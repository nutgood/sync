//! Reducer rules (PT-7), one test per rule, citing the sections.

use super::*;
use crate::NoEffect as N;
use crate::Outcome::{Applied, NoEffect as NE};

/// spec 7.1 / PT-5.4: the initial state is ROOT only, kind folder, unlisted.
#[test]
fn initial_state_pt_5_4() {
    let t = T::new();
    assert_eq!(t.rec(ROOT), Some(NodeRecord::root()));
    assert!(t.kids(ROOT).is_empty());
    assert_eq!(block(t.s.count_children(ROOT)).unwrap(), 0);
    assert_eq!(block(t.s.path(ROOT)).unwrap(), Some(vec![]));
}

/// PT-7.2: create puts `{0: parent, 1: name, 2: kind}` and its listing entry.
#[test]
fn create_pt_7_2() {
    let mut t = T::new();
    assert_eq!(t.create(id(1), ROOT, "docs", kind::FOLDER), Applied);
    assert_eq!(t.create(id(2), id(1), "a.txt", kind::FILE), Applied);
    assert_eq!(
        t.create(id(3), id(1), "opaque", 77),
        Applied,
        "other kinds opaque"
    );
    let r = t.rec(id(2)).unwrap();
    assert_eq!(r.parent, Some(id(1)));
    assert_eq!(r.name.as_deref(), Some("a.txt"));
    assert_eq!(r.kind, kind::FILE);
    assert_eq!(
        r.encode()[..3],
        [0xa3, 0x00, 0x50],
        "integer-keyed record, member 0 first"
    );
    assert_eq!(t.kids(ROOT), vec![("docs".into(), id(1))]);
    assert_eq!(
        t.kids(id(1)),
        vec![("a.txt".into(), id(2)), ("opaque".into(), id(3))]
    );
    assert_eq!(block(t.s.resolve(&["docs", "a.txt"])).unwrap(), Some(id(2)));
}

/// PT-7.2 no-effect conditions, in order: NodeExists, UnknownParent, InvalidName,
/// InvalidKind. PT-5.4: ROOT cannot be created.
#[test]
fn create_no_effect_pt_7_2() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    let h = t.hash();
    assert_eq!(t.create(id(1), ROOT, "b", 0), NE(N::NodeExists));
    assert_eq!(t.create(ROOT, ROOT, "b", 0), NE(N::NodeExists));
    assert_eq!(t.create(id(2), id(9), "b", 0), NE(N::UnknownParent));
    assert_eq!(t.create(id(2), id(2), "b", 0), NE(N::UnknownParent));
    for bad in ["", ".", "..", "a/b", "nul\0", &"n".repeat(1025)] {
        assert_eq!(t.create(id(2), ROOT, bad, 0), NE(N::InvalidName), "{bad:?}");
    }
    assert_eq!(t.create(id(2), ROOT, "m", kind::MOUNT), NE(N::InvalidKind));
    assert_eq!(t.hash(), h, "no-effect ops leave the state unchanged");
    assert!(t.rec(id(2)).is_none());
    // A node that exists in any state blocks create.
    t.op(Input::Tree(TreeOp::Delete { node: id(1) }));
    assert_eq!(t.create(id(1), ROOT, "a", 0), NE(N::NodeExists));
}

/// PT-7.2: creating under a deleted parent is allowed; the node is unreachable by path
/// until the parent is restored.
#[test]
fn create_under_deleted_parent() {
    let mut t = T::new();
    t.create(id(1), ROOT, "d", 0);
    t.op(Input::Tree(TreeOp::Delete { node: id(1) }));
    assert_eq!(t.create(id(2), id(1), "x", 1), Applied);
    assert_eq!(t.kids(id(1)), vec![("x".into(), id(2))]);
    assert_eq!(block(t.s.resolve(&["d", "x"])).unwrap(), None);
    assert_eq!(block(t.s.path(id(2))).unwrap(), None);
    t.op(Input::Tree(TreeOp::Restore { node: id(1) }));
    assert_eq!(block(t.s.resolve(&["d", "x"])).unwrap(), Some(id(2)));
    assert_eq!(
        block(t.s.path(id(2))).unwrap(),
        Some(vec!["d".to_string(), "x".to_string()])
    );
}

/// spec 7.1: two nodes may share a name in one folder; ordered by node_id.
#[test]
fn duplicate_names_spec_7_1() {
    let mut t = T::new();
    assert_eq!(t.create(id(9), ROOT, "same", 1), Applied);
    assert_eq!(t.create(id(3), ROOT, "same", 1), Applied);
    assert_eq!(t.create(id(5), ROOT, "samf", 1), Applied);
    assert_eq!(
        t.kids(ROOT),
        vec![
            ("same".into(), id(3)),
            ("same".into(), id(9)),
            ("samf".into(), id(5))
        ]
    );
    assert_eq!(block(t.s.resolve(&["same"])).unwrap(), Some(id(3)));
    t.op(Input::Tree(TreeOp::Delete { node: id(3) }));
    assert_eq!(block(t.s.resolve(&["same"])).unwrap(), Some(id(9)));
}

/// PT-7.3: move updates parent and listing, optionally renames.
#[test]
fn move_pt_7_3() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    t.create(id(2), ROOT, "b", 0);
    t.create(id(3), id(1), "f", 1);
    assert_eq!(t.mv(id(3), id(2), None), Applied);
    assert!(t.kids(id(1)).is_empty());
    assert_eq!(t.kids(id(2)), vec![("f".into(), id(3))]);
    assert_eq!(t.mv(id(3), id(1), Some("g")), Applied);
    assert_eq!(t.kids(id(1)), vec![("g".into(), id(3))]);
    assert_eq!(t.rec(id(3)).unwrap().name.as_deref(), Some("g"));
    // Moving to the same place is allowed (and changes nothing in the listing).
    assert_eq!(t.mv(id(3), id(1), None), Applied);
}

/// spec 7.1 cycle rule, PT-7.3: a move making a node its own ancestor has no effect;
/// IsRoot, UnknownNode, UnknownParent, InvalidName.
#[test]
fn move_cycle_spec_7_1() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    t.create(id(2), id(1), "b", 0);
    t.create(id(3), id(2), "c", 0);
    let h = t.hash();
    assert_eq!(t.mv(id(1), id(1), None), NE(N::Cycle));
    assert_eq!(t.mv(id(1), id(3), None), NE(N::Cycle));
    assert_eq!(t.mv(id(2), id(3), None), NE(N::Cycle));
    assert_eq!(t.mv(ROOT, id(1), None), NE(N::IsRoot));
    assert_eq!(t.mv(id(9), id(1), None), NE(N::UnknownNode));
    assert_eq!(t.mv(id(1), id(9), None), NE(N::UnknownParent));
    assert_eq!(t.mv(id(3), ROOT, Some("x/y")), NE(N::InvalidName));
    assert_eq!(t.hash(), h);
    // The walk follows parents through deleted nodes.
    t.op(Input::Tree(TreeOp::Delete { node: id(2) }));
    assert_eq!(t.mv(id(1), id(3), None), NE(N::Cycle));
    assert_eq!(t.mv(id(3), ROOT, None), Applied);
    assert_eq!(t.mv(id(1), id(3), None), Applied);
}

/// PT-7.3: the ancestor walk is bounded by MAX_WALK (4096) steps.
#[test]
fn move_walk_limit_pt_7_3() {
    let mut t = T::new();
    let depth = MAX_WALK + 2;
    let mut parent = ROOT;
    for i in 0..depth {
        let n = nid(i);
        assert_eq!(t.create(n, parent, "d", 0), Applied);
        parent = n;
    }
    t.create(id(1), ROOT, "x", 0);
    // From nid(MAX_WALK - 1): MAX_WALK steps reach ROOT, so the walk is allowed.
    assert_eq!(t.mv(id(1), nid(MAX_WALK - 1), None), Applied);
    t.mv(id(1), ROOT, None);
    // One deeper: MAX_WALK + 1 steps.
    assert_eq!(t.mv(id(1), nid(MAX_WALK), None), NE(N::WalkLimit));
    // A cycle found before the limit is still a cycle.
    assert_eq!(
        t.mv(nid(MAX_WALK - 10), nid(MAX_WALK + 1), None),
        NE(N::Cycle)
    );
    // Paths of honest deep trees still resolve (no limit on reads).
    assert_eq!(
        block(t.s.path(nid(depth - 1))).unwrap().unwrap().len(),
        depth as usize
    );
}

/// PT-7.4: rename, delete, restore and their no-effect reasons; ROOT is protected.
#[test]
fn rename_delete_restore_pt_7_4() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    let rename = |n, s: &str| {
        Input::Tree(TreeOp::Rename {
            node: n,
            name: s.into(),
        })
    };
    assert_eq!(t.op(rename(id(1), "b")), Applied);
    assert_eq!(t.kids(ROOT), vec![("b".into(), id(1))]);
    assert_eq!(t.op(rename(ROOT, "r")), NE(N::IsRoot));
    assert_eq!(t.op(rename(id(9), "r")), NE(N::UnknownNode));
    assert_eq!(t.op(rename(id(1), "..")), NE(N::InvalidName));
    let del = |n| Input::Tree(TreeOp::Delete { node: n });
    let res = |n| Input::Tree(TreeOp::Restore { node: n });
    assert_eq!(t.op(del(ROOT)), NE(N::IsRoot));
    assert_eq!(t.op(del(id(9))), NE(N::UnknownNode));
    assert_eq!(t.op(res(id(1))), NE(N::NotDeleted));
    assert_eq!(t.op(res(ROOT)), NE(N::IsRoot));
    assert_eq!(t.op(res(id(9))), NE(N::UnknownNode));
    assert_eq!(t.op(del(id(1))), Applied);
    assert!(t.rec(id(1)).unwrap().deleted);
    assert!(
        t.kids(ROOT).is_empty(),
        "deleted nodes are unlisted (PT-5.1)"
    );
    assert_eq!(t.op(del(id(1))), NE(N::AlreadyDeleted));
    assert_eq!(t.op(res(id(1))), Applied);
    assert_eq!(t.kids(ROOT), vec![("b".into(), id(1))]);
}

/// spec 7.1: an op on a deleted node applies and the node stays deleted; it is re-listed
/// under its current parent and name on restore (PT-7.4).
#[test]
fn ops_on_deleted_node_spec_7_1() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    t.create(id(2), ROOT, "dir", 0);
    t.create(id(3), id(1), "child", 1);
    t.op(Input::Tree(TreeOp::Delete { node: id(1) }));
    assert_eq!(t.mv(id(1), id(2), Some("moved")), Applied);
    assert_eq!(
        t.op(Input::Tree(TreeOp::Rename {
            node: id(1),
            name: "renamed".into()
        })),
        Applied
    );
    assert_eq!(t.op(meta(id(1), &[("k", Some(b"v"))])), Applied);
    assert_eq!(t.op(version(id(1), 1, &[])), Applied);
    let r = t.rec(id(1)).unwrap();
    assert!(r.deleted, "stays deleted");
    assert_eq!(r.parent, Some(id(2)));
    assert!(t.kids(id(2)).is_empty());
    // Descendants are untouched and stay listed under it (PT-5.1, PT-7.4).
    assert_eq!(t.kids(id(1)), vec![("child".into(), id(3))]);
    assert!(!t.rec(id(3)).unwrap().deleted);
    assert_eq!(block(t.s.path(id(3))).unwrap(), None);
    t.op(Input::Tree(TreeOp::Restore { node: id(1) }));
    assert_eq!(t.kids(id(2)), vec![("renamed".into(), id(1))]);
    assert_eq!(
        block(t.s.path(id(3))).unwrap(),
        Some(vec!["dir".into(), "renamed".into(), "child".into()])
    );
}

/// spec 7.1 / PT-7.5: last write in log order wins per field; null removes; ROOT applies.
#[test]
fn meta_lww_pt_7_5() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    assert_eq!(
        t.op(meta(
            id(1),
            &[("color", Some(b"red")), ("size", Some(b"1"))]
        )),
        Applied
    );
    assert_eq!(t.op(meta(id(1), &[("color", Some(b"blue"))])), Applied);
    let r = t.rec(id(1)).unwrap();
    assert_eq!(r.meta["color"], b"blue");
    assert_eq!(r.meta["size"], b"1");
    assert_eq!(
        t.op(meta(id(1), &[("size", None), ("absent", None)])),
        Applied
    );
    let r = t.rec(id(1)).unwrap();
    assert_eq!(r.meta.len(), 1);
    // Same batch: later op index wins.
    let out = t.batch(vec![
        meta(id(1), &[("color", Some(b"x"))]),
        meta(id(1), &[("color", Some(b"y"))]),
    ]);
    assert_eq!(out, vec![Applied, Applied]);
    assert_eq!(t.rec(id(1)).unwrap().meta["color"], b"y");
    assert_eq!(
        t.op(meta(ROOT, &[("fsync.space.name", Some(&[0x61, b'S']))])),
        Applied
    );
    assert_eq!(t.rec(ROOT).unwrap().meta["fsync.space.name"], [0x61, b'S']);
    assert_eq!(t.op(meta(id(9), &[("a", None)])), NE(N::UnknownNode));
    // Field limits (PT-6.2) on a directly built input: Malformed.
    assert_eq!(t.op(meta(id(1), &[])), NE(N::Malformed));
    assert_eq!(t.op(meta(id(1), &[("", None)])), NE(N::Malformed));
    let big = vec![0u8; MAX_META_VALUE + 1];
    assert_eq!(t.op(meta(id(1), &[("a", Some(&big))])), NE(N::Malformed));
    // Removing every field drops member 6.
    t.op(meta(id(1), &[("color", None)]));
    assert!(t.rec(id(1)).unwrap().meta.is_empty());
}

/// PT-5.3 / PT-12 #10: an op whose record would exceed 65,536 bytes has no effect.
#[test]
fn record_limit_pt_5_3() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    let v = vec![7u8; MAX_META_VALUE];
    for f in ["f1", "f2", "f3"] {
        assert_eq!(t.op(meta(id(1), &[(f, Some(&v))])), Applied);
    }
    let len = t.rec(id(1)).unwrap().encode().len();
    assert!(len < MAX_RECORD);
    let h = t.hash();
    assert_eq!(
        t.op(meta(id(1), &[("f4", Some(&v))])),
        NE(N::RecordTooLarge)
    );
    assert_eq!(t.hash(), h);
    assert_eq!(t.rec(id(1)).unwrap().encode().len(), len);
    // Exactly at the limit is fine: fill up to 65,536 bytes.
    let room = MAX_RECORD - len;
    // Adding a field "f4" costs 3 (key) + head + value bytes.
    let vlen = room - 3 - 3;
    let fits = vec![1u8; vlen];
    assert_eq!(t.op(meta(id(1), &[("f4", Some(&fits))])), Applied);
    assert_eq!(t.rec(id(1)).unwrap().encode().len(), MAX_RECORD);
    // Now even a rename to a longer name is refused.
    assert_eq!(
        t.op(Input::Tree(TreeOp::Rename {
            node: id(1),
            name: "ab".into()
        })),
        NE(N::RecordTooLarge)
    );
}

/// spec 8.2 / PT-5.5: heads, parents not heads ignored, duplicate version, winner by
/// (seq, idx), conflict and merge.
#[test]
fn version_heads_pt_5_5() {
    let mut t = T::new();
    t.create(id(1), ROOT, "f", 1);
    assert_eq!(t.op(version(id(1), 1, &[])), Applied);
    assert_eq!(t.op(version(id(1), 2, &[1])), Applied);
    let r = t.rec(id(1)).unwrap();
    assert_eq!(r.heads.len(), 1);
    assert_eq!(r.heads[0].version_id, [2; 32]);
    assert_eq!(r.heads[0].manifest_id, Some([2; 32]));
    assert_eq!(r.heads[0].fk.as_ref().unwrap().len(), 73);
    assert_eq!(r.heads[0].size, Some(20));
    // Concurrent: both name 2 as parent.
    let out = t.batch(vec![version(id(1), 0x30, &[2]), version(id(1), 0x20, &[2])]);
    assert_eq!(out, vec![Applied, Applied]);
    let r = t.rec(id(1)).unwrap();
    assert!(r.in_conflict());
    let vids: Vec<_> = r.heads.iter().map(|h| h.version_id[0]).collect();
    assert_eq!(vids, vec![0x20, 0x30], "sorted by version_id");
    // Same seq: the later op in the batch wins (PT-12 #2).
    assert_eq!(r.winner().unwrap().version_id, [0x20; 32]);
    // Parent that is not a head is ignored.
    assert_eq!(t.op(version(id(1), 0x40, &[1, 0x99])), Applied);
    assert_eq!(t.rec(id(1)).unwrap().heads.len(), 3);
    assert_eq!(
        t.rec(id(1)).unwrap().winner().unwrap().version_id,
        [0x40; 32]
    );
    // Merge resolves all.
    assert_eq!(t.op(version(id(1), 0x50, &[0x20, 0x30, 0x40])), Applied);
    assert!(!t.rec(id(1)).unwrap().in_conflict());
    // Duplicate head: no effect.
    let h = t.hash();
    assert_eq!(t.op(version(id(1), 0x50, &[])), NE(N::DuplicateVersion));
    assert_eq!(t.op(version(id(9), 0x60, &[])), NE(N::UnknownNode));
    assert_eq!(t.hash(), h);
    // A superseded (non-head) version id can reappear as a head: only heads are known.
    assert_eq!(t.op(version(id(1), 1, &[0x50])), Applied);
}

/// PT-7.4 / PT-12 #1: tombstones change heads only, not the deleted flag; PT-5.4: ROOT
/// cannot be tombstoned or moved out, but version ops on ROOT apply.
#[test]
fn tombstone_and_root_pt_7_6() {
    let mut t = T::new();
    t.create(id(1), ROOT, "f", 1);
    t.op(version(id(1), 1, &[]));
    assert_eq!(t.op(tombstone(id(1), 2, &[1])), Applied);
    let r = t.rec(id(1)).unwrap();
    assert!(!r.deleted);
    assert_eq!(r.heads.len(), 1);
    assert_eq!(r.heads[0].kind, HeadKind::Tombstone);
    assert_eq!(t.kids(ROOT).len(), 1, "still listed");
    // Restore: a version whose parent is the tombstone.
    assert_eq!(t.op(version(id(1), 3, &[2])), Applied);
    assert_eq!(t.rec(id(1)).unwrap().heads[0].kind, HeadKind::Version);
    assert_eq!(t.op(tombstone(ROOT, 4, &[])), NE(N::IsRoot));
    assert_eq!(t.op(moved(ROOT, 4, &[], 9)), NE(N::IsRoot));
    assert_eq!(t.op(version(ROOT, 4, &[])), Applied);
    assert_eq!(t.rec(ROOT).unwrap().heads.len(), 1);
}

/// PT-7.6: `moved` sets member 4 and unlists the node; ops still apply afterwards.
#[test]
fn moved_pt_7_6() {
    let mut t = T::new();
    t.create(id(1), ROOT, "f", 1);
    t.create(id(2), id(1), "c", 1);
    t.op(version(id(1), 1, &[]));
    assert_eq!(t.op(moved(id(1), 2, &[1], 7)), Applied);
    let r = t.rec(id(1)).unwrap();
    assert_eq!(r.moved_to, Some(SpaceId([7; 16])));
    assert_eq!(r.heads[0].dest, Some(SpaceId([7; 16])));
    assert!(t.kids(ROOT).is_empty());
    assert_eq!(block(t.s.path(id(2))).unwrap(), None);
    // Restore of a moved-out node does not re-list it.
    t.op(Input::Tree(TreeOp::Delete { node: id(1) }));
    t.op(Input::Tree(TreeOp::Restore { node: id(1) }));
    assert!(t.kids(ROOT).is_empty());
    // moved on a node without versions has empty parents.
    t.create(id(3), ROOT, "g", 0);
    assert_eq!(t.op(moved(id(3), 5, &[], 8)), Applied);
}

/// PT-6.3 / PT-5.3: version inputs inconsistent with their kind are Malformed.
#[test]
fn version_input_shapes() {
    let mut t = T::new();
    t.create(id(1), ROOT, "f", 1);
    let base = match version(id(1), 1, &[]) {
        Input::Version(v) => v,
        _ => unreachable!(),
    };
    type Mutate = Box<dyn Fn(&mut VersionInput)>;
    let cases: Vec<Mutate> = vec![
        Box::new(|v| v.manifest_id = None),
        Box::new(|v| v.edges_hash = None),
        Box::new(|v| v.dest = Some(SpaceId([1; 16]))),
        Box::new(|v| v.fk = Some(vec![0; 72])),
        Box::new(|v| v.fk_epoch = None),
        Box::new(|v| v.kind = HeadKind::Tombstone),
        Box::new(|v| {
            v.kind = HeadKind::Moved;
            v.manifest_id = None;
            v.edges_hash = None;
            v.fk = None;
            v.fk_epoch = None;
            v.size = None;
            v.mtime = None;
            v.media_type = None;
        }),
    ];
    for f in cases {
        let mut v = base.clone();
        f(&mut v);
        assert_eq!(t.op(Input::Version(v)), NE(N::Malformed));
    }
    assert_eq!(t.op(Input::Version(base)), Applied);
}

/// PT-7.6 `rewrap`: NotAHead, StaleRewrap (same/older epoch, head without fk), applied.
#[test]
fn rewrap_pt_7_6() {
    let mut t = T::new();
    t.create(id(1), ROOT, "f", 1);
    t.op(version(id(1), 1, &[]));
    let rw = |v: u8, epoch: u32, fk: u8| {
        Input::Rewrap(RewrapInput {
            node: id(1),
            version_id: [v; 32],
            epoch,
            fk: vec![fk; FK_WRAP_LEN],
        })
    };
    assert_eq!(t.op(rw(9, 1, 5)), NE(N::NotAHead));
    assert_eq!(t.op(rw(1, 0, 5)), NE(N::StaleRewrap));
    assert_eq!(t.op(rw(1, 2, 5)), Applied);
    let h = &t.rec(id(1)).unwrap().heads[0];
    assert_eq!((h.fk_epoch, h.fk.clone()), (Some(2), Some(vec![5; 73])));
    assert_eq!(t.op(rw(1, 2, 6)), NE(N::StaleRewrap));
    assert_eq!(t.op(rw(1, 1, 6)), NE(N::StaleRewrap));
    let mut bad = rw(1, 3, 6);
    if let Input::Rewrap(r) = &mut bad {
        r.fk.pop();
    }
    assert_eq!(t.op(bad), NE(N::Malformed));
    let mut unk = rw(1, 3, 6);
    if let Input::Rewrap(r) = &mut unk {
        r.node = id(9);
    }
    assert_eq!(t.op(unk), NE(N::UnknownNode));
    t.op(tombstone(id(1), 2, &[1]));
    assert_eq!(
        t.op(rw(2, 9, 6)),
        NE(N::StaleRewrap),
        "tombstone head has no fk"
    );
}

/// PT-7.7 / PT-5.6: mount creates a kind-3 node with member 5; create's conditions apply.
#[test]
fn mount_pt_7_7() {
    let mut t = T::new();
    t.create(id(1), ROOT, "shared", 0);
    let mount = |node, parent, name: &str| {
        Input::Mount(MountInput {
            node,
            parent,
            name: name.into(),
            space: SpaceId([5; 16]),
        })
    };
    assert_eq!(t.op(mount(id(2), id(1), "m")), Applied);
    let r = t.rec(id(2)).unwrap();
    assert_eq!((r.kind, r.mount), (kind::MOUNT, Some(SpaceId([5; 16]))));
    assert_eq!(t.kids(id(1)), vec![("m".into(), id(2))]);
    assert_eq!(t.op(mount(id(2), id(1), "n")), NE(N::NodeExists));
    assert_eq!(t.op(mount(id(3), id(9), "n")), NE(N::UnknownParent));
    assert_eq!(t.op(mount(id(3), id(1), "")), NE(N::InvalidName));
    // resolve stops at the mount and returns it.
    assert_eq!(
        block(t.s.resolve(&["shared", "m", "deeper", "x"])).unwrap(),
        Some(id(2))
    );
    assert_eq!(block(t.s.resolve(&["shared", "m"])).unwrap(), Some(id(2)));
    // Ops on a mount node apply like on any node.
    assert_eq!(t.mv(id(2), ROOT, Some("m2")), Applied);
    assert_eq!(t.op(meta(id(2), &[("k", Some(b"v"))])), Applied);
}

/// PT-7.8 / PT-5.7: doc payloads advance the opaque state hash chain.
#[test]
fn doc_pt_7_8() {
    let mut t = T::new();
    t.create(id(1), ROOT, "note", kind::DOCUMENT);
    t.create(id(2), ROOT, "file", kind::FILE);
    assert_eq!(t.op(doc(id(2), "loro", b"x")), NE(N::NotDocument));
    assert_eq!(t.op(doc(id(9), "loro", b"x")), NE(N::UnknownNode));
    assert_eq!(t.op(doc(id(1), "loro", b"p1")), Applied);
    let p1 = t.seq;
    assert_eq!(t.op(doc(id(1), "loro", b"p2")), Applied);
    let d = t.rec(id(1)).unwrap().doc.unwrap();
    let want = opaque_doc_step(&opaque_doc_step(&[0; 32], b"p1"), b"p2");
    assert_eq!(d.state, want);
    assert_eq!(d.n, 2);
    assert_eq!(
        d.last,
        OpPos {
            seq: p1 + 1,
            idx: 0
        }
    );
    assert_eq!(d.engine, "loro");
    assert_eq!(t.op(doc(id(1), "other", b"p3")), NE(N::EngineMismatch));
    let mut v2 = doc(id(1), "loro", b"p3");
    if let Input::Doc(d) = &mut v2 {
        d.engine_version = 7;
    }
    assert_eq!(t.op(v2), Applied);
    assert_eq!(t.rec(id(1)).unwrap().doc.unwrap().engine_version, 7);
    // A doc op on a deleted document still applies (spec 7.1).
    t.op(Input::Tree(TreeOp::Delete { node: id(1) }));
    assert_eq!(t.op(doc(id(1), "loro", b"p4")), Applied);
}

/// PT-7.8 snapshot acceptance and PT-8.4 truncation safety.
#[test]
fn snapshot_pt_7_8() {
    let mut t = T::new();
    t.create(id(1), ROOT, "note", kind::DOCUMENT);
    assert_eq!(t.op(snapshot(id(1), 1, 0, [0; 32])), NE(N::StaleSnapshot));
    t.op(doc(id(1), "loro", b"a"));
    let s0 = t.seq;
    let st = t.rec(id(1)).unwrap().doc.unwrap().state;
    assert_eq!(block(t.s.unsafe_documents()).unwrap(), vec![id(1)]);
    // at_seq must be >= last payload seq, < the snapshot op's seq, state equal.
    assert_eq!(t.op(snapshot(id(1), 1, s0 - 1, st)), NE(N::StaleSnapshot));
    assert_eq!(t.op(snapshot(id(1), 1, s0, [9; 32])), NE(N::StaleSnapshot));
    assert_eq!(
        t.op(snapshot(id(1), 1, t.seq + 1, st)),
        NE(N::StaleSnapshot),
        "at_seq must precede the snapshot op"
    );
    assert_eq!(t.op(snapshot(id(1), 1, s0, st)), Applied);
    let sn = t.rec(id(1)).unwrap().doc.unwrap().snapshot.unwrap();
    assert_eq!((sn.manifest_id, sn.at_seq), ([1; 32], s0));
    assert!(block(t.s.unsafe_documents()).unwrap().is_empty());
    // A later snapshot at a higher at_seq replaces it; an older one does not.
    let later = t.seq;
    assert_eq!(t.op(snapshot(id(1), 2, later, st)), Applied);
    assert_eq!(t.op(snapshot(id(1), 3, s0, st)), NE(N::StaleSnapshot));
    // A new payload makes it unsafe again until a new snapshot.
    t.op(doc(id(1), "loro", b"b"));
    assert_eq!(block(t.s.unsafe_documents()).unwrap(), vec![id(1)]);
    t.create(id(2), ROOT, "f", kind::FILE);
    assert_eq!(t.op(snapshot(id(2), 1, 1, st)), NE(N::NotDocument));
    assert_eq!(t.op(snapshot(id(9), 1, 1, st)), NE(N::UnknownNode));
    let mut bad = snapshot(id(1), 1, 1, st);
    if let Input::Snapshot(s) = &mut bad {
        s.fk_epoch = None;
    }
    assert_eq!(t.op(bad), NE(N::Malformed));
}

/// PT-7.1: Invalid inputs have no effect with their reason; NoTreeEffect leaves the tree
/// unchanged; both advance the position.
#[test]
fn invalid_and_no_tree_effect_pt_7_1() {
    let mut t = T::new();
    let h = t.hash();
    for r in [
        N::Undecryptable,
        N::Malformed,
        N::TagMismatch,
        N::EngineVersion,
    ] {
        assert_eq!(t.op(Input::Invalid(r)), NE(r));
    }
    assert_eq!(t.op(Input::NoTreeEffect), Applied);
    assert_eq!(t.hash(), h);
    assert_eq!(t.s.last_applied(), Some(OpPos { seq: 5, idx: 0 }));
}

/// PT-7.1 order: positions strictly increase; after a checkpoint at S, only seq > S.
#[test]
fn order_pt_7_1() {
    let mut t = T::new();
    let p = OpPos { seq: 5, idx: 2 };
    block(t.s.apply(p, Input::NoTreeEffect)).unwrap();
    for bad in [p, OpPos { seq: 5, idx: 1 }, OpPos { seq: 4, idx: 9 }] {
        assert!(matches!(
            block(t.s.apply(bad, Input::NoTreeEffect)),
            Err(TreeError::Order)
        ));
    }
    block(t.s.apply(OpPos { seq: 5, idx: 3 }, Input::NoTreeEffect)).unwrap();
    let cp = t.checkpoint(1);
    let cr = checkpoint::CheckpointRoot::from_root(5, &cp.root).unwrap();
    let r = cr.reader(
        t.store.clone(),
        tkeys(),
        ManifestId(cr.root.id.0),
        PageCache::new(1 << 20),
    );
    let mut s = TreeState::from_checkpoint(r, 5);
    assert!(matches!(
        block(s.apply(OpPos { seq: 5, idx: 9 }, Input::NoTreeEffect)),
        Err(TreeError::Order)
    ));
    block(s.apply(OpPos { seq: 6, idx: 0 }, Input::NoTreeEffect)).unwrap();
}

/// PT-7.1: a store failure is an error, not a no-effect, and leaves state and position
/// unchanged (the op can be retried).
#[test]
fn store_failure_is_atomic() {
    let mut t = T::new();
    for i in 0..200u32 {
        t.create(nid(i), ROOT, &format!("n{i}"), 0);
    }
    t.checkpoint(1);
    let last = t.s.last_applied();
    let overlay = t.s.overlay().clone();
    // Remove every page: any read misses.
    let ids = t.store.inner().ids();
    let saved: Vec<_> = ids
        .iter()
        .map(|i| (*i, t.store.inner().remove(i).unwrap()))
        .collect();
    t.s.reader().clear_cache();
    let r = block(t.s.apply(
        OpPos { seq: 1000, idx: 0 },
        Input::Tree(TreeOp::Rename {
            node: nid(3),
            name: "x".into(),
        }),
    ));
    assert!(matches!(r, Err(TreeError::Prolly(_))));
    assert_eq!(t.s.last_applied(), last);
    assert_eq!(t.s.overlay(), &overlay);
    for (i, c) in saved {
        t.store.inner().insert(i, c);
    }
    let r = block(t.s.apply(
        OpPos { seq: 1000, idx: 0 },
        Input::Tree(TreeOp::Rename {
            node: nid(3),
            name: "x".into(),
        }),
    ))
    .unwrap();
    assert_eq!(r, Applied);
}

/// PT-9.2 `take_dirty`: changed keys since the last call, with overlay values.
#[test]
fn take_dirty_pt_9_2() {
    let mut t = T::new();
    let d = t.s.take_dirty();
    assert_eq!(
        d,
        vec![(keys::node_key(ROOT).to_vec(), Some(vec![0xa1, 0x02, 0x00]))]
    );
    assert!(t.s.take_dirty().is_empty());
    t.create(id(1), ROOT, "a", 0);
    let d = t.s.take_dirty();
    assert_eq!(d.len(), 2);
    t.op(Input::Tree(TreeOp::Rename {
        node: id(1),
        name: "b".into(),
    }));
    let d = t.s.take_dirty();
    assert_eq!(d.len(), 3, "record, old listing (deleted), new listing");
    assert!(
        d.iter()
            .any(|(k, v)| *k == keys::listing_key(ROOT, "a", id(1)) && v.is_none())
    );
    t.op(Input::Invalid(N::Malformed));
    assert!(t.s.take_dirty().is_empty(), "no-effect ops write nothing");
    // Rebuilding from the persisted overlay gives the same state.
    let store = new_store();
    let r = Reader::empty(store, tkeys(), PARAMS_V1, PageCache::new(1 << 20));
    let s2 = TreeState::from_parts(
        r,
        StateParts {
            base_pos: None,
            overlay: t.s.overlay().clone(),
            last: t.s.last_applied(),
            pending_documents: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(block(s2.state_hash()).unwrap(), t.hash());
}

/// client.md C-11.2: a fork shares the base and diverges independently.
#[test]
fn fork_is_independent() {
    let mut t = T::new();
    t.create(id(1), ROOT, "a", 0);
    let h = t.hash();
    let mut f = t.s.fork();
    block(f.apply(
        OpPos { seq: 100, idx: 0 },
        Input::Tree(TreeOp::Delete { node: id(1) }),
    ))
    .unwrap();
    assert_eq!(t.hash(), h);
    assert_ne!(block(f.state_hash()).unwrap(), h);
    assert!(!t.rec(id(1)).unwrap().deleted);
}
