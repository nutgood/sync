//! Replicas whose tree was folded by a build with other document rules, and
//! document stops of this device while it verifies a checkpoint.

use fsync_proto::codec::{Bytes, from_slice};
use pollster::block_on;

use crate::document::{Document, Edit, test_reject};
use crate::store::memory::MemoryStore;
use crate::store::table;
use crate::testing::fake::FakeServer;
use crate::testing::flows::{open, second_device, server, signed_up};
use crate::{Error, Space, Sync, WriteBatch};

const USER: &str = "rules@example.org";

/// The laptop keeps its store, so that a later build can reopen it.
fn laptop() -> (FakeServer, MemoryStore, Sync, Space) {
    let (srv, store) = (server(), MemoryStore::new());
    let sync = open(&srv, &store, USER, "laptop");
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    (srv, store, sync, space)
}

fn type_text(doc: &Document, text: &str) {
    block_on(doc.edit(&[Edit::Splice {
        at: 0,
        delete: 0,
        insert: text.into(),
    }]))
    .unwrap();
}

/// The update bytes of every document edit in the queue.
fn queued(space: &Space) -> Vec<Vec<u8>> {
    let cell = space.cell().unwrap();
    block_on(crate::outbox::active_intents(&space.inner, &cell.id))
        .unwrap()
        .iter()
        .flat_map(|i| &i.ops)
        .filter(|op| op.kind == "doc")
        .map(|op| from_slice::<Bytes>(&op.body).unwrap().0)
        .collect()
}

fn text(space: &Space, path: &str) -> String {
    block_on(async { space.doc(path).await?.read().await })
        .unwrap()
        .text()
}

fn state_hash(space: &Space) -> [u8; 32] {
    block_on(async {
        let cell = space.cell().unwrap();
        let mut st = cell.state.lock().await;
        crate::log::ensure_tree(&space.inner, &cell, &mut st)
            .await
            .unwrap();
        st.tree
            .as_ref()
            .unwrap()
            .state
            .state_hash()
            .await
            .unwrap()
            .0
    })
}

/// Forget which rules folded the tree, as a build without them would.
fn as_older_build(space: &Space) {
    let mut b = WriteBatch::default();
    b.delete(table::META, super::rules::key(&space.id()));
    block_on(space.inner.db.commit(b)).unwrap();
}

struct Upgrade {
    srv: FakeServer,
    store: MemoryStore,
    phone: Sync,
    there: Space,
    id: crate::SpaceId,
}

/// The laptop's old build recorded the phone's edit "two " as invalid.
fn rejected_edit() -> Upgrade {
    rejected_edit_then(|_| {})
}

/// `more` happens on the phone before the laptop's old build syncs.
fn rejected_edit_then(more: impl FnOnce(&Space)) -> Upgrade {
    let (srv, store, sync, space) = laptop();
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one");
    block_on(sync.flush()).unwrap();
    let phone = second_device(&srv, &sync, USER);
    let there = block_on(phone.space_by_id(space.id())).unwrap();
    type_text(&block_on(there.doc("/plan")).unwrap(), "two ");
    let update = queued(&there);
    more(&there);
    block_on(phone.flush()).unwrap();
    test_reject(update);
    block_on(sync.flush()).unwrap();
    assert_eq!(text(&space, "/plan"), "one");
    as_older_build(&space);
    test_reject(Vec::new());
    Upgrade {
        srv,
        store,
        phone,
        there,
        id: space.id(),
    }
}

impl Upgrade {
    fn reopen(&self) -> (Sync, Space) {
        let sync = open(&self.srv, &self.store, USER, "laptop");
        let space = block_on(sync.space_by_id(self.id)).unwrap();
        (sync, space)
    }
}

/// `(seq, base seq, objections)`.
fn position(space: &Space) -> (u64, Option<u64>, Vec<u32>) {
    let rec = space.cell().unwrap().rec();
    (rec.seq, rec.tree_base.map(|b| b.seq), rec.objections)
}

fn is_current(space: &Space) -> bool {
    block_on(super::rules::current(&space.inner, &space.cell().unwrap())).unwrap()
}

/// Without the rebuild this tree never matches its own log, nor any
/// checkpoint made of it.
#[test]
fn an_edit_rejected_by_an_older_build_returns_before_the_next_checkpoint() {
    let up = rejected_edit();
    let (sync, space) = up.reopen();
    // The draft of an offline edit survives the rebuild below it.
    type_text(&block_on(space.doc("/plan")).unwrap(), "draft ");
    let cp = block_on(space.checkpoint_now()).unwrap();
    let agreed = (cp.seq, Some(cp.seq), Vec::new());
    assert_eq!(position(&space), agreed);
    let merged = text(&space, "/plan");
    assert!(merged.contains("two ") && merged.contains("draft ") && merged.ends_with("one"));
    assert_eq!(
        block_on(async { space.doc("/plan").await?.tags().await }).unwrap(),
        Vec::<String>::new()
    );
    block_on(up.phone.flush()).unwrap();
    assert_eq!(position(&up.there), agreed);
    assert_eq!(text(&up.there, "/plan"), merged);
    // A device that replays the log from its start agrees.
    let fresh = second_device(&up.srv, &sync, USER);
    let anew = block_on(fresh.space_by_id(space.id())).unwrap();
    assert_eq!(position(&anew), agreed);
    assert_eq!(state_hash(&anew), state_hash(&space));
}

/// An older build also accepted edits that every new device drops.
#[test]
fn an_edit_accepted_by_an_older_build_stays_readable_as_a_private_version() {
    let (srv, store, sync, space) = laptop();
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one");
    block_on(sync.flush()).unwrap();
    type_text(&doc, "two ");
    let update = queued(&space);
    block_on(sync.flush()).unwrap();
    as_older_build(&space);
    drop((doc, sync));
    test_reject(update);

    let sync = open(&srv, &store, USER, "laptop");
    let space = block_on(sync.space_by_id(space.id())).unwrap();
    let doc = block_on(space.doc("/plan")).unwrap();
    // Offline, nothing changes yet.
    assert_eq!(text(&space, "/plan"), "two one");
    // This edit follows the one that is about to disappear.
    type_text(&doc, "three ");
    block_on(sync.flush()).unwrap();
    assert_eq!(text(&space, "/plan"), "one");
    let held = block_on(space.pending()).unwrap();
    assert_eq!(held.len(), 1);
    let draft = block_on(sync.pending_document(space.id(), held[0].intent)).unwrap();
    assert_eq!(draft.text(), "three two one");
    let saved = || {
        srv.set_intercept(|r| panic!("a local version used the network: {}", r.url));
        assert_eq!(block_on(doc.tags()).unwrap(), ["Before update"]);
        let old = block_on(doc.at_tag("Before update")).unwrap();
        assert_eq!(old.text(), "two one");
        srv.set_intercept(|_| None);
    };
    saved();
    block_on(sync.discard_pending_write(space.id(), held[0].intent)).unwrap();
    let cp = block_on(space.checkpoint_now()).unwrap();
    assert_eq!(position(&space), (cp.seq, Some(cp.seq), Vec::new()));
    let fresh = second_device(&srv, &sync, USER);
    let anew = block_on(fresh.space_by_id(space.id())).unwrap();
    assert_eq!(state_hash(&anew), state_hash(&space));
    // Going back and forth between builds does not pile up copies.
    as_older_build(&space);
    space.cell().unwrap().rules_current.set(false);
    block_on(sync.flush()).unwrap();
    saved();
    test_reject(Vec::new());
}

/// Sharing without history restarts each document and keeps private copies
/// of the old one. A replay writes both again, from other verdicts.
#[test]
fn a_rebuild_across_a_history_break_keeps_the_private_copies() {
    let (srv, store, sync, space) = laptop();
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one");
    block_on(sync.flush()).unwrap();
    type_text(&doc, "two ");
    let update = queued(&space);
    block_on(sync.flush()).unwrap();
    // A trashed document starts over empty. Its content is only kept here.
    let node = block_on(space.node("/plan")).unwrap().unwrap();
    block_on(node.delete()).unwrap();
    block_on(sync.flush()).unwrap();
    // Without the checkpoint after it, the break stays above the base.
    srv.set_intercept(|r| {
        r.url.contains("/chunks/").then(|| crate::HttpResponse {
            status: 503,
            headers: Vec::new(),
            body: Vec::new(),
        })
    });
    crate::document::verification_tests::grant_without_history(&srv, &sync, &space);
    block_on(space.mkdir("/after")).unwrap();
    block_on(sync.flush()).unwrap();
    let cell = space.cell().unwrap();
    assert_eq!(cell.rec().tree_base, None);
    srv.set_intercept(|_| None);
    as_older_build(&space);
    drop((doc, node, cell, sync));
    test_reject(update);

    let sync = open(&srv, &store, USER, "laptop");
    let space = block_on(sync.space_by_id(space.id())).unwrap();
    block_on(sync.flush()).unwrap();
    assert!(is_current(&space));
    let trashed = block_on(async { space.directory().await?.trash_roots().await }).unwrap();
    assert_eq!(trashed.len(), 1);
    let node = block_on(space.node_by_id(trashed[0].id)).unwrap().unwrap();
    block_on(node.undelete()).unwrap();
    let doc = block_on(space.doc("/plan")).unwrap();
    let mut texts = Vec::new();
    for name in block_on(doc.tags()).unwrap() {
        texts.push((name.clone(), block_on(doc.at_tag(&name)).unwrap().text()));
    }
    assert!(
        texts.contains(&("Before update".into(), "two one".into())),
        "{texts:?}"
    );
    assert!(
        texts.contains(&("Before sharing (epoch 1)".into(), "one".into())),
        "{texts:?}"
    );
    test_reject(Vec::new());
}

/// Only an upgrade costs a replay. The simulated panic would stop any.
#[test]
fn a_current_replica_and_a_space_without_documents_are_not_replayed() {
    let (srv, store, sync, space) = laptop();
    let files = block_on(sync.create_space("no documents")).unwrap();
    block_on(files.mkdir("/a")).unwrap();
    type_text(&block_on(space.doc("/plan")).unwrap(), "one");
    block_on(sync.flush()).unwrap();
    as_older_build(&files);
    assert!(is_current(&space));
    drop(sync);
    let sync = open(&srv, &store, USER, "laptop");
    let space = block_on(sync.space_by_id(space.id())).unwrap();
    let files = block_on(sync.space_by_id(files.id())).unwrap();
    assert!(is_current(&space));
    assert!(!is_current(&files));
    let _panic = fsync_document::test_engine_panic();
    block_on(sync.flush()).unwrap();
    assert!(is_current(&files));
}

/// An older build opened the store in between and moved the tree.
#[test]
fn a_tree_extended_by_an_older_build_is_replayed_again() {
    let up = rejected_edit();
    let (sync, space) = up.reopen();
    block_on(sync.flush()).unwrap();
    assert!(is_current(&space));
    let row = block_on(sync.inner.db.get(table::META, &super::rules::key(&up.id)))
        .unwrap()
        .unwrap();
    type_text(&block_on(up.there.doc("/plan")).unwrap(), "three ");
    let update = queued(&up.there);
    block_on(up.phone.flush()).unwrap();
    test_reject(update);
    block_on(sync.flush()).unwrap();
    test_reject(Vec::new());
    let mut b = WriteBatch::default();
    b.put(table::META, super::rules::key(&up.id), row);
    block_on(sync.inner.db.commit(b)).unwrap();
    drop((sync, space));
    let (sync, space) = up.reopen();
    assert!(!is_current(&space));
    block_on(sync.flush()).unwrap();
    assert_eq!(text(&space, "/plan"), "three two one");
}

/// A stop or a crash during the rebuild leaves the old tree in place, and
/// the space neither moves on nor signs until a retry succeeds.
#[test]
fn an_interrupted_rebuild_keeps_the_old_tree_and_starts_over() {
    let up = rejected_edit();
    let (sync, space) = up.reopen();
    let cell = space.cell().unwrap();
    let before = position(&space);
    block_on(space.mkdir("/waiting")).unwrap();
    type_text(&block_on(up.there.doc("/plan")).unwrap(), "three ");
    block_on(up.phone.flush()).unwrap();
    {
        let _panic = fsync_document::test_engine_panic();
        let stopped = block_on(sync.flush());
        assert!(matches!(stopped, Err(Error::DocumentEngine)), "{stopped:?}");
        assert!(matches!(
            block_on(space.checkpoint_now()),
            Err(Error::DocumentEngine)
        ));
    }
    assert!(sync.status().document_errors.contains(&up.id));
    assert_eq!(position(&space), before);
    assert_eq!(text(&space, "/plan"), "one");
    assert_eq!(block_on(space.pending()).unwrap().len(), 1);
    up.store.fail_next_commit();
    let crashed = block_on(async {
        let mut st = cell.state.lock().await;
        super::rules::refresh(&sync.inner, &cell, &mut st, true).await
    });
    assert!(matches!(crashed, Err(Error::Store(_))), "{crashed:?}");
    drop((sync, space));

    let (sync, space) = up.reopen();
    assert_eq!(position(&space), before);
    assert_eq!(text(&space, "/plan"), "one");
    block_on(sync.flush()).unwrap();
    assert!(sync.status().document_errors.is_empty());
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert_eq!(text(&space, "/plan"), "three two one");
}

/// Being out of date explains nothing about another device's checkpoint.
#[test]
fn a_false_checkpoint_is_still_disputed_after_an_upgrade() {
    let up = rejected_edit();
    let there = up.there.cell().unwrap();
    block_on(super::write(&up.phone.inner, &there, Some([7; 32]))).unwrap();
    let (sync, space) = up.reopen();
    block_on(sync.flush()).unwrap();
    assert_eq!(text(&space, "/plan"), "two one");
    let (_, base, objections) = position(&space);
    assert_eq!((base, objections.len()), (None, 1));
}

/// A checkpoint written with the current rules replaces a base that the
/// server released, together with the stale tree on top of it.
#[test]
fn a_released_base_is_replaced_during_an_upgrade() {
    let up = rejected_edit();
    let cp = block_on(up.there.checkpoint_now()).unwrap();
    type_text(&block_on(up.there.doc("/plan")).unwrap(), "three ");
    block_on(up.phone.flush()).unwrap();
    up.srv.truncate(&up.id, cp.seq + 1);
    let (sync, space) = up.reopen();
    block_on(sync.flush()).unwrap();
    assert!(is_current(&space));
    let (seq, base, objections) = position(&space);
    assert_eq!((base, objections), (Some(cp.seq), Vec::new()));
    assert_eq!(seq, position(&up.there).0);
    assert_eq!(text(&space, "/plan"), "three two one");
    assert_eq!(state_hash(&space), state_hash(&up.there));
}

/// Without its log a device can judge no checkpoint, its own included.
#[test]
fn a_replica_without_its_log_keeps_working_but_writes_no_checkpoint() {
    let up = rejected_edit();
    let (sync, space) = up.reopen();
    let mut b = WriteBatch::default();
    b.delete(table::BATCH_LOG, crate::store::seq_key(&up.id, 2));
    block_on(sync.inner.db.commit(b)).unwrap();
    block_on(up.there.checkpoint_now()).unwrap();
    block_on(space.mkdir("/new")).unwrap();
    block_on(sync.flush()).unwrap();
    assert!(!is_current(&space));
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert_eq!(text(&space, "/plan"), "one");
    let refused = block_on(space.checkpoint_now());
    assert!(
        matches!(refused, Err(Error::InvalidArgument(_))),
        "{refused:?}"
    );
    let (_, base, objections) = position(&space);
    assert_eq!((base, objections), (None, Vec::new()));
}

/// The log is already verified. Only the checkpoint replay stops.
#[test]
fn a_document_stop_while_verifying_a_checkpoint_is_shown_and_retried() {
    let (srv, _store, sync, space) = laptop();
    type_text(&block_on(space.doc("/plan")).unwrap(), "one");
    block_on(sync.flush()).unwrap();
    let phone = second_device(&srv, &sync, USER);
    let there = block_on(phone.space_by_id(space.id())).unwrap();
    let cell = there.cell().unwrap();
    let cp = block_on(space.checkpoint_now()).unwrap();
    phone
        .inner
        .ckpt_seen
        .borrow_mut()
        .insert((space.id(), cp.keyring_n));
    block_on(phone.flush()).unwrap();
    phone.inner.ckpt_seen.borrow_mut().clear();
    assert_eq!(cell.rec().seq, cp.seq);
    assert_eq!(cell.rec().tree_base, None);
    {
        let _panic = fsync_document::test_engine_panic();
        let stopped = block_on(phone.flush());
        assert!(matches!(stopped, Err(Error::DocumentEngine)), "{stopped:?}");
    }
    assert!(phone.status().document_errors.contains(&space.id()));
    assert_eq!(cell.rec().objections, Vec::<u32>::new());
    assert_eq!(cell.rec().tree_base, None);
    assert_eq!(text(&there, "/plan"), "one");
    // New records neither hide the warning nor repeat the replay.
    block_on(space.mkdir("/more")).unwrap();
    block_on(sync.flush()).unwrap();
    let served = |after: u64| {
        let page = block_on(phone.inner.api.log_get(&space.id(), after, 100, None, None));
        crate::sync_loop::parse_log(&space.id(), &page.unwrap()).unwrap()
    };
    block_on(async {
        let mut st = cell.state.lock().await;
        let records = served(cp.seq);
        crate::log::apply_records(&phone.inner, &cell, &mut st, records)
            .await
            .unwrap();
    });
    assert!(cell.rec().seq > cp.seq);
    assert!(phone.status().document_errors.contains(&space.id()));
    // The background loop waits a minute before it tries again.
    block_on(crate::sync_loop::periodic(&phone.inner, false)).unwrap();
    assert_eq!(cell.rec().tree_base, None);
    srv.clock.advance(crate::config::DOCUMENT_RETRY_MS);
    block_on(crate::sync_loop::periodic(&phone.inner, false)).unwrap();
    assert!(phone.status().document_errors.is_empty());
    assert_eq!(cell.rec().tree_base.map(|b| b.seq), Some(cp.seq));
}

/// The server released every checkpoint but this one, and the log up to it.
fn retain_only(srv: &FakeServer, space: &Space, cp: &crate::CheckpointInfo) {
    let kept = cp.keyring_n;
    srv.set_tamper(move |req, resp| {
        if req.url.ends_with("/checkpoints") {
            let mut list: fsync_proto::api::Checkpoints =
                serde_json::from_slice(&resp.body).unwrap();
            list.checkpoints.retain(|c| c.keyring_n == kept);
            resp.body = serde_json::to_vec(&list).unwrap();
        }
    });
    srv.truncate(&space.id(), cp.seq + 1);
}

#[test]
fn retained_history_repair_continues_after_a_short_page() {
    use super::rules::Retained;
    use crate::document::history::Scope;
    use crate::store::seq_key;

    let (srv, _, sync, space) = laptop();
    let id = space.id();
    let cell = space.cell().unwrap();
    let from = position(&space).0;
    for i in 0..66 {
        block_on(space.mkdir(&format!("/item-{i}"))).unwrap();
        block_on(sync.flush()).unwrap();
    }
    let before = position(&space);
    assert_eq!(before.0, from + 66);
    let mut remove = WriteBatch::default();
    let mut originals = Vec::new();
    for seq in from + 1..=before.0 {
        let key = seq_key(&id, seq);
        let raw = block_on(sync.inner.db.get(table::BATCH_LOG, &key))
            .unwrap()
            .unwrap();
        remove.delete(table::BATCH_LOG, key.clone());
        originals.push((key, raw));
    }
    block_on(sync.inner.db.commit(remove)).unwrap();

    // Return just one record for the first request. The next page is
    // full and the final record must still be requested and checked.
    let first = originals[0].1.clone();
    srv.set_intercept(move |r| {
        r.url
            .contains(&format!("/log?after={from}&limit=64"))
            .then(|| crate::HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: first.clone(),
            })
    });
    let mut log = Retained::new(&cell, from, before.0, Scope::Base);
    let mut at = from;
    for count in [1, 64, 1] {
        let page = block_on(log.next(&sync.inner)).unwrap().unwrap();
        assert_eq!(page.len(), count);
        for (seq, _) in page {
            at += 1;
            assert_eq!(seq, at);
        }
    }
    assert!(block_on(log.next(&sync.inner)).unwrap().is_none());
    for (key, raw) in originals {
        assert_eq!(
            block_on(sync.inner.db.get(table::BATCH_LOG, &key)).unwrap(),
            Some(raw)
        );
    }
    assert_eq!(position(&space), before);
}

#[test]
fn a_released_base_recovers_the_damaged_tail_after_restart() {
    enum Reply {
        Complete,
        Empty,
        WrongBatch,
    }
    for reply in [Reply::Complete, Reply::Empty, Reply::WrongBatch] {
        let (srv, disk, sync, space) = laptop();
        let id = space.id();
        block_on(space.mkdir("/first")).unwrap();
        block_on(sync.flush()).unwrap();
        let old = block_on(space.checkpoint_now()).unwrap();
        let phone = second_device(&srv, &sync, USER);
        let there = block_on(phone.space_by_id(id)).unwrap();
        block_on(there.mkdir("/second")).unwrap();
        block_on(phone.flush()).unwrap();
        let kept = block_on(there.checkpoint_now()).unwrap();
        sync.inner
            .ckpt_seen
            .borrow_mut()
            .insert((id, kept.keyring_n));
        block_on(there.mkdir("/third")).unwrap();
        block_on(phone.flush()).unwrap();
        block_on(there.mkdir("/fourth")).unwrap();
        block_on(phone.flush()).unwrap();
        block_on(sync.flush()).unwrap();
        let (seq, base, _) = position(&space);
        assert_eq!(base, Some(old.seq));
        assert!(seq >= kept.seq + 2);
        assert!(is_current(&space));

        // The old checkpoint and log prefix are gone. Only the tail
        // after its replacement is still available from the server.
        let key = crate::store::seq_key(&id, seq);
        let original = block_on(sync.inner.db.get(table::BATCH_LOG, &key))
            .unwrap()
            .unwrap();
        let mut b = WriteBatch::default();
        b.put(table::BATCH_LOG, key.clone(), vec![0]);
        block_on(sync.inner.db.commit(b)).unwrap();
        retain_only(&srv, &space, &kept);
        drop((sync, space));
        block_on(there.mkdir("/fifth")).unwrap();
        block_on(phone.flush()).unwrap();
        let sync = open(&srv, &disk, USER, "laptop");
        let space = block_on(sync.space_by_id(id)).unwrap();
        block_on(space.mkdir("/local")).unwrap();

        if matches!(reply, Reply::WrongBatch) {
            // Even a well-formed page chained from the right starting
            // point has to end at this device's verified head.
            let prev = crate::store::seq_key(&id, seq - 1);
            let row = block_on(sync.inner.db.get(table::BATCH_LOG, &prev))
                .unwrap()
                .unwrap();
            let (_, head, bytes) = fsync_proto::log::split_log_record(&row).unwrap();
            let end = fsync_proto::log::log_head(&head, bytes);
            let wrong = fsync_proto::log::log_record_bytes(seq, &end, bytes);
            srv.set_intercept(move |r| {
                r.url
                    .contains(&format!("/log?after={}&", seq - 1))
                    .then(|| crate::host::HttpResponse {
                        status: 200,
                        headers: Vec::new(),
                        body: wrong.clone(),
                    })
            });
            let cell = space.cell().unwrap();
            let before = cell.rec();
            let result = block_on(crate::sync_loop::catch_up(&sync.inner, &cell));
            assert!(matches!(result, Err(Error::Tamper(_))), "{result:?}");
            assert_eq!(cell.rec().head, before.head);
            assert_eq!(position(&space), (seq, Some(old.seq), vec![]));
            assert_eq!(
                block_on(sync.inner.db.get(table::BATCH_LOG, &key)).unwrap(),
                Some(vec![0])
            );
            continue;
        }
        if matches!(reply, Reply::Empty) {
            // A successful response with no records is not a repair.
            srv.set_intercept(move |r| {
                r.url
                    .contains(&format!("/log?after={}&", seq - 1))
                    .then(|| crate::host::HttpResponse {
                        status: 200,
                        headers: Vec::new(),
                        body: Vec::new(),
                    })
            });
            let _ = block_on(sync.flush());
            assert!(sync.status().history_incomplete.contains(&id));
            assert_eq!(position(&space), (seq, Some(old.seq), vec![]));
            assert!(!block_on(space.pending()).unwrap().is_empty());
            srv.set_intercept(|_| None);
        }

        block_on(sync.flush()).unwrap();
        assert_eq!(position(&space).1, Some(kept.seq));
        assert_eq!(
            block_on(sync.inner.db.get(table::BATCH_LOG, &key)).unwrap(),
            Some(original)
        );
        assert!(is_current(&space));
        assert!(sync.status().history_incomplete.is_empty());
        assert!(block_on(space.pending()).unwrap().is_empty());
        assert!(block_on(space.node("/fourth")).unwrap().is_some());
        assert!(block_on(space.node("/fifth")).unwrap().is_some());
        block_on(phone.flush()).unwrap();
        assert!(block_on(there.node("/local")).unwrap().is_some());
        assert_eq!(state_hash(&space), state_hash(&there));
    }
}

/// Another device judged an edit differently and wrote its own checkpoint.
/// The edit is below the base here, so no replay ever looks at it again.
#[test]
fn text_in_a_released_base_stays_readable_when_its_replacement_lacks_it() {
    for truncated in [false, true] {
        let (srv, _store, sync, space) = laptop();
        let doc = block_on(space.doc("/plan")).unwrap();
        let same = block_on(space.doc("/same")).unwrap();
        type_text(&doc, "one");
        type_text(&same, "untouched");
        block_on(sync.flush()).unwrap();
        let phone = second_device(&srv, &sync, USER);
        let there = block_on(phone.space_by_id(space.id())).unwrap();
        type_text(&doc, "two ");
        let update = queued(&space);
        block_on(sync.flush()).unwrap();
        let released = block_on(space.checkpoint_now()).unwrap();
        assert_eq!(position(&space).1, Some(released.seq));

        test_reject(update);
        block_on(phone.flush()).unwrap();
        assert_eq!(position(&there).2, [released.keyring_n]);
        type_text(&block_on(there.doc("/same")).unwrap(), "still ");
        let kept = block_on(there.checkpoint_now()).unwrap();
        test_reject(Vec::new());
        assert_eq!(text(&there, "/plan"), "one");
        if !truncated {
            // This device saw the log, but not the checkpoint.
            let seen = (space.id(), kept.keyring_n);
            sync.inner.ckpt_seen.borrow_mut().insert(seen);
            block_on(sync.flush()).unwrap();
            assert!(position(&space).0 >= kept.seq);
            sync.inner.ckpt_seen.borrow_mut().clear();
        }
        assert!(is_current(&space));
        assert_eq!(text(&space, "/plan"), "two one");
        retain_only(&srv, &space, &kept);
        block_on(sync.flush()).unwrap();
        assert_eq!(position(&space).1, Some(kept.seq), "{truncated}");
        assert_eq!(text(&space, "/plan"), "one");
        assert_eq!(state_hash(&space), state_hash(&there));

        srv.set_intercept(|r| panic!("a local version used the network: {}", r.url));
        assert_eq!(block_on(doc.tags()).unwrap(), ["Before update"]);
        let old = block_on(doc.at_tag("Before update")).unwrap();
        assert_eq!(old.text(), "two one");
        // The replacement has everything that this device had here.
        assert_eq!(text(&space, "/same"), "still untouched");
        assert_eq!(block_on(same.tags()).unwrap(), Vec::<String>::new());
        srv.set_intercept(|_| None);
    }
}

/// The comparison only decides about a private copy. It cannot stop a space.
#[test]
fn an_old_copy_that_does_not_open_is_kept_and_does_not_block_the_rebuild() {
    let (srv, store, sync, space) = laptop();
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one");
    block_on(sync.flush()).unwrap();
    let long = "two ".repeat(50_000);
    type_text(&doc, &long);
    let update = queued(&space);
    block_on(sync.flush()).unwrap();
    as_older_build(&space);
    drop((doc, sync));
    test_reject(update);
    let sync = open(&srv, &store, USER, "laptop");
    let space = block_on(sync.space_by_id(space.id())).unwrap();
    {
        // Enough for the document without the long edit only.
        let _small = fsync_document::test_memory_budget(100_000);
        assert!(matches!(
            block_on(async { space.doc("/plan").await?.read().await }),
            Err(Error::DocumentMemory)
        ));
        block_on(sync.flush()).unwrap();
        assert!(is_current(&space));
        assert_eq!(text(&space, "/plan"), "one");
    }
    test_reject(Vec::new());
    let doc = block_on(space.doc("/plan")).unwrap();
    let old = block_on(doc.at_tag("Before update")).unwrap();
    assert_eq!(old.text(), long + "one");
}

/// The old build refused this device's own edits after they were sent, and
/// kept them for recovery. One of them is in the document again.
#[test]
fn an_edit_that_is_valid_again_is_no_longer_listed_as_a_conflict() {
    for cut in [false, true] {
        let (srv, store, sync, space) = laptop();
        for path in ["/plan", "/other", "/trashed"] {
            type_text(&block_on(space.doc(path)).unwrap(), "one");
        }
        block_on(sync.flush()).unwrap();
        let mut updates = Vec::new();
        for path in ["/plan", "/other", "/trashed"] {
            type_text(&block_on(space.doc(path)).unwrap(), "two ");
            updates.extend(queued(&space));
            // It is valid when it leaves. The reply gets lost, and what the
            // old build finds in the log is too much for it by then.
            let before = srv.log_len(&space.id());
            let (log, id) = (srv.clone(), space.id());
            srv.set_break_after(move |_| log.log_len(&id) > before);
            assert!(matches!(block_on(sync.flush()), Err(Error::Offline)));
            srv.set_break_after(|_| false);
            test_reject(updates.clone());
            block_on(sync.flush()).unwrap();
            test_reject(Vec::new());
        }
        assert_eq!(text(&space, "/plan"), "one");
        let held = block_on(space.pending()).unwrap();
        assert_eq!(held.len(), 3);
        for write in &held {
            assert_eq!(write.blocked.as_ref().unwrap().as_str(), "write_conflict");
        }
        test_reject(updates.clone());
        let trashed = block_on(space.node("/trashed")).unwrap().unwrap();
        block_on(trashed.delete()).unwrap();
        if cut {
            // The content was copied into a history without this edit. Refuse
            // the checkpoint after it, so that the replay starts before.
            let refuse = |part: &'static str| {
                srv.set_intercept(move |r| {
                    r.url.contains(part).then(|| crate::HttpResponse {
                        status: 503,
                        headers: Vec::new(),
                        body: Vec::new(),
                    })
                });
            };
            refuse("/chunks/");
            crate::document::verification_tests::grant_without_history(&srv, &sync, &space);
            refuse("/v1/keyring");
            block_on(space.mkdir("/after")).unwrap();
        }
        block_on(sync.flush()).unwrap();
        srv.set_intercept(|_| None);
        assert_eq!(position(&space).1, None);
        as_older_build(&space);
        drop((trashed, sync));

        // These rules still refuse the edit of the second document.
        test_reject(vec![updates[1].clone()]);
        let sync = open(&srv, &store, USER, "laptop");
        let space = block_on(sync.space_by_id(space.id())).unwrap();
        let mut events = sync.events();
        block_on(sync.flush()).unwrap();
        assert_eq!((cut, text(&space, "/plan")), (cut, "two one".into()));
        assert_eq!(text(&space, "/other"), "one");
        let left = block_on(space.pending()).unwrap();
        // Text in Trash is not in anyone's view, so its copy stays as well.
        let ids: Vec<_> = left.iter().map(|w| w.intent).collect();
        assert_eq!(ids, [held[1].intent, held[2].intent], "{cut}");
        assert_eq!(sync.status().blocked.len(), 2);
        let settled = std::iter::from_fn(|| events.try_next())
            .filter(|e| matches!(e, crate::Event::WriteCommitted { intent, .. } if *intent == held[0].intent))
            .count();
        assert_eq!(settled, 1);
        assert!(matches!(
            block_on(sync.pending_document(space.id(), held[0].intent)),
            Err(Error::NotFound)
        ));
        let draft = block_on(sync.pending_document(space.id(), held[1].intent)).unwrap();
        assert_eq!(draft.text(), "two one");
        test_reject(Vec::new());
    }
}

/// A build without the cost limit let one history grow past anything this one
/// writes, and it is the base now. New edits end there, not the whole sync.
#[test]
fn a_history_over_the_cost_limit_takes_no_edits_and_blocks_nothing() {
    for cold in [false, true] {
        let (srv, _store, sync, space) = laptop();
        let healthy = block_on(sync.create_space("healthy")).unwrap();
        let doc = block_on(space.doc("/plan")).unwrap();
        // A long history of very little text.
        let retype: Vec<_> = (0..200)
            .map(|i| Edit::Splice {
                at: 0,
                delete: usize::from(i > 0),
                insert: "x".into(),
            })
            .collect();
        block_on(doc.edit(&retype)).unwrap();
        block_on(sync.flush()).unwrap();
        block_on(space.checkpoint_now()).unwrap();
        let phone = second_device(&srv, &sync, USER);
        let there = block_on(phone.space_by_id(space.id())).unwrap();
        type_text(&block_on(there.doc("/plan")).unwrap(), "late ");
        block_on(there.mkdir("/after")).unwrap();
        block_on(phone.flush()).unwrap();
        let elsewhere = block_on(phone.space_by_id(healthy.id())).unwrap();
        block_on(elsewhere.mkdir("/photos")).unwrap();
        block_on(phone.flush()).unwrap();
        if cold {
            // Only the snapshot of the checkpoint is left.
            let mut b = WriteBatch::default();
            for (key, _) in
                block_on(sync.inner.db.scan_prefix(table::DOCUMENT, &space.id().0)).unwrap()
            {
                b.delete(table::DOCUMENT, key);
            }
            block_on(sync.inner.db.commit(b)).unwrap();
        }

        let limit = fsync_document::test_max_cost(3_000);
        let mut events = sync.events();
        block_on(sync.flush()).unwrap();
        assert!(
            std::iter::from_fn(|| events.try_next())
                .any(|e| matches!(e, crate::Event::FaultyOp { space: s, .. } if s == space.id()))
        );
        assert!(block_on(space.node("/after")).unwrap().is_some());
        assert!(block_on(healthy.node("/photos")).unwrap().is_some());
        assert!(sync.status().document_errors.is_empty());
        // It can be read and copied, but not edited.
        assert_eq!(text(&space, "/plan"), "x");
        let edit = [Edit::Splice {
            at: 0,
            delete: 0,
            insert: "y".into(),
        }];
        assert!(matches!(
            block_on(doc.edit(&edit)),
            Err(Error::InvalidArgument(_))
        ));
        // Sharing without history starts it over with the text it has.
        crate::document::verification_tests::grant_without_history(&srv, &sync, &space);
        block_on(sync.flush()).unwrap();
        assert_eq!(text(&space, "/plan"), "x");
        block_on(doc.edit(&edit)).unwrap();
        block_on(sync.flush()).unwrap();
        assert_eq!(text(&space, "/plan"), "yx");
        let base = position(&space).1.unwrap();
        srv.truncate(&space.id(), base + 1);
        let fresh = second_device(&srv, &sync, USER);
        let anew = block_on(fresh.space_by_id(space.id())).unwrap();
        assert_eq!(position(&anew), position(&space));
        assert_eq!(state_hash(&anew), state_hash(&space));
        drop(limit);
    }
}

/// Each attempt can read the whole log. Pulls and uploads must not repeat it,
/// and someone who looks can see what is wrong.
#[test]
fn a_rebuild_that_lacks_an_object_waits_longer_after_each_attempt() {
    // The old build had no use for the snapshot of a state it did not have.
    let up = rejected_edit_then(|there| {
        block_on(async { there.doc("/plan").await?.tag("draft").await }).unwrap();
    });
    // Verification of a later checkpoint also needs the missing history.
    block_on(up.there.checkpoint_now()).unwrap();
    let (sync, space) = up.reopen();
    let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = attempts.clone();
    let gone = std::rc::Rc::new(std::cell::Cell::new(true));
    let missing = gone.clone();
    up.srv.set_intercept(move |r| {
        (missing.get() && r.url.contains("/chunks/read")).then(|| {
            count.set(count.get() + 1);
            let problem = fsync_proto::Problem::new(fsync_proto::ErrorCode::NotFound, "gone");
            crate::HttpResponse {
                status: problem.status,
                headers: Vec::new(),
                body: serde_json::to_vec(&problem).unwrap(),
            }
        })
    });
    let cell = space.cell().unwrap();
    block_on(sync.flush()).unwrap();
    let first = attempts.get();
    assert!(first > 0);
    for name in ["/a", "/b", "/c"] {
        block_on(space.mkdir(name)).unwrap();
        block_on(sync.flush()).unwrap();
    }
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert_eq!(attempts.get(), first);
    assert!(sync.status().history_incomplete.contains(&up.id));
    assert!(sync.status().document_errors.is_empty());
    assert_eq!(text(&space, "/plan"), "one");

    let wait = || {
        up.srv.clock.advance(crate::config::DOCUMENT_RETRY_MS);
        let before = attempts.get();
        block_on(sync.flush()).unwrap();
        attempts.get() - before
    };
    let one = wait();
    assert!(one > 0);
    // Two minutes after the second attempt.
    assert_eq!(wait(), 0);
    assert_eq!(wait(), one);
    // Asking for a checkpoint does not wait.
    assert!(matches!(
        block_on(space.checkpoint_now()),
        Err(Error::InvalidArgument(_))
    ));
    assert_eq!(attempts.get(), first + 3 * one);
    gone.set(false);
    let cp = block_on(space.checkpoint_now()).unwrap();
    assert!(sync.status().history_incomplete.is_empty());
    assert!(cell.rules_current.get());
    assert_eq!(position(&space), (cp.seq, Some(cp.seq), Vec::new()));
    assert_eq!(text(&space, "/plan"), "two one");
}

/// A damaged record of one upgraded space is no reason to stop the others.
#[test]
fn a_damaged_local_log_does_not_stop_other_spaces() {
    let up = rejected_edit();
    // Verification of a later checkpoint also needs the missing history.
    block_on(up.there.checkpoint_now()).unwrap();
    let (sync, space) = up.reopen();
    let healthy = block_on(up.phone.create_space("healthy")).unwrap();
    block_on(healthy.mkdir("/photos")).unwrap();
    block_on(up.phone.flush()).unwrap();
    let mut b = WriteBatch::default();
    b.put(table::BATCH_LOG, crate::store::seq_key(&up.id, 2), vec![0]);
    block_on(sync.inner.db.commit(b)).unwrap();
    block_on(space.mkdir("/new")).unwrap();
    block_on(sync.flush()).unwrap();
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert!(sync.status().history_incomplete.contains(&up.id));
    let here = block_on(sync.space_by_id(healthy.id())).unwrap();
    assert!(block_on(here.node("/photos")).unwrap().is_some());
}

// A current rules marker says which rules produced the tree. It cannot
// tell us that all the retained records are still readable.
#[test]
fn damage_before_a_checkpoint_only_defers_that_spaces_history() {
    damaged_history(false);
}

#[test]
fn damage_after_a_checkpoint_only_defers_that_spaces_history() {
    damaged_history(true);
}

fn damaged_history(suffix: bool) {
    let (srv, disk, sync, space) = laptop();
    block_on(space.mkdir("/first")).unwrap();
    block_on(sync.flush()).unwrap();
    let phone = second_device(&srv, &sync, USER);
    let there = block_on(phone.space_by_id(space.id())).unwrap();
    let cp = block_on(there.checkpoint_now()).unwrap();
    // Delay verification until there are records on both sides of the checkpoint.
    let seen = (space.id(), cp.keyring_n);
    sync.inner.ckpt_seen.borrow_mut().insert(seen);
    block_on(there.mkdir("/second")).unwrap();
    block_on(phone.flush()).unwrap();
    block_on(sync.flush()).unwrap();
    let (seq, base, _) = position(&space);
    assert!(seq > cp.seq);
    assert_eq!(base, None);
    assert!(is_current(&space));
    let key = crate::store::seq_key(&space.id(), if suffix { seq } else { cp.seq });
    let original = block_on(sync.inner.db.get(table::BATCH_LOG, &key))
        .unwrap()
        .unwrap();
    let replace = |sync: &Sync, bytes| {
        let mut b = WriteBatch::default();
        b.put(table::BATCH_LOG, key.clone(), bytes);
        block_on(sync.inner.db.commit(b)).unwrap();
    };
    replace(&sync, vec![0]);
    sync.inner.ckpt_seen.borrow_mut().remove(&seen);
    let healthy = block_on(phone.create_space("healthy")).unwrap();
    block_on(healthy.mkdir("/photos")).unwrap();
    block_on(phone.flush()).unwrap();
    block_on(sync.flush()).unwrap();
    assert_eq!(position(&space), (seq, None, vec![]));
    assert!(!sync.inner.ckpt_seen.borrow().contains(&seen));
    assert!(sync.status().history_incomplete.contains(&space.id()));
    assert!(block_on(space.node("/second")).unwrap().is_some());
    let other = block_on(sync.space_by_id(healthy.id())).unwrap();
    assert!(block_on(other.node("/photos")).unwrap().is_some());
    block_on(space.mkdir("/third")).unwrap();
    block_on(sync.flush()).unwrap();
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert!(matches!(
        block_on(space.checkpoint_now()),
        Err(Error::InvalidArgument(_))
    ));

    // Reopening must not lose the need to repair, even after a new write.
    let id = space.id();
    drop((space, other, sync));
    let sync = open(&srv, &disk, USER, "laptop");
    let space = block_on(sync.space_by_id(id)).unwrap();
    assert!(!is_current(&space));
    block_on(sync.flush()).unwrap();
    assert!(sync.status().history_incomplete.contains(&id));
    assert_eq!(position(&space).1, None);

    // Retry the same checkpoint after backoff, not on every flush.
    replace(&sync, original);
    block_on(sync.flush()).unwrap();
    assert!(sync.status().history_incomplete.contains(&id));
    assert_eq!(position(&space).1, None);
    srv.clock.advance(60 * 60_000);
    block_on(sync.flush()).unwrap();
    assert_eq!(position(&space).1, Some(cp.seq));
    assert!(sync.status().history_incomplete.is_empty());
    assert!(block_on(space.node("/third")).unwrap().is_some());
}

#[test]
fn a_cancelled_verification_rechecks_the_checkpoint_after_repair() {
    use crate::testing::{CountingStore, TestIdTokens, config};
    let (srv, disk, sync, space) = laptop();
    block_on(space.mkdir("/first")).unwrap();
    block_on(sync.flush()).unwrap();
    let phone = second_device(&srv, &sync, USER);
    let id = space.id();
    drop((sync, space));
    let there = block_on(phone.space_by_id(id)).unwrap();
    let cp = block_on(there.checkpoint_now()).unwrap();

    let store = CountingStore {
        inner: disk,
        ..Default::default()
    };
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new(USER));
    let sync = block_on(Sync::open(config("laptop"), host)).unwrap();
    let space = block_on(sync.space_by_id(id)).unwrap();
    let key = crate::store::seq_key(&id, cp.seq);
    let original = block_on(sync.inner.db.get(table::BATCH_LOG, &key))
        .unwrap()
        .unwrap();
    let mut b = WriteBatch::default();
    b.delete(table::BATCH_LOG, key.clone());
    block_on(sync.inner.db.commit(b)).unwrap();

    // IndexedDB has removed the marker, but its callback never arrived.
    store.delay_tree_reply.set(true);
    let marker = super::rules::key(&id);
    block_on(async {
        let mut flush = Box::pin(sync.flush());
        for _ in 0..2000 {
            assert!(futures::poll!(&mut flush).is_pending());
            if sync
                .inner
                .db
                .get(table::META, &marker)
                .await
                .unwrap()
                .is_none()
            {
                return;
            }
        }
        panic!("verification did not clear the marker");
    });
    store.delay_tree_reply.set(false);
    block_on(sync.flush()).unwrap();
    assert!(sync.status().history_incomplete.contains(&id));
    assert_eq!(position(&space).1, None);

    let mut b = WriteBatch::default();
    b.put(table::BATCH_LOG, key, original);
    block_on(sync.inner.db.commit(b)).unwrap();
    srv.clock.advance(60 * 60_000);

    // Now drop the completion of the successful repair. The next
    // refresh must clear the warning before any checkpoint is applied.
    store.delay_tree_reply.set(true);
    block_on(async {
        let cell = space.cell().unwrap();
        let mut st = cell.state.lock().await;
        let mut repair = Box::pin(super::rules::refresh(&sync.inner, &cell, &mut st, false));
        assert!(futures::poll!(&mut repair).is_pending());
        drop(repair);
        assert!(
            sync.inner
                .db
                .get(table::META, &marker)
                .await
                .unwrap()
                .is_some()
        );
        store.delay_tree_reply.set(false);
        assert!(
            super::rules::refresh(&sync.inner, &cell, &mut st, false)
                .await
                .unwrap()
        );
    });
    assert!(sync.status().history_incomplete.is_empty());
    block_on(sync.flush()).unwrap();
    assert_eq!(position(&space).1, Some(cp.seq));
    assert!(sync.status().history_incomplete.is_empty());
}

/// The log is verified up to its end. Only the checkpoint is not.
#[test]
fn edits_are_sent_while_a_checkpoint_replay_is_stopped() {
    let (srv, store, sync, space) = laptop();
    type_text(&block_on(space.doc("/plan")).unwrap(), "one");
    block_on(sync.flush()).unwrap();
    let phone = second_device(&srv, &sync, USER);
    let there = block_on(phone.space_by_id(space.id())).unwrap();
    let cp = block_on(there.checkpoint_now()).unwrap();
    let seen = (space.id(), cp.keyring_n);
    sync.inner.ckpt_seen.borrow_mut().insert(seen);
    block_on(sync.flush()).unwrap();
    assert_eq!(position(&space).1, None);
    block_on(space.mkdir("/queued")).unwrap();
    drop(sync);

    let sync = open(&srv, &store, USER, "laptop");
    let space = block_on(sync.space_by_id(space.id())).unwrap();
    {
        let _panic = fsync_document::test_engine_panic();
        let stopped = block_on(sync.flush());
        assert!(matches!(stopped, Err(Error::DocumentEngine)), "{stopped:?}");
        assert!(block_on(space.pending()).unwrap().is_empty());
        assert!(sync.status().document_errors.contains(&space.id()));
    }
    // It would succeed now, but uploads do not repeat the replay.
    block_on(space.mkdir("/next")).unwrap();
    let mut retries = crate::retry::Backoff::new();
    let cell = space.cell().unwrap();
    block_on(crate::outbox::flush_space(&sync.inner, &cell, &mut retries)).unwrap();
    assert!(block_on(space.pending()).unwrap().is_empty());
    block_on(crate::sync_loop::catch_up(&sync.inner, &cell)).unwrap();
    assert_eq!(position(&space).1, None);
    assert!(sync.status().document_errors.contains(&space.id()));
    // Someone who asks for a sync does not have to wait.
    block_on(sync.flush()).unwrap();
    assert_eq!(position(&space).1, Some(cp.seq));
    assert!(sync.status().document_errors.is_empty());
    block_on(phone.flush()).unwrap();
    assert!(block_on(there.node("/queued")).unwrap().is_some());
}

/// On the web the transaction ends even if nobody waits for it any more.
#[test]
fn a_rebuild_that_is_dropped_while_it_commits_continues_from_the_store() {
    use crate::testing::{CountingStore, TestIdTokens, config};
    let (srv, disk, sync, space) = laptop();
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one");
    block_on(sync.flush()).unwrap();
    // No document needs a snapshot according to the old position.
    block_on(space.checkpoint_now()).unwrap();
    let phone = second_device(&srv, &sync, USER);
    let there = block_on(phone.space_by_id(space.id())).unwrap();
    type_text(&block_on(there.doc("/plan")).unwrap(), "two ");
    let update = queued(&there);
    block_on(phone.flush()).unwrap();
    test_reject(update);
    block_on(sync.flush()).unwrap();
    test_reject(Vec::new());
    as_older_build(&space);
    drop((doc, sync));

    let store = CountingStore {
        inner: disk,
        ..Default::default()
    };
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new(USER));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    let space = block_on(sync.space_by_id(space.id())).unwrap();
    assert_eq!(text(&space, "/plan"), "one");
    let cell = space.cell().unwrap();
    store.delay_tree_reply.set(true);
    block_on(async {
        let mut flush = Box::pin(sync.flush());
        for _ in 0..2000 {
            assert!(futures::poll!(&mut flush).is_pending());
            if cell.commit_open.get() {
                break;
            }
        }
        assert!(cell.commit_open.get());
    });
    store.delay_tree_reply.set(false);
    // Offline readers continue from the store as well.
    srv.set_intercept(|r| panic!("a local read used the network: {}", r.url));
    assert_eq!(text(&space, "/plan"), "two one");
    srv.set_intercept(|_| None);
    assert_eq!(state_hash(&space), state_hash(&there));

    // The same can happen to records. They must not be applied twice.
    let before = cell.rec().seq;
    type_text(&block_on(there.doc("/plan")).unwrap(), "three ");
    block_on(phone.flush()).unwrap();
    store.delay_log_reply.set(true);
    block_on(async {
        let mut flush = Box::pin(sync.flush());
        for _ in 0..2000 {
            assert!(futures::poll!(&mut flush).is_pending());
            if store.log_waiting.get() {
                break;
            }
        }
        assert!(store.log_waiting.get());
    });
    store.delay_log_reply.set(false);
    assert_eq!(cell.rec().seq, before);
    assert_eq!(text(&space, "/plan"), "three two one");
    assert!(cell.rec().seq > before);
    let cp = block_on(space.checkpoint_now()).unwrap();
    assert_eq!(position(&space), (cp.seq, Some(cp.seq), Vec::new()));
    srv.truncate(&space.id(), cp.seq + 1);
    let fresh = second_device(&srv, &sync, USER);
    let anew = block_on(fresh.space_by_id(space.id())).unwrap();
    assert_eq!(text(&anew, "/plan"), "three two one");
    assert_eq!(state_hash(&anew), state_hash(&space));
}
