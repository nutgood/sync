//! Checkpoints (spec 6.7; PT-8): content, state hash, `CheckpointRoot` sealing, folding the
//! tail, incremental verification.

use fsync_crypto::secret::{AeadKey, SpaceEpochKey};

use super::*;
use crate::checkpoint::{self as ck, CheckpointRoot};

const SMALL: Params = Params {
    min: 64,
    target: 256,
    max: 1024,
};

fn kckpt(b: u8) -> AeadKey {
    SpaceEpochKey::from_bytes([b; 32]).checkpoint_key()
}

/// PT-5.4 / PT-3.5 vector anchor: the initial state is one leaf page whose `PageBody` is
/// `83 01 00 81 82 51 01 <16 x 00> 43 A1 02 00`; its hash is the initial state hash.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn initial_state_hash_pt_5_4() {
    let mut t = T::new();
    let mut body = vec![0x83, 0x01, 0x00, 0x81, 0x82, 0x51, 0x01];
    body.extend_from_slice(&[0; 16]);
    body.extend_from_slice(&[0x43, 0xa1, 0x02, 0x00]);
    assert_eq!(body.len(), 27);
    let want = fsync_prolly::page::hash(&tkeys(), &body);
    assert_eq!(t.hash(), want);
    // A checkpoint of the initial state seals exactly that page.
    let cp = t.checkpoint(1);
    assert_eq!(cp.root.hash, want);
    assert_eq!(cp.root.count, 1);
    assert_eq!(cp.pages.len(), 1);
    assert!(cp.pages[0].edges.is_empty());
    // The rebased state reads back the same.
    assert_eq!(t.hash(), want);
    assert_eq!(t.rec(ROOT), Some(NodeRecord::root()));
}

/// spec 7.1 "same state, same root": the state hash depends only on the state, not on the
/// op history, the base/overlay split or the DK that sealed pages.
#[test]
fn state_hash_is_canonical_spec_7_1() {
    let mut a = T::with_params(SMALL);
    let mut b = T::with_params(SMALL);
    for i in 0..60 {
        a.create(nid(i), ROOT, &format!("n{i}"), 0);
    }
    for i in (0..60).rev() {
        b.create(nid(i), ROOT, &format!("tmp{i}"), 0);
        if i % 3 == 0 {
            b.checkpoint(i as u8 % 4);
        }
    }
    for i in 0..60 {
        b.op(Input::Tree(TreeOp::Rename {
            node: nid(i),
            name: format!("n{i}"),
        }));
    }
    assert_eq!(a.hash(), b.hash());
    let cpa = a.checkpoint(1);
    let cpb = b.checkpoint(2);
    assert_eq!(cpa.root.hash, cpb.root.hash);
    assert_ne!(cpa.root.page.unwrap().id, cpb.root.page.unwrap().id);
    // Equal to a bulk build of the same records.
    let mut recs = BTreeMap::new();
    recs.insert(ROOT, NodeRecord::root());
    for i in 0..60 {
        recs.insert(nid(i), block(a.s.record(nid(i))).unwrap().unwrap());
    }
    let (root, _) = build::build(&tkeys(), SMALL, None, &recs).unwrap();
    assert_eq!(root.hash, cpa.root.hash);
}

/// PT-8.6 / PT-10.2: checkpoint + fold of the tail = full replay.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn checkpoint_plus_fold_equals_replay() {
    let ops: Vec<Input> = (0..120u32)
        .map(|i| match i % 6 {
            0 | 1 => Input::Tree(TreeOp::Create {
                node: nid(i),
                parent: if i > 10 { nid(i / 3) } else { ROOT },
                name: format!("x{}", i % 7),
                kind: u64::from(i % 3),
            }),
            2 => Input::Tree(TreeOp::Move {
                node: nid(i / 2),
                parent: nid(i / 5),
                name: None,
            }),
            3 => meta(nid(i / 3), &[("k", Some(&[i as u8]))]),
            4 => version(nid(i / 4), i as u8, &[(i - 4) as u8]),
            _ => Input::Tree(TreeOp::Delete { node: nid(i / 6) }),
        })
        .collect();
    let mut full = T::with_params(SMALL);
    for o in &ops {
        full.op(o.clone());
    }
    for split in [0usize, 1, 37, 60, 119, 120] {
        let mut t = T::with_params(SMALL);
        for o in &ops[..split] {
            t.op(o.clone());
        }
        let cp = t.checkpoint(3);
        // A new client starting from the checkpoint (fresh reader, cold cache).
        let cr = CheckpointRoot::from_root(t.seq, &cp.root).unwrap();
        let reader = Reader::new(
            t.store.clone(),
            tkeys(),
            SMALL,
            cr.to_root(),
            cr.root.id,
            PageCache::new(1 << 16),
        );
        let mut s = TreeState::from_checkpoint(reader, t.seq);
        for (seq, o) in (t.seq + 1..).zip(ops[split..].iter()) {
            block(s.apply(OpPos { seq, idx: 0 }, o.clone())).unwrap();
        }
        assert_eq!(block(s.state_hash()).unwrap(), full.hash(), "split {split}");
        for i in 0..120 {
            assert_eq!(
                block(s.record(nid(i))).unwrap(),
                full.rec(nid(i)),
                "split {split} node {i}"
            );
        }
    }
}

fn sealed_cp(t: &mut T, b: u8) -> (CheckpointRoot, ManifestId, Vec<u8>) {
    let cp = t.checkpoint(b);
    let cr = CheckpointRoot::from_root(t.seq, &cp.root).unwrap();
    let (mid, obj) = ck::seal(&kckpt(7), SpaceId([3; 16]), 2, &cr).unwrap();
    (cr, mid, obj)
}

/// PT-8.2: CheckpointRoot sealing, opening and every check.
#[test]
fn checkpoint_root_pt_8_2() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    let (cr, mid, obj) = sealed_cp(&mut t, 1);
    assert_eq!(obj[0], 0x01);
    assert_eq!(obj[1], 0x01);
    assert_eq!(mid, ck::object_id(&obj));
    assert_eq!(
        mid.0,
        fsync_crypto::hash::hash(fsync_crypto::ctx::CHUNK_ID, &[&obj])
    );
    let k = kckpt(7);
    let sp = SpaceId([3; 16]);
    let got = ck::open(&k, sp, 2, cr.seq, &cr.state_hash, &obj).unwrap();
    assert_eq!(got, cr);
    // Random nonces: two seals differ, both open.
    let (mid2, obj2) = ck::seal(&k, sp, 2, &cr).unwrap();
    assert_ne!(mid, mid2);
    assert_eq!(
        ck::open(&k, sp, 2, cr.seq, &cr.state_hash, &obj2).unwrap(),
        cr
    );
    let mism = |r: Result<CheckpointRoot, TreeError>| {
        assert!(matches!(r, Err(TreeError::CheckpointMismatch(_))), "{r:?}")
    };
    mism(ck::open(&kckpt(8), sp, 2, cr.seq, &cr.state_hash, &obj));
    mism(ck::open(
        &k,
        SpaceId([4; 16]),
        2,
        cr.seq,
        &cr.state_hash,
        &obj,
    ));
    mism(ck::open(&k, sp, 3, cr.seq, &cr.state_hash, &obj));
    mism(ck::open(&k, sp, 2, cr.seq + 1, &cr.state_hash, &obj));
    mism(ck::open(&k, sp, 2, cr.seq, &PageHash([0; 32]), &obj));
    for i in 0..obj.len() {
        let mut m = obj.clone();
        m[i] ^= 0x40;
        mism(ck::open(&k, sp, 2, cr.seq, &cr.state_hash, &m));
    }
    for n in 0..obj.len() {
        mism(ck::open(&k, sp, 2, cr.seq, &cr.state_hash, &obj[..n]));
    }
    let mut ext = obj.clone();
    ext.push(0);
    mism(ck::open(&k, sp, 2, cr.seq, &cr.state_hash, &ext));
    // Readers MUST check that the decrypted seq and state_hash equal the entry's: an object
    // sealed with an AD for (seq, h) but holding other values is refused.
    let mut lying = cr.clone();
    lying.seq += 1;
    let pt = lying.encode();
    let ad = ck::associated_data(sp, 2, cr.seq, &cr.state_hash);
    let nonce = [5u8; 24];
    let mut o = vec![1, 1];
    o.extend_from_slice(&nonce);
    o.extend(fsync_crypto::aead::seal(&k, &nonce, &ad, &pt));
    mism(ck::open(&k, sp, 2, cr.seq, &cr.state_hash, &o));
}

/// PT-0.3: CheckpointRoot decoding is strict.
#[test]
fn checkpoint_root_strict_decoding() {
    let mut t = T::new();
    let cp = t.checkpoint(1);
    let cr = CheckpointRoot::from_root(4, &cp.root).unwrap();
    let b = cr.encode();
    assert_eq!(CheckpointRoot::decode(&b).unwrap(), cr);
    assert_eq!(&b[..3], &[0xa6, 0x61, b'v']);
    for i in 0..b.len() {
        let mut m = b.to_vec();
        m[i] ^= 0x01;
        if let Ok(d) = CheckpointRoot::decode(&m) {
            assert_eq!(&*d.encode(), &m[..]);
        }
    }
    let mut v2 = b.to_vec();
    v2[3] = 0x02;
    assert!(CheckpointRoot::decode(&v2).is_err(), "v != 1");
}

/// PT-8.1: the CheckpointRoot edge list is `[root page chunk_id]`.
#[test]
fn checkpoint_edges_pt_8_1() {
    let mut t = T::new();
    let cp = t.checkpoint(1);
    let cr = CheckpointRoot::from_root(1, &cp.root).unwrap();
    let (list, h) = ck::edges(&cr);
    assert_eq!(list, vec![cr.root.id]);
    assert_eq!(h, fsync_chunk::edges_hash(&[cr.root.id]).0);
}

/// PT-3.8: leaf pages list document snapshot manifests as edges.
#[test]
fn snapshot_leaf_edges_pt_3_8() {
    let mut t = T::new();
    t.create(id(1), ROOT, "d", kind::DOCUMENT);
    t.op(doc(id(1), "loro", b"x"));
    let s = t.seq;
    let st = t.rec(id(1)).unwrap().doc.unwrap().state;
    t.op(snapshot(id(1), 0x77, s, st));
    let cp = t.checkpoint(1);
    let all: Vec<_> = cp.pages.iter().flat_map(|p| p.edges.clone()).collect();
    assert_eq!(all, vec![ChunkId([0x77; 32])]);
}

struct Pair {
    prev_t: T,
    c1: CheckpointRoot,
    next_t: T,
}

/// A big tree checkpointed (C1), then a tail of ops folded on a second state.
fn pair() -> Pair {
    let mut t = T::with_params(SMALL);
    for i in 0..400 {
        t.create(
            nid(i),
            if i < 20 { ROOT } else { nid(i % 20) },
            &format!("f{i}"),
            1,
        );
    }
    let cp = t.checkpoint(1);
    let c1 = CheckpointRoot::from_root(t.seq, &cp.root).unwrap();
    // Second, independent client from C1 that folds the tail.
    let mut n = T::with_params(SMALL);
    n.store = t.store.clone();
    n.seq = t.seq;
    n.s = TreeState::from_checkpoint(
        Reader::new(
            t.store.clone(),
            tkeys(),
            SMALL,
            c1.to_root(),
            c1.root.id,
            PageCache::new(1 << 20),
        ),
        t.seq,
    );
    Pair {
        prev_t: t,
        c1,
        next_t: n,
    }
}

fn reader_of(t: &T, c: &CheckpointRoot) -> Reader<Store> {
    Reader::new(
        t.store.clone(),
        tkeys(),
        SMALL,
        c.to_root(),
        c.root.id,
        PageCache::new(1 << 20),
    )
}

/// PT-8.5 (spec 6.7 incremental verification): an honest checkpoint verifies, reading only
/// the pages that changed.
#[test]
fn verify_incremental_honest_pt_8_5() {
    let Pair {
        mut prev_t,
        c1,
        mut next_t,
    } = pair();
    let tail = vec![
        Input::Tree(TreeOp::Rename {
            node: nid(33),
            name: "renamed".into(),
        }),
        meta(nid(250), &[("k", Some(b"v"))]),
        Input::Tree(TreeOp::Create {
            node: id(0xee),
            parent: nid(5),
            name: "new".into(),
            kind: 1,
        }),
    ];
    for x in &tail {
        prev_t.op(x.clone());
        next_t.op(x.clone());
    }
    // The checkpointer (prev_t) writes C2 reusing C1's pages.
    let cp2 = prev_t.checkpoint(2);
    let c2 = CheckpointRoot::from_root(prev_t.seq, &cp2.root).unwrap();
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c2);
    let rep = block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)).unwrap();
    assert_eq!(rep.state_hash, c2.state_hash);
    let total = next_t.store.inner().len() as u64;
    assert!(
        rep.pages_fetched < total / 3,
        "proportional to changes: {} of {total}",
        rep.pages_fetched
    );
}

/// PT-8.5 step 2: a checkpoint of a different state is a mismatch.
#[test]
fn verify_incremental_wrong_state_pt_8_5() {
    let Pair {
        mut prev_t,
        c1,
        mut next_t,
    } = pair();
    prev_t.op(Input::Tree(TreeOp::Delete { node: nid(77) }));
    next_t.op(Input::Tree(TreeOp::Delete { node: nid(78) }));
    let cp2 = prev_t.checkpoint(2);
    let c2 = CheckpointRoot::from_root(prev_t.seq, &cp2.root).unwrap();
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c2);
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::CheckpointMismatch("state hash"))
    ));
}

/// PT-8.5 step 4: correct state hash but stored pages that do not match it (tampered page)
/// is a mismatch; a missing page is a store error (no verdict).
#[test]
fn verify_incremental_bad_storage_pt_8_5() {
    let Pair {
        mut prev_t,
        c1,
        mut next_t,
    } = pair();
    prev_t.op(meta(nid(100), &[("a", Some(b"b"))]));
    next_t.op(meta(nid(100), &[("a", Some(b"b"))]));
    let cp2 = prev_t.checkpoint(2);
    let c2 = CheckpointRoot::from_root(prev_t.seq, &cp2.root).unwrap();
    // A future authenticated envelope gives no verdict, even with a matching state hash.
    {
        use fsync_prolly::{PageSealer, ProllyError};
        let mut future = c2.clone();
        let (page, bytes) = SpaceChunking::new(&dk(2))
            .seal_page(b"\0FSP\x02future")
            .unwrap();
        next_t.store.inner().insert(page.id, bytes);
        future.root = page;
        let prev = reader_of(&next_t, &c1);
        let next = reader_of(&next_t, &future);
        assert!(matches!(
            block(ck::verify_incremental(&prev, &next_t.s, &future, &next)),
            Err(TreeError::Prolly(ProllyError::UnsupportedCompactVersion(2)))
        ));
    }
    // Tamper with one new leaf page.
    let leaf = cp2.pages.iter().find(|p| p.level == 0).unwrap();
    let mut c = next_t.store.inner().get(&leaf.r#ref.id).unwrap();
    c[30] ^= 1;
    next_t.store.inner().insert(leaf.r#ref.id, c);
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c2);
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::CheckpointMismatch(_))
    ));
    next_t.store.inner().remove(&leaf.r#ref.id);
    let next = reader_of(&next_t, &c2);
    let prev = reader_of(&next_t, &c1);
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::Prolly(fsync_prolly::ProllyError::Store(_)))
    ));
}

/// PT-8.5: a checkpointer that re-seals unchanged pages under a new DK still verifies
/// (more reads), and the state hash is independent of the DK (PT-3.6).
#[test]
fn verify_incremental_resealed_pt_8_5() {
    let Pair {
        prev_t,
        c1,
        mut next_t,
    } = pair();
    next_t.op(meta(nid(1), &[("a", None)]));
    // Full rebuild sealed under another DK.
    let mut recs = BTreeMap::new();
    recs.insert(ROOT, NodeRecord::root());
    for i in 0..400 {
        recs.insert(nid(i), block(next_t.s.record(nid(i))).unwrap().unwrap());
    }
    let sc = SpaceChunking::new(&dk(9));
    let (root, pages) = build::build(&tkeys(), SMALL, Some(&*sc), &recs).unwrap();
    prev_t.store.inner().insert_sealed(&pages);
    let c2 = CheckpointRoot::from_root(next_t.seq, &root).unwrap();
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c2);
    let rep = block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)).unwrap();
    assert!(rep.pages_fetched as usize >= pages.len());
}

/// PT-8.5 step 5 / PT-8.4: an unsafe document in the folded range is a mismatch.
#[test]
fn verify_incremental_unsafe_document_pt_8_4() {
    let Pair {
        mut prev_t,
        c1,
        mut next_t,
    } = pair();
    for x in [
        Input::Tree(TreeOp::Create {
            node: id(0xdd),
            parent: ROOT,
            name: "doc".into(),
            kind: kind::DOCUMENT,
        }),
        doc(id(0xdd), "loro", b"edit"),
    ] {
        prev_t.op(x.clone());
        next_t.op(x);
    }
    let cp2 = prev_t.checkpoint(2);
    let c2 = CheckpointRoot::from_root(prev_t.seq, &cp2.root).unwrap();
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c2);
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::CheckpointMismatch(
            "document not truncation-safe"
        ))
    ));
}

/// PT-8.5: the reader must be on the checkpoint's root (a caller mistake, no verdict).
#[test]
fn verify_incremental_reader_mismatch() {
    let Pair { c1, next_t, .. } = pair();
    let mut c2 = c1.clone();
    c2.count += 1;
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c1);
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::Usage(_))
    ));
}

/// PT-8.5 step 2 precondition: a state folded past `S2` or not yet up to it is a caller
/// mistake (`Usage`), never a `CheckpointMismatch` that would lead to an objection.
#[test]
fn verify_incremental_fold_position_pt_8_5() {
    let Pair {
        mut prev_t,
        c1,
        mut next_t,
    } = pair();
    let x = meta(nid(3), &[("k", Some(b"v"))]);
    prev_t.op(x.clone());
    let cp2 = prev_t.checkpoint(2);
    let c2 = CheckpointRoot::from_root(prev_t.seq, &cp2.root).unwrap();
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c2);
    // Not folded yet.
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::Usage(_))
    ));
    next_t.op(x);
    block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)).unwrap();
    // Folded past S2, even by a no-op.
    next_t.op(Input::NoTreeEffect);
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::Usage(_))
    ));
}

/// PT-8.5 step 5 across a local materialization of the folded state (PT-8.6): the unsafe
/// document changed in `(S1, S2]` is still found.
#[test]
fn verify_incremental_unsafe_after_materialize_pt_8_4() {
    let Pair {
        mut prev_t,
        c1,
        mut next_t,
    } = pair();
    let ops = [
        Input::Tree(TreeOp::Create {
            node: id(0xdd),
            parent: ROOT,
            name: "doc".into(),
            kind: kind::DOCUMENT,
        }),
        doc(id(0xdd), "loro", b"edit"),
    ];
    for x in &ops {
        prev_t.op(x.clone());
        next_t.op(x.clone());
    }
    next_t.checkpoint(5);
    let x = meta(nid(4), &[("z", Some(b"1"))]);
    prev_t.op(x.clone());
    next_t.op(x);
    let cp2 = prev_t.checkpoint(2);
    let c2 = CheckpointRoot::from_root(prev_t.seq, &cp2.root).unwrap();
    let prev = reader_of(&next_t, &c1);
    let next = reader_of(&next_t, &c2);
    assert!(matches!(
        block(ck::verify_incremental(&prev, &next_t.s, &c2, &next)),
        Err(TreeError::CheckpointMismatch(
            "document not truncation-safe"
        ))
    ));
}

/// PT-8.4 / PT-8.6: a local materialization keeps unsafe documents visible to
/// `unsafe_documents`, and a checkpointer cannot seal while one is unsafe.
#[test]
fn materialize_keeps_unsafe_documents_pt_8_4() {
    let mut t = T::new();
    t.create(id(1), ROOT, "note", kind::DOCUMENT);
    t.op(doc(id(1), "loro", b"a"));
    let s0 = t.seq;
    assert_eq!(block(t.s.unsafe_documents()).unwrap(), vec![id(1)]);
    let store = t.store.clone();
    assert!(matches!(
        block(t.s.checkpoint_to(&mut t.chunking, &dk(1), &store)),
        Err(TreeError::Usage(_))
    ));
    assert!(matches!(
        block(t.s.seal_checkpoint(&mut t.chunking, &dk(1))),
        Err(TreeError::Usage(_))
    ));
    t.checkpoint(1); // materialize
    t.create(id(2), ROOT, "other", kind::FILE);
    assert!(t.rec(id(1)).unwrap().doc.unwrap().snapshot.is_none());
    assert_eq!(block(t.s.unsafe_documents()).unwrap(), vec![id(1)]);
    assert_eq!(t.s.pending_documents().len(), 1);
    // Another materialization keeps it pending; persistence round trip keeps it too.
    t.checkpoint(1);
    assert_eq!(block(t.s.unsafe_documents()).unwrap(), vec![id(1)]);
    let r = Reader::new(
        t.store.clone(),
        tkeys(),
        PARAMS_V1,
        t.s.reader().root().clone(),
        *t.s.reader().via(),
        PageCache::new(1 << 20),
    );
    let mut s2 = TreeState::from_parts(
        r,
        StateParts {
            base_pos: t.s.base_pos(),
            overlay: t.s.overlay().clone(),
            last: t.s.last_applied(),
            pending_documents: t.s.pending_documents().clone(),
        },
    )
    .unwrap();
    assert_eq!(block(s2.unsafe_documents()).unwrap(), vec![id(1)]);
    // A covering snapshot makes it safe; a checkpoint is then allowed.
    let st = t.rec(id(1)).unwrap().doc.unwrap().state;
    let pos = OpPos {
        seq: t.seq + 1,
        idx: 0,
    };
    let x = snapshot(id(1), 1, s0, st);
    assert_eq!(block(s2.apply(pos, x.clone())).unwrap(), Outcome::Applied);
    assert_eq!(t.op(x), Outcome::Applied);
    assert!(block(t.s.unsafe_documents()).unwrap().is_empty());
    let store = t.store.clone();
    block(t.s.checkpoint_to(&mut t.chunking, &dk(1), &store)).unwrap();
    assert!(t.s.pending_documents().is_empty());
    assert!(block(s2.unsafe_documents()).unwrap().is_empty());
}

/// PT-8.3 / client.md C-12.2: `seal_checkpoint` does not change the state (a catch-up
/// after `head_conflict` keeps reading the old base); `rebase` onto the published
/// `CheckpointRoot` once stored; a rebase onto another state is refused.
#[test]
fn seal_then_rebase_pt_8_3() {
    let mut t = T::new();
    for i in 0..50 {
        t.create(nid(i), ROOT, &format!("n{i}"), 0);
    }
    t.checkpoint(1);
    t.create(id(1), ROOT, "a", 0);
    let h = t.hash();
    let before = t.s.reader().root().clone();
    let cp = block(t.s.seal_checkpoint(&mut t.chunking, &dk(1))).unwrap();
    assert_eq!(cp.root.hash, h);
    assert_eq!(t.s.reader().root(), &before);
    assert!(!t.s.overlay().0.is_empty());
    // head_conflict: catch up on the old base without the new pages stored anywhere.
    t.create(id(2), ROOT, "b", 0);
    assert_ne!(t.hash(), cp.root.hash);
    let cp = block(t.s.seal_checkpoint(&mut t.chunking, &dk(1))).unwrap();
    let cr = CheckpointRoot::from_root(t.seq, &cp.root).unwrap();
    t.store.inner().insert_sealed(&cp.pages);
    let (mid, obj) = ck::seal(&kckpt(7), SpaceId([3; 16]), 0, &cr).unwrap();
    t.store.inner().insert(ChunkId(mid.0), obj);
    // Wrong state: refused, nothing changes.
    let stale = CheckpointRoot::from_root(t.seq, &before).unwrap();
    let r = stale.reader(t.store.clone(), tkeys(), mid, PageCache::new(1 << 20));
    assert!(matches!(block(t.s.rebase(r)), Err(TreeError::Usage(_))));
    assert_eq!(t.s.reader().root(), &before);
    let r = cr.reader(t.store.clone(), tkeys(), mid, PageCache::new(1 << 20));
    block(t.s.rebase(r)).unwrap();
    assert!(t.s.overlay().0.is_empty());
    assert_eq!(t.s.base_pos(), t.s.last_applied());
    assert_eq!(t.hash(), cp.root.hash);
    assert_eq!(t.rec(id(2)).unwrap().name.as_deref(), Some("b"));
}

/// PT-7.1 order after reload: `from_parts` keeps the base position, so ops already in the
/// base are refused.
#[test]
fn from_parts_keeps_base_pos_pt_7_1() {
    let mut t = T::new();
    t.seq = 4;
    t.create(id(1), ROOT, "a", 0);
    t.checkpoint(1);
    assert_eq!(t.s.base_pos(), Some(OpPos { seq: 5, idx: 0 }));
    let mk = |base_pos, last| {
        let r = Reader::new(
            t.store.clone(),
            tkeys(),
            PARAMS_V1,
            t.s.reader().root().clone(),
            *t.s.reader().via(),
            PageCache::new(1 << 20),
        );
        TreeState::from_parts(
            r,
            StateParts {
                base_pos,
                overlay: Overlay::default(),
                last,
                pending_documents: Default::default(),
            },
        )
    };
    let mut s = mk(t.s.base_pos(), None).unwrap();
    for seq in [3, 5] {
        assert!(matches!(
            block(s.apply(
                OpPos { seq, idx: 0 },
                Input::Tree(TreeOp::Delete { node: id(1) })
            )),
            Err(TreeError::Order)
        ));
    }
    assert_eq!(
        block(s.apply(
            OpPos { seq: 6, idx: 0 },
            Input::Tree(TreeOp::Delete { node: id(1) })
        ))
        .unwrap(),
        Outcome::Applied
    );
    assert!(matches!(
        mk(t.s.base_pos(), Some(OpPos { seq: 2, idx: 0 })),
        Err(TreeError::Order)
    ));
}

/// PT-8.7: promotion's seq-0 tree is built from records; invalid record sets are refused.
#[test]
fn build_records_pt_8_7() {
    let mut recs = BTreeMap::new();
    let mut root = NodeRecord::root();
    root.kind = kind::FILE;
    root.meta
        .insert("fsync.space.name".into(), vec![0x61, b'x']);
    recs.insert(ROOT, root);
    recs.insert(
        id(1),
        NodeRecord {
            parent: Some(ROOT),
            name: Some("a".into()),
            ..Default::default()
        },
    );
    let sc = SpaceChunking::new(&dk(1));
    let (r, pages) = build::build(&tkeys(), PARAMS_V1, Some(&*sc), &recs).unwrap();
    assert_eq!(r.count, 3, "two records and one listing entry");
    let store = new_store();
    store.inner().insert_sealed(&pages);
    let cr = CheckpointRoot::from_root(0, &r).unwrap();
    let s = TreeState::from_checkpoint(
        cr.reader(store, tkeys(), ManifestId([0; 32]), PageCache::new(1 << 20)),
        0,
    );
    assert_eq!(
        block(s.children(ROOT, None, 10)).unwrap(),
        vec![("a".into(), id(1))]
    );
    // Missing parent, missing ROOT, cycle: refused.
    let mut bad = recs.clone();
    bad.get_mut(&id(1)).unwrap().parent = Some(id(5));
    assert!(build::build(&tkeys(), PARAMS_V1, None, &bad).is_err());
    let mut bad = recs.clone();
    bad.remove(&ROOT);
    assert!(build::build(&tkeys(), PARAMS_V1, None, &bad).is_err());
    let mut bad = recs.clone();
    bad.insert(
        id(2),
        NodeRecord {
            parent: Some(id(3)),
            name: Some("x".into()),
            ..Default::default()
        },
    );
    bad.insert(
        id(3),
        NodeRecord {
            parent: Some(id(2)),
            name: Some("y".into()),
            ..Default::default()
        },
    );
    assert!(build::build(&tkeys(), PARAMS_V1, None, &bad).is_err());
}

/// PT-2.1: tree keys come from STK only; a different STK gives a different state hash.
#[test]
fn tree_keys_pt_2_1() {
    let s1 = TreeState::initial(new_store(), tkeys(), PageCache::new(1 << 16));
    let s2 = TreeState::initial(
        new_store(),
        tree_keys(&SpaceTagKey::from_bytes([0x12; 32])),
        PageCache::new(1 << 16),
    );
    assert_ne!(
        block(s1.state_hash()).unwrap(),
        block(s2.state_hash()).unwrap()
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn compact_storage_keeps_snapshot_edges_and_canonical_page_body() {
    let mut t = T::new();
    t.create(id(1), ROOT, "d", kind::DOCUMENT);
    t.op(doc(id(1), "loro", b"x"));
    let seq = t.seq;
    let state = t.rec(id(1)).unwrap().doc.unwrap().state;
    let sealer = fsync_prolly::CompactPages(t.chunking.get(&dk(7)));
    assert!(block(t.s.seal_checkpoint_with(&sealer)).is_err());
    t.op(snapshot(id(1), 0x77, seq, state));
    let v1 = block(t.s.seal_checkpoint(&mut t.chunking, &dk(7))).unwrap();
    let compact = block(t.s.seal_checkpoint_with(&sealer)).unwrap();
    assert_eq!(compact.root.hash, v1.root.hash);
    assert_eq!(compact.pages.len(), 1);
    let a = &v1.pages[0];
    let b = &compact.pages[0];
    assert!(b.ciphertext.len() < a.ciphertext.len());
    assert_eq!(
        a.r#ref.open(&a.ciphertext).unwrap(),
        b.r#ref.open(&b.ciphertext).unwrap()
    );
    assert_eq!(a.edges, b.edges);
    assert_eq!(b.edges, vec![ChunkId([0x77; 32])]);
}
