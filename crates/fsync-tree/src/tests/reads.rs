//! Reads (PT-7.9) through base + overlay, and partial sync through `PageStore` (spec 7.1,
//! PT-8.6).

use super::*;
use crate::checkpoint::CheckpointRoot;
use crate::keys::Key;

const SMALL: Params = Params {
    min: 64,
    target: 256,
    max: 1024,
};

/// Builds a tree of `folders` folders with `per` files each, checkpoints it, and returns a
/// fresh state reading it from the store (cold cache).
fn big(folders: u32, per: u32, params: Params) -> (T, TreeState<Store>, Store) {
    let mut t = T::with_params(params);
    for f in 0..folders {
        t.create(nid(f), ROOT, &format!("folder{f:03}"), kind::FOLDER);
        for i in 0..per {
            t.create(
                nid(10_000 + f * per + i),
                nid(f),
                &format!("file{i:04}"),
                kind::FILE,
            );
        }
    }
    let cp = t.checkpoint(1);
    let s = from_root(&t, &cp.root, params);
    let store = t.store.clone();
    (t, s, store)
}

fn from_root(t: &T, root: &Root, params: Params) -> TreeState<Store> {
    let via = root.page.as_ref().unwrap().id;
    let r = Reader::new(
        t.store.clone(),
        tkeys(),
        params,
        root.clone(),
        via,
        PageCache::new(1 << 20),
    );
    TreeState::from_checkpoint(r, t.seq)
}

/// spec 7.1 partial sync: a record lookup reads at most `height` pages; listing a folder
/// reads O(height + pages of that folder), not the whole tree.
#[test]
fn partial_sync_spec_7_1() {
    let (_t, s, store) = big(40, 50, SMALL);
    let height = u64::from(s.reader().root().level) + 1;
    assert!(height >= 3, "multi-level tree");
    let total = store.inner().len() as u64;
    store.reset();
    let r = block(s.record(nid(10_000 + 7 * 50 + 3))).unwrap().unwrap();
    assert_eq!(r.name.as_deref(), Some("file0003"));
    assert!(store.stats().pages <= height, "{:?}", store.stats());
    store.reset();
    s.reader().clear_cache();
    let kids = block(s.children(nid(7), None, usize::MAX)).unwrap();
    assert_eq!(kids.len(), 50);
    assert!(
        store.stats().pages < total / 4,
        "{:?} of {total}",
        store.stats()
    );
    // Path resolution: depth x height pages at most (cold).
    store.reset();
    s.reader().clear_cache();
    let got = block(s.resolve(&["folder007", "file0049"])).unwrap();
    assert_eq!(got, Some(nid(10_000 + 7 * 50 + 49)));
    assert!(store.stats().pages <= 4 * height, "{:?}", store.stats());
}

/// A probe should fetch a path, not whole batches of adjacent subtrees.
#[test]
fn cold_probes_only_fetch_their_paths() {
    use crate::journal::{Header, Stream};
    use fsync_proto::ids::{AccountId, DeviceId};
    let (mut t, mut s, store) = big(1, 800, SMALL);
    for with_journal in [false, true] {
        if with_journal {
            let head = Header {
                stream: Stream::sealed(&[7; 32]),
                account: AccountId([0; 32]),
                device: DeviceId([0; 16]),
                id: [2; 16],
                parts: 1,
                through: 0,
                object: false,
                guard: None,
            };
            for _ in 0..100 {
                assert_eq!(t.op(Input::Meta(head.op(0, &[3; 32]))), Outcome::Applied);
            }
            let cp = t.checkpoint(2);
            s = from_root(&t, &cp.root, SMALL);
        }
        let height = u64::from(s.reader().root().level) + 1;
        assert!(height >= 3);
        store.reset();
        block(s.apply(
            OpPos {
                seq: t.seq + 1,
                idx: 0,
            },
            Input::NoTreeEffect,
        ))
        .unwrap();
        assert!(store.stats().pages <= 2 * height, "{:?}", store.stats());

        s.reader().clear_cache();
        store.reset();
        assert_eq!(block(s.children(nid(0), None, 1)).unwrap().len(), 1);
        assert!(store.stats().pages <= height, "{:?}", store.stats());
    }
}

/// One sealed entry of `parts` rows of about 15 KB, each on its own leaf page.
fn entry(t: &mut T, stream: &crate::journal::Stream, tag: u8, parts: u32) {
    use fsync_proto::ids::{AccountId, DeviceId};
    let head = crate::journal::Header {
        stream: stream.clone(),
        account: AccountId([0; 32]),
        device: DeviceId([0; 16]),
        id: [tag; 16],
        parts,
        through: 0,
        object: false,
        guard: None,
    };
    let rows = (0..parts)
        .map(|i| Input::Meta(head.op(i, &vec![tag ^ i as u8; crate::journal::PART_BYTES])))
        .collect();
    assert!(t.batch(rows).iter().all(|o| *o == Outcome::Applied));
}

/// An entry of many large rows is read in sibling batches, not one page per request.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn cold_multipart_streams_read_ahead() {
    let stream = crate::journal::Stream::sealed(&[7; 32]);
    let mut t = T::new();
    for tag in 0..8 {
        entry(&mut t, &stream, tag, 64);
    }
    for tag in 8..12 {
        entry(&mut t, &stream, tag, 1);
    }
    let want = block(t.s.stream_page(&stream, 0, usize::MAX)).unwrap();
    assert_eq!(want.len(), 12);
    let cp = t.checkpoint(1);
    let s = from_root(&t, &cp.root, PARAMS_V1);
    // Leave only the stream rows to be measured.
    block(s.check_base()).unwrap();
    for (after, limit, calls, pages) in [
        (0, 1, 10, 72),
        (0, 8, 64, 540),
        (0, 128, 40, 545),
        (8, 1, 4, 4),
    ] {
        s.reader().clear_cache();
        t.store.reset();
        let got = block(s.stream_page(&stream, after, limit)).unwrap();
        let at = after as usize;
        assert_eq!(got, want[at..want.len().min(at.saturating_add(limit))]);
        let stats = t.store.stats();
        assert!(stats.calls <= calls && stats.pages <= pages, "{stats:?}");
    }
}

/// Rows deleted since the checkpoint use up the caller's limit. Read-ahead has to
/// recover with the length of the scan instead of requesting one page at a time.
#[test]
fn cold_scans_skip_deleted_rows_in_batches() {
    let (_t, mut s, store) = big(2, 20_000, PARAMS_V1);
    for i in 0..20_000 {
        s.commit(BTreeMap::from([(
            keys::listing_key(nid(0), &format!("file{i:04}"), nid(10_000 + i)),
            None,
        )]));
    }
    block(s.check_base()).unwrap();
    for limit in [1, 100, 1000, usize::MAX] {
        s.reader().clear_cache();
        store.reset();
        assert!(block(s.children(nid(0), None, limit)).unwrap().is_empty());
        let stats = store.stats();
        assert!(stats.calls <= 24, "{limit}: {stats:?}");
        // The next folder is untouched, and a small page of it stays cheap.
        store.reset();
        assert_eq!(block(s.children(nid(1), None, 1)).unwrap().len(), 1);
        assert!(store.stats().pages <= 4, "{:?}", store.stats());
    }
}

/// Node IDs are random, so the records of one folder are spread over the whole node map.
/// Reading them together shares requests and returns what single lookups return,
/// including changes since the checkpoint.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn records_by_id_batches_cold_lookups() {
    let mut t = T::new();
    let random = |n: u32| {
        let h = u128::from(n + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835);
        NodeId((h ^ (h >> 64)).to_be_bytes())
    };
    for f in 0..40 {
        t.create(nid(f), ROOT, &format!("folder{f:03}"), kind::FOLDER);
        for i in 0..500 {
            let name = format!("file{i:04}");
            t.create(random(f * 500 + i), nid(f), &name, kind::FILE);
        }
    }
    let cp = t.checkpoint(1);
    let mut s = from_root(&t, &cp.root, PARAMS_V1);
    for (i, op) in [
        TreeOp::Delete { node: random(3) },
        TreeOp::Create {
            node: id(9),
            parent: nid(0),
            name: "new".into(),
            kind: kind::FILE,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let pos = OpPos {
            seq: t.seq + 1 + i as u64,
            idx: 0,
        };
        block(s.apply(pos, Input::Tree(op))).unwrap();
    }
    let rows = block(s.children(nid(0), None, usize::MAX)).unwrap();
    assert_eq!(rows.len(), 500);
    let mut ids: Vec<_> = rows.into_iter().map(|(_, id)| id).collect();
    // Trashed, absent and repeated nodes.
    ids.extend([random(3), id(0xee), ids[0]]);

    s.reader().clear_cache();
    t.store.reset();
    let single: Vec<_> = ids.iter().map(|id| block(s.record(*id)).unwrap()).collect();
    let before = t.store.stats();
    s.reader().clear_cache();
    t.store.reset();
    assert_eq!(block(s.records_by_id(&ids)).unwrap(), single);
    let after = t.store.stats();
    assert!(after.pages <= before.pages);
    assert!(after.calls * 5 < before.calls, "{before:?} {after:?}");
    assert!(single[500].as_ref().unwrap().deleted && single[501].is_none());

    // Changes in the overlay need no page at all.
    s.reader().clear_cache();
    t.store.reset();
    assert!(block(s.records_by_id(&[id(9)])).unwrap()[0].is_some());
    assert!(block(s.records_by_id(&[])).unwrap().is_empty());
    assert_eq!(t.store.stats().calls, 0);
}

/// PT-7.9: children pagination with `after`, merged over base and overlay.
#[test]
fn children_pagination_and_overlay_merge() {
    let (_t, mut s, _store) = big(3, 30, SMALL);
    let mut seq = 10_000;
    let mut ap = |s: &mut TreeState<Store>, x: Input| {
        seq += 1;
        block(s.apply(OpPos { seq, idx: 0 }, x)).unwrap()
    };
    // Overlay changes in folder 1: delete one, rename one, add two, move one in.
    ap(
        &mut s,
        Input::Tree(TreeOp::Delete {
            node: nid(10_000 + 30 + 5),
        }),
    );
    ap(
        &mut s,
        Input::Tree(TreeOp::Rename {
            node: nid(10_000 + 30 + 6),
            name: "zzz".into(),
        }),
    );
    for (i, n) in [(1u32, "aaa"), (2, "file0010")] {
        ap(
            &mut s,
            Input::Tree(TreeOp::Create {
                node: nid(50_000 + i),
                parent: nid(1),
                name: n.into(),
                kind: 1,
            }),
        );
    }
    ap(
        &mut s,
        Input::Tree(TreeOp::Move {
            node: nid(10_000),
            parent: nid(1),
            name: None,
        }),
    );
    let all = block(s.children(nid(1), None, usize::MAX)).unwrap();
    assert_eq!(all.len(), 30 - 1 + 2 + 1);
    let mut sorted = all.clone();
    sorted.sort_by(|a, b| (a.0.as_bytes(), a.1).cmp(&(b.0.as_bytes(), b.1)));
    assert_eq!(all, sorted, "name bytes then node_id");
    assert_eq!(all[0].0, "aaa");
    assert_eq!(all.last().unwrap().0, "zzz");
    assert!(!all.iter().any(|(_, i)| *i == nid(10_000 + 35)));
    // Two same-named entries ("file0010"), ordered by node_id.
    let dup: Vec<_> = all.iter().filter(|(n, _)| n == "file0010").collect();
    assert_eq!(dup.len(), 2);
    assert!(dup[0].1 < dup[1].1);
    // Pages of 7 with `after`.
    let mut got = Vec::new();
    let mut after: Option<(String, NodeId)> = None;
    loop {
        let page =
            block(s.children(nid(1), after.as_ref().map(|(n, i)| (n.as_str(), *i)), 7)).unwrap();
        if page.is_empty() {
            break;
        }
        after = page.last().cloned();
        got.extend(page);
    }
    assert_eq!(got, all);
    assert_eq!(
        block(s.count_children(nid(1))).unwrap(),
        all.len() as u64,
        "count = base count adjusted by overlay"
    );
    assert_eq!(block(s.count_children(nid(0))).unwrap(), 29);
    assert_eq!(block(s.count_children(nid(2))).unwrap(), 30);
    assert_eq!(block(s.count_children(ROOT)).unwrap(), 3);
    assert_eq!(block(s.children(nid(1), None, 0)).unwrap(), vec![]);
}

/// PT-7.9 `ancestors` and `path`.
#[test]
fn ancestors_and_path() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    t.create(id(2), id(1), "b", 0);
    t.create(id(3), id(2), "c", 1);
    assert_eq!(
        block(t.s.ancestors(id(3))).unwrap(),
        Some(vec![id(2), id(1), ROOT])
    );
    assert_eq!(block(t.s.ancestors(ROOT)).unwrap(), Some(vec![]));
    assert_eq!(block(t.s.ancestors(id(9))).unwrap(), None);
    assert_eq!(
        block(t.s.path(id(3))).unwrap(),
        Some(vec!["a".into(), "b".into(), "c".into()])
    );
    assert_eq!(block(t.s.path(id(9))).unwrap(), None);
    t.op(Input::Tree(TreeOp::Delete { node: id(3) }));
    assert_eq!(block(t.s.path(id(3))).unwrap(), None, "deleted itself");
    assert_eq!(block(t.s.resolve(&[])).unwrap(), Some(ROOT));
    assert_eq!(block(t.s.resolve(&["a", ".."])).unwrap(), None);
}

/// PT-3.9 / PT-7.1: a tampered page is an integrity error, never "absent".
#[test]
fn tampered_page_is_integrity_error() {
    let (_t, s, store) = big(10, 20, SMALL);
    for pid in store.inner().ids() {
        let mut c = store.inner().get(&pid).unwrap();
        let n = c.len();
        c[n / 2] ^= 1;
        store.inner().insert(pid, c);
    }
    s.reader().clear_cache();
    let e = block(s.record(nid(3))).unwrap_err();
    assert!(matches!(
        e,
        TreeError::Prolly(fsync_prolly::ProllyError::Integrity(..))
    ));
}

/// PT-5.1 / PT-5.3: content the reducer never writes is an integrity error when read: a
/// reserved key prefix, a listing entry with a value, a malformed record, a record whose
/// parent is missing on an ancestor walk.
#[test]
fn hostile_tree_contents() {
    let keys = tkeys();
    let sc = SpaceChunking::new(&dk(1));
    let build_state = |entries: Vec<(Vec<u8>, Vec<u8>)>| {
        let store = new_store();
        let mut b = fsync_prolly::Builder::new(&keys, PARAMS_V1, Some(&*sc), &LeafSnapshotEdges);
        let mut out = Vec::new();
        let mut es = entries;
        es.sort();
        for (k, v) in &es {
            b.push(k, v, &mut out).unwrap();
        }
        let root = b.finish(&mut out).unwrap();
        store.inner().insert_sealed(&out);
        let cr = CheckpointRoot::from_root(1, &root).unwrap();
        TreeState::from_checkpoint(
            cr.reader(store, tkeys(), ManifestId([0; 32]), PageCache::new(1 << 20)),
            1,
        )
    };
    let root = (keys::node_key(ROOT).to_vec(), NodeRecord::root().encode());
    // Listing entry with a value.
    let s = build_state(vec![
        root.clone(),
        (keys::listing_key(ROOT, "a", id(1)), vec![1]),
    ]);
    assert!(matches!(
        block(s.children(ROOT, None, 10)),
        Err(TreeError::Integrity(_))
    ));
    // Malformed record.
    let s = build_state(vec![
        root.clone(),
        (keys::node_key(id(1)).to_vec(), vec![0xa0]),
    ]);
    assert!(matches!(
        block(s.record(id(1))),
        Err(TreeError::Integrity(_))
    ));
    // Record whose parent is missing: a move into it hits the ancestor walk.
    let orphan = NodeRecord {
        parent: Some(id(7)),
        name: Some("o".into()),
        ..Default::default()
    };
    let mut s = build_state(vec![
        root.clone(),
        (keys::node_key(id(1)).to_vec(), orphan.encode()),
        (
            keys::node_key(id(2)).to_vec(),
            NodeRecord {
                parent: Some(ROOT),
                name: Some("x".into()),
                ..Default::default()
            }
            .encode(),
        ),
    ]);
    assert!(matches!(
        block(s.apply(
            OpPos { seq: 2, idx: 0 },
            Input::Tree(TreeOp::Move {
                node: id(2),
                parent: id(1),
                name: None
            })
        )),
        Err(TreeError::Integrity(_))
    ));
    assert!(matches!(block(s.path(id(1))), Err(TreeError::Integrity(_))));
    // A parent cycle (only possible in a hostile tree): reads detect it, a move hits the
    // walk limit or the cycle check deterministically.
    let a = NodeRecord {
        parent: Some(id(2)),
        name: Some("a".into()),
        ..Default::default()
    };
    let b = NodeRecord {
        parent: Some(id(1)),
        name: Some("b".into()),
        ..Default::default()
    };
    let mut s = build_state(vec![
        root.clone(),
        (keys::node_key(id(1)).to_vec(), a.encode()),
        (keys::node_key(id(2)).to_vec(), b.encode()),
        (
            keys::node_key(id(3)).to_vec(),
            NodeRecord {
                parent: Some(ROOT),
                name: Some("c".into()),
                ..Default::default()
            }
            .encode(),
        ),
    ]);
    assert!(matches!(
        block(s.ancestors(id(1))),
        Err(TreeError::Integrity(_))
    ));
    let out = block(s.apply(
        OpPos { seq: 2, idx: 0 },
        Input::Tree(TreeOp::Move {
            node: id(3),
            parent: id(1),
            name: None,
        }),
    ))
    .unwrap();
    assert_eq!(out, Outcome::NoEffect(NoEffect::WalkLimit));
    // PT-5.1 reserved prefixes (0x00, 0x03..=0xFF) and a tree without ROOT: every path that
    // folds into or hashes the tree (apply, state_hash, checkpoints) is an integrity error,
    // even though no op reads those keys.
    for bad in [
        vec![root.clone(), (vec![0x03, 0xde, 0xad], b"junk".to_vec())],
        vec![root.clone(), (vec![0xff], vec![])],
        vec![(vec![0x00, 1], vec![]), root.clone()],
        vec![(keys::node_key(id(1)).to_vec(), orphan.encode())],
    ] {
        let mut s = build_state(bad);
        assert!(matches!(
            block(s.state_hash()),
            Err(TreeError::Integrity(_))
        ));
        let r = block(s.apply(
            OpPos { seq: 2, idx: 0 },
            Input::Tree(TreeOp::Create {
                node: id(9),
                parent: ROOT,
                name: "a".into(),
                kind: 0,
            }),
        ));
        assert!(matches!(r, Err(TreeError::Integrity(_))), "{r:?}");
        assert_eq!(s.last_applied(), None, "nothing applied");
        let mut cc = ChunkingCache::new();
        let st = new_store();
        assert!(matches!(
            block(s.materialize_to(&mut cc, &dk(1), &st)),
            Err(TreeError::Integrity(_))
        ));
        // Scans that cross a reserved key also fail.
        let all = block(s.scan(
            core::ops::Bound::Unbounded,
            core::ops::Bound::Unbounded,
            usize::MAX,
        ))
        .unwrap();
        assert!(
            all.iter().any(|(k, _)| keys::parse(k).is_err())
                || all.first().map(|e| e.0.as_slice()) != Some(&keys::node_key(ROOT)[..])
        );
    }
    let _ = Key::Node(ROOT);
}

/// Spec 7.1 and 9.2: a paged local view sees trash as well as new and renamed nodes,
/// even when the two maps straddle a shared leaf.
#[test]
fn records_page_merges_overlay_and_base() {
    let (_, mut s, _) = big(3, 30, SMALL);
    for (i, op) in [
        TreeOp::Delete { node: nid(10_001) },
        TreeOp::Rename {
            node: nid(10_004),
            name: "new".into(),
        },
        TreeOp::Create {
            node: nid(50_000),
            parent: ROOT,
            name: "last".into(),
            kind: kind::FILE,
        },
    ]
    .into_iter()
    .enumerate()
    {
        block(s.apply(
            OpPos {
                seq: 10_000 + i as u64,
                idx: 0,
            },
            Input::Tree(op),
        ))
        .unwrap();
    }
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let next = block(s.records(cursor, 7)).unwrap();
        if next.is_empty() {
            break;
        }
        assert!(next.len() <= 7);
        cursor = next.last().map(|(id, _)| *id);
        rows.extend(next);
    }
    assert_eq!(rows.len(), 95);
    assert_eq!(rows[0].0, ROOT);
    assert!(rows.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(rows, block(s.records(None, usize::MAX)).unwrap());
    assert!(block(s.records(None, 0)).unwrap().is_empty());
    for (id, record) in rows {
        assert_eq!(block(s.record(id)).unwrap(), Some(record));
    }
}
