//! Workloads on a built dataset (prolly-tree.md PT-11.6): reads R1-R3 under three cache
//! states (M2), reducer throughput W1 (M4), checkpoint cost W2 (M3), the adversarial
//! forced-cut run (M6) and whole-tree download (M7). Single-threaded through
//! `fsync-tree`, as a client would run them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use fsync_prolly::page::{self, Page};
use fsync_prolly::{
    ChunkId, DEFAULT_BUDGET_NATIVE, PageCache, PageSink, Reader, SealedPage, StoreError,
};
use fsync_tree::checkpoint::{self, CheckpointRoot};
use fsync_tree::{
    ChunkingCache, HeadKind, Input, LeafSnapshotEdges, MetaOp, NoEffect, NodeId, OpPos, Outcome,
    TreeOp, TreeState, VersionInput, keys as tkeys, kind,
};

use crate::BenchError;
use crate::datagen::{self, Shape, ShapeKind, rnd, role, tag};
use crate::dataset::{Dataset, Store, bench_dk};
use crate::results::{CaseRec, CheckpointRec, DatasetKey, ReadRec, ReducerRec};
use crate::stats::Dist;

/// Cache states of PT-11.6.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheState {
    /// Empty `PageCache` per operation.
    Cold,
    /// Only the PT-4.2 pinned levels (root and the level below).
    Pinned,
    /// 64 MiB LRU after 10,000 warm-up operations.
    Warm,
}

impl CacheState {
    /// All three, in report order.
    pub const ALL: [CacheState; 3] = [CacheState::Cold, CacheState::Pinned, CacheState::Warm];

    /// Name.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheState::Cold => "cold",
            CacheState::Pinned => "pinned",
            CacheState::Warm => "warm",
        }
    }

    fn cache(self) -> PageCache {
        match self {
            CacheState::Cold | CacheState::Warm => PageCache::new(DEFAULT_BUDGET_NATIVE),
            CacheState::Pinned => PageCache::new(0),
        }
    }
}

/// Per-operation measurement through the dataset's counting store.
struct Meter {
    pages: Dist,
    bytes: Dist,
    calls: Dist,
    lat: Dist,
}

impl Meter {
    fn new() -> Self {
        Meter {
            pages: Dist::new(),
            bytes: Dist::new(),
            calls: Dist::new(),
            lat: Dist::new(),
        }
    }

    fn begin(store: &Store) -> (fsync_prolly::StoreStats, Instant) {
        (store.stats(), Instant::now())
    }

    fn end(&mut self, store: &Store, b: (fsync_prolly::StoreStats, Instant)) {
        let lat = b.1.elapsed();
        let s = store.stats();
        self.pages.record(s.pages - b.0.pages);
        self.bytes.record(s.bytes - b.0.bytes);
        self.calls.record(s.calls - b.0.calls);
        self.lat.record(lat.as_micros() as u64);
    }

    fn rec(
        &self,
        key: &DatasetKey,
        op: &str,
        cache: CacheState,
        warmup: u64,
        notes: String,
    ) -> ReadRec {
        ReadRec {
            key: key.clone(),
            op: op.into(),
            cache: cache.as_str().into(),
            ops: self.pages.len(),
            warmup: Some(warmup),
            pages: self.pages.summary(),
            bytes: self.bytes.summary(),
            latency_us: self.lat.summary(),
            calls: self.calls.summary(),
            notes,
        }
    }
}

/// A uniformly random live node (reachable by path, not ROOT) for op `j` of stream `t`.
pub fn random_live(shape: &Shape, t: u64, j: u64) -> u64 {
    let mut k = 0u64;
    loop {
        let i = 1 + rnd(t, j.wrapping_mul(1 << 20).wrapping_add(k)) % (shape.n - 1).max(1);
        if shape.n == 1 {
            return 0;
        }
        if shape.live(i) || k > 10_000 {
            return i;
        }
        k += 1;
    }
}

/// A uniformly random folder ordinal for op `j` of stream `t`.
pub fn random_folder(shape: &Shape, t: u64, j: u64) -> usize {
    (rnd(t, j) % shape.folders.len() as u64) as usize
}

/// A uniformly random folder with at least one child (rejection sampling over
/// [`random_folder`]; most Drive folders at the BFS frontier are empty).
pub fn random_nonempty_folder(shape: &Shape, t: u64, j: u64) -> usize {
    for k in 0..100_000u64 {
        let f = random_folder(shape, t, j.wrapping_mul(1 << 17).wrapping_add(k));
        if shape.folders[f].k > 0 {
            return f;
        }
    }
    0
}

const T_R1: u64 = tag::WORK + 1;
const T_R1_WARM: u64 = tag::WORK + 2;
const T_R2: u64 = tag::WORK + 3;
const T_R2_WARM: u64 = tag::WORK + 4;
const T_R3: u64 = tag::WORK + 5;
const T_R3_WARM: u64 = tag::WORK + 6;
const T_W1: u64 = tag::WORK + 20;

/// Read workload options.
#[derive(Clone, Copy, Debug)]
pub struct ReadOpts {
    /// Measured operations per point (PT-11.6: 10,000).
    pub ops: u64,
    /// Warm-up operations for the warm state (PT-11.6: 10,000).
    pub warmup: u64,
}

impl Default for ReadOpts {
    fn default() -> Self {
        ReadOpts {
            ops: 10_000,
            warmup: 10_000,
        }
    }
}

/// Which read workloads to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOp {
    /// R1 open path.
    OpenPath,
    /// R2a list 100.
    List,
    /// R2a list the largest folder fully.
    ListLargest,
    /// R2b list 100 plus records.
    ListRecords,
    /// R2a on a uniformly random non-empty folder.
    ListNonEmpty,
    /// R2b on a uniformly random non-empty folder.
    ListRecordsNonEmpty,
    /// R3 move.
    Move,
}

impl ReadOp {
    /// All, in report order.
    pub const ALL: [ReadOp; 7] = [
        ReadOp::OpenPath,
        ReadOp::List,
        ReadOp::ListLargest,
        ReadOp::ListRecords,
        ReadOp::ListNonEmpty,
        ReadOp::ListRecordsNonEmpty,
        ReadOp::Move,
    ];

    /// Report name.
    pub fn as_str(self) -> &'static str {
        match self {
            ReadOp::OpenPath => "open path",
            ReadOp::List => "list 100",
            ReadOp::ListLargest => "list largest",
            ReadOp::ListRecords => "list 100 + records",
            ReadOp::ListNonEmpty => "list 100 (non-empty)",
            ReadOp::ListRecordsNonEmpty => "list 100 + records (non-empty)",
            ReadOp::Move => "move",
        }
    }

    /// Parses a report name or short name.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" | "open path" | "r1" => Some(ReadOp::OpenPath),
            "list" | "list 100" | "r2a" => Some(ReadOp::List),
            "largest" | "list largest" => Some(ReadOp::ListLargest),
            "records" | "list 100 + records" | "r2b" => Some(ReadOp::ListRecords),
            "list-nonempty" | "list 100 (non-empty)" => Some(ReadOp::ListNonEmpty),
            "records-nonempty" | "list 100 + records (non-empty)" => {
                Some(ReadOp::ListRecordsNonEmpty)
            }
            "move" | "r3" => Some(ReadOp::Move),
            _ => None,
        }
    }
}

/// Counters of op-specific notes.
#[derive(Default)]
struct Notes {
    depth: Dist,
    mismatch: u64,
    not_found: u64,
    entries: Dist,
    outcomes: BTreeMap<&'static str, u64>,
}

impl Notes {
    fn text(&self, op: ReadOp) -> String {
        match op {
            ReadOp::OpenPath => format!(
                "depth mean {:.2} max {}; not measured (same-name sibling): other node {}, not found {}",
                self.depth.summary().mean,
                self.depth.summary().max,
                self.mismatch,
                self.not_found
            ),
            ReadOp::List
            | ReadOp::ListRecords
            | ReadOp::ListLargest
            | ReadOp::ListNonEmpty
            | ReadOp::ListRecordsNonEmpty => format!(
                "entries/op mean {:.1} max {}",
                self.entries.summary().mean,
                self.entries.summary().max
            ),
            ReadOp::Move => self
                .outcomes
                .iter()
                .map(|(k, v)| format!("{k}: {v}"))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }
}

async fn one_read(
    ds: &Dataset,
    st: &TreeState<Store>,
    op: ReadOp,
    t: u64,
    j: u64,
    notes: &mut Notes,
) -> Result<bool, BenchError> {
    let shape = &ds.shape;
    match op {
        ReadOp::OpenPath => {
            let i = random_live(shape, t, j);
            let path = shape.path(i);
            let refs: Vec<&str> = path.iter().map(String::as_str).collect();
            // Same-named siblings (Drive's generated 1% duplicates and chance collisions)
            // make `resolve` pick the lowest node_id (spec 7.1), which can lead elsewhere
            // or nowhere. Such an open is a different operation (a cut-off walk), so it is
            // counted but not measured.
            let want = datagen::node_id(i);
            match st.resolve(&refs).await? {
                Some(g) if g == want => {}
                Some(_) => {
                    notes.mismatch += 1;
                    return Ok(false);
                }
                None => {
                    notes.not_found += 1;
                    return Ok(false);
                }
            }
            let r = st
                .record(want)
                .await?
                .ok_or_else(|| BenchError::Check("resolved node has no record".into()))?;
            if r.name.as_deref() != path.last().map(String::as_str) {
                return Err(BenchError::Check(format!("node {i} has another name")));
            }
            notes.depth.record(path.len() as u64);
        }
        ReadOp::List | ReadOp::ListRecords | ReadOp::ListNonEmpty | ReadOp::ListRecordsNonEmpty => {
            let f = if matches!(op, ReadOp::ListNonEmpty | ReadOp::ListRecordsNonEmpty) {
                random_nonempty_folder(shape, t, j)
            } else {
                random_folder(shape, t, j)
            };
            let parent = datagen::node_id(shape.folders[f].node);
            let kids = st.children(parent, None, 100).await?;
            notes.entries.record(kids.len() as u64);
            if matches!(op, ReadOp::ListRecords | ReadOp::ListRecordsNonEmpty) {
                for (_, id) in &kids {
                    st.record(*id)
                        .await?
                        .ok_or_else(|| BenchError::Check("listed node without record".into()))?;
                }
            }
        }
        ReadOp::ListLargest => {
            let (node, _) = shape.largest_folder();
            let parent = datagen::node_id(node);
            let mut after: Option<(String, NodeId)> = None;
            let mut n = 0u64;
            loop {
                let page = st
                    .children(
                        parent,
                        after.as_ref().map(|(s, id)| (s.as_str(), *id)),
                        1000,
                    )
                    .await?;
                n += page.len() as u64;
                match page.last() {
                    Some(l) if page.len() == 1000 => after = Some(l.clone()),
                    _ => break,
                }
            }
            notes.entries.record(n);
        }
        ReadOp::Move => {
            let node = 1 + rnd(t, j) % (shape.n - 1).max(1);
            let f = random_folder(shape, t ^ 0x55, j);
            let parent = datagen::node_id(shape.folders[f].node);
            let mut fork = st.fork();
            let o = fork
                .apply(
                    ds.next_pos(),
                    Input::Tree(TreeOp::Move {
                        node: datagen::node_id(node),
                        parent,
                        name: None,
                    }),
                )
                .await?;
            *notes.outcomes.entry(outcome_name(&o)).or_default() += 1;
        }
    }
    Ok(true)
}

fn outcome_name(o: &Outcome) -> &'static str {
    match o {
        Outcome::Applied => "applied",
        Outcome::NoEffect(r) => r.as_str(),
    }
}

/// Runs the read workloads (M2) for every cache state; returns one record per point.
pub fn reads(ds: &Dataset, ops: &[ReadOp], o: ReadOpts) -> Result<Vec<ReadRec>, BenchError> {
    let mut out = Vec::new();
    for &op in ops {
        for cache in CacheState::ALL {
            out.push(read_point(ds, op, cache, o)?);
        }
    }
    Ok(out)
}

/// One (operation, cache state) point.
pub fn read_point(
    ds: &Dataset,
    op: ReadOp,
    cache: CacheState,
    o: ReadOpts,
) -> Result<ReadRec, BenchError> {
    let (t, tw) = match op {
        ReadOp::OpenPath => (T_R1, T_R1_WARM),
        ReadOp::List
        | ReadOp::ListRecords
        | ReadOp::ListLargest
        | ReadOp::ListNonEmpty
        | ReadOp::ListRecordsNonEmpty => (T_R2, T_R2_WARM),
        ReadOp::Move => (T_R3, T_R3_WARM),
    };
    let st = ds.state(cache.cache())?;
    let n_ops = if op == ReadOp::ListLargest { 1 } else { o.ops };
    pollster::block_on(async {
        // The PT-5.1 base check runs once per base (tree-2 item 4); run it before forking
        // so that each measured move pays only for its own reads.
        if op == ReadOp::Move {
            st.state_hash().await?;
        }
        let mut scratch = Notes::default();
        let warm_op = if op == ReadOp::ListLargest {
            ReadOp::List
        } else {
            op
        };
        let warmup = match cache {
            CacheState::Cold => 0,
            // Load the pinned levels.
            CacheState::Pinned => 16,
            CacheState::Warm => o.warmup,
        };
        for j in 0..warmup {
            one_read(ds, &st, warm_op, tw, j, &mut scratch).await?;
        }
        let mut m = Meter::new();
        let mut notes = Notes::default();
        // Unmeasured opens (see `one_read`) are replaced by further draws, so every point
        // measures `n_ops` operations; give up if most draws fail.
        let mut j = 0u64;
        while m.pages.len() < n_ops {
            if j >= 2 * n_ops + 100 {
                return Err(BenchError::Check(format!(
                    "{}: only {} of {j} operations measurable",
                    op.as_str(),
                    m.pages.len()
                )));
            }
            if cache == CacheState::Cold {
                st.reader().clear_cache();
            }
            let b = Meter::begin(&ds.store);
            if one_read(ds, &st, op, t, j, &mut notes).await? {
                m.end(&ds.store, b);
            }
            j += 1;
        }
        Ok(m.rec(&ds.meta.key, op.as_str(), cache, warmup, notes.text(op)))
    })
}

// ---------------------------------------------------------------------- W1 / W2

/// One stream item: one or two reducer inputs (a create carries its version op).
pub type Item = Vec<(OpPos, Input)>;

/// The W1 op stream (PT-11.6): `count` items at positions after `start`, with the
/// shape's mix. Drive: 30% create (+1 version), 25% version, 10% rename, 10% move,
/// 5% delete, 3% restore, 17% meta. Music: 60% meta, 20% create (+version), 10% version,
/// 5% move, 5% delete.
pub fn w1_stream(shape: &Shape, start: OpPos, count: u64) -> Vec<Item> {
    w1_items(shape, start, count).collect()
}

/// Generate the same workload lazily when generation time is not being measured.
pub fn w1_items(shape: &Shape, start: OpPos, count: u64) -> impl Iterator<Item = Item> + '_ {
    let mut g = StreamGen {
        shape,
        created: Vec::new(),
        heads: HashMap::new(),
        deleted: BTreeSet::new(),
        undeleted: BTreeSet::new(),
    };
    (0..count).map(move |j| g.item(j, start.seq + j))
}

struct StreamGen<'s> {
    shape: &'s Shape,
    /// Created nodes: (index, is_folder).
    created: Vec<(u64, bool)>,
    /// Current heads of nodes touched by the stream.
    heads: HashMap<u64, Vec<[u8; 32]>>,
    deleted: BTreeSet<u64>,
    undeleted: BTreeSet<u64>,
}

impl StreamGen<'_> {
    fn total(&self) -> u64 {
        self.shape.n + self.created.len() as u64
    }

    fn is_deleted(&self, i: u64) -> bool {
        if self.deleted.contains(&i) {
            return true;
        }
        i < self.shape.n && self.shape.deleted(i) && !self.undeleted.contains(&i)
    }

    fn random_node(&self, r: u64) -> u64 {
        1 + r % (self.total() - 1).max(1)
    }

    fn is_file(&self, i: u64) -> bool {
        if i < self.shape.n {
            self.shape.kind(i) == kind::FILE
        } else {
            !self.created[(i - self.shape.n) as usize].1
        }
    }

    fn random_file(&self, j: u64) -> u64 {
        for k in 0..64 {
            let i = self.random_node(rnd(T_W1 + 1, j.wrapping_mul(64).wrapping_add(k)));
            if self.is_file(i) {
                return i;
            }
        }
        self.random_node(rnd(T_W1 + 1, j))
    }

    fn random_folder_node(&self, j: u64) -> u64 {
        let r = rnd(T_W1 + 2, j);
        let folders = self.shape.folders.len() as u64;
        let pick = r % folders;
        match self.shape.kind {
            // Music creates go into albums.
            ShapeKind::Music => {
                for k in 0..64 {
                    let f = (rnd(T_W1 + 2, j.wrapping_mul(64).wrapping_add(k)) % folders) as usize;
                    let node = self.shape.folders[f].node;
                    if self.shape.role(node) == role::ALBUM {
                        return node;
                    }
                }
                self.shape.folders[pick as usize].node
            }
            ShapeKind::Drive => self.shape.folders[pick as usize].node,
        }
    }

    fn heads_of(&self, i: u64) -> Vec<[u8; 32]> {
        if let Some(h) = self.heads.get(&i) {
            return h.clone();
        }
        if i < self.shape.n {
            self.shape
                .record(i)
                .heads
                .iter()
                .map(|h| h.version_id)
                .collect()
        } else {
            Vec::new()
        }
    }

    fn version(&mut self, i: u64, j: u64, pos: OpPos) -> (OpPos, Input) {
        let parents = self.heads_of(i);
        let vid = rnd32w(T_W1 + 3, j);
        self.heads.insert(i, vec![vid]);
        let media = if self.shape.kind == ShapeKind::Music {
            "audio/flac"
        } else {
            datagen::MEDIA[(rnd(T_W1 + 4, j) % 20) as usize].0
        };
        (
            pos,
            Input::Version(VersionInput {
                node: datagen::node_id(i),
                version_id: vid,
                parents,
                kind: HeadKind::Version,
                manifest_id: Some(rnd32w(T_W1 + 5, j)),
                edges_hash: Some(rnd32w(T_W1 + 6, j)),
                fk_epoch: Some(0),
                fk: Some(datagen::fk_wrap(1 << 50 | j, 7)),
                size: Some(1000 + rnd(T_W1 + 7, j) % 100_000_000),
                mtime: Some(1_700_000_000_000 + (j as i64) * 1000),
                media_type: Some(media.into()),
                dest: None,
            }),
        )
    }

    fn item(&mut self, j: u64, seq: u64) -> Item {
        let at = |idx| OpPos { seq, idx };
        let u = rnd(T_W1, j) % 100;
        let action = match self.shape.kind {
            ShapeKind::Drive => match u {
                0..30 => 0,  // create
                30..55 => 1, // version
                55..65 => 2, // rename
                65..75 => 3, // move
                75..80 => 4, // delete
                80..83 => 5, // restore
                _ => 6,      // meta
            },
            ShapeKind::Music => match u {
                0..60 => 6,
                60..80 => 0,
                80..90 => 1,
                90..95 => 3,
                _ => 4,
            },
        };
        let name = || format!("w1 {} {:x}.dat", j, rnd(T_W1 + 8, j) & 0xffff);
        match action {
            0 => {
                let parent = self.random_folder_node(j);
                let i = self.total();
                let folder = self.shape.kind == ShapeKind::Drive && rnd(T_W1 + 9, j) % 100 < 8;
                self.created.push((i, folder));
                let create = (
                    at(0),
                    Input::Tree(TreeOp::Create {
                        node: datagen::node_id(i),
                        parent: datagen::node_id(parent),
                        name: name(),
                        kind: if folder { kind::FOLDER } else { kind::FILE },
                    }),
                );
                if folder {
                    vec![create]
                } else {
                    let v = self.version(i, j, at(1));
                    vec![create, v]
                }
            }
            1 => {
                let i = self.random_file(j);
                vec![self.version(i, j, at(0))]
            }
            2 => {
                let i = self.random_node(rnd(T_W1 + 10, j));
                vec![(
                    at(0),
                    Input::Tree(TreeOp::Rename {
                        node: datagen::node_id(i),
                        name: name(),
                    }),
                )]
            }
            3 => {
                let i = self.random_node(rnd(T_W1 + 11, j));
                let parent = self.random_folder_node(j ^ (1 << 62));
                vec![(
                    at(0),
                    Input::Tree(TreeOp::Move {
                        node: datagen::node_id(i),
                        parent: datagen::node_id(parent),
                        name: None,
                    }),
                )]
            }
            4 => {
                let i = self.random_node(rnd(T_W1 + 12, j));
                self.deleted.insert(i);
                self.undeleted.remove(&i);
                vec![(
                    at(0),
                    Input::Tree(TreeOp::Delete {
                        node: datagen::node_id(i),
                    }),
                )]
            }
            5 => {
                // A deleted node: one deleted by the stream, else a base trash node.
                let mut i = self.deleted.iter().next().copied();
                if i.is_none() {
                    for k in 0..256 {
                        let c =
                            self.random_node(rnd(T_W1 + 13, j.wrapping_mul(256).wrapping_add(k)));
                        if self.is_deleted(c) {
                            i = Some(c);
                            break;
                        }
                    }
                }
                let i = i.unwrap_or_else(|| self.random_node(rnd(T_W1 + 13, j)));
                self.deleted.remove(&i);
                self.undeleted.insert(i);
                vec![(
                    at(0),
                    Input::Tree(TreeOp::Restore {
                        node: datagen::node_id(i),
                    }),
                )]
            }
            _ => {
                let i = self.random_node(rnd(T_W1 + 14, j));
                let mut set = BTreeMap::new();
                match self.shape.kind {
                    ShapeKind::Music => {
                        set.insert(
                            "rating".to_string(),
                            Some(datagen::cbor_uint(1 + rnd(T_W1 + 15, j) % 5)),
                        );
                    }
                    ShapeKind::Drive => {
                        if rnd(T_W1 + 15, j).is_multiple_of(2) {
                            set.insert("starred".to_string(), Some(vec![0xF5]));
                        } else {
                            set.insert("color".to_string(), Some(datagen::cbor_text("blue")));
                        }
                    }
                }
                vec![(
                    at(0),
                    Input::Meta(MetaOp {
                        node: datagen::node_id(i),
                        set,
                    }),
                )]
            }
        }
    }
}

fn rnd32w(t: u64, j: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (w, c) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        c.copy_from_slice(&rnd(t ^ ((w as u64 + 1) << 48), j).to_le_bytes());
    }
    out
}

/// W1 and W2 options.
#[derive(Clone, Debug)]
pub struct OpsOpts {
    /// Checkpoint points (items since the base), ascending; the stream length is the last.
    pub ks: Vec<u64>,
    /// Warm-up reads before W1 (PT-11.6: warm cache).
    pub warmup: u64,
}

/// Runs W1 (reducer throughput, warm cache) and W2 (checkpoint after the first K items,
/// then incremental verification against the dataset root).
pub fn ops(ds: &Dataset, o: &OpsOpts) -> Result<(ReducerRec, Vec<CheckpointRec>), BenchError> {
    let total = o.ks.iter().copied().max().unwrap_or(0);
    let stream = w1_stream(&ds.shape, ds.next_pos(), total);
    let mut st = ds.state(PageCache::new(DEFAULT_BUDGET_NATIVE))?;
    let mut chunking = ChunkingCache::new();
    let dk = bench_dk();
    pollster::block_on(async {
        let mut scratch = Notes::default();
        for j in 0..o.warmup {
            one_read(ds, &st, ReadOp::OpenPath, T_R1_WARM, j, &mut scratch).await?;
        }
        let mut apply_secs = 0f64;
        let mut inputs = 0u64;
        let mut reads = (0u64, 0u64);
        let mut no_effect: BTreeMap<&'static str, u64> = BTreeMap::new();
        let mut cps = Vec::new();
        let mut series = o.clone();
        series.ks.sort_unstable();
        series.ks.dedup();
        let mut next_k = series.ks.iter().copied().peekable();
        for (j, item) in stream.into_iter().enumerate() {
            let s0 = ds.store.stats();
            let t = Instant::now();
            for (pos, input) in item {
                inputs += 1;
                if let Outcome::NoEffect(r) = st.apply(pos, input).await? {
                    *no_effect.entry(r.as_str()).or_default() += 1;
                }
            }
            apply_secs += t.elapsed().as_secs_f64();
            let s1 = ds.store.stats();
            reads.0 += s1.pages - s0.pages;
            reads.1 += s1.bytes - s0.bytes;
            if next_k.peek() == Some(&(j as u64 + 1)) {
                next_k.next();
                cps.push(
                    checkpoint_point(ds, &st, &mut chunking, &dk, &series, j as u64 + 1, inputs)
                        .await?,
                );
            }
        }
        let items = total;
        let rec = ReducerRec {
            key: ds.meta.key.clone(),
            items,
            warmup: Some(o.warmup),
            ks: series.ks,
            inputs,
            inputs_per_sec: inputs as f64 / apply_secs.max(1e-9),
            items_per_sec: items as f64 / apply_secs.max(1e-9),
            pages_per_input: reads.0 as f64 / inputs.max(1) as f64,
            bytes_per_input: reads.1 as f64 / inputs.max(1) as f64,
            no_effect: no_effect
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            secs: apply_secs,
        };
        let _ = &mut st;
        Ok((rec, cps))
    })
}

/// W2 at one K: hash-only compute, seal, store the new pages, verify incrementally.
async fn checkpoint_point(
    ds: &Dataset,
    st: &TreeState<Store>,
    chunking: &mut ChunkingCache,
    dk: &fsync_crypto::secret::DedupKey,
    series: &OpsOpts,
    k: u64,
    inputs: u64,
) -> Result<CheckpointRec, BenchError> {
    let t = Instant::now();
    let u = fsync_prolly::apply(st.reader(), &st.overlay().0).await?;
    let hash_secs = t.elapsed().as_secs_f64();
    drop(u);
    let t = Instant::now();
    let cp = st.seal_checkpoint(chunking, dk).await?;
    let seal_secs = t.elapsed().as_secs_f64();
    let mut per_level = Vec::new();
    let mut bytes = 0u64;
    let mut edges = 1u64;
    let mut manifests = 1u64;
    for p in &cp.pages {
        let l = usize::from(p.level);
        if per_level.len() <= l {
            per_level.resize(l + 1, 0);
        }
        per_level[l] += 1;
        bytes += p.ciphertext.len() as u64;
        if !p.edges.is_empty() {
            manifests += 1;
            edges += p.edges.len() as u64;
        }
    }
    ds.store.put_pages(&cp.pages).await?;
    let seq = st
        .last_applied()
        .map(|p| p.seq)
        .ok_or(BenchError::Check("nothing applied".into()))?;
    let cpr = CheckpointRoot::from_root(seq, &cp.root)?;
    let prev = ds.reader(PageCache::new(DEFAULT_BUDGET_NATIVE))?;
    let next = Reader::new(
        ds.store.clone(),
        ds.keys.clone(),
        ds.params,
        cp.root.clone(),
        cpr.root.id,
        PageCache::new(DEFAULT_BUDGET_NATIVE),
    );
    let t = Instant::now();
    let rep = checkpoint::verify_incremental(&prev, st, &cpr, &next).await?;
    let verify_secs = t.elapsed().as_secs_f64();
    ds.store.inner().clear_scratch()?;
    Ok(CheckpointRec {
        key: ds.meta.key.clone(),
        k,
        warmup: Some(series.warmup),
        ks: series.ks.clone(),
        inputs,
        mutations: st.overlay().0.len() as u64,
        pages_per_level: per_level,
        bytes,
        edges,
        manifests,
        hash_secs,
        seal_secs,
        verify_pages: rep.pages_fetched,
        verify_bytes: rep.bytes_fetched,
        verify_secs,
    })
}

// ---------------------------------------------------------------------- M7

/// A sink that only counts.
#[derive(Default)]
struct CountSink {
    pages: core::cell::Cell<u64>,
    bytes: core::cell::Cell<u64>,
}

impl PageSink for CountSink {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
        self.pages.set(self.pages.get() + pages.len() as u64);
        self.bytes
            .set(self.bytes.get() + pages.iter().map(|p| p.ciphertext.len() as u64).sum::<u64>());
        Ok(())
    }
}

/// M7: `prefetch_all` with full PT-3.9 verification of every page.
pub fn whole_tree(ds: &Dataset) -> Result<CaseRec, BenchError> {
    let r = ds.reader(PageCache::new(DEFAULT_BUDGET_NATIVE))?;
    let sink = CountSink::default();
    let t = Instant::now();
    let n = pollster::block_on(r.prefetch_all_with(&sink, &LeafSnapshotEdges))?;
    let secs = t.elapsed().as_secs_f64();
    if n != ds.meta.pages {
        return Err(BenchError::Check(format!(
            "prefetch_all read {n} pages, the dataset has {}",
            ds.meta.pages
        )));
    }
    Ok(CaseRec {
        key: ds.meta.key.clone(),
        case: "whole tree (prefetch_all, verified)".into(),
        pages: n,
        max_page: 0,
        rewritten: None,
        bytes: sink.bytes.get(),
        secs,
        plaintext: Default::default(),
        notes: format!("{:.0} pages/s, single thread", n as f64 / secs.max(1e-9)),
    })
}

// ---------------------------------------------------------------------- M6

/// Grinds a child name of `parent` whose listing entry has no natural cut at level 0
/// (the attacker holds STK, so it can evaluate the boundary PRF, PT-3.14).
pub fn ground_name(ds: &Dataset, parent: NodeId, id: NodeId, c: u64) -> (String, u32) {
    let d = ds.params.target - ds.params.min;
    let mut salt = 0u32;
    loop {
        let name = format!("adv {c:07} {salt:x}");
        let key = tkeys::listing_key(parent, &name, id);
        let w = page::leaf_weight(&key, &[]);
        if !page::natural(page::prf(&ds.keys, 0, &key), w, d) {
            return (name, salt);
        }
        salt += 1;
    }
}

/// M6 (PT-3.14, PT-11.6): one folder of `children` nodes whose listing entries never hit
/// a natural cut; page sizes in the run and pages rewritten by an insert at the start of
/// the run vs at the start of a normal folder.
pub fn adversarial(ds: &Dataset, children: u64) -> Result<Vec<CaseRec>, BenchError> {
    let mut st = ds.state(PageCache::new(DEFAULT_BUDGET_NATIVE))?;
    let mut chunking = ChunkingCache::new();
    let dk = bench_dk();
    let base = ds.shape.n;
    let folder = datagen::node_id(base);
    let mut seq = ds.next_pos().seq;
    let mut grind = 0u64;
    let mut out = Vec::new();
    pollster::block_on(async {
        let t = Instant::now();
        let o = st
            .apply(
                OpPos { seq, idx: 0 },
                Input::Tree(TreeOp::Create {
                    node: folder,
                    parent: fsync_tree::ROOT,
                    name: "adversarial run".into(),
                    kind: kind::FOLDER,
                }),
            )
            .await?;
        if o != Outcome::Applied {
            return Err(BenchError::Check("adversarial folder not created".into()));
        }
        for c in 0..children {
            seq += 1;
            let id = datagen::node_id(base + 1 + c);
            let (name, salt) = ground_name(ds, folder, id, c);
            grind += u64::from(salt);
            let o = st
                .apply(
                    OpPos { seq, idx: 0 },
                    Input::Tree(TreeOp::Create {
                        node: id,
                        parent: folder,
                        name,
                        kind: kind::FILE,
                    }),
                )
                .await?;
            if o != Outcome::Applied {
                return Err(BenchError::Check("adversarial child not created".into()));
            }
        }
        let apply_secs = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let cp = st.materialize_to(&mut chunking, &dk, &*ds.store).await?;
        let mat_secs = t.elapsed().as_secs_f64();
        // Pages of the run: level-0 pages whose first key is in the folder's listing range.
        let prefix = tkeys::listing_prefix(folder);
        let mut run = Dist::new();
        let mut run_bytes = 0u64;
        for p in cp.pages.iter().filter(|p| p.level == 0) {
            let pt = p.r#ref.open(&p.ciphertext)?;
            if let Page::Leaf(es) = page::decode(&pt)?
                && es.first().is_some_and(|(k, _)| k.starts_with(&prefix))
            {
                run.record(pt.len() as u64);
                run_bytes += p.ciphertext.len() as u64;
            }
        }
        let rs = run.summary();
        out.push(CaseRec {
            key: ds.meta.key.clone(),
            case: format!("adversarial run, {} children: pages in the run", children),
            pages: rs.n,
            max_page: rs.max,
            rewritten: None,
            bytes: run_bytes,
            secs: apply_secs + mat_secs,
            plaintext: rs,
            notes: format!(
                "grinding tries/name {:.3}; apply {:.1} s, materialize {:.1} s",
                1.0 + grind as f64 / children.max(1) as f64,
                apply_secs,
                mat_secs
            ),
        });
        seq += 1;
        // Insert at the start of the run.
        let (largest, k) = ds.shape.largest_folder();
        for (case, parent, name) in [
            (
                "insert at the start of the adversarial run".to_string(),
                folder,
                "! first".to_string(),
            ),
            (
                format!("insert at the start of a normal folder ({k} children)"),
                datagen::node_id(largest),
                "! first".to_string(),
            ),
        ] {
            let mut f = st.fork();
            let id = datagen::node_id(base + children + 10 + u64::from(case.len() as u32));
            let o = f
                .apply(
                    OpPos { seq, idx: 0 },
                    Input::Tree(TreeOp::Create {
                        node: id,
                        parent,
                        name,
                        kind: kind::FILE,
                    }),
                )
                .await?;
            if o != Outcome::Applied {
                return Err(BenchError::Check("insert had no effect".into()));
            }
            let t = Instant::now();
            let cp = f.seal_checkpoint(&mut chunking, &dk).await?;
            let secs = t.elapsed().as_secs_f64();
            let mut d = Dist::new();
            let mut bytes = 0u64;
            for p in &cp.pages {
                d.record(p.ciphertext.len() as u64);
                bytes += p.ciphertext.len() as u64;
            }
            let leaf = cp.pages.iter().filter(|p| p.level == 0).count() as u64;
            out.push(CaseRec {
                key: ds.meta.key.clone(),
                // A run of another size is another case and never replaces this one.
                case: format!("{case}, run of {children}"),
                pages: cp.pages.len() as u64,
                max_page: d.summary().max,
                rewritten: Some(cp.pages.len() as u64),
                bytes,
                secs,
                plaintext: d.summary(),
                notes: format!("leaf pages rewritten {leaf}"),
            });
        }
        Ok::<_, BenchError>(())
    })?;
    ds.store.inner().clear_scratch()?;
    Ok(out)
}

/// Names of no-effect reasons (for stable output ordering).
pub fn no_effect_name(r: NoEffect) -> &'static str {
    r.as_str()
}

/// Every chunk ID of a reader's tree (test helper; walks with `prefetch_all`).
pub fn tree_ids(r: &Reader<Store>) -> Result<Vec<ChunkId>, BenchError> {
    #[derive(Default)]
    struct Ids(core::cell::RefCell<Vec<ChunkId>>);
    impl PageSink for Ids {
        async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
            self.0.borrow_mut().extend(pages.iter().map(|p| p.r#ref.id));
            Ok(())
        }
    }
    let ids = Ids::default();
    pollster::block_on(r.prefetch_all(&ids))?;
    Ok(ids.0.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::{BuildOpts, build};

    fn ds(shape: ShapeKind, n: u64) -> (tempfile::TempDir, Dataset) {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("ds");
        build(&BuildOpts {
            shape,
            nodes: n,
            target: 4096,
            dir: dir.clone(),
            verify: false,
        })
        .unwrap();
        let ds = Dataset::open(&dir).unwrap();
        (d, ds)
    }

    /// PT-11.6 R1-R3: every read workload runs under the three cache states; cold reads
    /// at least `height` pages per open path; warm reads fewer pages than cold.
    #[test]
    fn read_workloads_pt_11_6() {
        let (_d, ds) = ds(ShapeKind::Drive, 20_000);
        let o = ReadOpts {
            ops: 200,
            warmup: 500,
        };
        let recs = reads(&ds, &ReadOp::ALL, o).unwrap();
        assert_eq!(recs.len(), 21);
        let get = |op: &str, c: &str| {
            recs.iter()
                .find(|r| r.op == op && r.cache == c)
                .unwrap()
                .clone()
        };
        let cold = get("open path", "cold");
        let warm = get("open path", "warm");
        assert_eq!(cold.ops, 200);
        assert_eq!((cold.warmup, warm.warmup), (Some(0), Some(500)));
        assert!(cold.pages.mean >= f64::from(ds.meta.height));
        assert!(warm.pages.mean < cold.pages.mean);
        assert!(get("list largest", "cold").ops == 1);
        assert!(get("move", "pinned").notes.contains("applied"));
    }

    /// R1 on Music: every generated path resolves to its node (unique artist and album
    /// names), and every point measures exactly `ops` opens.
    #[test]
    fn music_open_path_resolves_every_target() {
        let (_d, ds) = ds(ShapeKind::Music, 30_000);
        let o = ReadOpts {
            ops: 300,
            warmup: 50,
        };
        for cache in CacheState::ALL {
            let r = read_point(&ds, ReadOp::OpenPath, cache, o).unwrap();
            assert_eq!(r.ops, 300);
            assert!(
                r.notes.ends_with("other node 0, not found 0"),
                "{}",
                r.notes
            );
        }
    }

    /// PT-11.6 W1/W2: the stream applies, checkpoints verify against the base
    /// (PT-8.5), and checkpoint cost grows with K.
    #[test]
    fn ops_and_checkpoints_pt_11_6() {
        for shape in [ShapeKind::Drive, ShapeKind::Music] {
            let (_d, ds) = ds(shape, 15_000);
            let (w1, cps) = ops(
                &ds,
                &OpsOpts {
                    ks: vec![100, 10, 1000, 100],
                    warmup: 100,
                },
            )
            .unwrap();
            assert_eq!((w1.items, w1.warmup), (1000, Some(100)));
            assert!(w1.inputs >= 1000);
            assert_eq!(cps.len(), 3);
            assert_eq!(w1.ks, [10, 100, 1000]);
            assert!(cps.iter().all(|c| c.warmup == w1.warmup && c.ks == w1.ks));
            assert!(cps[0].bytes < cps[2].bytes);
            assert!(cps.iter().all(|c| c.verify_pages > 0 && c.edges >= 2));
        }
    }

    /// W1 stream generation is deterministic and positions strictly increase.
    #[test]
    fn stream_is_deterministic() {
        let s = Shape::generate(ShapeKind::Drive, 3_000).unwrap();
        let start = OpPos {
            seq: s.base_seq() + 1,
            idx: 0,
        };
        let a = w1_stream(&s, start, 500);
        let b = w1_stream(&s, start, 500);
        assert_eq!(a, b);
        let mut last = OpPos::default();
        for item in &a {
            for (p, _) in item {
                assert!(*p > last);
                last = *p;
            }
        }
    }

    /// M7: prefetch reads every stored page exactly once, verified.
    #[test]
    fn whole_tree_m7() {
        let (_d, ds) = ds(ShapeKind::Music, 10_000);
        let r = whole_tree(&ds).unwrap();
        assert_eq!(r.pages, ds.meta.pages);
        assert_eq!(r.bytes, ds.meta.bytes);
        let ids = tree_ids(&ds.reader(PageCache::new(1 << 20)).unwrap()).unwrap();
        let mut stored: Vec<ChunkId> = ds.store.inner().ids().collect();
        let mut ids = ids;
        ids.sort();
        stored.sort();
        assert_eq!(ids, stored);
    }

    /// M6 / PT-3.14: a ground run has only forced cuts (pages near MAX), and an insert at
    /// its start rewrites the run while a normal folder rewrites a page or two per level.
    #[test]
    fn adversarial_run_pt_3_14() {
        let (_d, ds) = ds(ShapeKind::Drive, 5_000);
        let recs = adversarial(&ds, 3_000).unwrap();
        assert_eq!(recs.len(), 3);
        let run = &recs[0];
        assert!(run.pages >= 5);
        assert!(
            run.plaintext.p50 >= u64::from(ds.params.max) - 200,
            "{:?}",
            run.plaintext
        );
        let adv = recs[1].rewritten.unwrap();
        let normal = recs[2].rewritten.unwrap();
        assert!(adv >= run.pages, "{adv} {}", run.pages);
        assert!(normal < adv);
    }
}
