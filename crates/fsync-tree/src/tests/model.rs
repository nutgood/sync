//! Model-based property tests (PT-10.2): a simple in-memory reference reducer written
//! directly from PT-7, compared with `TreeState` over random op sequences with random
//! checkpoints (checkpoint + fold = full replay), plus the listing invariant (PT-5.1) and
//! acyclicity after every op, and the state hash against a canonical bulk build.

use std::collections::BTreeSet;
use std::ops::Bound;

use proptest::prelude::*;

use super::*;
use crate::keys::{Key, valid_name};

const SMALL: Params = Params {
    min: 64,
    target: 256,
    max: 1024,
};

/// The reference reducer: every node record in a map; the listing is derived.
#[derive(Clone, Debug)]
pub(crate) struct Model {
    pub recs: BTreeMap<NodeId, NodeRecord>,
}

fn ne(r: NoEffect) -> Outcome {
    Outcome::NoEffect(r)
}

impl Model {
    pub fn new() -> Self {
        let mut recs = BTreeMap::new();
        recs.insert(ROOT, NodeRecord::root());
        Model { recs }
    }

    fn set(&mut self, id: NodeId, r: NodeRecord) -> Outcome {
        if r.encode().len() > MAX_RECORD {
            return ne(NoEffect::RecordTooLarge);
        }
        self.recs.insert(id, r);
        Outcome::Applied
    }

    fn is_ancestor_or_self(&self, node: NodeId, mut a: NodeId) -> Option<NoEffect> {
        let mut steps = 0u32;
        loop {
            if a == node {
                return Some(NoEffect::Cycle);
            }
            if a == ROOT {
                return None;
            }
            a = self.recs[&a].parent.unwrap();
            steps += 1;
            if steps > MAX_WALK {
                return Some(NoEffect::WalkLimit);
            }
        }
    }

    pub fn apply(&mut self, pos: OpPos, input: &Input) -> Outcome {
        use NoEffect::*;
        match input {
            Input::Invalid(r) => ne(*r),
            Input::NoTreeEffect => Outcome::Applied,
            Input::Tree(TreeOp::Create {
                node,
                parent,
                name,
                kind: k,
            }) => {
                if self.recs.contains_key(node) {
                    return ne(NodeExists);
                }
                if !self.recs.contains_key(parent) {
                    return ne(UnknownParent);
                }
                if !valid_name(name) {
                    return ne(InvalidName);
                }
                if *k == kind::MOUNT {
                    return ne(InvalidKind);
                }
                self.set(
                    *node,
                    NodeRecord {
                        parent: Some(*parent),
                        name: Some(name.clone()),
                        kind: *k,
                        ..Default::default()
                    },
                )
            }
            Input::Mount(m) => {
                if self.recs.contains_key(&m.node) {
                    return ne(NodeExists);
                }
                if !self.recs.contains_key(&m.parent) {
                    return ne(UnknownParent);
                }
                if !valid_name(&m.name) {
                    return ne(InvalidName);
                }
                self.set(
                    m.node,
                    NodeRecord {
                        parent: Some(m.parent),
                        name: Some(m.name.clone()),
                        kind: kind::MOUNT,
                        mount: Some(m.space),
                        ..Default::default()
                    },
                )
            }
            Input::Tree(TreeOp::Move { node, parent, name }) => {
                if *node == ROOT {
                    return ne(IsRoot);
                }
                let Some(r) = self.recs.get(node).cloned() else {
                    return ne(UnknownNode);
                };
                if !self.recs.contains_key(parent) {
                    return ne(UnknownParent);
                }
                if name.as_ref().is_some_and(|n| !valid_name(n)) {
                    return ne(InvalidName);
                }
                if let Some(e) = self.is_ancestor_or_self(*node, *parent) {
                    return ne(e);
                }
                let mut r = r;
                r.parent = Some(*parent);
                if let Some(n) = name {
                    r.name = Some(n.clone());
                }
                self.set(*node, r)
            }
            Input::Tree(TreeOp::Rename { node, name }) => {
                if *node == ROOT {
                    return ne(IsRoot);
                }
                let Some(mut r) = self.recs.get(node).cloned() else {
                    return ne(UnknownNode);
                };
                if !valid_name(name) {
                    return ne(InvalidName);
                }
                r.name = Some(name.clone());
                self.set(*node, r)
            }
            Input::Tree(TreeOp::Delete { node }) | Input::Tree(TreeOp::Restore { node }) => {
                let del = matches!(input, Input::Tree(TreeOp::Delete { .. }));
                if *node == ROOT {
                    return ne(IsRoot);
                }
                let Some(mut r) = self.recs.get(node).cloned() else {
                    return ne(UnknownNode);
                };
                if del && r.deleted {
                    return ne(AlreadyDeleted);
                }
                if !del && !r.deleted {
                    return ne(NotDeleted);
                }
                r.deleted = del;
                self.set(*node, r)
            }
            Input::Meta(m) => {
                let valid = !m.set.is_empty()
                    && m.set.iter().all(|(k, v)| {
                        !k.is_empty()
                            && k.len() <= MAX_FIELD
                            && v.as_ref().is_none_or(|b| b.len() <= MAX_META_VALUE)
                    });
                if !valid {
                    return ne(Malformed);
                }
                let Some(mut r) = self.recs.get(&m.node).cloned() else {
                    return ne(UnknownNode);
                };
                for (k, v) in &m.set {
                    match v {
                        Some(v) => r.meta.insert(k.clone(), v.clone()),
                        None => r.meta.remove(k),
                    };
                }
                self.set(m.node, r)
            }
            Input::Version(v) => {
                let fk_ok = v.fk.is_some() == v.fk_epoch.is_some()
                    && v.fk.as_ref().is_none_or(|f| f.len() == 73);
                let shape_ok = match v.kind {
                    HeadKind::Version => {
                        v.manifest_id.is_some() && v.edges_hash.is_some() && v.dest.is_none()
                    }
                    HeadKind::Tombstone => {
                        v.manifest_id.is_none()
                            && v.edges_hash.is_none()
                            && v.fk.is_none()
                            && v.size.is_none()
                            && v.mtime.is_none()
                            && v.media_type.is_none()
                            && v.dest.is_none()
                    }
                    HeadKind::Moved => {
                        v.manifest_id.is_none()
                            && v.edges_hash.is_none()
                            && v.fk.is_none()
                            && v.size.is_none()
                            && v.mtime.is_none()
                            && v.media_type.is_none()
                            && v.dest.is_some()
                    }
                };
                if !(fk_ok && shape_ok) {
                    return ne(Malformed);
                }
                let Some(mut r) = self.recs.get(&v.node).cloned() else {
                    return ne(UnknownNode);
                };
                if v.node == ROOT && v.kind != HeadKind::Version {
                    return ne(IsRoot);
                }
                if r.heads.iter().any(|h| h.version_id == v.version_id) {
                    return ne(DuplicateVersion);
                }
                let mut heads: Vec<Head> = r
                    .heads
                    .into_iter()
                    .filter(|h| !v.parents.contains(&h.version_id))
                    .collect();
                heads.push(Head {
                    version_id: v.version_id,
                    pos,
                    kind: v.kind,
                    manifest_id: v.manifest_id,
                    edges_hash: v.edges_hash,
                    fk_epoch: v.fk_epoch,
                    fk: v.fk.clone(),
                    size: v.size,
                    mtime: v.mtime,
                    media_type: v.media_type.clone(),
                    dest: v.dest,
                });
                heads.sort_by_key(|h| h.version_id);
                r.heads = heads;
                if v.kind == HeadKind::Moved {
                    r.moved_to = v.dest;
                }
                self.set(v.node, r)
            }
            Input::Rewrap(w) => {
                if w.fk.len() != 73 {
                    return ne(Malformed);
                }
                let Some(mut r) = self.recs.get(&w.node).cloned() else {
                    return ne(UnknownNode);
                };
                let Some(h) = r.heads.iter_mut().find(|h| h.version_id == w.version_id) else {
                    return ne(NotAHead);
                };
                match h.fk_epoch {
                    Some(e) if e < w.epoch => {
                        h.fk_epoch = Some(w.epoch);
                        h.fk = Some(w.fk.clone());
                    }
                    _ => return ne(StaleRewrap),
                }
                self.set(w.node, r)
            }
            Input::Doc(d) => {
                let Some(mut r) = self.recs.get(&d.node).cloned() else {
                    return ne(UnknownNode);
                };
                if r.kind != kind::DOCUMENT {
                    return ne(NotDocument);
                }
                let (state, n, snap) = match &r.doc {
                    Some(s) if s.engine != d.engine => return ne(EngineMismatch),
                    Some(s) => (s.state, s.n, s.snapshot.clone()),
                    None => ([0; 32], 0, None),
                };
                r.doc = Some(DocState {
                    engine: d.engine.clone(),
                    engine_version: d.engine_version,
                    state: opaque_doc_step(&state, &d.payload),
                    n: n + 1,
                    last: pos,
                    snapshot: snap,
                });
                self.set(d.node, r)
            }
            Input::Snapshot(s) => {
                if s.fk.is_some() != s.fk_epoch.is_some()
                    || s.fk.as_ref().is_some_and(|f| f.len() != 73)
                {
                    return ne(Malformed);
                }
                let Some(mut r) = self.recs.get(&s.node).cloned() else {
                    return ne(UnknownNode);
                };
                if r.kind != kind::DOCUMENT {
                    return ne(NotDocument);
                }
                let Some(ds) = r.doc.as_mut() else {
                    return ne(StaleSnapshot);
                };
                let newer = ds.snapshot.as_ref().is_none_or(|x| s.at_seq >= x.at_seq);
                if !(s.at_seq < pos.seq && s.at_seq >= ds.last.seq && s.state == ds.state && newer)
                {
                    return ne(StaleSnapshot);
                }
                ds.snapshot = Some(DocSnapshot {
                    manifest_id: s.manifest_id,
                    at_seq: s.at_seq,
                    pos,
                    fk_epoch: s.fk_epoch,
                    fk: s.fk.clone(),
                });
                self.set(s.node, r)
            }
        }
    }

    /// The listing map derived from the records (PT-5.1 invariant).
    pub fn listing(&self) -> BTreeSet<(NodeId, String, NodeId)> {
        self.recs
            .iter()
            .filter(|(id, r)| **id != ROOT && !r.deleted && r.moved_to.is_none())
            .map(|(id, r)| (r.parent.unwrap(), r.name.clone().unwrap(), *id))
            .collect()
    }

    /// Every parent chain reaches ROOT.
    pub fn acyclic(&self) -> bool {
        self.recs.keys().all(|id| {
            let mut a = *id;
            for _ in 0..=self.recs.len() {
                if a == ROOT {
                    return true;
                }
                a = self.recs[&a].parent.unwrap();
            }
            false
        })
    }
}

/// Full comparison of a `TreeState` with the model: node map, listing map (PT-5.1),
/// acyclicity (PT-7.3), read APIs.
pub(crate) fn compare(s: &TreeState<Store>, m: &Model) {
    let all = block(s.scan(Bound::Unbounded, Bound::Unbounded, usize::MAX)).unwrap();
    let mut nodes = BTreeMap::new();
    let mut listing = BTreeSet::new();
    for (k, v) in all {
        match keys::parse(&k).unwrap() {
            Key::Journal(_) => panic!("file-only workload created an application event"),
            Key::Node(id) => {
                let r = NodeRecord::decode(&v).unwrap();
                r.check_for(id).unwrap();
                nodes.insert(id, r);
            }
            Key::Listing { parent, name, id } => {
                assert!(v.is_empty());
                listing.insert((parent, name, id));
            }
        }
    }
    assert_eq!(nodes, m.recs, "node map");
    assert_eq!(listing, m.listing(), "listing invariant (PT-5.1)");
    assert!(m.acyclic(), "acyclic (PT-7.3)");
    for p in m.recs.keys() {
        let want: Vec<(String, NodeId)> = m
            .listing()
            .into_iter()
            .filter(|(pp, _, _)| pp == p)
            .map(|(_, n, i)| (n, i))
            .collect();
        assert_eq!(block(s.children(*p, None, usize::MAX)).unwrap(), want);
        assert_eq!(block(s.count_children(*p)).unwrap(), want.len() as u64);
    }
}

fn hash_of(m: &Model, params: Params) -> PageHash {
    build::build(&tkeys(), params, None, &m.recs)
        .unwrap()
        .0
        .hash
}

#[derive(Clone, Debug)]
enum Gen {
    Op {
        new_batch: bool,
        input: Box<Input>,
    },
    /// A document snapshot at the model's current state, `back` seqs before the last
    /// payload (0 = exactly at it), with a correct or wrong state.
    Snap {
        node: NodeId,
        back: u8,
        good: bool,
    },
    Checkpoint(u8),
}

fn pool_id(n: u8) -> impl Strategy<Value = NodeId> {
    (0..=n).prop_map(|i| if i == 0 { ROOT } else { id(i) })
}

fn name() -> impl Strategy<Value = String> {
    prop_oneof![
        8 => prop::sample::select(vec!["a", "b", "c", "a.b", "日本"]).prop_map(String::from),
        1 => prop::sample::select(vec!["", ".", "..", "x/y", "n\0"]).prop_map(String::from),
    ]
}

fn small_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..4)
}

fn input(n: u8) -> impl Strategy<Value = Input> {
    prop_oneof![
        4 => (pool_id(n), pool_id(n), name(), 0u64..5).prop_map(|(node, parent, name, kind)| {
            Input::Tree(TreeOp::Create { node, parent, name, kind })
        }),
        4 => (pool_id(n), pool_id(n), prop::option::of(name())).prop_map(|(node, parent, name)| {
            Input::Tree(TreeOp::Move { node, parent, name })
        }),
        1 => (pool_id(n), name()).prop_map(|(node, name)| Input::Tree(TreeOp::Rename { node, name })),
        2 => pool_id(n).prop_map(|node| Input::Tree(TreeOp::Delete { node })),
        2 => pool_id(n).prop_map(|node| Input::Tree(TreeOp::Restore { node })),
        2 => (pool_id(n), prop::collection::btree_map(
                prop::sample::select(vec!["x", "y", "z"]).prop_map(String::from),
                prop::option::of(small_bytes()), 0..3))
            .prop_map(|(node, set)| Input::Meta(MetaOp { node, set })),
        3 => (pool_id(n), 0u8..6, prop::collection::vec(0u8..6, 0..3), 0u8..3, 0u8..3)
            .prop_map(|(node, v, parents, k, d)| {
                let mut x = match k {
                    0 => version(node, v, &parents),
                    1 => tombstone(node, v, &parents),
                    _ => moved(node, v, &parents, d),
                };
                if let (Input::Version(vi), 0) = (&mut x, d) {
                    vi.size = None; // optional fields may be absent
                }
                x
            }),
        1 => (pool_id(n), pool_id(n), name(), 0u8..3).prop_map(|(node, parent, name, s)| {
            Input::Mount(MountInput { node, parent, name, space: SpaceId([s; 16]) })
        }),
        1 => (pool_id(n), 0u8..6, 0u32..4, any::<u8>()).prop_map(|(node, v, epoch, f)| {
            Input::Rewrap(RewrapInput { node, version_id: [v; 32], epoch, fk: vec![f; 73] })
        }),
        3 => (pool_id(n), prop::sample::select(vec!["loro", "other"]), small_bytes())
            .prop_map(|(node, e, p)| doc(node, e, &p)),
        1 => prop::sample::select(vec![
            Input::NoTreeEffect,
            Input::Invalid(NoEffect::TagMismatch),
            Input::Invalid(NoEffect::Undecryptable),
        ]),
    ]
}

fn gen_op(n: u8) -> impl Strategy<Value = Gen> {
    prop_oneof![
        20 => (any::<bool>(), input(n)).prop_map(|(new_batch, input)| Gen::Op { new_batch, input: Box::new(input) }),
        2 => (pool_id(n), 0u8..3, any::<bool>()).prop_map(|(node, back, good)| Gen::Snap { node, back, good }),
        1 => (0u8..3).prop_map(Gen::Checkpoint),
    ]
}

fn run(gens: Vec<Gen>, params: Params, check_every_op: bool) {
    let mut t = T::with_params(params);
    let mut m = Model::new();
    let mut pos = OpPos { seq: 0, idx: 0 };
    let mut full_replay: Vec<(OpPos, Input)> = Vec::new();
    for g in gens {
        let (new_batch, input) = match g {
            Gen::Checkpoint(b) => {
                let cp = t.checkpoint(b);
                assert_eq!(cp.root.hash, hash_of(&m, params), "checkpoint root");
                continue;
            }
            Gen::Op { new_batch, input } => (new_batch, *input),
            Gen::Snap { node, back, good } => {
                let (at, state) = match m.recs.get(&node).and_then(|r| r.doc.as_ref()) {
                    Some(d) => (d.last.seq.saturating_sub(u64::from(back)), d.state),
                    None => (pos.seq, [0; 32]),
                };
                let state = if good { state } else { [0xbb; 32] };
                (true, snapshot(node, 0x5a, at, state))
            }
        };
        pos = if new_batch || pos.seq == 0 {
            OpPos {
                seq: pos.seq + 1,
                idx: 0,
            }
        } else {
            OpPos {
                seq: pos.seq,
                idx: pos.idx + 1,
            }
        };
        let want = m.apply(pos, &input);
        full_replay.push((pos, input.clone()));
        let got = block(t.s.apply(pos, input.clone())).unwrap();
        assert_eq!(got, want, "outcome of {input:?} at {pos:?}");
        if check_every_op {
            compare(&t.s, &m);
        }
    }
    compare(&t.s, &m);
    assert_eq!(
        t.hash(),
        hash_of(&m, params),
        "state hash = canonical build"
    );
    // Full replay on a fresh state without checkpoints gives the same hash.
    let mut fresh = T::with_params(params);
    for (p, x) in full_replay {
        block(fresh.s.apply(p, x)).unwrap();
    }
    assert_eq!(fresh.hash(), t.hash(), "checkpoint + fold = full replay");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// PT-10.2: the reducer equals the reference model on random sequences over a small
    /// node pool (every rule exercised), with the listing invariant and acyclicity after
    /// every op, and checkpoint + fold = full replay.
    #[test]
    fn reducer_matches_model(gens in prop::collection::vec(gen_op(6), 1..80)) {
        run(gens, PARAMS_V1, true);
    }
}

fn wide_input(n: u8) -> impl Strategy<Value = Gen> {
    prop_oneof![
        6 => (any::<bool>(), pool_id(n), pool_id(n), name(), 0u64..3).prop_map(|(b, node, parent, name, kind)| {
            Gen::Op { new_batch: b, input: Box::new(Input::Tree(TreeOp::Create { node, parent, name, kind })) }
        }),
        4 => (pool_id(n), pool_id(n)).prop_map(|(node, parent)| {
            Gen::Op { new_batch: true, input: Box::new(Input::Tree(TreeOp::Move { node, parent, name: None })) }
        }),
        1 => pool_id(n).prop_map(|node| Gen::Op { new_batch: true, input: Box::new(Input::Tree(TreeOp::Delete { node })) }),
        1 => pool_id(n).prop_map(|node| Gen::Op { new_batch: true, input: Box::new(Input::Tree(TreeOp::Restore { node })) }),
        2 => (pool_id(n), prop::collection::vec(any::<u8>(), 0..300)).prop_map(|(node, v)| {
            Gen::Op { new_batch: true, input: Box::new(meta(node, &[("blob", Some(&v))])) }
        }),
        1 => (0u8..3).prop_map(Gen::Checkpoint),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

    /// PT-10.2 / PT-3.11: larger multi-level trees (small Prolly parameters) with frequent
    /// checkpoints: final state equals the model and its canonical build.
    #[test]
    fn multi_level_matches_model(gens in prop::collection::vec(wide_input(120), 50..400)) {
        run(gens, SMALL, false);
    }
}

/// Deterministic long run on the small pool (quick regression of the property).
#[test]
fn fixed_seed_long_run() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &[7; 32]),
    );
    let gens = prop::collection::vec(gen_op(8), 400)
        .new_tree(&mut runner)
        .unwrap()
        .current();
    run(gens, SMALL, false);
}
