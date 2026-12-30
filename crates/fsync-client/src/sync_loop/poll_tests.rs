//! Long polling stays responsive while the outbox worker or a handler waits.
use super::*;
use crate::host::Method;
use crate::objects::tests::setup;
use crate::testing::flows::{problem_resp, second_device, server, signed_up};
use crate::testing::{CountingStore, TestIdTokens, config, fake::FakeServer};
use pollster::block_on;
use std::cell::Cell;
use std::task::Poll;

fn uploads(srv: &FakeServer) -> usize {
    let state = srv.state.borrow();
    let puts = state.log.iter();
    puts.filter(|(verb, url)| *verb == Method::Put && url.ends_with("/chunks"))
        .count()
}

fn stop(srv: &FakeServer, sync: &crate::Sync, upgrade: bool) {
    if upgrade {
        srv.block_upgrades(false);
    } else {
        sync.shutdown();
    }
}

#[test]
fn stuck_upload_does_not_hold_up_updates_shutdown_or_an_upgrade() {
    for upgrade in [false, true] {
        let (srv, sync, space) = setup("poll-upload@example.org");
        let remote = second_device(&srv, &sync, "poll-upload@example.org");
        let other = block_on(remote.space_by_id(space.id())).unwrap();
        let cell = sync.inner.space_cell(&space.id()).unwrap();
        let bytes = vec![7; 256 * 1024];
        block_on(space.put(
            "/slow",
            crate::PutSource::Bytes(bytes.clone()),
            crate::PutOptions::default(),
        ))
        .unwrap();
        srv.enable_realtime();
        srv.block_upgrades(true);
        srv.state.borrow_mut().stall_uploads = true;
        let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
        let mut backoff = Backoff::new();
        block_on(async {
            let before = uploads(&srv);
            let mut task = Box::pin(long_poll(&sync.inner, &mut rx, &mut backoff, true));
            for _ in 0..500 {
                assert!(futures::poll!(&mut task).is_pending());
                if uploads(&srv) > before {
                    break;
                }
            }
            assert_eq!(uploads(&srv), before + 1, "upload never started");
            for name in ["/one", "/two"] {
                other.mkdir(name).await.unwrap();
                remote.flush().await.unwrap();
                let tip = srv.log_len(&space.id()) as u64;
                for _ in 0..500 {
                    sync.inner.wake(Wake::Outbox(space.id()));
                    assert!(futures::poll!(&mut task).is_pending());
                    if cell.rec().seq == tip {
                        break;
                    }
                }
                assert_eq!(cell.rec().seq, tip, "the upload blocked a remote write");
            }
            assert_eq!(uploads(&srv), before + 1, "a second flush started");
            stop(&srv, &sync, upgrade);
            let mut result = None;
            for _ in 0..100 {
                if let Poll::Ready(r) = futures::poll!(&mut task) {
                    result = Some(r.unwrap());
                    break;
                }
            }
            let connected = result.expect("the session waited for a stuck upload");
            assert_eq!(connected.is_some(), upgrade);
            drop(task);
            assert_ne!(sync.status().pending_batches, 0);
            srv.state.borrow_mut().stall_uploads = false;
            sync.flush().await.unwrap();
            assert_eq!(sync.status().pending_batches, 0);
            let node = space.node("/slow").await.unwrap().unwrap();
            assert_eq!(node.read_all().await.unwrap(), bytes);
            assert!(!cell.is_faulted());
        });
    }
}

// A handler can need a space which another caller holds across a request.
#[test]
fn blocked_handler_does_not_hold_up_shutdown_or_an_upgrade() {
    for upgrade in [false, true] {
        let (srv, sync, space) = setup("poll-handler@example.org");
        srv.enable_realtime();
        srv.block_upgrades(true);
        let cell = sync.inner.space_cell(&space.id()).unwrap();
        let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
        let mut backoff = Backoff::new();
        block_on(async {
            let mut task = Box::pin(long_poll(&sync.inner, &mut rx, &mut backoff, true));
            for _ in 0..50 {
                assert!(futures::poll!(&mut task).is_pending());
            }
            let held = cell.state.lock().await;
            srv.set_intercept(|r| {
                (r.method == Method::Get && r.url.contains("/log?"))
                    .then(|| problem_resp(ErrorCode::SeqTruncated))
            });
            for _ in 0..50 {
                assert!(futures::poll!(&mut task).is_pending());
            }
            stop(&srv, &sync, upgrade);
            let mut result = None;
            for _ in 0..100 {
                if let Poll::Ready(r) = futures::poll!(&mut task) {
                    result = Some(r.unwrap());
                    break;
                }
            }
            let connected = result.expect("the session waited for a blocked handler");
            assert_eq!(connected.is_some(), upgrade);
            drop(held);
        });
    }
}

#[test]
fn stopping_a_poll_session_publishes_a_pending_log_commit() {
    for (remote_write, upgrade) in [(false, false), (false, true), (true, false), (true, true)] {
        let srv = server();
        let store = CountingStore::default();
        let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
            .with_id_tokens(TestIdTokens::new("poll-commit@example.org"));
        let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
        signed_up(&sync);
        let space = block_on(sync.create_space("files")).unwrap();
        block_on(sync.flush()).unwrap();
        let remote = second_device(&srv, &sync, "poll-commit@example.org");
        let other = block_on(remote.space_by_id(space.id())).unwrap();
        let cell = sync.inner.space_cell(&space.id()).unwrap();
        srv.enable_realtime();
        srv.block_upgrades(true);
        let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
        let mut backoff = Backoff::new();
        block_on(async {
            let mut task = Box::pin(long_poll(&sync.inner, &mut rx, &mut backoff, true));
            for _ in 0..50 {
                assert!(futures::poll!(&mut task).is_pending());
            }
            let before = cell.rec().seq;
            if remote_write {
                other.mkdir("/remote").await.unwrap();
                remote.flush().await.unwrap();
            } else {
                space.mkdir("/local").await.unwrap();
            }
            store.delay_log_reply.set(true);
            for _ in 0..500 {
                assert!(futures::poll!(&mut task).is_pending());
                if store.log_waiting.get() {
                    break;
                }
            }
            assert!(store.log_waiting.get());
            stop(&srv, &sync, upgrade);
            for _ in 0..100 {
                assert!(
                    futures::poll!(&mut task).is_pending(),
                    "session abandoned its local commit"
                );
            }
            store.delay_log_reply.set(false);
            assert_eq!(task.await.unwrap().is_some(), upgrade);
            let durable: SpaceRecord = sync
                .inner
                .db
                .get_rec(table::SPACE, &space.id().0)
                .await
                .unwrap()
                .unwrap();
            assert!(durable.seq > before);
            assert_eq!(cell.rec().seq, durable.seq);
            sync.flush().await.unwrap();
            assert!(!cell.is_faulted());
            assert_eq!(sync.status().pending_batches, 0);
        });
    }
}

#[test]
fn a_write_during_a_flush_gets_another_pass() {
    let srv = server();
    let store = CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("poll-pass@example.org"));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    signed_up(&sync);
    let first = block_on(sync.create_space("first")).unwrap();
    let second = block_on(sync.create_space("second")).unwrap();
    block_on(sync.flush()).unwrap();
    let before = srv.log_len(&second.id());
    block_on(first.mkdir("/a")).unwrap();
    let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
    let mut backoff = Backoff::new();
    store.delay_log_reply.set(true);
    block_on(async {
        let mut task = Box::pin(long_poll(&sync.inner, &mut rx, &mut backoff, false));
        for _ in 0..500 {
            assert!(futures::poll!(&mut task).is_pending());
            if store.log_waiting.get() {
                break;
            }
        }
        assert!(store.log_waiting.get());
        // The running pass has already chosen its spaces.
        second.mkdir("/b").await.unwrap();
        for _ in 0..50 {
            assert!(futures::poll!(&mut task).is_pending());
        }
        assert_eq!(srv.log_len(&second.id()), before, "flushes overlapped");
        store.delay_log_reply.set(false);
        for _ in 0..500 {
            assert!(futures::poll!(&mut task).is_pending());
            if sync.status().pending_batches == 0 {
                break;
            }
        }
        assert_eq!(sync.status().pending_batches, 0);
        assert_eq!(srv.log_len(&second.id()), before + 1);
    });
}

#[test]
fn poll_session_honors_the_outbox_retry_hint_between_wakes() {
    let (srv, sync, space) = setup("poll-hint@example.org");
    block_on(space.mkdir("/draft")).unwrap();
    let attempts = Rc::new(std::cell::RefCell::new(Vec::new()));
    let limited = Rc::new(Cell::new(true));
    let (seen, limit, clock) = (attempts.clone(), limited.clone(), srv.clock.clone());
    srv.set_intercept(move |r| {
        if r.method != Method::Post || !(r.url.contains("/log") || r.url.contains("/commit")) {
            return None;
        }
        seen.borrow_mut().push(clock.now.get());
        limit.replace(false).then(|| {
            let mut response = problem_resp(ErrorCode::RateLimited);
            response.headers.push(("retry-after".into(), "30".into()));
            response
        })
    });
    let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
    let mut backoff = Backoff::new();
    block_on(async {
        let mut task = Box::pin(long_poll(&sync.inner, &mut rx, &mut backoff, false));
        for _ in 0..500 {
            sync.inner.wake(Wake::Outbox(space.id()));
            assert!(futures::poll!(&mut task).is_pending());
            if attempts.borrow().len() > 1 && sync.status().pending_batches == 0 {
                break;
            }
        }
    });
    let attempts = attempts.borrow();
    assert_eq!(attempts.len(), 2);
    assert!(attempts[1] - attempts[0] >= 30_000, "{attempts:?}");
    assert_eq!(sync.status().pending_batches, 0);
}

#[test]
fn long_poll_refresh_checks_each_admin_space_once() {
    let (srv, sync, files) = setup("poll-admin@example.org");
    let other = block_on(sync.create_space("other")).unwrap();
    block_on(sync.flush()).unwrap();
    // One open invitation is due for the minute retry as well as the refresh.
    block_on(files.share(
        "/",
        crate::invites::tests::opts(
            "poll-reader@example.org",
            true,
            crate::Delivery::SelfDelivered,
        ),
    ))
    .unwrap();
    let count = |space: &crate::Space| {
        let url = format!("/v1/spaces/{}/invites", space.id().to_hex());
        srv.state
            .borrow()
            .log
            .iter()
            .filter(|(m, p)| *m == Method::Get && *p == url)
            .count()
    };
    // Hold the long polls open so only the timer advances the test clock.
    srv.set_stall(|req| req.url.contains("&wait="));
    for drift in [0, 25] {
        let baseline = (count(&files), count(&other));
        let (send, rx) = futures::channel::mpsc::unbounded();
        block_on(async {
            let mut task = Box::pin(resume::run(&sync.inner, |pulls| {
                poll_spaces(&sync.inner, rx, pulls)
            }));
            // Each HTTP response yields once. The clock advances only once the
            // session has handled the timer and is sleeping until the next one.
            let start = srv.clock.now.get();
            let refresh = SPACE_LIST_REFRESH_MS / TICK_MS;
            for minute in 0..=refresh + 1 {
                // A slightly late timer must not schedule another invitation
                // check just after the full refresh.
                if minute == 1 {
                    srv.clock.advance(drift);
                }
                let before = srv.clock.now.get();
                for _ in 0..100 {
                    assert!(futures::poll!(&mut task).is_pending());
                    if srv.clock.now.get() != before {
                        break;
                    }
                }
                let next = if minute + 1 == refresh {
                    start + SPACE_LIST_REFRESH_MS
                } else {
                    before + TICK_MS
                };
                assert_eq!(srv.clock.now.get(), next, "minute {minute}, drift {drift}");
                assert_eq!(
                    (count(&files) - baseline.0, count(&other) - baseline.1),
                    (1 + minute as usize, 1 + (minute / refresh) as usize),
                    "minute {minute}"
                );
            }
            send.unbounded_send(Wake::Shutdown).unwrap();
            task.await.unwrap();
        });
    }
}
