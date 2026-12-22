//! Crate-level tests: reducer rules, reads and partial sync, checkpoints, model-based
//! property tests, test vectors.

use std::collections::BTreeMap;
use std::rc::Rc;

use fsync_crypto::secret::{DedupKey, SpaceTagKey};
use fsync_prolly::{CountingStore, MemPageStore, PageCache, TreeKeys};

use crate::*;

mod checkpoints;
mod model;
mod reads;
mod reducer;
mod vectors;

pub(crate) type Store = Rc<CountingStore<MemPageStore>>;

pub(crate) fn stk() -> SpaceTagKey {
    SpaceTagKey::from_bytes([0x11; 32])
}

pub(crate) fn tkeys() -> TreeKeys {
    tree_keys(&stk())
}

pub(crate) fn dk(b: u8) -> DedupKey {
    DedupKey::from_bytes([b; 32])
}

pub(crate) fn block<F: core::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
}

pub(crate) fn id(b: u8) -> NodeId {
    NodeId([b; 16])
}

pub(crate) fn nid(n: u32) -> NodeId {
    let mut a = [0xa0u8; 16];
    a[12..].copy_from_slice(&n.to_be_bytes());
    NodeId(a)
}

pub(crate) fn new_store() -> Store {
    Rc::new(CountingStore::new(MemPageStore::new()))
}

/// Test driver: a state, its store, a log position counter and a chunking cache.
pub(crate) struct T {
    pub s: TreeState<Store>,
    pub store: Store,
    pub seq: u64,
    pub chunking: ChunkingCache,
}

impl T {
    pub fn new() -> Self {
        let store = new_store();
        T {
            s: TreeState::initial(store.clone(), tkeys(), PageCache::new(1 << 20)),
            store,
            seq: 0,
            chunking: ChunkingCache::new(),
        }
    }

    pub fn with_params(p: Params) -> Self {
        let store = new_store();
        T {
            s: TreeState::initial_with_params(store.clone(), tkeys(), p, PageCache::new(1 << 20)),
            store,
            seq: 0,
            chunking: ChunkingCache::new(),
        }
    }

    pub fn op(&mut self, input: Input) -> Outcome {
        self.seq += 1;
        block(self.s.apply(
            OpPos {
                seq: self.seq,
                idx: 0,
            },
            input,
        ))
        .unwrap()
    }

    /// Several ops in one batch (same seq, idx 0..).
    pub fn batch(&mut self, inputs: Vec<Input>) -> Vec<Outcome> {
        self.seq += 1;
        inputs
            .into_iter()
            .enumerate()
            .map(|(i, x)| {
                block(self.s.apply(
                    OpPos {
                        seq: self.seq,
                        idx: i as u32,
                    },
                    x,
                ))
                .unwrap()
            })
            .collect()
    }

    pub fn create(&mut self, node: NodeId, parent: NodeId, name: &str, k: u64) -> Outcome {
        self.op(Input::Tree(TreeOp::Create {
            node,
            parent,
            name: name.into(),
            kind: k,
        }))
    }

    pub fn mv(&mut self, node: NodeId, parent: NodeId, name: Option<&str>) -> Outcome {
        self.op(Input::Tree(TreeOp::Move {
            node,
            parent,
            name: name.map(Into::into),
        }))
    }

    pub fn rec(&self, i: NodeId) -> Option<NodeRecord> {
        block(self.s.record(i)).unwrap()
    }

    pub fn kids(&self, i: NodeId) -> Vec<(String, NodeId)> {
        block(self.s.children(i, None, usize::MAX)).unwrap()
    }

    pub fn hash(&self) -> PageHash {
        block(self.s.state_hash()).unwrap()
    }

    /// Materializes into the store under DK `[b; 32]` (allowed with unsafe documents,
    /// PT-8.6); [`TreeState::checkpoint_to`] when every document is truncation-safe.
    pub fn checkpoint(&mut self, b: u8) -> CheckpointPages {
        let store = self.store.clone();
        block(self.s.materialize_to(&mut self.chunking, &dk(b), &store)).unwrap()
    }
}

pub(crate) fn version(node: NodeId, v: u8, parents: &[u8]) -> Input {
    Input::Version(VersionInput {
        node,
        version_id: [v; 32],
        parents: parents.iter().map(|p| [*p; 32]).collect(),
        kind: HeadKind::Version,
        manifest_id: Some([v; 32]),
        edges_hash: Some([v ^ 0xff; 32]),
        fk_epoch: Some(0),
        fk: Some(vec![1; FK_WRAP_LEN]),
        size: Some(u64::from(v) * 10),
        mtime: Some(1_700_000_000_000),
        media_type: Some("text/plain".into()),
        dest: None,
    })
}

pub(crate) fn tombstone(node: NodeId, v: u8, parents: &[u8]) -> Input {
    Input::Version(VersionInput {
        node,
        version_id: [v; 32],
        parents: parents.iter().map(|p| [*p; 32]).collect(),
        kind: HeadKind::Tombstone,
        manifest_id: None,
        edges_hash: None,
        fk_epoch: None,
        fk: None,
        size: None,
        mtime: None,
        media_type: None,
        dest: None,
    })
}

pub(crate) fn moved(node: NodeId, v: u8, parents: &[u8], dest: u8) -> Input {
    Input::Version(VersionInput {
        node,
        version_id: [v; 32],
        parents: parents.iter().map(|p| [*p; 32]).collect(),
        kind: HeadKind::Moved,
        manifest_id: None,
        edges_hash: None,
        fk_epoch: None,
        fk: None,
        size: None,
        mtime: None,
        media_type: None,
        dest: Some(SpaceId([dest; 16])),
    })
}

pub(crate) fn meta(node: NodeId, set: &[(&str, Option<&[u8]>)]) -> Input {
    Input::Meta(MetaOp {
        node,
        set: set
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(<[u8]>::to_vec)))
            .collect::<BTreeMap<_, _>>(),
    })
}

pub(crate) fn doc(node: NodeId, engine: &str, payload: &[u8]) -> Input {
    Input::Doc(DocInput {
        node,
        engine: engine.into(),
        engine_version: 1,
        payload: payload.to_vec(),
    })
}

pub(crate) fn snapshot(node: NodeId, m: u8, at_seq: u64, state: [u8; 32]) -> Input {
    Input::Snapshot(SnapshotInput {
        node,
        manifest_id: [m; 32],
        at_seq,
        state,
        fk_epoch: Some(0),
        fk: Some(vec![2; FK_WRAP_LEN]),
    })
}
