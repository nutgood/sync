//! The Sync tree (spec 7.1): a deterministic reducer over log order whose state lives
//! in an encrypted Prolly tree that clients read page by page
//! (`docs/impl/decisions/prolly-tree.md` PT-5 to PT-9).
//!
//! - [`keys`]: the node map and listing map keys (PT-5.1) and name rules (PT-5.2).
//! - [`NodeRecord`] and its parts (PT-5.3), [`payload`] bodies of `tree`/`meta` ops (PT-6).
//! - [`TreeState`]: base tree + overlay (PT-8.6), the reducer [`TreeState::apply`] (PT-7),
//!   reads (PT-7.9), state hash and checkpoints (PT-8.3).
//! - [`checkpoint`]: `CheckpointRoot` sealing and opening (PT-8.1, PT-8.2) and incremental
//!   verification (PT-8.5).
//! - [`build`]: bulk build of a tree from records (promotion's seq-0 tree, PT-8.7).
//!
//! Portable: no threads, no I/O, no clock. Page storage is the host's
//! [`PageStore`]/[`PageSink`].
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::sync::Arc;

use fsync_crypto::secret::{DedupKey, SpaceTagKey};
use fsync_crypto::{ctx, hash};
use fsync_prolly::{LeafEdges, TreeKeys};

pub mod build;
pub mod checkpoint;
mod error;
mod input;
pub mod journal;
pub mod keys;
pub mod payload;
mod record;
mod reduce;
mod state;

#[cfg(test)]
mod tests;

pub use error::{Malformed, NoEffect, Outcome, TreeError};
pub use fsync_chunk::SpaceChunking;
pub use fsync_prolly::{
    PARAMS_V1, PageCache, PageHash, PageRef, PageSink, PageStore, Params, Reader, Root, SealedPage,
};
pub use fsync_proto::ids::{ChunkId, ManifestId, NodeId, SpaceId};
pub use input::{
    DocInput, Input, MetaOp, MountInput, RewrapInput, SnapshotInput, TreeOp, VersionInput,
};
pub use keys::MAX_NAME;
pub use record::{DocSnapshot, DocState, Head, HeadKind, NodeRecord};
pub use state::{CheckpointPages, Overlay, StateParts, TreeState};

/// The root node (PT-5.4).
pub const ROOT: NodeId = NodeId([0; 16]);

/// Engine name of every non-doc payload (PT-6, encoding.md E-9.2).
pub const ENGINE: &str = "fsync-tree";
/// The tree engine version this crate implements (`u32`, encoding.md E-9.2).
pub const ENGINE_VERSION: u32 = fsync_proto::op::TREE_ENGINE_VERSION;
/// Longest metadata field name in bytes (PT-6.2).
pub const MAX_FIELD: usize = 255;
/// Largest metadata value in bytes (PT-6.2).
pub const MAX_META_VALUE: usize = 16384;
/// Largest encoded record in bytes (PT-5.3).
pub const MAX_RECORD: usize = 65536;
/// Longest ancestor walk of the move cycle check (PT-7.3).
pub const MAX_WALK: u32 = 4096;
/// Length of an `FkWrap` (crypto.md C-12.3 `SymWrap`).
pub const FK_WRAP_LEN: usize = fsync_crypto::wrap::SYM_WRAP_LEN;

/// Node kinds (PT-5.3 member 2). Other values are opaque.
pub mod kind {
    /// Folder.
    pub const FOLDER: u64 = 0;
    /// File.
    pub const FILE: u64 = 1;
    /// Document.
    pub const DOCUMENT: u64 = 2;
    /// Mount (created only by `mount` ops).
    pub const MOUNT: u64 = 3;
}

/// Log position of an op: batch `seq`, index in `Batch.ops` (PT-5.3 `OpPos`). Ordered
/// lexicographically (PT-5.5).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct OpPos {
    /// Log sequence number of the batch.
    pub seq: u64,
    /// Index of the op in the batch.
    pub idx: u32,
}

/// `K_state` and `K_bound` (PT-2.1): `TreeKeys::new(stk.tree_state_key(),
/// stk.tree_boundary_key())`.
pub fn tree_keys(stk: &SpaceTagKey) -> TreeKeys {
    TreeKeys::new(stk.tree_state_key(), stk.tree_boundary_key())
}

/// Spec 6.8: a client whose implemented tree engine version is below the policy minimum
/// `V` (`PolicyBody.min_engine["fsync-tree"]`, 1 if absent) MUST refuse to open the
/// space.
pub fn check_min_engine(v: u32) -> Result<(), TreeError> {
    if v > ENGINE_VERSION {
        Err(TreeError::UnsupportedEngine(v))
    } else {
        Ok(())
    }
}

/// One cached `Arc<SpaceChunking>` per DK (PT-2.2): rebuilt only when the DK differs
/// (constant-time comparison).
#[derive(Default)]
pub struct ChunkingCache {
    cur: Option<(DedupKey, Arc<SpaceChunking>)>,
}

impl core::fmt::Debug for ChunkingCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ChunkingCache")
            .field("cached", &self.cur.is_some())
            .finish()
    }
}

impl ChunkingCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// The `SpaceChunking` of `dk`, built with `SpaceChunking::new(dk)` the first time.
    pub fn get(&mut self, dk: &DedupKey) -> Arc<SpaceChunking> {
        if let Some((k, c)) = &self.cur
            && k.ct_eq(dk)
        {
            return c.clone();
        }
        let c = SpaceChunking::new(dk);
        self.cur = Some((dk.clone(), c.clone()));
        c
    }
}

/// PT-5.7 milestone-1 document state step:
/// `H("fsync opaque doc state v1" || prev || BLAKE3(payload))`.
pub fn opaque_doc_step(prev: &[u8; 32], payload: &[u8]) -> [u8; 32] {
    let h = hash::plain_hash(payload);
    hash::hash(ctx::OPAQUE_DOC_STATE, &[prev, &h])
}

/// Leaf edges of a tree page (PT-3.8), including document and journal objects.
#[derive(Clone, Copy, Debug, Default)]
pub struct LeafSnapshotEdges;

impl LeafEdges for LeafSnapshotEdges {
    fn edges(&self, key: &[u8], value: &[u8], out: &mut Vec<ChunkId>) {
        if key.starts_with(&journal::PREFIX)
            && let Some(id) = journal::manifest(value)
        {
            out.push(ChunkId(id));
        }
        if key.first() != Some(&keys::NODE_PREFIX) {
            return;
        }
        if let Ok(r) = NodeRecord::decode(value)
            && let Some(s) = r.doc.as_ref().and_then(|d| d.snapshot.as_ref())
        {
            out.push(ChunkId(s.manifest_id));
        }
    }
}

#[cfg(test)]
mod lib_tests {
    use super::*;

    /// PT-5.7: the step is H(OPAQUE_DOC_STATE || prev || BLAKE3(payload)).
    #[test]
    fn opaque_doc_step_pt_5_7() {
        let p = b"payload";
        let want = hash::hash(ctx::OPAQUE_DOC_STATE, &[&[0u8; 32], &hash::plain_hash(p)]);
        assert_eq!(opaque_doc_step(&[0; 32], p), want);
        assert_ne!(opaque_doc_step(&want, p), want);
        assert_eq!(ctx::OPAQUE_DOC_STATE, "fsync opaque doc state v1");
    }

    /// PT-2.2: one SpaceChunking per DK, replaced when the DK changes.
    #[test]
    fn chunking_cache_pt_2_2() {
        let mut c = ChunkingCache::new();
        let a = c.get(&DedupKey::from_bytes([1; 32]));
        let a2 = c.get(&DedupKey::from_bytes([1; 32]));
        assert!(Arc::ptr_eq(&a, &a2));
        let b = c.get(&DedupKey::from_bytes([2; 32]));
        assert!(!Arc::ptr_eq(&a, &b));
    }

    /// spec 6.8: refuse spaces needing a newer engine.
    #[test]
    fn min_engine_spec_6_8() {
        assert!(check_min_engine(1).is_ok());
        assert!(check_min_engine(0).is_ok());
        assert!(check_min_engine(2).is_ok());
        assert!(matches!(
            check_min_engine(3),
            Err(TreeError::UnsupportedEngine(3))
        ));
    }

    /// PT-3.8: leaf edges are document snapshot manifests only.
    #[test]
    fn leaf_edges_pt_3_8() {
        let mut r = NodeRecord::root();
        r.kind = kind::DOCUMENT;
        let mut out = Vec::new();
        LeafSnapshotEdges.edges(&keys::node_key(ROOT), &r.encode(), &mut out);
        assert!(out.is_empty());
        r.doc = Some(DocState {
            engine: "loro".into(),
            engine_version: 1,
            state: [0; 32],
            n: 1,
            last: OpPos { seq: 1, idx: 0 },
            snapshot: Some(DocSnapshot {
                manifest_id: [9; 32],
                at_seq: 1,
                pos: OpPos { seq: 2, idx: 0 },
                fk_epoch: None,
                fk: None,
            }),
        });
        LeafSnapshotEdges.edges(&keys::node_key(ROOT), &r.encode(), &mut out);
        assert_eq!(out, vec![ChunkId([9; 32])]);
        LeafSnapshotEdges.edges(&keys::listing_key(ROOT, "a", ROOT), &[], &mut out);
        assert_eq!(out.len(), 1);
    }
}
