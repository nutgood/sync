//! Dataset directories: bulk build of a generated shape into the on-disk store (PT-11.4,
//! M1) and opening a built dataset as a tree (PT-11.5, PT-11.6).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Instant;

use fsync_crypto::secret::{DedupKey, SpaceTagKey};
use fsync_prolly::{
    Builder, ChunkId, CountingStore, MemPageStore, NoEdges, PageCache, PageRef, Params, Reader,
    Root, SpaceChunking, TreeKeys,
};
use fsync_tree::{LeafSnapshotEdges, OpPos, TreeState, keys as tkeys, tree_keys};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::BenchError;
use crate::build::{BuiltPage, Entry, ParBuilder};
use crate::datagen::{self, Shape, ShapeKind};
use crate::results::{BuildRec, DatasetKey, LevelRec, ParamsRec, VerifyRec};
use crate::stats::Dist;
use crate::store::{DiskStore, DiskWriter};

/// Leaf entries generated per parallel chunk.
pub const CHUNK: usize = 1 << 20;

/// `meta.json` of a dataset directory (PT-11.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    /// Dataset.
    pub key: DatasetKey,
    /// Parameters.
    pub params: ParamsRec,
    /// Generator seed.
    pub seed: u64,
    /// Root page hash (hex).
    pub root_hash: String,
    /// Root level.
    pub root_level: u8,
    /// Leaf entries.
    pub root_count: u64,
    /// Root page chunk ID (hex).
    pub root_id: String,
    /// Root page CK (hex; the bench DK is a fixed test key).
    pub root_ck: String,
    /// Root page nonce prefix (hex).
    pub root_nonce: String,
    /// Height.
    pub height: u32,
    /// Distinct pages stored.
    pub pages: u64,
    /// Ciphertext bytes stored.
    pub bytes: u64,
    /// Build time.
    pub build_secs: f64,
    /// Log position the tree covers (the dataset's checkpoint seq).
    pub seq: u64,
}

impl Meta {
    /// The root this dataset's tree has.
    pub fn root(&self) -> Result<Root, BenchError> {
        let h = |s: &str, n: usize| -> Result<Vec<u8>, BenchError> {
            let v = hex::decode(s).map_err(|_| BenchError::Corrupt("meta.json hex"))?;
            if v.len() != n {
                return Err(BenchError::Corrupt("meta.json field length"));
            }
            Ok(v)
        };
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&h(&self.root_hash, 32)?);
        let mut id = [0u8; 32];
        id.copy_from_slice(&h(&self.root_id, 32)?);
        let mut ck = [0u8; 32];
        ck.copy_from_slice(&h(&self.root_ck, 32)?);
        let mut nonce = [0u8; 19];
        nonce.copy_from_slice(&h(&self.root_nonce, 19)?);
        Ok(Root {
            hash: fsync_prolly::PageHash(hash),
            level: self.root_level,
            count: self.root_count,
            page: Some(PageRef {
                id: ChunkId(id),
                ck: fsync_crypto::secret::ChunkKey::from_bytes(ck),
                nonce,
            }),
        })
    }
}

/// The fixed bench tree keys (PT-11.2 STK).
pub fn bench_keys() -> TreeKeys {
    tree_keys(&SpaceTagKey::from_bytes(datagen::STK))
}

/// The fixed bench DK's chunking (PT-11.2).
pub fn bench_chunking() -> Arc<SpaceChunking> {
    SpaceChunking::new(&bench_dk())
}

/// The fixed bench DK.
pub fn bench_dk() -> DedupKey {
    DedupKey::from_bytes(datagen::DK)
}

/// Parameters for a page target: `{target/4, target, 4·target}` (PT-3.4 ratios;
/// `PARAMS_V1` for 4096).
pub fn params_for(target: u32) -> Result<Params, BenchError> {
    let p = Params {
        min: target / 4,
        target,
        max: target.saturating_mul(4),
    };
    p.validate()?;
    Ok(p)
}

/// Build options.
#[derive(Clone, Debug)]
pub struct BuildOpts {
    /// Shape.
    pub shape: ShapeKind,
    /// Nodes including ROOT.
    pub nodes: u64,
    /// Page target.
    pub target: u32,
    /// Output directory (must not hold a dataset).
    pub dir: PathBuf,
    /// Run the PT-11.4 step 5 equality checks.
    pub verify: bool,
}

/// Sorted level-0 entries of a shape, produced chunk by chunk in parallel (PT-11.4
/// steps 2 and 3): the node map in `node_id` order, then the listing map by parent
/// `node_id`, name, child `node_id`.
pub struct EntrySource<'s> {
    shape: &'s Shape,
    nodes: Vec<([u8; 16], u32)>,
    folders: Vec<([u8; 16], u32)>,
    node_pos: usize,
    folder_pos: usize,
    /// Node-map entries produced.
    pub node_entries: u64,
    /// Listing entries produced.
    pub listing_entries: u64,
}

impl<'s> EntrySource<'s> {
    /// Sorts node IDs and folders (parallel).
    pub fn new(shape: &'s Shape) -> Self {
        let mut nodes: Vec<([u8; 16], u32)> = (0..shape.n)
            .into_par_iter()
            .map(|i| (datagen::node_id(i).0, i as u32))
            .collect();
        nodes.par_sort_unstable();
        let mut folders: Vec<([u8; 16], u32)> = shape
            .folders
            .par_iter()
            .enumerate()
            .filter(|(_, f)| f.k > 0)
            .map(|(o, f)| (datagen::node_id(f.node).0, o as u32))
            .collect();
        folders.par_sort_unstable();
        EntrySource {
            shape,
            nodes,
            folders,
            node_pos: 0,
            folder_pos: 0,
            node_entries: 0,
            listing_entries: 0,
        }
    }

    /// The next chunk of sorted entries, or `None` when done.
    pub fn next_chunk(&mut self) -> Option<Vec<Entry>> {
        let shape = self.shape;
        if self.node_pos < self.nodes.len() {
            let end = (self.node_pos + CHUNK).min(self.nodes.len());
            let out: Vec<Entry> = self.nodes[self.node_pos..end]
                .par_iter()
                .map(|(id, i)| {
                    (
                        tkeys::node_key(fsync_tree::NodeId(*id)).to_vec(),
                        shape.record(u64::from(*i)).encode(),
                    )
                })
                .collect();
            self.node_pos = end;
            self.node_entries += out.len() as u64;
            return Some(out);
        }
        if self.folder_pos < self.folders.len() {
            let mut end = self.folder_pos;
            let mut kids = 0usize;
            while end < self.folders.len() && kids < CHUNK {
                kids += shape.folders[self.folders[end].1 as usize].k as usize;
                end += 1;
            }
            let parts: Vec<Vec<Entry>> = self.folders[self.folder_pos..end]
                .par_iter()
                .map(|(pid, o)| {
                    let parent = fsync_tree::NodeId(*pid);
                    let mut v: Vec<Entry> = shape
                        .children(*o as usize)
                        .filter(|&c| shape.listed(c))
                        .map(|c| {
                            (
                                tkeys::listing_key(parent, &shape.name(c), datagen::node_id(c)),
                                Vec::new(),
                            )
                        })
                        .collect();
                    v.sort_unstable();
                    v
                })
                .collect();
            self.folder_pos = end;
            let out: Vec<Entry> = parts.into_iter().flatten().collect();
            self.listing_entries += out.len() as u64;
            return Some(out);
        }
        None
    }
}

/// Per-level page statistics (M1).
#[derive(Default)]
struct PageStats {
    by: BTreeMap<(u8, String), (Dist, Dist, Dist)>,
    all_pt: Dist,
    all_ct: Dist,
    per_level: Vec<u64>,
    manifests: u64,
    edges: u64,
}

impl PageStats {
    fn add(&mut self, p: &BuiltPage) {
        let map = if p.level > 0 {
            "branch"
        } else {
            match p.prefixes {
                (tkeys::NODE_PREFIX, tkeys::NODE_PREFIX) => "node",
                (tkeys::LISTING_PREFIX, tkeys::LISTING_PREFIX) => "listing",
                _ => "mixed",
            }
        };
        let e = self.by.entry((p.level, map.to_string())).or_default();
        e.0.record(u64::from(p.plaintext_len));
        e.1.record(p.ciphertext.len() as u64);
        e.2.record(u64::from(p.entries));
        self.all_pt.record(u64::from(p.plaintext_len));
        self.all_ct.record(p.ciphertext.len() as u64);
        let l = usize::from(p.level);
        if self.per_level.len() <= l {
            self.per_level.resize(l + 1, 0);
        }
        self.per_level[l] += 1;
        if p.edges > 0 {
            self.manifests += 1;
            self.edges += u64::from(p.edges);
        }
    }

    fn levels(&self) -> Vec<LevelRec> {
        self.by
            .iter()
            .map(|((level, map), (pt, ct, en))| LevelRec {
                level: *level,
                map: map.clone(),
                plaintext: pt.summary(),
                ciphertext: ct.summary(),
                entries: en.summary(),
            })
            .collect()
    }
}

/// Builds a dataset directory (PT-11.4): generate, sort, parallel build with sealing,
/// one writer thread appending pages in emission order; writes `meta.json` and returns
/// the M1 record.
pub fn build(opts: &BuildOpts) -> Result<BuildRec, BenchError> {
    let t0 = Instant::now();
    let params = params_for(opts.target)?;
    let shape = Shape::generate(opts.shape, opts.nodes)?;
    let gen_secs = t0.elapsed().as_secs_f64();
    let keys = bench_keys();
    let sealer = bench_chunking();

    let (tx, rx) = mpsc::sync_channel::<Vec<(ChunkId, Vec<u8>)>>(4);
    let mut writer = DiskWriter::create(&opts.dir)?;
    let wthread = std::thread::spawn(move || -> Result<(u64, u64), BenchError> {
        for batch in rx {
            for (id, ct) in batch {
                writer.append(&id, &ct)?;
            }
        }
        let bytes = writer.bytes();
        let pages = writer.finish()?;
        Ok((pages, bytes))
    });

    let mut stats = PageStats::default();
    let mut src = EntrySource::new(&shape);
    let root = {
        let mut out = |pages: Vec<BuiltPage>| -> Result<(), BenchError> {
            let mut batch = Vec::with_capacity(pages.len());
            for p in pages {
                stats.add(&p);
                let id = p.id.ok_or(BenchError::Check("unsealed page".into()))?;
                batch.push((id, p.ciphertext));
            }
            tx.send(batch)
                .map_err(|_| BenchError::Usage("page writer stopped".into()))
        };
        let edges = LeafSnapshotEdges;
        let mut b = ParBuilder::new(&keys, params, Some(sealer.clone()), &edges)?;
        while let Some(chunk) = src.next_chunk() {
            b.push_chunk(chunk, &mut out)?;
        }
        b.finish(&mut out)?
    };
    drop(tx);
    let (pages, bytes) = wthread
        .join()
        .map_err(|_| BenchError::Usage("page writer panicked".into()))??;
    let build_secs = t0.elapsed().as_secs_f64();

    let key = DatasetKey {
        shape: opts.shape.as_str().into(),
        nodes: opts.nodes,
        target: opts.target,
        variant: String::new(),
    };
    let rp = root
        .page
        .clone()
        .ok_or(BenchError::Check("unsealed root".into()))?;
    let meta = Meta {
        key: key.clone(),
        params: params.into(),
        seed: datagen::SEED,
        root_hash: hex::encode(root.hash.0),
        root_level: root.level,
        root_count: root.count,
        root_id: hex::encode(rp.id.0),
        root_ck: hex::encode(rp.ck.expose_secret()),
        root_nonce: hex::encode(rp.nonce),
        height: u32::from(root.level) + 1,
        pages,
        bytes,
        build_secs,
        seq: shape.base_seq(),
    };
    std::fs::write(
        opts.dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta)?,
    )?;

    let verify = if opts.verify {
        Some(verify_build(&shape, &keys, params, &root)?)
    } else {
        None
    };
    let mut depth = Dist::new();
    for i in 0..shape.n {
        depth.record(u64::from(shape.depth(i)));
    }
    Ok(BuildRec {
        key,
        format: Some(fsync_prolly::FORMAT_V1),
        params: params.into(),
        seed: datagen::SEED,
        leaf_entries: root.count,
        node_entries: src.node_entries,
        listing_entries: src.listing_entries,
        height: u32::from(root.level) + 1,
        pages_per_level: stats.per_level.clone(),
        levels: stats.levels(),
        all_plaintext: stats.all_pt.summary(),
        all_ciphertext: stats.all_ct.summary(),
        manifests: stats.manifests,
        edges: stats.edges,
        gen_secs,
        build_secs,
        depth: depth.summary(),
        largest_folder: u64::from(shape.largest_folder().1),
        folders: shape.folders.len() as u64,
        root_hash: hex::encode(root.hash.0),
        verify,
    })
}

/// PT-11.4 step 5: the parallel build's root equals the streaming `Builder`'s and the
/// state hash of a full replay of every node's ops through `TreeState`.
pub fn verify_build(
    shape: &Shape,
    keys: &TreeKeys,
    params: Params,
    root: &Root,
) -> Result<VerifyRec, BenchError> {
    let t = Instant::now();
    let mut b = Builder::new(keys, params, None, &NoEdges);
    let mut sink = Vec::new();
    let mut src = EntrySource::new(shape);
    while let Some(chunk) = src.next_chunk() {
        for (k, v) in &chunk {
            b.push(k, v, &mut sink)?;
        }
    }
    let br = b.finish(&mut sink)?;
    let builder_equal = br.hash == root.hash && br.level == root.level && br.count == root.count;
    let builder_secs = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let (h, n) = replay_hash(shape, keys, params)?;
    let replay_secs = t.elapsed().as_secs_f64();
    Ok(VerifyRec {
        builder_equal,
        replay_equal: h == root.hash,
        replay_ops: n,
        builder_secs,
        replay_secs,
    })
}

/// State hash after replaying every node's creation ops through the reducer, starting from
/// the initial state (PT-5.4); returns the number of ops.
pub fn replay_hash(
    shape: &Shape,
    keys: &TreeKeys,
    params: Params,
) -> Result<(fsync_prolly::PageHash, u64), BenchError> {
    let mut st = TreeState::initial_with_params(
        MemPageStore::new(),
        keys.clone(),
        params,
        PageCache::new(1 << 20),
    );
    let mut n = 0u64;
    pollster::block_on(async {
        for i in 1..shape.n {
            for (pos, input) in shape.replay_ops(i) {
                match st.apply(pos, input).await? {
                    fsync_tree::Outcome::Applied => {}
                    fsync_tree::Outcome::NoEffect(r) => {
                        return Err(BenchError::Check(format!(
                            "replay op of node {i} had no effect: {}",
                            r.as_str()
                        )));
                    }
                }
                n += 1;
            }
        }
        Ok::<_, BenchError>(())
    })?;
    let h = pollster::block_on(st.state_hash())?;
    Ok((h, n))
}

/// The page store type of an opened dataset.
pub type Store = Rc<CountingStore<DiskStore>>;

/// An opened dataset: its meta, regenerated shape and counting disk store.
pub struct Dataset {
    /// `meta.json`.
    pub meta: Meta,
    /// The generator shape (regenerated deterministically).
    pub shape: Shape,
    /// Store with counters.
    pub store: Store,
    /// Tree keys.
    pub keys: TreeKeys,
    /// Parameters.
    pub params: Params,
    /// Directory.
    pub dir: PathBuf,
}

impl Dataset {
    /// Opens `dir` (reads `meta.json`, loads the index, regenerates the shape).
    pub fn open(dir: &Path) -> Result<Dataset, BenchError> {
        let meta: Meta = serde_json::from_slice(&std::fs::read(dir.join("meta.json"))?)?;
        let kind = ShapeKind::parse(&meta.key.shape).ok_or(BenchError::Corrupt("shape"))?;
        if meta.seed != datagen::SEED {
            return Err(BenchError::Corrupt("dataset built with another seed"));
        }
        let shape = Shape::generate(kind, meta.key.nodes)?;
        let params: Params = meta.params.into();
        params.validate()?;
        let store = Rc::new(CountingStore::new(DiskStore::open(dir)?));
        Ok(Dataset {
            meta,
            shape,
            store,
            keys: bench_keys(),
            params,
            dir: dir.to_path_buf(),
        })
    }

    /// The dataset root.
    pub fn root(&self) -> Result<Root, BenchError> {
        self.meta.root()
    }

    /// A reader of the dataset's tree (via = the root page's own ID, PT-4.1).
    pub fn reader(&self, cache: PageCache) -> Result<Reader<Store>, BenchError> {
        let root = self.root()?;
        let via = root
            .page
            .as_ref()
            .map(|r| r.id)
            .ok_or(BenchError::Corrupt("root without page"))?;
        Ok(Reader::new(
            self.store.clone(),
            self.keys.clone(),
            self.params,
            root,
            via,
            cache,
        ))
    }

    /// The reducer state at the dataset's position (a checkpoint at `meta.seq`).
    pub fn state(&self, cache: PageCache) -> Result<TreeState<Store>, BenchError> {
        Ok(TreeState::from_checkpoint(
            self.reader(cache)?,
            self.meta.seq,
        ))
    }

    /// First position after the dataset.
    pub fn next_pos(&self) -> OpPos {
        OpPos {
            seq: self.meta.seq + 1,
            idx: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_build(shape: ShapeKind, n: u64, target: u32) -> (tempfile::TempDir, BuildRec) {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("ds");
        let rec = build(&BuildOpts {
            shape,
            nodes: n,
            target,
            dir,
            verify: true,
        })
        .unwrap();
        (d, rec)
    }

    /// PT-11.4 step 5: parallel build == Builder == replay through TreeState, for both
    /// shapes and a non-default page target.
    #[test]
    fn three_way_equality_pt_11_4() {
        for (shape, n, target) in [
            (ShapeKind::Drive, 30_000, 4096),
            (ShapeKind::Music, 30_000, 4096),
            (ShapeKind::Drive, 5_000, 1024),
        ] {
            let (_d, rec) = tmp_build(shape, n, target);
            let v = rec.verify.unwrap();
            assert!(v.builder_equal, "{shape:?}");
            assert!(v.replay_equal, "{shape:?}");
            assert!(v.replay_ops > n);
            assert_eq!(rec.node_entries, n);
            assert_eq!(rec.leaf_entries, rec.node_entries + rec.listing_entries);
            assert_eq!(rec.pages_per_level.len() as u32, rec.height);
        }
    }

    /// PT-11.5 / PT-3.9: an opened dataset reads back through verified reads; every node
    /// record and listing entry is present; a tampered segment is an integrity error.
    #[test]
    fn open_and_read_back_pt_11_5() {
        let (d, rec) = tmp_build(ShapeKind::Drive, 4_000, 4096);
        let dir = d.path().join("ds");
        let ds = Dataset::open(&dir).unwrap();
        assert_eq!(ds.meta.pages, rec.pages_per_level.iter().sum::<u64>());
        let st = ds.state(PageCache::new(1 << 20)).unwrap();
        pollster::block_on(async {
            for i in (0..4_000).step_by(37) {
                let r = st.record(datagen::node_id(i)).await.unwrap().unwrap();
                assert_eq!(r, ds.shape.record(i));
            }
            let h = st.state_hash().await.unwrap();
            assert_eq!(hex::encode(h.0), rec.root_hash);
            // Whole tree through the verified cursor.
            let mut cur = st
                .reader()
                .range(core::ops::Bound::Unbounded, core::ops::Bound::Unbounded);
            let mut n = 0u64;
            while cur.next().await.unwrap().is_some() {
                n += 1;
            }
            assert_eq!(n, rec.leaf_entries);
        });
        drop(st);
        drop(ds);
        // Tamper with one byte of the first segment.
        let seg = dir.join(crate::store::segment_name(0));
        let mut b = std::fs::read(&seg).unwrap();
        let mid = b.len() / 2;
        b[mid] ^= 0x40;
        std::fs::write(&seg, b).unwrap();
        let ds = Dataset::open(&dir).unwrap();
        let st = ds.state(PageCache::new(1 << 20)).unwrap();
        let r = pollster::block_on(async {
            let mut cur = st
                .reader()
                .range(core::ops::Bound::Unbounded, core::ops::Bound::Unbounded);
            loop {
                match cur.next().await {
                    Ok(Some(_)) => continue,
                    Ok(None) => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        });
        assert!(matches!(r, Err(fsync_prolly::ProllyError::Integrity(..))));
    }

    /// PT-3.4: page-target parameter sets keep the PT-3.4 ratios and validate.
    #[test]
    fn params_for_targets_pt_3_4() {
        assert_eq!(params_for(4096).unwrap(), fsync_prolly::PARAMS_V1);
        assert_eq!(params_for(16384).unwrap().max, 65536);
        assert!(params_for(32768).is_err());
    }

    /// meta.json with a wrong-length field is refused.
    #[test]
    fn meta_rejects_bad_hex() {
        let (d, _) = tmp_build(ShapeKind::Music, 500, 4096);
        let p = d.path().join("ds").join("meta.json");
        let mut m: Meta = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        m.root_nonce = "00".into();
        assert!(m.root().is_err());
        m.root_nonce = "zz".into();
        assert!(m.root().is_err());
    }
}
