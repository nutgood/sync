//! Scheduled checkpoints finish while uploads and edits continue, and never
//! make the sync loop wait for the outbox worker.
use super::*;
use crate::Space;
use crate::document::{Document, Edit};
use crate::host::Method;
use crate::objects::tests::setup;
use crate::testing::fake::FakeServer;
use crate::testing::flows::{problem_resp, second_device};
use pollster::block_on;
use std::cell::Cell;
use std::task::Poll;

const DAY: u64 = 86_400_001;

fn type_text(doc: &Document, text: &str) {
    block_on(doc.edit(&[Edit::Splice {
        at: 0,
        delete: 0,
        insert: text.into(),
    }]))
    .unwrap();
}

fn put(space: &Space, path: &str, bytes: Vec<u8>) {
    let source = crate::PutSource::Bytes(bytes);
    block_on(space.put(path, source, crate::PutOptions::default())).unwrap();
}

/// Only the background worker, never the settling path of `flush()`.
fn worker_pass(sync: &crate::Sync) {
    block_on(flush_all(&sync.inner, &mut FlushRetries::new())).unwrap();
}

/// The cadence elapsed and so did the jitter.
fn overdue(srv: &FakeServer, sync: &crate::Sync, space: &Space) -> Rc<SpaceCell> {
    srv.clock.advance(DAY);
    let cell = sync.inner.space_cell(&space.id()).unwrap();
    assert!(crate::checkpoint::due(&sync.inner, &cell.rec()));
    sync.inner.ckpt_due.borrow_mut().insert(space.id(), 0);
    cell
}

fn due(sync: &crate::Sync, cell: &SpaceCell) -> bool {
    crate::checkpoint::due(&sync.inner, &cell.rec())
}

fn snapshots_queued(sync: &crate::Sync, cell: &SpaceCell) -> usize {
    block_on(crate::outbox::active_intents(&sync.inner, &cell.id))
        .unwrap()
        .iter()
        .filter(|i| i.ops.iter().any(crate::document::is_snapshot))
        .count()
}

/// Everything must finish while someone else holds the outbox.
fn finishes_during_upload(cell: &SpaceCell, work: impl Future<Output = Result<(), Error>>) {
    block_on(async {
        let _upload = cell.outbox.lock().await;
        let mut work = Box::pin(work);
        for _ in 0..1000 {
            if let Poll::Ready(r) = futures::poll!(&mut work) {
                return r.unwrap();
            }
        }
        panic!("waited for the outbox");
    });
}

#[test]
fn blocked_upload_does_not_stop_a_due_checkpoint() {
    let (srv, sync, space) = setup("ckpt-blocked@example.org");
    block_on(space.mkdir("/before")).unwrap();
    block_on(sync.flush()).unwrap();
    srv.set_quota(Some(0));
    put(&space, "/big", vec![7; 300_000]);
    worker_pass(&sync);
    assert_eq!(sync.status().blocked.len(), 1);
    let cell = overdue(&srv, &sync, &space);
    // Checkpoint pages need space too, so only the file stays refused.
    srv.set_quota(None);
    block_on(periodic(&sync.inner)).unwrap();
    assert!(!due(&sync, &cell));
    assert_eq!(cell.rec().last_ckpt.unwrap().seq, cell.rec().seq);
    assert_eq!(sync.status().blocked.len(), 1);
}

#[test]
fn running_upload_does_not_stop_a_due_checkpoint() {
    let (srv, sync, space) = setup("ckpt-upload@example.org");
    let doc = block_on(space.doc("/plan")).unwrap();
    block_on(sync.flush()).unwrap();
    put(&space, "/big", vec![7; 300_000]);
    // Queued behind the file and not part of the verified tree yet.
    type_text(&doc, "draft");
    let cell = overdue(&srv, &sync, &space);
    finishes_during_upload(&cell, periodic(&sync.inner));
    assert!(!due(&sync, &cell));
    assert_eq!(snapshots_queued(&sync, &cell), 0);
    block_on(sync.flush()).unwrap();
    assert_eq!(sync.status().pending_batches, 0);
    assert_eq!(block_on(doc.read()).unwrap().text(), "draft");
}

#[test]
fn snapshot_waits_for_queued_edits_without_blocking_the_loop() {
    let (srv, sync, space) = setup("ckpt-behind@example.org");
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one ");
    worker_pass(&sync);
    put(&space, "/big", vec![7; 300_000]);
    type_text(&doc, "two ");
    let cell = overdue(&srv, &sync, &space);
    finishes_during_upload(&cell, periodic(&sync.inner));
    // A snapshot behind that edit would already be stale once it lands.
    assert_eq!(snapshots_queued(&sync, &cell), 0);
    assert!(due(&sync, &cell));
    worker_pass(&sync);
    block_on(periodic(&sync.inner)).unwrap();
    assert_eq!(snapshots_queued(&sync, &cell), 1);
    worker_pass(&sync);
    assert!(!due(&sync, &cell));
}

#[test]
fn checkpoint_lands_before_the_next_queued_edit() {
    let (srv, sync, space) = setup("ckpt-typing@example.org");
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one ");
    worker_pass(&sync);
    let cell = overdue(&srv, &sync, &space);
    block_on(crate::checkpoint::tick(
        &sync.inner,
        &cell,
        Mode::Background,
    ))
    .unwrap();
    assert_eq!(snapshots_queued(&sync, &cell), 1);
    // More typing while the snapshot uploads makes the document unsafe
    // again in this very pass.
    type_text(&doc, "two ");
    worker_pass(&sync);
    assert!(!due(&sync, &cell));
    let rec = cell.rec();
    assert_eq!(rec.last_ckpt.unwrap().seq + 1, rec.seq);
    assert_eq!(sync.status().pending_batches, 0);
    assert_eq!(block_on(doc.read()).unwrap().text(), "two one ");
}

#[test]
fn many_documents_checkpoint_in_one_pass() {
    let (srv, sync, space) = setup("ckpt-many@example.org");
    for i in 0..35 {
        type_text(&block_on(space.doc(&format!("/d{i}"))).unwrap(), "text");
    }
    worker_pass(&sync);
    let cell = overdue(&srv, &sync, &space);
    let before = cell.rec().seq;
    block_on(crate::checkpoint::tick(
        &sync.inner,
        &cell,
        Mode::Background,
    ))
    .unwrap();
    worker_pass(&sync);
    assert!(!due(&sync, &cell));
    // 16 + 16 + 3
    assert_eq!(cell.rec().seq, before + 3);
}

#[test]
fn stale_snapshots_are_not_uploaded_on_every_push() {
    let email = "ckpt-stale@example.org";
    let (srv, sync, space) = setup(email);
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "start ");
    block_on(sync.flush()).unwrap();
    let remote = second_device(&srv, &sync, email);
    let peer = block_on(remote.space_by_id(space.id())).unwrap();
    let theirs = block_on(peer.doc("/plan")).unwrap();
    let cell = overdue(&srv, &sync, &space);
    let mut staged = 0;
    for _ in 0..8 {
        block_on(after_push(&sync.inner, &space.id())).unwrap();
        staged += snapshots_queued(&sync, &cell);
        // The other device always gets its edit in first.
        type_text(&theirs, "x");
        worker_pass(&remote);
        worker_pass(&sync);
        assert_eq!(snapshots_queued(&sync, &cell), 0);
    }
    assert_eq!(staged, 1);
    assert!(due(&sync, &cell));
    srv.clock.advance(crate::config::TICK_MS);
    block_on(periodic(&sync.inner)).unwrap();
    worker_pass(&sync);
    assert!(!due(&sync, &cell));
}

#[test]
fn an_unaccepted_snapshot_is_not_sent_again() {
    let (srv, sync, space) = setup("ckpt-refused@example.org");
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "text");
    worker_pass(&sync);
    let cell = overdue(&srv, &sync, &space);
    let tick = || {
        sync.inner.ckpt_due.borrow_mut().insert(space.id(), 0);
        block_on(crate::checkpoint::tick(
            &sync.inner,
            &cell,
            Mode::Background,
        ))
        .unwrap();
    };
    let row = || {
        block_on(crate::outbox::active_intents(&sync.inner, &cell.id))
            .unwrap()
            .remove(0)
    };
    tick();
    // As if its batch had been verified without an effect.
    let mut b = WriteBatch::default();
    b.delete(table::OUTBOX, crate::store::outbox_key(&cell.id, row().id));
    block_on(sync.inner.db.commit(b)).unwrap();
    for _ in 0..3 {
        srv.clock.advance(crate::config::TICK_MS);
        tick();
        assert_eq!(snapshots_queued(&sync, &cell), 0);
    }
    // A new edit is a new state, and an explicit cancel is no refusal.
    type_text(&doc, "more ");
    worker_pass(&sync);
    tick();
    let id = row().id;
    block_on(crate::outbox::cancel(&sync.inner, &cell, id)).unwrap();
    tick();
    assert_eq!(snapshots_queued(&sync, &cell), 1);
    worker_pass(&sync);
    assert!(!due(&sync, &cell));
}

#[test]
fn explicit_flush_finishes_the_checkpoint_and_its_snapshots() {
    for fail in [false, true] {
        let (srv, sync, space) = setup("ckpt-flush@example.org");
        let doc = block_on(space.doc("/plan")).unwrap();
        block_on(sync.flush()).unwrap();
        type_text(&doc, "text");
        let cell = overdue(&srv, &sync, &space);
        let failed = Rc::new(Cell::new(!fail));
        let once = failed.clone();
        srv.set_intercept(move |r| {
            (r.method == Method::Put && r.url.contains("/chunks") && !once.replace(true))
                .then(|| problem_resp(ErrorCode::Unavailable))
        });
        block_on(sync.flush()).unwrap();
        assert!(failed.get());
        assert_eq!(sync.status().pending_batches, 0);
        assert!(!due(&sync, &cell));
    }
}

#[test]
fn explicit_flush_returns_with_a_snapshot_behind_a_blocked_write() {
    let (srv, sync, space) = setup("ckpt-flush-blocked@example.org");
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "text");
    worker_pass(&sync);
    srv.set_quota(Some(0));
    put(&space, "/big", vec![7; 300_000]);
    worker_pass(&sync);
    let cell = overdue(&srv, &sync, &space);
    for _ in 0..2 {
        block_on(sync.flush()).unwrap();
        assert!(due(&sync, &cell));
        assert_eq!(snapshots_queued(&sync, &cell), 1);
    }
    srv.set_quota(None);
    block_on(crate::outbox::unblock_quota(&sync.inner)).unwrap();
    sync.inner.ckpt_due.borrow_mut().insert(space.id(), 0);
    block_on(sync.flush()).unwrap();
    assert!(!due(&sync, &cell));
    assert_eq!(sync.status().pending_batches, 0);
}

fn duties(sync: &crate::Sync, space: &Space) -> usize {
    block_on(sync.inner.db.scan_prefix(table::BREAK_DUTY, &space.id().0))
        .unwrap()
        .len()
}

#[test]
fn history_break_finishes_in_the_background() {
    use crate::invites::tests::{invitee, opts};
    let (srv, sync, space) = setup("ckpt-break@example.org");
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "secret ");
    block_on(sync.flush()).unwrap();
    let options = opts("reader@example.org", false, crate::Delivery::SelfDelivered);
    let invite = block_on(space.share("/", options)).unwrap();
    let guest = invitee(&srv, "reader@example.org", false);
    block_on(guest.accept_invite(&invite.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&sync.inner)).unwrap();
    assert_eq!(duties(&sync, &space), 1);
    worker_pass(&sync);
    let cell = sync.inner.space_cell(&space.id()).unwrap();
    // The rewraps landed. A large file and an edit are next in line.
    put(&space, "/big", vec![7; 300_000]);
    type_text(&doc, "after ");
    finishes_during_upload(&cell, periodic(&sync.inner));
    finishes_during_upload(&cell, after_push(&sync.inner, &space.id()));
    assert_eq!(duties(&sync, &space), 1);
    worker_pass(&sync);
    // The snapshot's own batch completes the duty, with no push or tick.
    block_on(periodic(&sync.inner)).unwrap();
    assert_eq!(snapshots_queued(&sync, &cell), 1);
    type_text(&doc, "last ");
    worker_pass(&sync);
    assert_eq!(duties(&sync, &space), 0);
    assert_eq!(sync.status().pending_batches, 0);
    block_on(guest.flush()).unwrap();
    let shared = block_on(guest.space_by_id(space.id())).unwrap();
    let copy = block_on(shared.doc("/plan")).unwrap();
    assert_eq!(block_on(copy.read()).unwrap().text(), "last after secret ");
}

/// Both transports, with a document edit stuck behind a real upload.
#[test]
fn session_stays_responsive_while_a_checkpoint_waits_for_an_upload() {
    for realtime in [false, true] {
        stalled_session(realtime, Waiting::Checkpoint);
        stalled_session(realtime, Waiting::HistoryBreak);
    }
}

#[test]
fn automatic_invitation_waits_for_edits_without_stopping_the_session() {
    for realtime in [false, true] {
        stalled_session(realtime, Waiting::Invitation);
    }
}

#[derive(PartialEq)]
enum Waiting {
    Checkpoint,
    HistoryBreak,
    Invitation,
}

fn stalled_session(realtime: bool, waiting: Waiting) {
    let email = "ckpt-session@example.org";
    let (srv, sync, space) = setup(email);
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "one ");
    worker_pass(&sync);
    let remote = second_device(&srv, &sync, email);
    let other = block_on(remote.space_by_id(space.id())).unwrap();
    if waiting == Waiting::Invitation {
        use crate::invites::tests::{invitee, opts};
        let name = "reader@example.org";
        let options = opts(name, false, crate::Delivery::SelfDelivered);
        let invite = block_on(space.share("/", options)).unwrap();
        let guest = invitee(&srv, name, false);
        block_on(guest.accept_invite(&invite.link, None)).unwrap();
    }
    put(&space, "/slow", vec![7; 300_000]);
    type_text(&doc, "two ");
    let cell = if waiting == Waiting::Invitation {
        let cell = sync.inner.space_cell(&space.id()).unwrap();
        finishes_during_upload(&cell, periodic(&sync.inner));
        assert_eq!(block_on(space.invites()).unwrap()[0].status, "accepted");
        cell
    } else if waiting == Waiting::HistoryBreak {
        let mut b = WriteBatch::default();
        put_rec(
            &mut b,
            table::BREAK_DUTY,
            crate::store::epoch_key(&space.id(), 0),
            &crate::store::BreakDuty {
                state: "checkpoint".into(),
                intents: vec![],
                anchor_seq: 0,
            },
        );
        block_on(sync.inner.db.commit(b)).unwrap();
        sync.inner.space_cell(&space.id()).unwrap()
    } else {
        overdue(&srv, &sync, &space)
    };
    if realtime {
        srv.enable_realtime();
    }
    srv.state.borrow_mut().stall_uploads = true;
    let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
    let mut backoff = Backoff::new();
    block_on(async {
        let mut task: LocalBoxFuture<'_, ()> = if realtime {
            let connected = connect(&sync.inner).await.unwrap().unwrap();
            let (inner, rx, backoff) = (&sync.inner, &mut rx, &mut backoff);
            Box::pin(async move {
                let Connected { rt, mut expires_ms } = connected;
                realtime_body(inner, &rt, rx, backoff, &mut expires_ms)
                    .await
                    .unwrap();
            })
        } else {
            Box::pin(async {
                long_poll(&sync.inner, &mut rx, &mut backoff, false)
                    .await
                    .unwrap();
            })
        };
        for name in ["/a", "/b", "/c"] {
            other.mkdir(name).await.unwrap();
            // A full flush may upload a checkpoint, which stalls too.
            flush_all(&remote.inner, &mut FlushRetries::new())
                .await
                .unwrap();
            let tip = srv.log_len(&space.id()) as u64;
            for _ in 0..1000 {
                assert!(futures::poll!(&mut task).is_pending());
                if cell.rec().seq == tip {
                    break;
                }
            }
            assert_eq!(cell.rec().seq, tip, "the loop waited for the upload");
        }
        sync.shutdown();
        for _ in 0..200 {
            if futures::poll!(&mut task).is_ready() {
                return;
            }
        }
        panic!("shutdown waited for the upload");
    });
    srv.state.borrow_mut().stall_uploads = false;
    block_on(sync.flush()).unwrap();
    if waiting == Waiting::Invitation {
        block_on(periodic(&sync.inner)).unwrap();
        assert_eq!(block_on(space.invites()).unwrap()[0].status, "completed");
        block_on(sync.flush()).unwrap();
    }
    assert_eq!(sync.status().pending_batches, 0);
    assert_eq!(duties(&sync, &space), 0);
}

/// Someone edits every 30 seconds and nothing else ever runs.
#[test]
fn an_active_document_still_gets_its_checkpoint() {
    let (srv, sync, space) = setup("ckpt-active@example.org");
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "start");
    worker_pass(&sync);
    let cell = overdue(&srv, &sync, &space);
    let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
    let mut backoff = Backoff::new();
    let start = srv.clock.now.get();
    block_on(async {
        let mut task = Box::pin(long_poll(&sync.inner, &mut rx, &mut backoff, false));
        let mut next = start;
        while due(&sync, &cell) {
            let now = srv.clock.now.get();
            assert!(now < start + 5 * 60_000, "no checkpoint in five minutes");
            if now >= next {
                next = now + 30_000;
                let edits = [Edit::Splice {
                    at: 0,
                    delete: 0,
                    insert: "x".into(),
                }];
                // The session can hold the space while it waits.
                let mut edit = Box::pin(doc.edit(&edits));
                loop {
                    if let Poll::Ready(r) = futures::poll!(&mut edit) {
                        r.unwrap();
                        break;
                    }
                    assert!(futures::poll!(&mut task).is_pending());
                }
            }
            assert!(futures::poll!(&mut task).is_pending());
        }
    });
}

/// Polling a timer and a long poll in the same turn must not advance time
/// twice. Let the editor set the pace, even while an unlock forces a pull.
#[test]
fn unlock_during_edits_does_not_starve_a_checkpoint() {
    use crate::host::{Clock, Host};
    use crate::store::memory::MemoryStore;
    use crate::testing::flows::{server, signed_up};
    use crate::testing::{TestClock, TestIdTokens, config, yield_now};

    struct Stepped(TestClock);
    impl Clock for Stepped {
        fn now_unix_ms(&self) -> u64 {
            self.0.now_unix_ms()
        }
        async fn sleep_ms(&self, ms: u64) {
            let until = self.now_unix_ms() + ms;
            while self.now_unix_ms() < until {
                yield_now().await;
            }
        }
    }

    let srv = server();
    let host = Host::new(srv.clone(), MemoryStore::new(), Stepped(srv.clock.clone()))
        .with_id_tokens(TestIdTokens::new("ckpt-unlock@example.org"));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    let doc = block_on(space.doc("/plan")).unwrap();
    type_text(&doc, "start");
    worker_pass(&sync);
    let cell = overdue(&srv, &sync, &space);
    // An idle poll stays open. The fake server would otherwise add 25s
    // to the clock each time it replies with an empty log.
    srv.set_stall(|req| req.url.contains("&wait="));
    let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
    let mut backoff = Backoff::new();
    let start = srv.clock.now.get();
    block_on(async {
        let mut task = Box::pin(long_poll(&sync.inner, &mut rx, &mut backoff, false));
        for step in 0..10 {
            if step == 1 {
                sync.inner.wake(Wake::Unlocked);
            }
            type_text(&doc, "x");
            for _ in 0..100 {
                assert!(futures::poll!(&mut task).is_pending());
            }
            assert_eq!(srv.clock.now.get(), start + step * 30_000);
            if !due(&sync, &cell) {
                assert!(step >= 2);
                return;
            }
            srv.clock.advance(30_000);
        }
        panic!("no checkpoint in five minutes");
    });
}
