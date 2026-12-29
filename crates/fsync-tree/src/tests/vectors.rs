//! `testvectors/tree.json` (PT-10.2): generated here and compared on every run. Set
//! `FSYNC_REGEN_VECTORS=1` to rewrite after an intentional change (same policy as the
//! other crates).
//!
//! Content: a fixed STK and its tree keys; the PT-5.4 initial state hash; ~200 ops covering
//! every reducer rule and no-effect reason, each with its outcome and the state hash after
//! it (`tree`/`meta` ops as payload bodies with their `node_tag`); final record encodings; a
//! deep chain for `WalkLimit`; a checkpoint with its sealed `CheckpointRoot` (fixed nonce).

use std::path::PathBuf;

use fsync_crypto::secret::SpaceEpochKey;
use serde_json::{Value, json};

use super::*;
use crate::checkpoint::{self as ck, CheckpointRoot};

const FILE: &str = "tree.json";

fn dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testvectors"))
}

fn x(b: impl AsRef<[u8]>) -> String {
    hex::encode(b)
}

fn vstk() -> SpaceTagKey {
    SpaceTagKey::from_bytes(core::array::from_fn(|i| 0x60 + i as u8))
}

const MISSING: NodeId = NodeId([0x99; 16]);

fn n(b: u8) -> NodeId {
    let mut a = [b; 16];
    a[0] = 0x4e;
    NodeId(a)
}

/// SplitMix64, for the deterministic filler.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One scripted op: the input as the client would build it, plus for `tree`/`meta` the
/// payload body and envelope `node_tag`.
struct Step {
    batch: bool,
    input: Input,
    body: Option<(&'static str, Vec<u8>, [u8; 32])>,
}

fn tree(op: TreeOp) -> Step {
    let stk = vstk();
    let body = payload::encode_tree(&op);
    let tag = stk.node_tag(&op.node().0);
    Step {
        batch: false,
        input: Input::from_tree_body(&body, &tag, &stk),
        body: Some(("tree", body, tag)),
    }
}

fn tree_tag(op: TreeOp, tag_node: NodeId) -> Step {
    let stk = vstk();
    let body = payload::encode_tree(&op);
    let tag = stk.node_tag(&tag_node.0);
    Step {
        batch: false,
        input: Input::from_tree_body(&body, &tag, &stk),
        body: Some(("tree", body, tag)),
    }
}

fn meta_raw(node: NodeId, body: Vec<u8>) -> Step {
    let stk = vstk();
    let tag = stk.node_tag(&node.0);
    Step {
        batch: false,
        input: Input::from_meta_body(&body, &tag, &stk),
        body: Some(("meta", body, tag)),
    }
}

fn metas(node: NodeId, set: &[(&str, Option<&[u8]>)]) -> Step {
    let op = MetaOp {
        node,
        set: set
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(<[u8]>::to_vec)))
            .collect(),
    };
    meta_raw(node, payload::encode_meta(&op))
}

fn plain(input: Input) -> Step {
    Step {
        batch: false,
        input,
        body: None,
    }
}

fn batched(mut s: Step) -> Step {
    s.batch = true;
    s
}

fn create(node: NodeId, parent: NodeId, name: &str, k: u64) -> Step {
    tree(TreeOp::Create {
        node,
        parent,
        name: name.into(),
        kind: k,
    })
}

fn mv(node: NodeId, parent: NodeId, name: Option<&str>) -> Step {
    tree(TreeOp::Move {
        node,
        parent,
        name: name.map(Into::into),
    })
}

fn rename(node: NodeId, name: &str) -> Step {
    tree(TreeOp::Rename {
        node,
        name: name.into(),
    })
}

fn rewrap(node: NodeId, v: u8, epoch: u32) -> Step {
    plain(Input::Rewrap(RewrapInput {
        node,
        version_id: [v; 32],
        epoch,
        fk: vec![0x10 + epoch as u8; FK_WRAP_LEN],
    }))
}

fn mount(node: NodeId, parent: NodeId, name: &str, s: u8) -> Step {
    plain(Input::Mount(MountInput {
        node,
        parent,
        name: name.into(),
        space: SpaceId([s; 16]),
    }))
}

/// The scripted part: every rule and every no-effect reason except `WalkLimit` (separate
/// section) and `RecordTooLarge` (at the end of the script).
fn script() -> Vec<Step> {
    let (a, b, c, d, e, m, f) = (n(1), n(2), n(3), n(4), n(5), n(6), n(7));
    let big = vec![0xabu8; MAX_META_VALUE];
    vec![
        create(a, ROOT, "Documents", kind::FOLDER),
        create(b, a, "report.txt", kind::FILE),
        create(c, a, "notes", kind::DOCUMENT),
        create(d, ROOT, "Music", kind::FOLDER),
        create(a, ROOT, "again", kind::FOLDER),
        create(e, MISSING, "x", kind::FILE),
        create(e, a, "a/b", kind::FILE),
        create(e, a, "m", kind::MOUNT),
        create(ROOT, ROOT, "root", kind::FOLDER),
        create(e, a, "report.txt", kind::FILE),
        mv(b, d, None),
        mv(a, c, None),
        mv(a, a, None),
        mv(ROOT, a, None),
        mv(MISSING, a, None),
        mv(b, MISSING, None),
        mv(b, a, Some("..")),
        mv(b, a, Some("final.txt")),
        rename(e, "draft.txt"),
        rename(ROOT, "r"),
        rename(MISSING, "r"),
        rename(e, ""),
        tree(TreeOp::Delete { node: d }),
        tree(TreeOp::Delete { node: d }),
        tree(TreeOp::Delete { node: ROOT }),
        tree(TreeOp::Delete { node: MISSING }),
        rename(d, "Old Music"),
        tree(TreeOp::Restore { node: d }),
        tree(TreeOp::Restore { node: d }),
        tree(TreeOp::Restore { node: MISSING }),
        tree(TreeOp::Restore { node: ROOT }),
        metas(a, &[("color", Some(b"red")), ("tag", Some(b"x"))]),
        metas(a, &[("color", Some(b"blue")), ("tag", None)]),
        metas(
            ROOT,
            &[(
                "fsync.space.name",
                Some(&[0x65, b'S', b'p', b'a', b'c', b'e']),
            )],
        ),
        metas(MISSING, &[("k", None)]),
        // `set` must be non-empty: {"set": {}, "node": a}
        meta_raw(a, {
            let mut v = vec![
                0xa2, 0x63, b's', b'e', b't', 0xa0, 0x64, b'n', b'o', b'd', b'e', 0x50,
            ];
            v.extend_from_slice(&a.0);
            v
        }),
        tree_tag(TreeOp::Delete { node: a }, b),
        plain(version(b, 0x01, &[])),
        plain(version(b, 0x02, &[0x01])),
        batched(plain(version(b, 0x03, &[0x01]))),
        plain(version(b, 0x02, &[])),
        plain(version(MISSING, 0x07, &[])),
        plain(version(b, 0x04, &[0x02, 0x03])),
        rewrap(b, 0x04, 1),
        rewrap(b, 0x04, 1),
        rewrap(b, 0x09, 2),
        plain(tombstone(b, 0x05, &[0x04])),
        rewrap(b, 0x05, 3),
        plain(version(b, 0x06, &[0x05])),
        plain(tombstone(ROOT, 0x08, &[])),
        plain(version(ROOT, 0x0a, &[])),
        mount(m, d, "Shared", 0x55),
        mount(m, d, "Shared2", 0x55),
        mount(f, MISSING, "x", 0x55),
        mount(f, d, ".", 0x55),
        create(f, m, "inside", kind::FILE),
        plain(moved(e, 0x0b, &[], 0x66)),
        plain(moved(ROOT, 0x0c, &[], 0x66)),
        plain(doc(c, "loro", b"payload-1")),
        plain(doc(c, "loro", b"payload-2")),
        plain(doc(c, "yjs", b"payload-x")),
        plain(doc(b, "loro", b"payload-x")),
        plain(doc(MISSING, "loro", b"payload-x")),
        // Snapshots are filled in by `run` with the live doc state (marker inputs).
        plain(snapshot(c, 0x21, 0, [0xee; 32])),
        plain(snapshot(c, 0x22, u64::MAX, [0; 32])),
        plain(snapshot(b, 0x23, 0, [0; 32])),
        plain(snapshot(MISSING, 0x23, 0, [0; 32])),
        plain(Input::Invalid(NoEffect::Undecryptable)),
        plain(Input::Invalid(NoEffect::EngineVersion)),
        plain(Input::Invalid(NoEffect::Malformed)),
        plain(Input::NoTreeEffect),
        plain({
            let mut v = version(b, 0x30, &[]);
            if let Input::Version(vi) = &mut v {
                vi.manifest_id = None;
            }
            v
        }),
        metas(b, &[("b1", Some(&big))]),
        metas(b, &[("b2", Some(&big))]),
        metas(b, &[("b3", Some(&big))]),
        metas(b, &[("b4", Some(&big))]),
        metas(b, &[("b1", None), ("b2", None), ("b3", None)]),
        tree(TreeOp::Delete { node: b }),
        plain(version(b, 0x31, &[0x06])),
    ]
}

/// Deterministic filler ops over a pool of 16 nodes.
fn filler(count: usize) -> Vec<Step> {
    let mut r = Rng(0x5eed);
    let names = ["a", "b", "c", "dup", "日本語", "x.y"];
    let pool = |r: &mut Rng| -> NodeId {
        match r.below(18) {
            0 => ROOT,
            1 => MISSING,
            k => n(0x20 + k as u8),
        }
    };
    (0..count)
        .map(|_| {
            let node = pool(&mut r);
            let other = pool(&mut r);
            let name = names[r.below(names.len() as u64) as usize];
            match r.below(10) {
                0..=2 => create(node, other, name, r.below(3)),
                3 | 4 => mv(node, other, (r.below(2) == 0).then_some(name)),
                5 => rename(node, name),
                6 => tree(TreeOp::Delete { node }),
                7 => tree(TreeOp::Restore { node }),
                8 => metas(node, &[(name, (r.below(3) > 0).then_some(name.as_bytes()))]),
                _ => {
                    let v = r.below(8) as u8;
                    plain(version(node, v, &[v.wrapping_sub(1)]))
                }
            }
        })
        .collect()
}

fn input_json(i: &Input) -> Value {
    let hx = |o: &Option<[u8; 32]>| o.map(x);
    match i {
        Input::Tree(op) => json!({"type": "tree", "op": format!("{op:?}")}),
        Input::Meta(m) => json!({"type": "meta", "node": x(m.node.0), "fields": m.set.len()}),
        Input::Version(v) => json!({
            "type": match v.kind { HeadKind::Version => "version", HeadKind::Tombstone => "tombstone", HeadKind::Moved => "moved" },
            "node": x(v.node.0),
            "version_id": x(v.version_id),
            "parents": v.parents.iter().map(x).collect::<Vec<_>>(),
            "manifest_id": hx(&v.manifest_id),
            "edges_hash": hx(&v.edges_hash),
            "fk_epoch": v.fk_epoch,
            "fk": v.fk.as_ref().map(x),
            "size": v.size,
            "mtime": v.mtime,
            "media_type": v.media_type,
            "dest": v.dest.map(|s| x(s.0)),
        }),
        Input::Mount(m) => {
            json!({"type": "mount", "node": x(m.node.0), "parent": x(m.parent.0), "name": m.name, "child_space": x(m.space.0)})
        }
        Input::Rewrap(w) => {
            json!({"type": "rewrap", "node": x(w.node.0), "version_id": x(w.version_id), "epoch": w.epoch, "fk": x(&w.fk)})
        }
        Input::Doc(d) => {
            json!({"type": "doc", "node": x(d.node.0), "engine": d.engine, "engine_version": d.engine_version, "payload": x(&d.payload)})
        }
        Input::Snapshot(s) => {
            json!({"type": "snapshot", "node": x(s.node.0), "manifest_id": x(s.manifest_id), "at_seq": s.at_seq, "state": x(s.state), "fk_epoch": s.fk_epoch, "fk": s.fk.as_ref().map(x)})
        }
        Input::NoTreeEffect => json!({"type": "no_tree_effect"}),
        Input::Invalid(r) => json!({"type": "invalid", "reason": r.as_str()}),
    }
}

fn generate() -> Value {
    let stk = vstk();
    let keys = tree_keys(&stk);
    let store = new_store();
    let mut s = TreeState::initial(store.clone(), keys.clone(), PageCache::new(1 << 20));
    let initial = block(s.state_hash()).unwrap();
    let mut steps = script();
    steps.extend(filler(200 - steps.len()));
    let mut pos = OpPos { seq: 0, idx: 0 };
    let mut ops = Vec::new();
    let mut reasons = std::collections::BTreeSet::new();
    for st in steps {
        pos = if st.batch {
            OpPos {
                seq: pos.seq,
                idx: pos.idx + 1,
            }
        } else {
            OpPos {
                seq: pos.seq + 1,
                idx: 0,
            }
        };
        // Snapshot markers: fill in the live document state.
        let input = match st.input {
            Input::Snapshot(mut sn) => {
                if let Some(d) = block(s.record(sn.node)).unwrap().and_then(|r| r.doc) {
                    match sn.at_seq {
                        0 => sn.at_seq = d.last.seq,
                        u64::MAX => {
                            sn.at_seq = d.last.seq;
                            sn.state = d.state;
                        }
                        _ => {}
                    }
                }
                Input::Snapshot(sn)
            }
            other => other,
        };
        let out = block(s.apply(pos, input.clone())).unwrap();
        reasons.insert(out.as_str());
        let h = block(s.state_hash()).unwrap();
        let mut o = json!({
            "seq": pos.seq,
            "idx": pos.idx,
            "input": input_json(&input),
            "outcome": out.as_str(),
            "state_hash": x(h.0),
        });
        if let Some((kind, body, tag)) = st.body {
            o["kind"] = json!(kind);
            o["body"] = json!(x(&body));
            o["node_tag"] = json!(x(tag));
        }
        ops.push(o);
    }
    for r in [
        "Applied",
        "Malformed",
        "TagMismatch",
        "Undecryptable",
        "EngineVersion",
        "NodeExists",
        "UnknownNode",
        "UnknownParent",
        "InvalidName",
        "InvalidKind",
        "IsRoot",
        "Cycle",
        "AlreadyDeleted",
        "NotDeleted",
        "DuplicateVersion",
        "NotAHead",
        "StaleRewrap",
        "NotDocument",
        "EngineMismatch",
        "StaleSnapshot",
        "RecordTooLarge",
    ] {
        assert!(reasons.contains(r), "vector sequence lacks outcome {r}");
    }
    // Final records.
    let mut records = Vec::new();
    let all = block(s.scan(
        core::ops::Bound::Unbounded,
        core::ops::Bound::Unbounded,
        usize::MAX,
    ))
    .unwrap();
    for (k, v) in &all {
        if let keys::Key::Node(id) = keys::parse(k).unwrap() {
            records.push(json!({"node": x(id.0), "record": x(v)}));
        }
    }
    // Checkpoint of the final state, sealed under a fixed DK, SEK and nonce.
    let dkb: [u8; 32] = core::array::from_fn(|i| 0x80 + i as u8);
    let sekb: [u8; 32] = core::array::from_fn(|i| 0xa0 + i as u8);
    let space = SpaceId([0x5c; 16]);
    let nonce: [u8; 24] = core::array::from_fn(|i| 0xc0 + i as u8);
    let mut cc = ChunkingCache::new();
    let cp = block(s.checkpoint_to(&mut cc, &DedupKey::from_bytes(dkb), &store)).unwrap();
    let cr = CheckpointRoot::from_root(pos.seq, &cp.root).unwrap();
    let k_ckpt = SpaceEpochKey::from_bytes(sekb).checkpoint_key();
    let (mid, obj) = ck::seal_with_nonce(&k_ckpt, space, 3, &cr, nonce);
    let (_, eh) = ck::edges(&cr);
    // WalkLimit: a chain of MAX_WALK + 2 folders under ROOT, then moves.
    let chain = walk_limit_section(&keys);
    json!({
        "description": "fsync-tree reducer vectors (prolly-tree.md PT-10.2)",
        "stk": x(stk.expose_secret()),
        "k_state": x(stk.tree_state_key().expose_secret()),
        "k_bound": x(stk.tree_boundary_key().expose_secret()),
        "initial_state_hash": x(initial.0),
        "ops": ops,
        "final_records": records,
        "walk_limit": chain,
        "engine_2": discard_section(&keys),
        "checkpoint": {
            "dk": x(dkb),
            "sek": x(sekb),
            "k_ckpt": x(k_ckpt.expose_secret()),
            "space_id": x(space.0),
            "epoch": 3,
            "seq": cr.seq,
            "state_hash": x(cr.state_hash.0),
            "root_chunk_id": x(cr.root.id.0),
            "root_ck": x(cr.root.ck.expose_secret()),
            "root_nonce": x(cr.root.nonce),
            "level": cr.level,
            "count": cr.count,
            "pages": cp.pages.len(),
            "page_ids": cp.pages.iter().map(|p| x(p.r#ref.id.0)).collect::<Vec<_>>(),
            "checkpoint_root_cbor": x(&*cr.encode()),
            "aead_nonce": x(nonce),
            "ad": x(ck::associated_data(space, 3, cr.seq, &cr.state_hash)),
            "object": x(&obj),
            "manifest_id": x(mid.0),
            "edges_hash": x(eh),
        },
    })
}

/// PT-7.4–5. These are reducer inputs, after the journal layer has
/// checked and sealed the records. The tree treats their bytes as opaque.
fn discard_section(keys: &fsync_prolly::TreeKeys) -> Value {
    use crate::journal::{Header, Stream};
    let node = n(0x42);
    let derivative = |slot, token| Stream::derivative(node, slot).unwrap().index(&[token; 32]);
    // Put an ordinary stream in the range scanned during discard.
    let prefix = format!("d{}0{}", node.to_hex(), "a".repeat(30));
    let ordinary = Stream::sealed(&hex::decode(&prefix).unwrap().try_into().unwrap());
    let streams = [
        derivative(0, 1),
        derivative(0, 2),
        derivative(1, 3),
        ordinary,
        Stream::derivative(n(0x43), 0).unwrap().index(&[4; 32]),
    ];
    let mut steps = vec![
        (1, create(node, ROOT, "photo", kind::FILE)),
        (1, create(n(0x43), ROOT, "other", kind::FILE)),
    ];
    for (i, stream) in streams.iter().enumerate() {
        let header = Header {
            stream: stream.clone(),
            account: Default::default(),
            device: Default::default(),
            id: [i as u8; 16],
            parts: 1,
            through: 0,
            object: true,
            guard: None,
        };
        let op = header.op(0, &[i as u8; 4]);
        steps.push((2, meta_raw(ROOT, payload::encode_meta(&op))));
    }
    const RECEIPT: &str = "fsync.trash.discarded";
    // The metadata value is a CBOR byte string containing 16 bytes.
    let receipt = [&[0x50][..], &[1; 16]].concat();
    steps.extend([
        (2, tree(TreeOp::Delete { node })),
        (2, metas(node, &[(RECEIPT, Some(&receipt))])),
        // A version 1 restore in a space that now requires engine 2.
        (1, tree(TreeOp::Restore { node })),
        (2, tree(TreeOp::Delete { node })),
    ]);
    let mut state = TreeState::initial(new_store(), keys.clone(), PageCache::new(1 << 20));
    let mut ops = Vec::new();
    for (i, (version, step)) in steps.into_iter().enumerate() {
        let seq = i as u64 + 1;
        let (kind, body, tag) = step.body.unwrap();
        let out = block(state.apply(OpPos { seq, idx: 0 }, step.input)).unwrap();
        assert_eq!(out.as_str(), "Applied");
        let receipt = block(state.record(node))
            .unwrap()
            .unwrap()
            .meta
            .contains_key(RECEIPT);
        assert_eq!(receipt, seq == 9);
        let mut present = Vec::new();
        for (index, stream) in streams.iter().enumerate() {
            let records = block(state.stream_page(stream, 0, 1)).unwrap();
            let expected = seq >= index as u64 + 3 && (seq < 9 || index >= 3);
            assert_eq!(records.len(), usize::from(expected));
            if expected {
                present.push(stream.name());
            }
        }
        ops.push(json!({
            "seq": seq, "idx": 0, "engine_version": version, "kind": kind,
            "node_tag": x(tag), "body": x(body), "outcome": out.as_str(),
            "has_discard_receipt": receipt, "journal_indexes": present,
            "state_hash": x(block(state.state_hash()).unwrap().0),
        }));
    }
    json!({"min_engine": 2, "ops": ops})
}

fn chain_id(i: u32) -> NodeId {
    let mut a = [0x77u8; 16];
    a[12..].copy_from_slice(&i.to_be_bytes());
    NodeId(a)
}

fn walk_limit_section(keys: &fsync_prolly::TreeKeys) -> Value {
    let mut s = TreeState::initial(new_store(), keys.clone(), PageCache::new(1 << 20));
    let depth = MAX_WALK + 2;
    let mut seq = 0;
    let mut ap = |s: &mut TreeState<Store>, x: Input| {
        seq += 1;
        block(s.apply(OpPos { seq, idx: 0 }, x)).unwrap()
    };
    let mut parent = ROOT;
    for i in 0..depth {
        ap(
            &mut s,
            Input::Tree(TreeOp::Create {
                node: chain_id(i),
                parent,
                name: "d".into(),
                kind: 0,
            }),
        );
        parent = chain_id(i);
    }
    let x_node = NodeId([0x78; 16]);
    ap(
        &mut s,
        Input::Tree(TreeOp::Create {
            node: x_node,
            parent: ROOT,
            name: "x".into(),
            kind: 0,
        }),
    );
    let mvx = |p| {
        Input::Tree(TreeOp::Move {
            node: x_node,
            parent: p,
            name: None,
        })
    };
    let ok = ap(&mut s, mvx(chain_id(MAX_WALK - 1)));
    let back = ap(&mut s, mvx(ROOT));
    let limit = ap(&mut s, mvx(chain_id(MAX_WALK)));
    assert_eq!(limit, Outcome::NoEffect(NoEffect::WalkLimit));
    json!({
        "chain": "node_id(i) = 77^12 || u32_be(i), i = 0..4098, each created as folder \"d\" under node_id(i-1) (ROOT for i = 0) at seq i+1; then x = 78^16 created as folder \"x\" under ROOT",
        "moves": [
            {"to": x(chain_id(MAX_WALK - 1).0), "outcome": ok.as_str()},
            {"to": "ROOT", "outcome": back.as_str()},
            {"to": x(chain_id(MAX_WALK).0), "outcome": limit.as_str()},
        ],
        "state_hash": x(block(s.state_hash()).unwrap().0),
    })
}

/// PT-10.2: `testvectors/tree.json` is regenerated and compared on every run.
#[test]
fn tree_vectors_pt_10_2() {
    let v = generate();
    let path = dir().join(FILE);
    if std::env::var_os("FSYNC_REGEN_VECTORS").is_some() {
        let mut s = serde_json::to_string_pretty(&v).expect("serialize");
        s.push('\n');
        std::fs::write(&path, s).expect("write vectors");
        return;
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!("{FILE}: missing or unreadable ({e}); run with FSYNC_REGEN_VECTORS=1")
    });
    let existing: Value = serde_json::from_str(&text).expect("parse vectors");
    assert!(
        existing == v,
        "{FILE}: regenerated vectors differ from the checked-in file"
    );
    // Independent checks of the file against the definitions.
    let stk = vstk();
    let keys = tree_keys(&stk);
    // PT-5.4 / PT-3.5 anchor.
    let mut body = vec![0x83, 0x01, 0x00, 0x81, 0x82, 0x51, 0x01];
    body.extend_from_slice(&[0; 16]);
    body.extend_from_slice(&[0x43, 0xa1, 0x02, 0x00]);
    assert_eq!(
        existing["initial_state_hash"].as_str().unwrap(),
        x(fsync_prolly::page::hash(&keys, &body).0)
    );
    // Bodies decode and tags are MAC(STK, node).
    for o in existing["ops"].as_array().unwrap() {
        if let Some(b) = o["body"].as_str() {
            let b = hex::decode(b).unwrap();
            let tag = o["node_tag"].as_str().unwrap();
            if o["kind"] == "tree" {
                if let Ok(op) = payload::decode_tree(&b) {
                    assert_eq!(payload::encode_tree(&op), b);
                    let good = x(stk.node_tag(&op.node().0)) == tag;
                    assert_eq!(good, o["outcome"] != "TagMismatch");
                }
            } else if let Ok(op) = payload::decode_meta(&b) {
                assert_eq!(payload::encode_meta(&op), b);
            }
        }
    }
    // Records decode canonically.
    for r in existing["final_records"].as_array().unwrap() {
        let b = hex::decode(r["record"].as_str().unwrap()).unwrap();
        assert_eq!(NodeRecord::decode(&b).unwrap().encode(), b);
    }
    // The CheckpointRoot opens with the listed key and matches the final state hash.
    let c = &existing["checkpoint"];
    let k = SpaceEpochKey::from_bytes(
        hex::decode(c["sek"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .checkpoint_key();
    let sh: [u8; 32] = hex::decode(c["state_hash"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let obj = hex::decode(c["object"].as_str().unwrap()).unwrap();
    let last = existing["ops"].as_array().unwrap().last().unwrap();
    assert_eq!(last["state_hash"], c["state_hash"]);
    let cr = ck::open(
        &k,
        SpaceId([0x5c; 16]),
        3,
        c["seq"].as_u64().unwrap(),
        &PageHash(sh),
        &obj,
    )
    .unwrap();
    assert_eq!(x(ck::object_id(&obj).0), c["manifest_id"].as_str().unwrap());
    assert_eq!(
        x(&*cr.encode()),
        c["checkpoint_root_cbor"].as_str().unwrap()
    );
    assert!(existing["ops"].as_array().unwrap().len() >= 200);
}
