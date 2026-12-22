//! Deterministic dataset generator (prolly-tree.md PT-11.2, PT-11.3).
//!
//! Counter-based: every attribute of node `i` is a pure function of `(seed, tag, i)`
//! through [`rnd`], so attributes can be computed in parallel with no shared RNG state.
//! Nodes are numbered in BFS order (ROOT is 0), so each folder's children are the
//! contiguous index range `[first, first + k)`.
//!
//! The generator also defines, for every node, the log ops whose replay through the
//! reducer produces exactly its record ([`Shape::replay_ops`]); the record itself
//! ([`Shape::record`]) is built from the same [`NodeSpec`], so "bulk build == replay" is a
//! checkable property (PT-11.4 step 5).

use std::collections::BTreeMap;

use fsync_crypto::{ctx, hash};
use fsync_tree::{
    DocInput, DocSnapshot, DocState, FK_WRAP_LEN, Head, HeadKind, Input, MetaOp, MountInput,
    NodeId, NodeRecord, OpPos, ROOT, SnapshotInput, SpaceId, TreeOp, VersionInput, kind,
    opaque_doc_step,
};

use crate::BenchError;

/// The generator seed (PT-11.2).
pub const SEED: u64 = 0xF070_5EED;

/// The standard SplitMix64 finalizer (PT-11.2).
pub fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `rnd(tag, i) = splitmix64(seed ^ splitmix64(tag) ^ splitmix64(i))` (PT-11.2).
pub fn rnd(tag: u64, i: u64) -> u64 {
    splitmix64(SEED ^ splitmix64(tag) ^ splitmix64(i))
}

/// `rnd` of a sub-attribute `j` of item `i` (e.g. head `j` of node `i`).
fn rnd2(tag: u64, i: u64, j: u64) -> u64 {
    rnd(tag ^ (j.wrapping_add(1) << 40), i)
}

/// 32 pseudo-random bytes for `(tag, i, j)`.
fn rnd32(tag: u64, i: u64, j: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (w, chunk) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&rnd2(tag, i, j * 4 + w as u64).to_le_bytes());
    }
    out
}

/// Attribute tags (inputs to [`rnd`]).
pub mod tag {
    /// Drive: child-count bucket.
    pub const KIDS: u64 = 1;
    /// Drive: child count within the bucket.
    pub const KIDS_IN: u64 = 2;
    /// Drive: child is a folder.
    pub const FOLDER: u64 = 3;
    /// Drive: folder is a mount.
    pub const MOUNT: u64 = 4;
    /// Drive: node is deleted.
    pub const DELETED: u64 = 5;
    /// Name words.
    pub const NAME: u64 = 6;
    /// Drive: duplicate of the previous sibling's name.
    pub const DUP: u64 = 7;
    /// Media type.
    pub const MEDIA: u64 = 8;
    /// Size.
    pub const SIZE: u64 = 9;
    /// mtime.
    pub const MTIME: u64 = 10;
    /// Conflict (two heads).
    pub const CONFLICT: u64 = 11;
    /// Metadata fields.
    pub const META: u64 = 12;
    /// version_id bytes.
    pub const VID: u64 = 13;
    /// manifest_id bytes.
    pub const MANIFEST: u64 = 14;
    /// edges_hash bytes.
    pub const EDGES: u64 = 15;
    /// FkWrap bytes.
    pub const FK: u64 = 16;
    /// Mount target space.
    pub const SPACE: u64 = 17;
    /// Music: albums per artist.
    pub const ALBUMS: u64 = 18;
    /// Music: tracks per album.
    pub const TRACKS: u64 = 19;
    /// Music: cover per album.
    pub const COVER: u64 = 20;
    /// Music: rating present.
    pub const RATING: u64 = 21;
    /// Document payload bytes.
    pub const DOC: u64 = 22;
    /// Name suffix " (n)".
    pub const SUFFIX: u64 = 23;
    /// Workload streams (benchmark ops).
    pub const WORK: u64 = 100;
}

/// Bench node IDs: `node_id(i) = H("fsync bench node v1" || u64_le(i))[0..16]` for
/// `i >= 1`; node 0 is ROOT (PT-11.2).
pub fn node_id(i: u64) -> NodeId {
    if i == 0 {
        return ROOT;
    }
    let h = hash::hash(ctx::BENCH_NODE, &[&i.to_le_bytes()]);
    let mut id = [0u8; 16];
    id.copy_from_slice(&h[..16]);
    NodeId(id)
}

/// Fixed test keys (PT-11.2).
pub const STK: [u8; 32] = [0x11; 32];
/// Fixed test DK (PT-11.2).
pub const DK: [u8; 32] = [0x22; 32];
/// Fixed test SEK (PT-11.2).
pub const SEK: [u8; 32] = [0x33; 32];

/// Dataset shape (PT-11.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShapeKind {
    /// Drive: random folder fan-out table, files with heads and some metadata.
    Drive,
    /// Music: Music/artist/album/track plus playlist documents.
    Music,
}

impl ShapeKind {
    /// Lowercase name.
    pub fn as_str(self) -> &'static str {
        match self {
            ShapeKind::Drive => "drive",
            ShapeKind::Music => "music",
        }
    }

    /// Parses `drive` / `music`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "drive" => Some(ShapeKind::Drive),
            "music" => Some(ShapeKind::Music),
            _ => None,
        }
    }
}

/// Node roles (one byte per node).
pub mod role {
    /// ROOT.
    pub const ROOT: u8 = 0;
    /// Drive folder.
    pub const FOLDER: u8 = 1;
    /// Drive file.
    pub const FILE: u8 = 2;
    /// Drive mount (kind 3).
    pub const MOUNT: u8 = 3;
    /// Music: the `Music` folder.
    pub const MUSIC_DIR: u8 = 4;
    /// Music: the `Playlists` folder.
    pub const PLAYLISTS_DIR: u8 = 5;
    /// Music: artist folder.
    pub const ARTIST: u8 = 6;
    /// Music: album folder.
    pub const ALBUM: u8 = 7;
    /// Music: track file.
    pub const TRACK: u8 = 8;
    /// Music: `cover.jpg`.
    pub const COVER: u8 = 9;
    /// Music: playlist document (kind 2).
    pub const DOC: u8 = 10;
}

/// A folder: its node, its children range and BFS depth (PT-11.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Folder {
    /// Node index.
    pub node: u64,
    /// First child index.
    pub first: u64,
    /// Number of children.
    pub k: u32,
    /// Depth (ROOT = 0).
    pub depth: u8,
    /// Shape-specific: Music artist ordinal (artist) or `artist << 8 | album` (album).
    pub aux: u64,
}

/// A generated dataset shape: the folder table and per-node parent folder and role.
#[derive(Debug)]
pub struct Shape {
    /// Shape kind.
    pub kind: ShapeKind,
    /// Number of nodes including ROOT.
    pub n: u64,
    /// Folders in BFS order (ascending node index).
    pub folders: Vec<Folder>,
    /// Parent folder ordinal of each node (`u32::MAX` for ROOT).
    pub parent_folder: Vec<u32>,
    /// Role of each node ([`role`]).
    pub roles: Vec<u8>,
}

/// Drive child-count buckets `(cumulative per-mille, lo, hi)` (PT-11.3).
const DRIVE_BUCKETS: [(u64, u64, u64); 6] = [
    (300, 0, 2),
    (600, 3, 10),
    (850, 11, 50),
    (970, 51, 500),
    (995, 501, 5_000),
    (1000, 5_001, 100_000),
];

fn drive_k(node: u64) -> u64 {
    let (lo, hi) = if node == 0 {
        (51, 500)
    } else {
        let u = rnd(tag::KIDS, node) % 1000;
        let b = DRIVE_BUCKETS
            .iter()
            .find(|b| u < b.0)
            .unwrap_or(&DRIVE_BUCKETS[5]);
        (b.1, b.2)
    };
    lo + rnd(tag::KIDS_IN, node) % (hi - lo + 1)
}

/// Music: albums of artist ordinal `a`: `1 + r%4 + [r%8 == 0] * (r%20)`.
fn music_albums(a: u64) -> u64 {
    let r = rnd(tag::ALBUMS, a);
    1 + r % 4
        + if (r >> 16).is_multiple_of(8) {
            (r >> 32) % 20
        } else {
            0
        }
}

/// Music: `(tracks, cover)` of album key `a << 8 | j`.
fn music_album(key: u64) -> (u64, bool) {
    (8 + rnd(tag::TRACKS, key) % 9, rnd(tag::COVER, key) & 1 == 1)
}

/// Largest node count the shape arrays support (`u32` parent ordinals and indices).
pub const MAX_NODES: u64 = u32::MAX as u64;

impl Shape {
    /// Generates the shape with exactly `n` nodes (ROOT included), sequential BFS
    /// (PT-11.4 step 1).
    pub fn generate(kind: ShapeKind, n: u64) -> Result<Shape, BenchError> {
        if n == 0 || n > MAX_NODES {
            return Err(BenchError::Usage(format!(
                "node count must be 1..={MAX_NODES}"
            )));
        }
        let mut s = Shape {
            kind,
            n,
            folders: vec![Folder {
                node: 0,
                first: 1,
                k: 0,
                depth: 0,
                aux: 0,
            }],
            parent_folder: vec![u32::MAX; n as usize],
            roles: vec![role::ROOT; n as usize],
        };
        match kind {
            ShapeKind::Drive => s.gen_drive(),
            ShapeKind::Music => s.gen_music(),
        }
        Ok(s)
    }

    fn push_children(
        &mut self,
        f: usize,
        next: &mut u64,
        k: u64,
        mut child: impl FnMut(&mut Shape, u64, u64) -> (u8, Option<u64>),
    ) {
        let k = k.min(self.n - *next).min(u64::from(u32::MAX));
        self.folders[f].first = *next;
        self.folders[f].k = k as u32;
        let depth = self.folders[f].depth;
        for p in 0..k {
            let c = *next + p;
            self.parent_folder[c as usize] = f as u32;
            let (r, aux) = child(self, c, p);
            self.roles[c as usize] = r;
            if let Some(aux) = aux {
                self.folders.push(Folder {
                    node: c,
                    first: 0,
                    k: 0,
                    depth: depth.saturating_add(1),
                    aux,
                });
            }
        }
        *next += k;
    }

    fn gen_drive(&mut self) {
        let mut next = 1u64;
        let mut f = 0usize;
        while next < self.n && f < self.folders.len() {
            let node = self.folders[f].node;
            let depth = self.folders[f].depth;
            let last_queued = f + 1 == self.folders.len();
            let mut k = drive_k(node);
            if last_queued {
                // Keep the BFS alive until exactly N nodes exist (PT-11.3).
                k = k.max(1);
            }
            self.push_children(f, &mut next, k, |_, c, p| {
                let forced = last_queued && p == 0;
                let folder =
                    forced || (u32::from(depth) + 1 < 20 && rnd(tag::FOLDER, c) % 10_000 < 800);
                if !folder {
                    (role::FILE, None)
                } else if !forced && rnd(tag::MOUNT, c).is_multiple_of(10_000) {
                    (role::MOUNT, None)
                } else {
                    (role::FOLDER, Some(0))
                }
            });
            f += 1;
        }
    }

    /// Music: the number of artists `A` such that the full tree has at least `n` nodes.
    fn music_plan(n: u64) -> (u64, u64) {
        let mut a = 0u64;
        let mut sub = 0u64;
        let mut tracks = 0u64;
        loop {
            let docs = (tracks / 1000).max(1);
            if 3 + a + docs + sub >= n || a >= n {
                return (a, docs);
            }
            let albums = music_albums(a);
            sub += albums;
            for j in 0..albums {
                let (t, c) = music_album(a << 8 | j);
                sub += t + u64::from(c);
                tracks += t;
            }
            a += 1;
        }
    }

    fn gen_music(&mut self) {
        let (artists, docs) = Self::music_plan(self.n);
        let mut next = 1u64;
        // ROOT -> Music, Playlists.
        self.push_children(0, &mut next, 2, |_, _, p| {
            if p == 0 {
                (role::MUSIC_DIR, Some(0))
            } else {
                (role::PLAYLISTS_DIR, Some(0))
            }
        });
        let mut f = 1usize;
        while next < self.n && f < self.folders.len() {
            let node = self.folders[f].node;
            let r = self.roles[node as usize];
            let aux = self.folders[f].aux;
            match r {
                role::MUSIC_DIR => {
                    self.push_children(f, &mut next, artists, |_, _, p| (role::ARTIST, Some(p)));
                }
                role::PLAYLISTS_DIR => {
                    self.push_children(f, &mut next, docs, |_, _, _| (role::DOC, None));
                }
                role::ARTIST => {
                    let albums = music_albums(aux);
                    self.push_children(f, &mut next, albums, |_, _, j| {
                        (role::ALBUM, Some(aux << 8 | j))
                    });
                }
                role::ALBUM => {
                    let (t, cover) = music_album(aux);
                    self.push_children(f, &mut next, t + u64::from(cover), |_, _, p| {
                        if p < t {
                            (role::TRACK, None)
                        } else {
                            (role::COVER, None)
                        }
                    });
                }
                _ => {}
            }
            f += 1;
        }
    }

    // ------------------------------------------------------------------ structure

    /// Parent node index of `i` (`None` for ROOT).
    pub fn parent(&self, i: u64) -> Option<u64> {
        let f = *self.parent_folder.get(i as usize)?;
        (f != u32::MAX).then(|| self.folders[f as usize].node)
    }

    /// Folder ordinal of node `i`, if it is a folder (binary search; folders are sorted).
    pub fn folder_ordinal(&self, i: u64) -> Option<usize> {
        self.folders.binary_search_by_key(&i, |f| f.node).ok()
    }

    /// Depth of `i` (ROOT = 0).
    pub fn depth(&self, i: u64) -> u32 {
        match self.parent_folder.get(i as usize) {
            Some(&f) if f != u32::MAX => u32::from(self.folders[f as usize].depth) + 1,
            _ => 0,
        }
    }

    /// Role of `i`.
    pub fn role(&self, i: u64) -> u8 {
        self.roles[i as usize]
    }

    /// Node kind (PT-5.3 member 2).
    pub fn kind(&self, i: u64) -> u64 {
        match self.role(i) {
            role::ROOT
            | role::FOLDER
            | role::MUSIC_DIR
            | role::PLAYLISTS_DIR
            | role::ARTIST
            | role::ALBUM => kind::FOLDER,
            role::MOUNT => kind::MOUNT,
            role::DOC => kind::DOCUMENT,
            _ => kind::FILE,
        }
    }

    /// Whether node `i` is a folder with a children range (mounts are not).
    pub fn is_folder(&self, i: u64) -> bool {
        self.kind(i) == kind::FOLDER
    }

    /// Drive: 3% of non-ROOT nodes are deleted (trash: record kept, not listed).
    pub fn deleted(&self, i: u64) -> bool {
        self.kind == ShapeKind::Drive && i != 0 && rnd(tag::DELETED, i) % 100 < 3
    }

    /// Listed in the listing map (PT-5.1): not ROOT and not deleted.
    pub fn listed(&self, i: u64) -> bool {
        i != 0 && !self.deleted(i)
    }

    /// Reachable by path: listed and every ancestor listed (or ROOT).
    pub fn live(&self, i: u64) -> bool {
        if i == 0 {
            return true;
        }
        let mut cur = i;
        while cur != 0 {
            if !self.listed(cur) {
                return false;
            }
            match self.parent(cur) {
                Some(p) => cur = p,
                None => return false,
            }
        }
        true
    }

    /// Names from ROOT down to `i` (empty for ROOT).
    pub fn path(&self, i: u64) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = i;
        while cur != 0 {
            out.push(self.name(cur));
            match self.parent(cur) {
                Some(p) => cur = p,
                None => break,
            }
        }
        out.reverse();
        out
    }

    /// Largest folder by child count: `(node, k)`.
    pub fn largest_folder(&self) -> (u64, u32) {
        self.folders
            .iter()
            .max_by_key(|f| (f.k, std::cmp::Reverse(f.node)))
            .map_or((0, 0), |f| (f.node, f.k))
    }

    /// Children index range of folder ordinal `f`.
    pub fn children(&self, f: usize) -> std::ops::Range<u64> {
        let fo = &self.folders[f];
        fo.first..fo.first + u64::from(fo.k)
    }

    // ------------------------------------------------------------------ names

    /// The name of node `i` (PT-5.2 valid, 8..=40 B for Drive). ROOT has none (`""`).
    pub fn name(&self, i: u64) -> String {
        match self.role(i) {
            role::ROOT => String::new(),
            role::MUSIC_DIR => "Music".into(),
            role::PLAYLISTS_DIR => "Playlists".into(),
            role::ARTIST => {
                let f = self.folder_ordinal(i).map_or(0, |o| self.folders[o].aux);
                artist_name(f)
            }
            role::ALBUM => {
                let key = self.folder_ordinal(i).map_or(0, |o| self.folders[o].aux);
                album_name(key)
            }
            role::TRACK => {
                let pos = self.position(i);
                format!("{:02} {}.flac", pos + 1, words(tag::NAME, i, 2, 5, true))
            }
            role::COVER => "cover.jpg".into(),
            role::DOC => format!("Playlist {:05}", self.position(i) + 1),
            _ => self.drive_name(i),
        }
    }

    /// Position of `i` among its siblings.
    fn position(&self, i: u64) -> u64 {
        match self.parent_folder.get(i as usize) {
            Some(&f) if f != u32::MAX => i - self.folders[f as usize].first,
            _ => 0,
        }
    }

    fn drive_name(&self, i: u64) -> String {
        // 1% duplicate the previous sibling's name (which may itself be a duplicate).
        let first = self
            .parent_folder
            .get(i as usize)
            .filter(|&&f| f != u32::MAX)
            .map_or(i, |&f| self.folders[f as usize].first);
        let mut src = i;
        while src > first && rnd(tag::DUP, src).is_multiple_of(100) {
            src -= 1;
        }
        drive_name_of(src, self.role(src))
    }

    // ------------------------------------------------------------------ records

    /// Log position of node `i`'s batch (ops of the node's creation): `seq = 2i`.
    pub fn seq_of(i: u64) -> u64 {
        2 * i
    }

    /// The log position the whole dataset covers (the checkpoint `seq`).
    pub fn base_seq(&self) -> u64 {
        2 * self.n + 1
    }

    /// The full description of node `i`'s state.
    pub fn spec(&self, i: u64) -> NodeSpec {
        let r = self.role(i);
        let mut spec = NodeSpec {
            id: node_id(i),
            parent: self.parent(i).map(node_id),
            name: (i != 0).then(|| self.name(i)),
            kind: self.kind(i),
            mount: None,
            heads: Vec::new(),
            meta: BTreeMap::new(),
            doc: None,
            deleted: self.deleted(i),
        };
        match r {
            role::MOUNT => {
                let mut s = [0u8; 16];
                s.copy_from_slice(&rnd32(tag::SPACE, i, 0)[..16]);
                spec.mount = Some(SpaceId(s));
            }
            role::FILE => {
                let media = rnd(tag::MEDIA, i) as usize % MEDIA.len();
                let heads = if rnd(tag::CONFLICT, i).is_multiple_of(1000) {
                    2
                } else {
                    1
                };
                for h in 0..heads {
                    spec.heads
                        .push(head_spec(i, h, MEDIA[media].0, log_uniform_size(i, h)));
                }
                if rnd(tag::META, i).is_multiple_of(10) {
                    drive_meta(i, &mut spec.meta);
                }
            }
            role::TRACK => {
                let size = 5_000_000 + rnd(tag::SIZE, i) % 55_000_001;
                spec.heads.push(head_spec(i, 0, "audio/flac", size));
                self.track_meta(i, &mut spec.meta);
            }
            role::COVER => {
                let size = 50_000 + rnd(tag::SIZE, i) % 1_950_001;
                spec.heads.push(head_spec(i, 0, "image/jpeg", size));
            }
            role::DOC => {
                let mut payload = Vec::with_capacity(96);
                for j in 0..12 {
                    payload.extend_from_slice(&rnd2(tag::DOC, i, j).to_le_bytes());
                }
                spec.doc = Some(DocSpec {
                    payload,
                    snapshot_manifest: rnd32(tag::MANIFEST, i, 99),
                    fk: fk_wrap(i, 99),
                });
            }
            _ => {}
        }
        spec
    }

    fn track_meta(&self, i: u64, meta: &mut BTreeMap<String, Vec<u8>>) {
        let (artist, album) = match self.parent_folder.get(i as usize) {
            Some(&f) if f != u32::MAX => {
                let key = self.folders[f as usize].aux;
                (artist_name(key >> 8), album_name(key))
            }
            _ => (String::new(), String::new()),
        };
        let pos = self.position(i);
        meta.insert("artist".into(), cbor_text(&artist));
        meta.insert("album".into(), cbor_text(&album));
        meta.insert("title".into(), cbor_text(&words(tag::NAME, i, 2, 5, true)));
        meta.insert("track".into(), cbor_uint(pos + 1));
        meta.insert("year".into(), cbor_uint(1960 + rnd2(tag::META, i, 1) % 66));
        meta.insert(
            "genre".into(),
            cbor_text(GENRES[rnd2(tag::META, i, 2) as usize % GENRES.len()]),
        );
        meta.insert(
            "duration".into(),
            cbor_uint(90 + rnd2(tag::META, i, 3) % 600),
        );
        if rnd(tag::RATING, i).is_multiple_of(5) {
            meta.insert("rating".into(), cbor_uint(1 + rnd2(tag::RATING, i, 1) % 5));
        }
    }

    /// The node record of `i` (PT-5.3), exactly what [`replay_ops`](Self::replay_ops)
    /// produces through the reducer.
    pub fn record(&self, i: u64) -> NodeRecord {
        self.spec(i).record(Self::seq_of(i))
    }

    /// The ops that create node `i` and give it its record, in log order (PT-11.4 step 5).
    /// ROOT has none.
    pub fn replay_ops(&self, i: u64) -> Vec<(OpPos, Input)> {
        if i == 0 {
            return Vec::new();
        }
        self.spec(i).ops(Self::seq_of(i))
    }
}

// ---------------------------------------------------------------------- node specs

/// One version head of a generated node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadSpec {
    /// `version_id`.
    pub version_id: [u8; 32],
    /// `manifest_id`.
    pub manifest_id: [u8; 32],
    /// `edges_hash`.
    pub edges_hash: [u8; 32],
    /// 73-byte `FkWrap` (crypto.md `SymWrap`: `0x01 || nonce || ct`).
    pub fk: Vec<u8>,
    /// Plaintext size.
    pub size: u64,
    /// mtime (ms).
    pub mtime: i64,
    /// Media type.
    pub media_type: String,
}

/// A playlist document's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocSpec {
    /// The one accepted `doc` payload.
    pub payload: Vec<u8>,
    /// Snapshot object `manifest_id`.
    pub snapshot_manifest: [u8; 32],
    /// Snapshot `FkWrap`.
    pub fk: Vec<u8>,
}

/// Everything about one generated node (PT-11.2, PT-11.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSpec {
    /// Node ID.
    pub id: NodeId,
    /// Parent (None for ROOT).
    pub parent: Option<NodeId>,
    /// Name (None for ROOT).
    pub name: Option<String>,
    /// Kind.
    pub kind: u64,
    /// Mount target (kind 3).
    pub mount: Option<SpaceId>,
    /// Version heads in op order.
    pub heads: Vec<HeadSpec>,
    /// Metadata fields.
    pub meta: BTreeMap<String, Vec<u8>>,
    /// Document state.
    pub doc: Option<DocSpec>,
    /// Deleted (trash).
    pub deleted: bool,
}

/// The engine name of generated documents.
pub const DOC_ENGINE: &str = "loro";

impl NodeSpec {
    /// Op indices in the node's batch: create 0, heads 1.., meta, doc, delete.
    fn layout(&self) -> (u32, u32, u32) {
        let after_heads = 1 + self.heads.len() as u32;
        let meta_idx = after_heads;
        let doc_idx = meta_idx + u32::from(!self.meta.is_empty());
        let del_idx = doc_idx + u32::from(self.doc.is_some());
        (meta_idx, doc_idx, del_idx)
    }

    /// The record the reducer holds after [`ops`](Self::ops) at batch `seq`.
    pub fn record(&self, seq: u64) -> NodeRecord {
        let (_, doc_idx, _) = self.layout();
        let mut heads: Vec<Head> = self
            .heads
            .iter()
            .enumerate()
            .map(|(h, s)| Head {
                version_id: s.version_id,
                pos: OpPos {
                    seq,
                    idx: 1 + h as u32,
                },
                kind: HeadKind::Version,
                manifest_id: Some(s.manifest_id),
                edges_hash: Some(s.edges_hash),
                fk_epoch: Some(0),
                fk: Some(s.fk.clone()),
                size: Some(s.size),
                mtime: Some(s.mtime),
                media_type: Some(s.media_type.clone()),
                dest: None,
            })
            .collect();
        heads.sort_by_key(|a| a.version_id);
        NodeRecord {
            parent: self.parent,
            name: self.name.clone(),
            kind: self.kind,
            deleted: self.deleted,
            moved_to: None,
            mount: self.mount,
            meta: self.meta.clone(),
            heads,
            doc: self.doc.as_ref().map(|d| DocState {
                engine: DOC_ENGINE.into(),
                engine_version: 1,
                state: opaque_doc_step(&[0; 32], &d.payload),
                n: 1,
                last: OpPos { seq, idx: doc_idx },
                snapshot: Some(DocSnapshot {
                    manifest_id: d.snapshot_manifest,
                    at_seq: seq,
                    pos: OpPos {
                        seq: seq + 1,
                        idx: 0,
                    },
                    fk_epoch: Some(0),
                    fk: Some(d.fk.clone()),
                }),
            }),
        }
    }

    /// The reducer inputs that create this node, at batch `seq` (and `seq + 1` for a
    /// document snapshot).
    pub fn ops(&self, seq: u64) -> Vec<(OpPos, Input)> {
        let (meta_idx, doc_idx, del_idx) = self.layout();
        let at = |idx| OpPos { seq, idx };
        let mut out = Vec::new();
        let (Some(parent), Some(name)) = (self.parent, self.name.clone()) else {
            return out;
        };
        let create = match self.mount {
            Some(space) => Input::Mount(MountInput {
                node: self.id,
                parent,
                name,
                space,
            }),
            None => Input::Tree(TreeOp::Create {
                node: self.id,
                parent,
                name,
                kind: self.kind,
            }),
        };
        out.push((at(0), create));
        for (h, s) in self.heads.iter().enumerate() {
            out.push((
                at(1 + h as u32),
                Input::Version(VersionInput {
                    node: self.id,
                    version_id: s.version_id,
                    parents: Vec::new(),
                    kind: HeadKind::Version,
                    manifest_id: Some(s.manifest_id),
                    edges_hash: Some(s.edges_hash),
                    fk_epoch: Some(0),
                    fk: Some(s.fk.clone()),
                    size: Some(s.size),
                    mtime: Some(s.mtime),
                    media_type: Some(s.media_type.clone()),
                    dest: None,
                }),
            ));
        }
        if !self.meta.is_empty() {
            out.push((
                at(meta_idx),
                Input::Meta(MetaOp {
                    node: self.id,
                    set: self
                        .meta
                        .iter()
                        .map(|(k, v)| (k.clone(), Some(v.clone())))
                        .collect(),
                }),
            ));
        }
        if let Some(d) = &self.doc {
            out.push((
                at(doc_idx),
                Input::Doc(DocInput {
                    node: self.id,
                    engine: DOC_ENGINE.into(),
                    engine_version: 1,
                    payload: d.payload.clone(),
                }),
            ));
        }
        if self.deleted {
            out.push((at(del_idx), Input::Tree(TreeOp::Delete { node: self.id })));
        }
        if let Some(d) = &self.doc {
            out.push((
                OpPos {
                    seq: seq + 1,
                    idx: 0,
                },
                Input::Snapshot(SnapshotInput {
                    node: self.id,
                    manifest_id: d.snapshot_manifest,
                    at_seq: seq,
                    state: opaque_doc_step(&[0; 32], &d.payload),
                    fk_epoch: Some(0),
                    fk: Some(d.fk.clone()),
                }),
            ));
        }
        out
    }
}

/// A 73-byte `FkWrap`: `0x01 || 72 pseudo-random bytes` (crypto.md C-12.3 shape).
pub fn fk_wrap(i: u64, j: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(FK_WRAP_LEN);
    v.push(0x01);
    let mut k = 0u64;
    while v.len() < FK_WRAP_LEN {
        v.extend_from_slice(&rnd32(tag::FK, i, j * 8 + k));
        k += 1;
    }
    v.truncate(FK_WRAP_LEN);
    v
}

fn head_spec(i: u64, h: u64, media: &str, size: u64) -> HeadSpec {
    HeadSpec {
        version_id: rnd32(tag::VID, i, h),
        manifest_id: rnd32(tag::MANIFEST, i, h),
        edges_hash: rnd32(tag::EDGES, i, h),
        fk: fk_wrap(i, h),
        size,
        mtime: 1_420_000_000_000 + (rnd2(tag::MTIME, i, h) % 360_000_000_000) as i64,
        media_type: media.into(),
    }
}

/// Log-uniform size between 1 KB and ~2 GB, integer arithmetic only.
fn log_uniform_size(i: u64, h: u64) -> u64 {
    let r = rnd2(tag::SIZE, i, h);
    let e = r % 21;
    let base = 1000u64 << e;
    base + (r >> 8) % base
}

/// 20 media types with their extensions (PT-11.3).
pub const MEDIA: [(&str, &str); 20] = [
    ("application/pdf", "pdf"),
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/heic", "heic"),
    ("video/mp4", "mp4"),
    ("video/quicktime", "mov"),
    ("audio/mpeg", "mp3"),
    ("audio/flac", "flac"),
    ("text/plain", "txt"),
    ("text/markdown", "md"),
    ("text/csv", "csv"),
    ("application/zip", "zip"),
    ("application/json", "json"),
    ("application/vnd.oasis.opendocument.text", "odt"),
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "docx",
    ),
    (
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xlsx",
    ),
    ("application/x-tar", "tar"),
    ("image/svg+xml", "svg"),
    ("text/html", "html"),
    ("application/octet-stream", "bin"),
];

const GENRES: [&str; 12] = [
    "Rock",
    "Jazz",
    "Classical",
    "Electronic",
    "Hip-Hop",
    "Folk",
    "Pop",
    "Metal",
    "Ambient",
    "Blues",
    "Soul",
    "Reggae",
];

const COLORS: [&str; 8] = [
    "red", "orange", "yellow", "green", "blue", "purple", "gray", "pink",
];

const SYLLABLES: [&str; 32] = [
    "ka", "lo", "mi", "ra", "ten", "vo", "su", "ne", "bar", "qui", "del", "fo", "ga", "ris", "ma",
    "to", "pen", "lu", "sa", "ver", "ni", "co", "dra", "be", "zu", "han", "el", "or", "pi", "mon",
    "ta", "ly",
];

/// One pseudo-word of 1..=3 syllables from `r`.
fn word(r: u64, capital: bool) -> String {
    let n = 1 + (r % 3) as usize;
    let mut w = String::new();
    for s in 0..n {
        w.push_str(SYLLABLES[((r >> (8 + 5 * s)) & 31) as usize]);
    }
    if capital && let Some(c) = w.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    w
}

/// `lo..=hi` words for `(tag, i)`, joined by spaces.
fn words(t: u64, i: u64, lo: u64, hi: u64, capital: bool) -> String {
    let n = lo + rnd(t, i) % (hi - lo + 1);
    (0..n)
        .map(|j| word(rnd2(t, i, j + 1), capital))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `n` as a capitalized pseudo-word of base-32 syllables (least significant first, at
/// least one): injective, so it makes the name it ends unique.
fn ordinal_word(mut n: u64) -> String {
    let mut w = String::new();
    loop {
        w.push_str(SYLLABLES[(n & 31) as usize]);
        n >>= 5;
        if n == 0 {
            break;
        }
    }
    if let Some(c) = w.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    w
}

/// Artist `a`: 1–2 pseudo-words, then the ordinal word of `a`, so artist names are unique
/// in the flat `Music` folder (implementation note bench-3: without it, about a third of
/// the artists shared a one-word name with a sibling and R1 resolved elsewhere).
fn artist_name(a: u64) -> String {
    format!(
        "{} {}",
        words(tag::NAME ^ 0xA0, a, 1, 2, true),
        ordinal_word(a)
    )
}

/// Album `key = a << 8 | j`: 1–3 pseudo-words, then the ordinal word of `j` (unique within
/// the artist).
fn album_name(key: u64) -> String {
    format!(
        "{} {}",
        words(tag::NAME ^ 0xA1, key, 1, 3, true),
        ordinal_word(key & 0xff)
    )
}

/// Drive name `<1–3 words>[ (n)].<ext>`, 8..=40 bytes (folders and mounts: no extension).
fn drive_name_of(i: u64, r: u8) -> String {
    let mut base = words(tag::NAME, i, 1, 3, false);
    let mut extra = 10u64;
    while base.len() < 8 {
        base.push(' ');
        base.push_str(&word(rnd2(tag::NAME, i, extra), false));
        extra += 1;
    }
    let suffix = if rnd(tag::SUFFIX, i).is_multiple_of(20) {
        format!(" ({})", 1 + rnd2(tag::SUFFIX, i, 1) % 9)
    } else {
        String::new()
    };
    let ext = if r == role::FILE {
        format!(".{}", MEDIA[rnd(tag::MEDIA, i) as usize % MEDIA.len()].1)
    } else {
        String::new()
    };
    let room = 40usize.saturating_sub(suffix.len() + ext.len());
    base.truncate(room);
    let trimmed = base.trim_end().to_string();
    let mut name = trimmed;
    while name.len() < 8 - (suffix.len() + ext.len()).min(7) {
        name.push('x');
    }
    format!("{name}{suffix}{ext}")
}

fn drive_meta(i: u64, meta: &mut BTreeMap<String, Vec<u8>>) {
    let m = 1 + rnd2(tag::META, i, 1) % 3;
    let start = rnd2(tag::META, i, 2) % 3;
    for j in 0..m {
        match (start + j) % 3 {
            0 => {
                meta.insert("starred".into(), vec![0xF5]);
            }
            1 => {
                let c = COLORS[rnd2(tag::META, i, 3) as usize % COLORS.len()];
                meta.insert("color".into(), cbor_text(c));
            }
            _ => {
                let mut d = words(tag::META ^ 0xD0, i, 3, 30, false);
                d.truncate(200);
                meta.insert("description".into(), cbor_text(&d));
            }
        }
    }
}

/// CBOR head of major type `major` with argument `n` (shortest form).
fn cbor_head(major: u8, n: u64, out: &mut Vec<u8>) {
    let m = major << 5;
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => out.extend_from_slice(&[m | 24, n as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend_from_slice(&n.to_be_bytes());
        }
    }
}

/// A CBOR text string (metadata values are application CBOR, PT-6.2).
pub fn cbor_text(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 3);
    cbor_head(3, s.len() as u64, &mut v);
    v.extend_from_slice(s.as_bytes());
    v
}

/// A CBOR unsigned integer.
pub fn cbor_uint(n: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(9);
    cbor_head(0, n, &mut v);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_tree::keys;

    /// PT-11.2: splitmix64 is the standard finalizer (reference values of the published
    /// algorithm with state 0 and 1 after one increment).
    #[test]
    fn splitmix64_reference_pt_11_2() {
        assert_eq!(splitmix64(0), 0xE220_A839_7B1D_CDAF);
        // Stateful SplitMix64 seeded with 0: second output = finalizer(0 + 2*golden).
        assert_eq!(splitmix64(0x9E37_79B9_7F4A_7C15), 0x6E78_9E6A_A1B9_65F4);
        assert_eq!(SEED, 0xF070_5EED);
        assert_eq!(rnd(3, 7), splitmix64(SEED ^ splitmix64(3) ^ splitmix64(7)));
    }

    /// PT-11.2: node 0 is ROOT, other IDs are the BENCH_NODE hash prefix.
    #[test]
    fn node_ids_pt_11_2() {
        assert_eq!(node_id(0), ROOT);
        let h = hash::hash(ctx::BENCH_NODE, &[&1u64.to_le_bytes()]);
        assert_eq!(node_id(1).0[..], h[..16]);
        assert_ne!(node_id(1), node_id(2));
        assert_eq!(ctx::BENCH_NODE, "fsync bench node v1");
    }

    /// PT-11.3: exactly N nodes, BFS ranges contiguous, parents before children.
    #[test]
    fn shapes_have_exact_size_and_bfs_order() {
        for kind in [ShapeKind::Drive, ShapeKind::Music] {
            for n in [1u64, 2, 3, 50, 1000, 20_000] {
                let s = Shape::generate(kind, n).unwrap();
                assert_eq!(s.n, n);
                let mut covered = 1u64;
                for f in &s.folders {
                    if f.k > 0 {
                        assert_eq!(f.first, covered, "{kind:?} {n}");
                        covered += u64::from(f.k);
                    }
                }
                assert_eq!(covered, n, "{kind:?} {n}");
                for i in 1..n {
                    let p = s.parent(i).unwrap();
                    assert!(p < i);
                    assert!(s.is_folder(p));
                    assert!(keys::valid_name(&s.name(i)), "{:?}", s.name(i));
                }
            }
        }
    }

    /// PT-11.3: Drive names are 8..=40 bytes; roughly 8% folders, 3% deleted.
    #[test]
    fn drive_statistics_pt_11_3() {
        let s = Shape::generate(ShapeKind::Drive, 200_000).unwrap();
        let mut folders = 0;
        let mut deleted = 0;
        for i in 1..s.n {
            let n = s.name(i);
            assert!((8..=40).contains(&n.len()), "{n:?}");
            folders += u64::from(s.is_folder(i));
            deleted += u64::from(s.deleted(i));
        }
        let f = folders as f64 / s.n as f64;
        let d = deleted as f64 / s.n as f64;
        assert!((0.06..0.10).contains(&f), "{f}");
        assert!((0.025..0.035).contains(&d), "{d}");
        assert!(s.folders.iter().all(|f| f.depth <= 21));
    }

    /// PT-11.3: Music layout.
    #[test]
    fn music_layout_pt_11_3() {
        let s = Shape::generate(ShapeKind::Music, 50_000).unwrap();
        assert_eq!(s.name(1), "Music");
        assert_eq!(s.name(2), "Playlists");
        assert_eq!(s.role(3), role::ARTIST);
        let tracks = (0..s.n).filter(|&i| s.role(i) == role::TRACK).count() as u64;
        let docs = (0..s.n).filter(|&i| s.role(i) == role::DOC).count() as u64;
        assert!(
            docs >= 1 && docs <= (tracks / 1000).max(1) + 1,
            "{docs} {tracks}"
        );
        let t = (0..s.n).find(|&i| s.role(i) == role::TRACK).unwrap();
        let r = s.record(t);
        assert_eq!(r.heads.len(), 1);
        assert_eq!(r.heads[0].media_type.as_deref(), Some("audio/flac"));
        assert!(r.meta.contains_key("artist") && r.meta.contains_key("duration"));
        assert!(s.name(t).ends_with(".flac"));
        let d = (0..s.n).find(|&i| s.role(i) == role::DOC).unwrap();
        let r = s.record(d);
        assert!(r.doc.as_ref().unwrap().snapshot.is_some());
    }

    /// Music names are unique within every folder (R1 must open the generated path).
    #[test]
    fn music_names_unique_per_folder() {
        let s = Shape::generate(ShapeKind::Music, 200_000).unwrap();
        for f in 0..s.folders.len() {
            let mut names = std::collections::HashSet::new();
            for c in s.children(f) {
                assert!(
                    names.insert(s.name(c)),
                    "folder {f}: duplicate {}",
                    s.name(c)
                );
            }
        }
        assert_eq!(ordinal_word(0), "Ka");
        assert_eq!(ordinal_word(31), "Ly");
        assert_eq!(ordinal_word(32), "Kalo");
        let ws: std::collections::HashSet<String> = (0..40_000).map(ordinal_word).collect();
        assert_eq!(ws.len(), 40_000);
    }

    /// Records are valid (PT-5.3 strict round trip) and within the 64 KiB limit.
    #[test]
    fn records_round_trip_pt_5_3() {
        for kind in [ShapeKind::Drive, ShapeKind::Music] {
            let s = Shape::generate(kind, 5_000).unwrap();
            for i in 0..s.n {
                let r = s.record(i);
                let b = r.encode();
                assert!(b.len() <= fsync_tree::MAX_RECORD);
                let d = NodeRecord::decode(&b).unwrap();
                assert_eq!(d, r);
                d.check_for(node_id(i)).unwrap();
            }
        }
    }

    /// Generation is deterministic.
    #[test]
    fn deterministic() {
        let a = Shape::generate(ShapeKind::Drive, 3_000).unwrap();
        let b = Shape::generate(ShapeKind::Drive, 3_000).unwrap();
        assert_eq!(a.folders, b.folders);
        assert_eq!(a.roles, b.roles);
        for i in 0..3_000 {
            assert_eq!(a.record(i), b.record(i));
        }
    }

    /// Adversarial input: zero and oversize node counts are refused.
    #[test]
    fn refuses_bad_sizes() {
        assert!(Shape::generate(ShapeKind::Drive, 0).is_err());
        assert!(Shape::generate(ShapeKind::Music, MAX_NODES + 1).is_err());
    }
}
