//! Checkpoints against the fake server (client.md C-12, C-9.7, C-18.10).

use pollster::block_on;

use crate::checkpoint::Mode;
use crate::error::Error;
use crate::events::Event;
use crate::objects::tests::{data, setup};
use crate::{PutOptions, PutSource};

/// client.md C-12.2 / C-18.10: a checkpoint is sealed, uploaded (pages, `CheckpointRoot`,
/// edges) and appended; verified from the server; the state rebases onto it (C-12.2 step 7)
/// and reads still work; `checkpoints()` lists it.
#[test]
fn write_verify_rebase() {
    let (srv, a, s) = setup("cp1@example.org");
    for i in 0..5 {
        block_on(s.put(
            &format!("/d/f{i}.txt"),
            PutSource::Bytes(format!("file {i}").into_bytes()),
            PutOptions::default(),
        ))
        .unwrap();
    }
    block_on(a.flush()).unwrap();
    let seq = block_on(s.info()).unwrap().seq;
    let info = block_on(s.checkpoint_now()).unwrap();
    assert_eq!(info.seq, seq);
    let c = a.inner.space_cell(&s.id()).unwrap();
    let rec = c.rec();
    assert_eq!(
        rec.tree_base.map(|b| b.seq),
        Some(seq),
        "rebased (C-12.2 step 7)"
    );
    assert_eq!(rec.last_ckpt.map(|l| l.seq), Some(seq));
    let list = block_on(s.checkpoints()).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].keyring_n, info.keyring_n);
    // The base serves reads (pages from local Page blobs).
    let n = block_on(s.node("/d/f3.txt")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"file 3");
    // More writes after the base, then reopen: the base reloads (C-12.3) with the overlay.
    block_on(s.put(
        "/d/after.txt",
        PutSource::Bytes(b"z".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    // A second device verifies the checkpoint against its own replay (C-12.4) and rebases.
    let b = crate::testing::flows::second_device(&srv, &a, "cp1@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let bc = b.inner.space_cell(&bs.id()).unwrap();
    assert_eq!(bc.rec().tree_base.map(|x| x.seq), Some(seq));
    assert!(bc.rec().objections.is_empty());
    let n = block_on(bs.node("/d/after.txt")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"z");
    // A second checkpoint later: incremental (only new pages), rebases again on both.
    let info2 = block_on(s.checkpoint_now()).unwrap();
    assert!(info2.seq > seq);
    block_on(b.flush()).unwrap();
    assert_eq!(bc.rec().tree_base.map(|x| x.seq), Some(info2.seq));
    assert_eq!(block_on(bs.list("/d")).unwrap().len(), 6);
}

/// C-9.7 case 1 / C-18.10: after the server truncates the log below a checkpoint, a new
/// device bootstraps from the checkpoint and reads.
#[test]
fn bootstrap_after_truncation() {
    let (srv, a, s) = setup("cp2@example.org");
    let big = data(9, 500_000);
    block_on(s.put("/big", PutSource::Bytes(big.clone()), PutOptions::default())).unwrap();
    block_on(a.flush()).unwrap();
    let info = block_on(s.checkpoint_now()).unwrap();
    block_on(s.put(
        "/tail",
        PutSource::Bytes(b"t".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    srv.truncate(&s.id(), info.seq + 1);
    let b = crate::testing::flows::second_device(&srv, &a, "cp2@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let bc = b.inner.space_cell(&bs.id()).unwrap();
    assert_eq!(bc.rec().base_seq, info.seq);
    let n = block_on(bs.node("/big")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), big);
    let t = block_on(bs.node("/tail")).unwrap().unwrap();
    assert_eq!(block_on(t.read_all()).unwrap(), b"t");
}

/// C-12.4 step 3 / spec 6.7: a checkpoint whose state hash does not match the log (the
/// C-2.12 hook writes one) is objected to by a writer that verifies it: an `objection` op,
/// `SpaceRecord.objections`, the `CheckpointObjection` event; it is not used as a base.
#[test]
fn objection_to_false_checkpoint() {
    let (srv, a, s) = setup("cp3@example.org");
    block_on(s.put("/x", PutSource::Bytes(b"x".to_vec()), PutOptions::default())).unwrap();
    block_on(a.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "cp3@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let mut ev = b.events();
    let c = a.inner.space_cell(&s.id()).unwrap();
    let bad = block_on(crate::checkpoint::write(&a.inner, &c, Some([7; 32])));
    // The writer's own verification objects as well.
    assert!(bad.is_ok());
    assert!(!c.rec().objections.is_empty());
    block_on(b.flush()).unwrap();
    let bc = b.inner.space_cell(&bs.id()).unwrap();
    assert!(!bc.rec().objections.is_empty());
    assert!(bc.rec().tree_base.is_none());
    let mut saw = false;
    while let Some(e) = ev.try_next() {
        saw |= matches!(e, Event::CheckpointObjection { .. });
    }
    assert!(saw);
    block_on(b.flush()).unwrap();
    block_on(a.flush()).unwrap();
    let listed = block_on(s.checkpoints()).unwrap();
    assert!(
        listed[0].objections >= 1,
        "the objection ops reached the log"
    );
}

/// C-12.1: the cadence — due after `checkpoint_every_batches` batches, waits the jitter,
/// then checkpoints; not due without new batches.
#[test]
fn cadence() {
    let (_srv, a, s) = setup("cp4@example.org");
    let c = a.inner.space_cell(&s.id()).unwrap();
    assert!(!crate::checkpoint::due(&a.inner, &c.rec()));
    // Lower the threshold for the test.
    let inner = a.inner.clone();
    let mut tx = s.tx();
    tx.meta_set(fsync_tree::ROOT, "a", crate::MetaValue::Int(1));
    block_on(tx.commit()).unwrap();
    block_on(a.flush()).unwrap();
    // Not due with the default policy (1000 batches / 24 h).
    assert!(!crate::checkpoint::due(&inner, &c.rec()));
    // 24 h later it is.
    crate::testing::TestClock {
        now: _srv.clock.now.clone(),
    }
    .advance(86_400_000 + 1);
    assert!(crate::checkpoint::due(&inner, &c.rec()));
    block_on(crate::checkpoint::tick(&inner, &c, Mode::Background)).unwrap();
    // The jitter (< 30 s) is pending, then the checkpoint is written.
    _srv.clock.advance(31_000);
    block_on(crate::checkpoint::tick(&inner, &c, Mode::Background)).unwrap();
    assert!(c.rec().tree_base.is_some());
    assert!(!crate::checkpoint::due(&inner, &c.rec()));
    // Nothing new: ticking again does nothing.
    block_on(crate::checkpoint::tick(&inner, &c, Mode::Background)).unwrap();
    assert!(inner.ckpt_due.borrow().is_empty());
    let _ = Error::Offline;
}

/// C-12.2 step 6: `head_conflict` on the checkpoint entry → catch up and retry.
#[test]
fn checkpoint_retries_head_conflict() {
    let (srv, a, s) = setup("cp5@example.org");
    let hits = std::rc::Rc::new(std::cell::Cell::new(0));
    let h2 = hits.clone();
    srv.set_intercept(move |req| {
        if req.url.ends_with("/v1/keyring") && h2.get() == 0 {
            h2.set(1);
            let p = fsync_proto::Problem::new(fsync_proto::ErrorCode::HeadConflict, "moved");
            return Some(crate::host::HttpResponse {
                status: p.status,
                headers: vec![],
                body: serde_json::to_vec(&p).unwrap(),
            });
        }
        None
    });
    let info = block_on(s.checkpoint_now()).unwrap();
    assert_eq!(hits.get(), 1);
    assert_eq!(
        block_on(s.checkpoints()).unwrap()[0].keyring_n,
        info.keyring_n
    );
    let _ = a;
}

/// A checkpoint download can fail before the root object, or inside the page
/// reader. Neither should create a second empty drive or misreport missing keys.
#[test]
fn bootstrap_propagates_network_failures_and_retries_the_same_drive() {
    let email = "bootstrap-retry@example.org";
    let (srv, a, s) = setup(email);
    block_on(s.put(
        "/retained",
        PutSource::Bytes(vec![1]),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let cp = block_on(s.checkpoint_now()).unwrap();
    srv.truncate(&s.id(), cp.seq + 1);
    let b = crate::testing::flows::open(&srv, &crate::MemoryStore::new(), email, "cold");
    let pe = block_on(b.request_enrollment(crate::KeyChoice::Primary)).unwrap();
    block_on(
        a.devices()
            .approve(&pe.enrollment_id, crate::KeyChoice::Primary),
    )
    .unwrap();
    block_on(b.await_enrollment()).unwrap();
    srv.set_intercept(|req| {
        req.url
            .ends_with("/chunks/read")
            .then(|| crate::HttpResponse {
                status: 503,
                headers: Vec::new(),
                body: Vec::new(),
            })
    });
    let e = block_on(b.space("files")).unwrap_err();
    assert_eq!(e.code(), Some(&crate::ProtoErrorCode::Unavailable));
    let cell = b.inner.space_cell(&s.id()).unwrap();
    assert!(cell.rec().tree_base.is_none());
    // Fetch the root object successfully. The next request is for a tree page.
    let first = std::cell::Cell::new(true);
    srv.set_break_after(move |req| req.url.ends_with("/chunks/read") && !first.replace(false));
    srv.set_intercept(|_| None);
    assert!(matches!(block_on(b.space("files")), Err(Error::Offline)));
    srv.set_break_after(|_| false);
    srv.set_intercept(|req| {
        req.url
            .ends_with("/chunks/read")
            .then(|| crate::HttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "42".into())],
                body: Vec::new(),
            })
    });
    let e = block_on(b.flush()).unwrap_err();
    assert_eq!(e.code(), Some(&crate::ProtoErrorCode::RateLimited));
    assert_eq!(e.problem().unwrap().retry_after, Some(42));
    assert!(cell.rec().tree_base.is_none());
    assert!(cell.rec().objections.is_empty());
    assert_ne!(*cell.status.borrow(), crate::SpaceStatus::KeyUnavailable);
    srv.set_intercept(|_| None);
    let restored = block_on(b.space("files")).unwrap();
    assert_eq!(restored.id(), s.id());
    assert_eq!(block_on(restored.list("/")).unwrap().len(), 1);
    assert_eq!(b.followed_spaces().unwrap().len(), 1);
}

/// Repeated idle refreshes during the gap between log truncation and
/// checkpoint release need only one list lookup. The same summary cannot
/// pin the old base indefinitely, or hide a failed fetch.
#[test]
fn idle_retention_check_expires_and_is_invalidated_by_page_fetches() {
    use std::{cell::Cell, rc::Rc};
    let (srv, a, s) = setup("retention@example.org");
    let write = |name: &str| {
        block_on(s.put(name, PutSource::Bytes(vec![0]), PutOptions::default())).unwrap();
        block_on(a.flush()).unwrap();
    };
    write("/first");
    let c1 = block_on(s.checkpoint_now()).unwrap();
    write("/second");
    write("/third");
    let cell = a.inner.space_cell(&s.id()).unwrap();
    let checks = Rc::new(Cell::new(0));
    let count = checks.clone();
    srv.set_tamper(move |req, _| {
        if req.url.ends_with("/checkpoints") {
            count.set(count.get() + 1);
        }
    });
    let refresh = || block_on(crate::sync_loop::catch_up(&a.inner, &cell)).unwrap();
    // Simulate a delayed release after the start of the retained log moved.
    srv.truncate(&s.id(), c1.seq + 2);
    refresh();
    refresh();
    srv.clock.advance(29_999);
    refresh();
    assert_eq!(checks.get(), 1);
    srv.clock.advance(1);
    refresh();
    assert_eq!(checks.get(), 2);
    srv.truncate(&s.id(), c1.seq + 3);
    refresh();
    assert_eq!(checks.get(), 3);

    // Force the checkpoint root to come from the network.
    let base = cell.rec().tree_base.unwrap();
    block_on(a.inner.db.blob_delete(crate::BlobKind::Page, &base.cp_id.0)).unwrap();
    block_on(cell.state.lock()).tree = None;
    cell.prov.borrow_mut().take();
    srv.set_intercept(|req| {
        req.url
            .ends_with("/chunks/read")
            .then(|| crate::HttpResponse {
                status: 404,
                headers: Vec::new(),
                body: Vec::new(),
            })
    });
    let error = block_on(s.list("/")).unwrap_err();
    assert_eq!(error.code(), Some(&crate::ProtoErrorCode::NotFound));
    srv.set_intercept(|_| None);
    refresh();
    assert_eq!(checks.get(), 4);
    assert_eq!(block_on(s.list("/")).unwrap().len(), 3);
}

/// A released base can be older than the truncation boundary even when the
/// replica has already verified the entire log, including writes after C2.
#[test]
fn released_base_preserves_verified_tail() {
    let email = "released-tail@example.org";
    let (srv, a, s) = setup(email);
    let write = |path: &str| {
        block_on(s.put(
            path,
            PutSource::Bytes(path.as_bytes().to_vec()),
            PutOptions::default(),
        ))
        .unwrap();
        block_on(a.flush()).unwrap();
    };
    write("/first");
    let c1 = block_on(s.checkpoint_now()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, email);
    let bs = block_on(b.space("files")).unwrap();
    let cell = b.inner.space_cell(&s.id()).unwrap();
    write("/second");
    let c2 = block_on(s.checkpoint_now()).unwrap();
    write("/tail");
    // Defer incremental checkpoint processing while the replica verifies the tail.
    b.inner
        .ckpt_seen
        .borrow_mut()
        .insert((s.id(), c2.keyring_n));
    srv.set_tamper(|req, _| assert!(!req.url.ends_with("/checkpoints")));
    block_on(b.flush()).unwrap();
    srv.clear_tamper();
    b.inner.ckpt_seen.borrow_mut().clear();
    let before = cell.rec();
    assert_eq!(before.tree_base.unwrap().seq, c1.seq);
    assert!(before.seq > c2.seq);
    block_on(cell.state.lock()).tree = None;
    for id in block_on(b.inner.db.blob_list(crate::BlobKind::Page)).unwrap() {
        block_on(b.inner.db.blob_delete(crate::BlobKind::Page, &id)).unwrap();
    }
    srv.truncate(&s.id(), c2.seq + 1);
    let retain = |keep: Option<u32>| {
        srv.set_tamper(move |req, resp| {
            if req.url.ends_with("/checkpoints") {
                let mut list: fsync_proto::api::Checkpoints =
                    serde_json::from_slice(&resp.body).unwrap();
                list.checkpoints.retain(|c| Some(c.keyring_n) == keep);
                resp.body = serde_json::to_vec(&list).unwrap();
            }
        });
    };
    retain(None);
    assert!(block_on(crate::sync_loop::catch_up(&b.inner, &cell)).is_err());
    let unchanged = cell.rec();
    assert_eq!(unchanged.tree_base, before.tree_base);
    assert_eq!((unchanged.seq, unchanged.head), (before.seq, before.head));
    retain(Some(c2.keyring_n));
    block_on(crate::sync_loop::catch_up(&b.inner, &cell)).unwrap();
    let after = cell.rec();
    assert_eq!(after.tree_base.unwrap().seq, c2.seq);
    assert_eq!((after.seq, after.head), (before.seq, before.head));
    block_on(cell.state.lock()).tree = None;
    for path in ["/first", "/second", "/tail"] {
        let file = block_on(bs.node(path)).unwrap().unwrap();
        assert_eq!(block_on(file.read_all()).unwrap(), path.as_bytes());
    }
}

#[test]
fn an_unlimited_listing_keeps_the_cursor_across_record_batches() {
    let (_srv, _device, s) = setup("listing@example.org");
    let mut tx = s.tx();
    for i in (0..515).rev() {
        block_on(tx.mkdir(&format!("/data/item-{i:03}"))).unwrap();
    }
    block_on(tx.commit()).unwrap();
    let folder = block_on(s.node("/data")).unwrap().unwrap().id();
    let dir = block_on(s.directory()).unwrap();
    assert!(block_on(dir.children(folder, None, 0)).unwrap().is_empty());
    let all = block_on(dir.children(folder, None, usize::MAX)).unwrap();
    assert_eq!(all.len(), 515);
    let after = Some((all[0].name.as_str(), all[0].id));
    assert_eq!(
        block_on(dir.children(folder, after, 513)).unwrap(),
        all[1..514]
    );
    let entries = block_on(s.list("/data")).unwrap();
    assert_eq!(entries.len(), all.len());
    for (i, (entry, info)) in entries.iter().zip(all).enumerate() {
        assert_eq!(entry.name, format!("item-{i:03}"));
        assert_eq!(entry.node_id, info.id);
    }
}

/// A device that starts from a checkpoint lists a folder and builds the native inventory
/// without one request per file. The result is the same as looking up each entry, also
/// after an interrupted listing.
#[test]
fn cold_listings_read_records_together() {
    use fsync_tree::ROOT;
    use std::{cell::RefCell, collections::BTreeSet, rc::Rc};
    const FOLDERS: usize = 4;
    const FILES: usize = 300;
    let email = "cold-listing@example.org";
    let (srv, a, s) = setup(email);
    for d in 0..FOLDERS {
        let mut tx = s.tx();
        for i in 0..FILES {
            block_on(tx.put(
                &format!("/d{d}/f{i:03}"),
                PutSource::Bytes(vec![d as u8, i as u8]),
                PutOptions::default(),
            ))
            .unwrap();
        }
        block_on(tx.commit()).unwrap();
    }
    block_on(a.flush()).unwrap();
    let cp = block_on(s.checkpoint_now()).unwrap();
    srv.truncate(&s.id(), cp.seq + 1);
    let folder = block_on(s.node("/d1")).unwrap().unwrap().id();
    let device = || {
        let b = crate::testing::flows::second_device(&srv, &a, email);
        let space = block_on(b.space("files")).unwrap();
        (b, space)
    };
    let reads = || {
        let state = srv.state.borrow();
        let paths = state.log.iter().map(|(_, path)| path);
        paths.filter(|p| p.ends_with("/chunks/read")).count()
    };

    // One lookup at a time.
    let (_b, space) = device();
    let dir = block_on(space.directory()).unwrap();
    let start = reads();
    let names = block_on(
        block_on(crate::tree::prov(&space.inner, &space.cell().unwrap()))
            .unwrap()
            .state
            .children(folder, None, usize::MAX),
    )
    .unwrap();
    let want: Vec<_> = names
        .iter()
        .map(|(_, id)| block_on(dir.entry(*id)).unwrap())
        .collect();
    let single = reads() - start;
    assert_eq!(want.len(), FILES);

    let (_c, space) = device();
    let dir = block_on(space.directory()).unwrap();
    let start = reads();
    assert_eq!(block_on(dir.children(folder, None, 512)).unwrap(), want);
    let batched = reads() - start;
    assert!(batched * 4 < single, "{batched} of {single}");
    // Pages continue after the last entry, in the same order.
    let mut paged = Vec::new();
    while let page = block_on(
        dir.children(
            folder,
            paged
                .last()
                .map(|n: &crate::NodeInfo| (n.name.as_str(), n.id)),
            70,
        ),
    )
    .unwrap()
        && !page.is_empty()
    {
        paged.extend(page);
    }
    assert_eq!(paged, want);
    assert_eq!(reads() - start, batched, "warm");

    // The path API and the subtree used for sharing start on other, cold
    // devices. Neither should need a separate network trip for each ID.
    let (_path_device, path_space) = device();
    let start = reads();
    let listed = block_on(path_space.list("/d1")).unwrap();
    let by_path = reads() - start;
    assert_eq!(listed.len(), want.len());
    for (entry, info) in listed.iter().zip(&want) {
        assert_eq!(entry.node_id, info.id);
        assert_eq!(entry.name, info.name);
        assert_eq!(entry.kind, info.kind);
        assert!(!entry.deleted);
    }

    let (_share_device, share_space) = device();
    let snapshot = block_on(crate::tree::prov(
        &share_space.inner,
        &share_space.cell().unwrap(),
    ))
    .unwrap();
    let start = reads();
    let subtree = block_on(crate::tree::live_descendants(&snapshot.state, folder)).unwrap();
    let by_subtree = reads() - start;
    assert!(
        subtree
            .iter()
            .map(|(id, _)| *id)
            .eq(want.iter().map(|i| i.id))
    );
    assert!(
        by_path * 4 < single && by_subtree * 4 < single,
        "single {single}, directory {batched}, path {by_path}, subtree {by_subtree}"
    );

    // Every request fails once. Each retry keeps the pages it already has.
    let (_d, space) = device();
    let dir = block_on(space.directory()).unwrap();
    let start = reads();
    let seen = RefCell::new(BTreeSet::new());
    srv.set_intercept(move |req| {
        (req.url.ends_with("/chunks/read") && seen.borrow_mut().insert(req.body.clone())).then(
            || crate::HttpResponse {
                status: 503,
                headers: Vec::new(),
                body: Vec::new(),
            },
        )
    });
    let got = (0..100).find_map(|_| block_on(dir.children(folder, None, 512)).ok());
    assert_eq!(got.as_ref(), Some(&want));
    assert!(reads() - start <= 2 * batched);

    // The inventory of every live file in the space.
    let pages = Rc::new(RefCell::new(Vec::new()));
    let sent = pages.clone();
    srv.set_intercept(move |req| {
        req.url.ends_with("/storage/inventory").then(|| {
            let page: fsync_proto::native::Inventory = serde_json::from_slice(&req.body).unwrap();
            sent.borrow_mut().push(page);
            crate::HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: b"true".to_vec(),
            }
        })
    });
    let (e, space) = device();
    let cell = space.cell().unwrap();
    let start = reads();
    block_on(crate::native::inventory(&e.inner, &cell, cell.rec().seq)).unwrap();
    let inventory = reads() - start;
    // One lookup at a time takes about 80.
    assert!(inventory <= 30, "{inventory}");
    let pages = pages.borrow();
    assert!(pages.last().unwrap().complete);
    let files: Vec<_> = pages.iter().flat_map(|p| &p.files).collect();
    assert!(files.windows(2).all(|w| w[0].tag < w[1].tag));
    let mut versions = BTreeSet::new();
    for (_, id) in block_on(
        block_on(crate::tree::prov(&a.inner, &s.cell().unwrap()))
            .unwrap()
            .state
            .children(ROOT, None, usize::MAX),
    )
    .unwrap()
    {
        let dir = block_on(s.directory()).unwrap();
        for file in block_on(dir.children(id, None, usize::MAX)).unwrap() {
            versions.insert(file.version.unwrap());
        }
    }
    assert_eq!(files.len(), FOLDERS * FILES);
    assert_eq!(
        files.iter().map(|f| f.version).collect::<BTreeSet<_>>(),
        versions
    );
}

/// Folder listings are keyed by parent ID. Give many unrelated parents a
/// listing so that even empty folders need to seek to different pages.
#[test]
fn cold_subtree_walks_batch_both_records_and_listing_seeks() {
    use fsync_tree::{Input, NodeId, OpPos, Outcome, TreeOp, kind};
    const CHILDREN: usize = 257;
    let email = "walks@example.org";
    let (srv, a, s) = setup(email);
    let padding = "x".repeat(360);
    for start in (0..1024).step_by(128) {
        let mut tx = s.tx();
        for i in start..start + 128 {
            block_on(tx.mkdir(&format!("/other-{i}/{padding}"))).unwrap();
        }
        block_on(tx.commit()).unwrap();
    }
    let mut tx = s.tx();
    for i in 0..CHILDREN {
        block_on(tx.mkdir(&format!("/data/f{i:03}"))).unwrap();
    }
    block_on(tx.commit()).unwrap();
    block_on(a.flush()).unwrap();
    let cp = block_on(s.checkpoint_now()).unwrap();
    srv.truncate(&s.id(), cp.seq + 1);
    let folder = block_on(s.node("/data")).unwrap().unwrap();
    let fresh = || {
        let b = crate::testing::flows::second_device(&srv, &a, email);
        let space = block_on(b.space("files")).unwrap();
        (b, space)
    };
    let reads = || {
        srv.state
            .borrow()
            .log
            .iter()
            .filter(|(_, p)| p.ends_with("/chunks/read"))
            .count()
    };

    // Page boundaries depend on random node IDs. Compare with the actual
    // number of single seeks required for this same checkpoint.
    let (_baseline, space) = fresh();
    let single = block_on(crate::tree::prov(&space.inner, &space.cell().unwrap())).unwrap();
    let names = block_on(single.state.children(folder.id(), None, usize::MAX)).unwrap();
    let start = reads();
    for (_, id) in &names {
        assert!(
            block_on(single.state.children(*id, None, 1))
                .unwrap()
                .is_empty()
        );
    }
    let seeks = reads() - start;
    for (_, id) in &names {
        block_on(single.state.record(*id)).unwrap().unwrap();
    }
    let singles = reads() - start;

    let (_b, share) = fresh();
    let snapshot = block_on(crate::tree::prov(&share.inner, &share.cell().unwrap())).unwrap();
    let mut state = snapshot.state.fork();
    // PT-7.2 permits a child of a file. An optimization that skips files
    // altogether would leave the child out of the promoted tree.
    let file = NodeId([73; 16]);
    let child = NodeId([74; 16]);
    for (idx, node, parent) in [(0, file, folder.id()), (1, child, file)] {
        let op = Input::Tree(TreeOp::Create {
            node,
            parent,
            name: "nested".into(),
            kind: kind::FILE,
        });
        assert_eq!(
            block_on(state.apply(
                OpPos {
                    seq: cp.seq + 1,
                    idx
                },
                op
            ))
            .unwrap(),
            Outcome::Applied
        );
    }
    let start = reads();
    let nodes = block_on(crate::tree::live_descendants(&state, folder.id())).unwrap();
    let share = reads() - start;
    assert_eq!(nodes.len(), CHILDREN + 2);
    assert_eq!(nodes[CHILDREN].0, file);
    assert_eq!(nodes[CHILDREN + 1].0, child);

    let (_c, offline) = fresh();
    let start = reads();
    let pin = block_on(offline.pin_node(folder.id(), true))
        .unwrap()
        .unwrap();
    let offline = reads() - start;
    assert_eq!(pin.state, crate::PinState::Ready);

    block_on(folder.delete()).unwrap();
    block_on(a.flush()).unwrap();
    let (_d, trash) = fresh();
    let start = reads();
    let plan = block_on(trash.preview_trash(&[folder.id()])).unwrap();
    let trash = reads() - start;
    assert_eq!(plan.items(), CHILDREN + 1);

    assert!(
        share * 4 < seeks * 3 && offline * 2 < singles && trash * 2 < singles,
        "share {share}, pin {offline}, trash {trash}, separate listings {seeks}, with records {singles}"
    );
}
