//! Races between durable store writes, network replies and realtime frames.
use super::*;
use crate::host::{LocalStore, Method};
use crate::objects::tests::setup;
use crate::testing::flows::{second_device, server, signed_up};
use crate::testing::{CountingStore, TestIdTokens, config, yield_now};
use pollster::block_on;
use std::cell::Cell;

#[test]
fn disconnect_cannot_drop_the_in_memory_half_of_a_log_commit() {
    let srv = server();
    let store = CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("delayed@example.org"));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    srv.enable_realtime();
    srv.state.borrow_mut().suppress_pushes = true;
    block_on(space.mkdir("/one")).unwrap();
    let cell = sync.inner.space_cell(&space.id()).unwrap();
    let before = cell.rec().seq;
    block_on(async {
        let Connected { rt, mut expires_ms } = connect(&sync.inner).await.unwrap().unwrap();
        let (_tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut backoff = Backoff::new();
        store.delay_log_reply.set(true);
        let mut task = Box::pin(realtime_body(
            &sync.inner,
            &rt,
            &mut rx,
            &mut backoff,
            &mut expires_ms,
        ));
        for _ in 0..2000 {
            assert!(futures::poll!(&mut task).is_pending());
            if store.log_waiting.get() {
                break;
            }
        }
        assert!(store.log_waiting.get());
        rt.close().await;
        for _ in 0..5 {
            assert!(
                futures::poll!(&mut task).is_pending(),
                "session abandoned its local commit"
            );
        }
        store.delay_log_reply.set(false);
        assert!(!task.await.unwrap());
        let durable: SpaceRecord = sync
            .inner
            .db
            .get_rec(table::SPACE, &space.id().0)
            .await
            .unwrap()
            .unwrap();
        assert!(durable.seq > before);
        assert_eq!(cell.rec().seq, durable.seq);
        catch_up(&sync.inner, &cell).await.unwrap();
        assert!(!cell.is_faulted());
        assert_eq!(sync.status().pending_batches, 0);
    });
}

#[test]
fn failed_push_is_retried_without_another_write() {
    retry_push(ErrorCode::Unavailable, None);
    retry_push(ErrorCode::RateLimited, Some(30));
}

fn retry_push(code: ErrorCode, hint: Option<u64>) {
    let (srv, owner, space) = setup("owner@example.org");
    let (member, shared) = crate::invites::tests::join(&srv, &owner, &space, "writer@example.org");
    block_on(owner.flush()).unwrap();
    // Make the owner verify one write of the first device, so the chain is cached.
    block_on(shared.mkdir("/first")).unwrap();
    block_on(member.flush()).unwrap();
    block_on(owner.flush()).unwrap();
    let m2 = second_device(&srv, &member, "writer@example.org");
    let remote = block_on(m2.space_by_id(space.id())).unwrap();
    srv.enable_realtime();
    let fails = Rc::new(Cell::new(0));
    let f = fails.clone();
    let cell = owner.inner.space_cell(&space.id()).unwrap();
    block_on(async {
        let Connected { rt, mut expires_ms } = connect(&owner.inner).await.unwrap().unwrap();
        let (_tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut backoff = Backoff::new();
        let mut task = Box::pin(realtime_body(
            &owner.inner,
            &rt,
            &mut rx,
            &mut backoff,
            &mut expires_ms,
        ));
        for _ in 0..200 {
            assert!(futures::poll!(&mut task).is_pending());
        }
        assert_eq!(cell.rec().seq as usize, srv.log_len(&space.id()));
        remote.mkdir("/from-new-device").await.unwrap();
        m2.flush().await.unwrap();
        srv.set_intercept(move |r| {
            (f.get() == 0 && r.method == Method::Get && r.url.contains("/chain")).then(|| {
                f.set(1);
                let mut response = crate::testing::flows::problem_resp(code.clone());
                if let Some(seconds) = hint {
                    response
                        .headers
                        .push(("retry-after".into(), seconds.to_string()));
                }
                response
            })
        });
        let start = srv.clock.now.get();
        let expected = srv.log_len(&space.id()) as u64;
        for _ in 0..2000 {
            assert!(futures::poll!(&mut task).is_pending());
            if cell.rec().seq == expected || srv.clock.now.get() - start >= SPACE_LIST_REFRESH_MS {
                break;
            }
        }
        assert_eq!(fails.get(), 1);
        assert!(srv.clock.now.get() - start >= hint.unwrap_or(0) * 1000);
        assert_eq!(cell.rec().seq, expected);
        assert!(!cell.is_faulted());
    });
}

// Lost reply to a promotion; the realtime push lands before the existence probe replies.
#[test]
fn promotion_with_lost_reply_and_early_push_counts_batches_once() {
    let (srv, a, space) = setup("promote@example.org");
    let dir = block_on(space.mkdir("/shared")).unwrap();
    block_on(a.flush()).unwrap();
    let pcell = a.inner.space_cell(&space.id()).unwrap();
    let before = pcell.rec();
    srv.set_break_after(|r| r.method == Method::Post && r.url.ends_with("/v1/keyring"));
    block_on(async {
        let promote = crate::membership::promote::promote(&a.inner, space.id(), dir.id());
        let push = async {
            // The push arrives while the POST is pending and queues on the space mutex.
            for _ in 0..200 {
                if srv.log_len(&space.id()) as u64 != before.seq {
                    break;
                }
                yield_now().await;
            }
            assert!(srv.log_len(&space.id()) as u64 > before.seq);
            let recs: Vec<_> = (before.seq..srv.log_len(&space.id()) as u64)
                .map(|i| {
                    let st = srv.state.borrow();
                    let (h, b) = st.spaces[&space.id()].log[i as usize].clone();
                    (i + 1, h, b)
                })
                .collect();
            let entries: Vec<Vec<u8>> = srv.state.borrow().spaces[&space.id()].entries
                [(before.keyring_n + 1) as usize..]
                .to_vec();
            if !entries.is_empty() {
                let _g = pcell.state.lock().await;
                crate::keyring::apply_pushed(&a.inner, &pcell, entries)
                    .await
                    .unwrap();
            }
            let mut st = pcell.state.lock().await;
            assert_eq!(
                apply_records(&a.inner, &pcell, &mut st, recs)
                    .await
                    .unwrap(),
                Applied::Done
            );
        };
        let (r, ()) = futures::join!(promote, push);
        r.unwrap();
    });
    srv.set_break_after(|_| false);
    assert_eq!(pcell.rec().device_seq, srv.log_len(&space.id()) as u64);
    block_on(space.mkdir("/later")).unwrap();
    block_on(a.flush()).unwrap();
    assert!(!pcell.is_faulted());
    assert_eq!(a.status().pending_batches, 0);
}

#[test]
fn listing_preserves_a_space_installed_while_waiting_for_other_locks() {
    let (srv, sync, space) = setup("replace@example.org");
    let other = block_on(sync.create_space("revoked")).unwrap();
    let dir = block_on(space.mkdir("/shared")).unwrap();
    block_on(sync.flush()).unwrap();
    let ocell = sync.inner.space_cell(&other.id()).unwrap();
    block_on(async {
        srv.state.borrow_mut().spaces.remove(&other.id()).unwrap();
        let held = ocell.state.lock().await;
        let mut promote = Box::pin(crate::membership::promote::promote(
            &sync.inner,
            space.id(),
            dir.id(),
        ));
        let n = srv.state.borrow().spaces.len();
        for _ in 0..200 {
            if srv.state.borrow().spaces.len() != n {
                break;
            }
            assert!(futures::poll!(&mut promote).is_pending());
        }
        assert!(srv.state.borrow().spaces.len() > n);
        // Reply still in flight; a notification lists the spaces.
        let mut list = Box::pin(resume::list(&sync.inner));
        for _ in 0..4 {
            assert!(futures::poll!(&mut list).is_pending());
        }
        let child = promote.await.unwrap();
        let cell = sync.inner.space_cell(&child).unwrap();
        let good = cell.rec();
        drop(held);
        list.await.unwrap();
        let now = sync.inner.space_cell(&child).unwrap();
        let durable: SpaceRecord = sync
            .inner
            .db
            .get_rec(table::SPACE, &child.0)
            .await
            .unwrap()
            .unwrap();
        assert!(Rc::ptr_eq(&cell, &now));
        assert_eq!(durable.keyring_n, good.keyring_n);
        assert_eq!(durable.seq, good.seq);
        assert!(now.view().is_some());
        sync.handle(child).mkdir("/inside").await.unwrap();
        sync.flush().await.unwrap();
    });
}

#[test]
fn disconnect_during_a_deferred_pull_finishes_the_local_commit() {
    let srv = server();
    let store = CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("pull@example.org"));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    let remote = second_device(&srv, &sync, "pull@example.org");
    let other = block_on(remote.space_by_id(space.id())).unwrap();
    let cell = sync.inner.space_cell(&space.id()).unwrap();
    let before = cell.rec().seq;
    block_on(async {
        let waiting = &store;
        let target = &cell;
        let mut session = Box::pin(resume::run(&sync.inner, |mut pulls| async move {
            other.mkdir("/remote").await.unwrap();
            remote.flush().await.unwrap();
            let error = Error::server(fsync_proto::Problem::new(ErrorCode::Unavailable, "busy"));
            pulls.settle(target, Err(error))?;
            waiting.delay_log_reply.set(true);
            // Poll the retry request until it has committed to disk, then
            // leave the session while its completion callback is outstanding.
            while !waiting.log_waiting.get() {
                assert!(futures::poll!(Box::pin(pulls.next())).is_pending());
                yield_now().await;
            }
            Ok(())
        }));
        for _ in 0..2000 {
            assert!(futures::poll!(&mut session).is_pending());
            if store.log_waiting.get() {
                break;
            }
        }
        assert!(store.log_waiting.get());
        assert!(futures::poll!(&mut session).is_pending());
        store.delay_log_reply.set(false);
        session.await.unwrap();
        assert!(cell.rec().seq > before);
        assert_eq!(cell.rec().seq, srv.log_len(&space.id()) as u64);
        catch_up(&sync.inner, &cell).await.unwrap();
        assert!(!cell.is_faulted());
    });
}

#[test]
fn poll_redirect_and_fault_wait_for_an_in_flight_space_write() {
    let (_srv, sync, space) = setup("region@example.org");
    let cell = sync.inner.space_cell(&space.id()).unwrap();
    let mut region = fsync_proto::Problem::new(ErrorCode::WrongRegion, "moved");
    let api = "https://example.org/region";
    region.api = Some(api.into());
    let mut backoff = Backoff::new();
    let mut redirected = BTreeSet::new();
    block_on(async {
        for reply in [Err(Error::server(region)), Ok(vec![0xff])] {
            let hold = cell.state.lock().await;
            let mut poll = Box::pin(after_poll(
                &sync.inner,
                &cell,
                reply,
                &mut backoff,
                &mut redirected,
            ));
            assert!(futures::poll!(&mut poll).is_pending());
            assert!(!cell.is_faulted());
            drop(hold);
            poll.await.unwrap();
            assert_eq!(cell.rec().api.as_deref(), Some(api));
        }
        assert!(cell.is_faulted());
        let durable: SpaceRecord = sync
            .inner
            .db
            .get_rec(table::SPACE, &space.id().0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(durable.api.as_deref(), Some(api));
        assert!(durable.fault.is_some());
    });
}

#[test]
fn closing_a_session_never_waits_for_a_stuck_upload() {
    for shutdown in [false, true] {
        let (srv, sync, space) = setup("upload@example.org");
        let bytes = vec![7; 256 * 1024];
        block_on(space.put(
            "/slow",
            crate::PutSource::Bytes(bytes.clone()),
            crate::PutOptions::default(),
        ))
        .unwrap();
        srv.enable_realtime();
        srv.state.borrow_mut().stall_uploads = true;
        block_on(async {
            let Connected { rt, mut expires_ms } = connect(&sync.inner).await.unwrap().unwrap();
            let (tx, mut rx) = futures::channel::mpsc::unbounded();
            let mut backoff = Backoff::new();
            let mut task = Box::pin(realtime_body(
                &sync.inner,
                &rt,
                &mut rx,
                &mut backoff,
                &mut expires_ms,
            ));
            let uploads = || {
                srv.state
                    .borrow()
                    .log
                    .iter()
                    .filter(|(verb, url)| *verb == Method::Put && url.ends_with("/chunks"))
                    .count()
            };
            let before = uploads();
            for _ in 0..300 {
                assert!(futures::poll!(&mut task).is_pending());
                if uploads() > before {
                    break;
                }
            }
            assert!(uploads() > before, "upload never started");
            if shutdown {
                tx.unbounded_send(Wake::Shutdown).unwrap();
            } else {
                rt.close().await;
            }
            let mut stopped = false;
            for _ in 0..20 {
                if let std::task::Poll::Ready(result) = futures::poll!(&mut task) {
                    assert_eq!(result.unwrap(), shutdown);
                    stopped = true;
                    break;
                }
            }
            assert!(stopped, "session waited for a stalled upload");
            drop(task);
            assert_ne!(sync.status().pending_batches, 0);
            srv.state.borrow_mut().stall_uploads = false;
            sync.flush().await.unwrap();
            assert_eq!(sync.status().pending_batches, 0);
            let node = space.node("/slow").await.unwrap().unwrap();
            assert_eq!(node.read_all().await.unwrap(), bytes);
        });
    }
}

#[test]
fn poll_verification_failures_honor_retry_after_and_keep_backing_off() {
    let mut backoff = Backoff::new();
    let mut busy = fsync_proto::Problem::new(ErrorCode::RateLimited, "busy");
    busy.retry_after = Some(30);
    assert_eq!(
        poll_delay(Err(Error::server(busy)), &mut backoff).unwrap(),
        30_000
    );
    assert!(poll_delay(Ok(false), &mut backoff).unwrap() >= 250);
    assert!(poll_delay(Err(Error::KeyUnavailable), &mut backoff).unwrap() >= 500);
    assert!(poll_delay(Ok(false), &mut backoff).unwrap() >= 1000);
    assert_eq!(poll_delay(Ok(true), &mut backoff).unwrap(), 0);
    assert!(poll_delay(Ok(false), &mut backoff).unwrap() < 500);
}

// A successful promotion can lose both the POST response and the GET which
// probes the new child. The next compact write signs before the usual pull.
#[test]
fn lost_promotion_cannot_reuse_a_signed_sequence() {
    uncertain_promotion(false, true, false);
}

#[test]
fn restart_after_losing_promotion_and_probe_replies() {
    uncertain_promotion(true, true, false);
}

#[test]
fn restart_after_a_timed_out_promotion_does_not_repeat_it() {
    uncertain_promotion(true, false, false);
}

#[test]
fn late_promotion_after_reopen_requeues_the_displaced_intent() {
    uncertain_promotion(true, false, true);
}

fn uncertain_promotion(restart: bool, received: bool, late: bool) {
    use crate::store::memory::MemoryStore;
    use crate::testing::flows::open;
    let srv = server();
    let store = MemoryStore::new();
    let email = "promotion-reply@example.org";
    let sync = open(&srv, &store, email, "laptop");
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    let dir = block_on(space.mkdir("/shared")).unwrap();
    block_on(sync.flush()).unwrap();
    let parent = space.id();
    let before = srv.log_len(&parent);
    let posted = Rc::new(std::cell::RefCell::new(Vec::new()));
    let sent = posted.clone();
    srv.set_break_after(move |r| {
        if r.method == Method::Post && r.url.ends_with("/v1/keyring") {
            sent.borrow_mut().push(r.body.clone());
            return true;
        }
        !sent.borrow().is_empty() && r.method == Method::Get && r.url.contains("/v1/spaces/")
    });
    if !received {
        srv.set_intercept(|r| {
            (r.method == Method::Post && r.url.ends_with("/v1/keyring")).then(|| {
                let p = fsync_proto::Problem::new(ErrorCode::Unavailable, "retry");
                crate::host::HttpResponse {
                    status: p.status,
                    headers: vec![],
                    body: serde_json::to_vec(&p).unwrap(),
                }
            })
        });
    }
    let res = block_on(crate::membership::promote::promote(
        &sync.inner,
        parent,
        dir.id(),
    ));
    assert!(res.is_err());
    assert!(!posted.borrow().is_empty());
    assert_eq!(srv.log_len(&parent) > before, received);
    srv.set_break_after(|_| false);
    let original = posted.borrow()[0].clone();
    // A slow uplink may never be able to send this large request in
    // time. Ordinary sync must make progress without resending it.
    srv.set_intercept(|r| {
        assert!(
            !(r.method == Method::Post && r.url.ends_with("/v1/keyring")),
            "catch-up unexpectedly resubmitted the share"
        );
        None
    });
    drop(dir);
    drop(space);
    let sync = if restart {
        drop(sync);
        open(&srv, &store, email, "laptop")
    } else {
        sync
    };
    let cell = sync.inner.space_cell(&parent).unwrap();
    let space = sync.handle(parent);
    block_on(space.mkdir("/after")).unwrap();
    let intent = block_on(crate::outbox::active_intents(&sync.inner, &parent))
        .unwrap()
        .remove(0);
    block_on(crate::outbox::sign_intent(&sync.inner, &cell, intent.id)).unwrap();
    if late {
        // A delayed request may reach the server after a successful
        // read of the unchanged head and a new local signature.
        srv.set_intercept(|_| None);
        block_on(sync.inner.api.keyring_append(original)).unwrap();
    }
    block_on(catch_up(&sync.inner, &cell)).unwrap();
    block_on(sync.flush()).unwrap();
    assert!(!cell.is_faulted());
    assert_eq!(sync.status().pending_batches, 0);
    assert!(block_on(space.node("/after")).unwrap().is_some());
    assert_eq!(cell.rec().device_seq, srv.log_len(&parent) as u64);
    assert_eq!(
        srv.state.borrow().spaces.len(),
        if received || late { 2 } else { 1 }
    );
    assert!(cell.rec().pending_promotion.is_none());
    assert!(
        block_on(sync.inner.db.scan_prefix(table::META, b"promotion\0"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cancelled_promotion_keeps_its_sequence_reserved() {
    let (srv, sync, space) = setup("promotion-cancel@example.org");
    let dir = block_on(space.mkdir("/shared")).unwrap();
    block_on(sync.flush()).unwrap();
    let cell = sync.inner.space_cell(&space.id()).unwrap();
    let before = srv.log_len(&space.id());
    block_on(async {
        let mut pending = Box::pin(crate::membership::promote::promote(
            &sync.inner,
            space.id(),
            dir.id(),
        ));
        for _ in 0..500 {
            assert!(futures::poll!(&mut pending).is_pending());
            if srv.log_len(&space.id()) > before {
                break;
            }
            yield_now().await;
        }
        assert!(srv.log_len(&space.id()) > before);
        drop(pending);
        assert!(cell.rec().pending_promotion.is_some());
        space.mkdir("/new").await.unwrap();
        let mut backoff = Backoff::new();
        crate::outbox::flush_space(&sync.inner, &cell, &mut backoff)
            .await
            .unwrap();
        sync.flush().await.unwrap();
        assert!(!cell.is_faulted());
        assert!(cell.rec().pending_promotion.is_none());
        assert_eq!(cell.rec().device_seq, srv.log_len(&space.id()) as u64);
        assert!(space.node("/new").await.unwrap().is_some());
        assert_eq!(sync.status().pending_batches, 0);
    });
}

fn interrupted_share() -> (
    crate::testing::fake::FakeServer,
    crate::Sync,
    crate::Space,
    crate::Node,
    SpaceId,
) {
    let (srv, sync, space) = setup("partial-child@example.org");
    let dir = block_on(space.mkdir("/share")).unwrap();
    block_on(space.put(
        "/share/before.txt",
        crate::PutSource::Bytes(b"before".to_vec()),
        crate::PutOptions::default(),
    ))
    .unwrap();
    block_on(space.put(
        "/share/second.txt",
        crate::PutSource::Bytes(b"second".to_vec()),
        crate::PutOptions::default(),
    ))
    .unwrap();
    // Keep one file per initial batch so a pull can stop mid-log.
    block_on(sync.flush()).unwrap();
    let previous_limit = {
        let mut discovery = sync.inner.api.discovery.borrow_mut();
        std::mem::replace(
            &mut Rc::make_mut(discovery.as_mut().unwrap())
                .limits
                .max_batch_bytes,
            5 * 1024,
        )
    };
    let posted = Cell::new(false);
    srv.set_break_after(move |r| {
        if r.method == Method::Post && r.url.ends_with("/v1/keyring") {
            posted.set(true);
        }
        posted.get()
    });
    let res = block_on(crate::membership::promote::promote(
        &sync.inner,
        space.id(),
        dir.id(),
    ));
    assert!(res.is_err());
    srv.set_break_after(|_| false);
    Rc::make_mut(sync.inner.api.discovery.borrow_mut().as_mut().unwrap())
        .limits
        .max_batch_bytes = previous_limit;
    let child = *srv
        .state
        .borrow()
        .spaces
        .keys()
        .find(|s| **s != space.id())
        .unwrap();
    (srv, sync, space, dir, child)
}

#[test]
fn listed_child_does_not_sign_over_its_initial_batches() {
    let (srv, sync, _, _, child) = interrupted_share();
    let path = format!("/v1/spaces/{}/log?", child.to_hex());
    srv.set_break_after(move |r| r.method == Method::Get && r.url.contains(&path));
    block_on(resume::list(&sync.inner)).unwrap();
    let cell = sync.inner.space_cell(&child).unwrap();
    assert!(block_on(catch_up(&sync.inner, &cell)).is_err());
    assert!(cell.rec().tree_base.is_some());
    assert_eq!(cell.rec().device_seq, 0);
    let space = sync.handle(child);
    block_on(space.mkdir("/after")).unwrap();
    let intent = block_on(crate::outbox::active_intents(&sync.inner, &child))
        .unwrap()
        .remove(0);
    assert!(block_on(crate::outbox::sign_intent(&sync.inner, &cell, intent.id)).is_err());
    srv.set_break_after(|_| false);
    block_on(sync.flush()).unwrap();
    assert_eq!(sync.status().pending_batches, 0);
    assert!(!cell.is_faulted());
    assert_eq!(cell.rec().device_seq, srv.log_len(&child) as u64);
    assert!(block_on(space.node("/after")).unwrap().is_some());
    assert!(block_on(space.node("/before.txt")).unwrap().is_some());
}

#[test]
fn sharing_again_after_a_lost_reply_finds_the_original_mount() {
    let (srv, sync, parent, dir, child) = interrupted_share();
    let retried = block_on(crate::membership::promote::promote(
        &sync.inner,
        parent.id(),
        dir.id(),
    ))
    .unwrap();
    assert_eq!(retried, child);
    assert_eq!(srv.state.borrow().spaces.len(), 2);
    let mounted = block_on(sync.space_by_id(child)).unwrap();
    assert!(block_on(mounted.node("/before.txt")).unwrap().is_some());
}

#[test]
fn partly_pulled_mount_waits_for_all_initial_batches() {
    let (srv, sync, _, _, child) = interrupted_share();
    assert!(srv.log_len(&child) >= 2);
    let path = format!("/v1/spaces/{}/log?", child.to_hex());
    srv.set_break_after(move |r| r.method == Method::Get && r.url.contains(&path));
    block_on(resume::list(&sync.inner)).unwrap();
    let cell = sync.inner.space_cell(&child).unwrap();
    assert!(block_on(catch_up(&sync.inner, &cell)).is_err());
    let (head, bytes) = srv.state.borrow().spaces[&child].log[0].clone();
    block_on(async {
        let mut st = cell.state.lock().await;
        apply_records(&sync.inner, &cell, &mut st, vec![(1, head, bytes)])
            .await
            .unwrap();
    });
    assert_eq!(cell.rec().device_seq, 1);
    let space = sync.handle(child);
    block_on(space.mkdir("/during")).unwrap();
    let intent = block_on(crate::outbox::active_intents(&sync.inner, &child))
        .unwrap()
        .remove(0);
    assert!(block_on(crate::outbox::sign_intent(&sync.inner, &cell, intent.id)).is_err());
    srv.set_break_after(|_| false);
    block_on(sync.flush()).unwrap();
    assert!(block_on(space.node("/during")).unwrap().is_some());
    assert!(block_on(space.node("/second.txt")).unwrap().is_some());
    assert!(!cell.is_faulted());
}

#[test]
fn first_edit_of_a_revoked_mount_is_exportable_and_blocked() {
    let (srv, sync, _, _, child) = interrupted_share();
    let path = format!("/v1/spaces/{}/log?", child.to_hex());
    srv.set_break_after(move |r| r.method == Method::Get && r.url.contains(&path));
    block_on(resume::list(&sync.inner)).unwrap();
    let cell = sync.inner.space_cell(&child).unwrap();
    assert!(block_on(catch_up(&sync.inner, &cell)).is_err());
    let space = sync.handle(child);
    Rc::make_mut(sync.inner.api.discovery.borrow_mut().as_mut().unwrap())
        .limits
        .commit_bytes = Some(fsync_proto::api::COMMIT_BYTES);
    let data = b"saved while offline";
    block_on(space.put(
        "/queued.txt",
        crate::PutSource::Bytes(data.to_vec()),
        crate::PutOptions::default(),
    ))
    .unwrap();
    srv.set_break_after(|_| false);
    let get = format!("/v1/spaces/{}", child.to_hex());
    srv.set_intercept(move |r| {
        (r.method == Method::Get && r.url.ends_with(&get)).then(|| {
            let p = fsync_proto::Problem::new(ErrorCode::NotMember, "no longer shared");
            crate::host::HttpResponse {
                status: p.status,
                headers: vec![],
                body: serde_json::to_vec(&p).unwrap(),
            }
        })
    });
    let mut retry = FlushRetries::new();
    block_on(flush_all(&sync.inner, &mut retry)).unwrap();
    let row = block_on(space.pending()).unwrap().remove(0);
    assert_eq!(row.blocked, Some(ErrorCode::NotMember));
    let content = block_on(sync.export_pending_files(child, row.intent)).unwrap();
    assert_eq!(content[0].1, data);
}

#[test]
fn sharing_the_original_handle_after_a_push_uses_its_exact_mount() {
    let (srv, sync, parent, dir, child) = interrupted_share();
    let file = block_on(parent.node("/share/before.txt")).unwrap().unwrap();
    let cell = sync.inner.space_cell(&parent.id()).unwrap();
    block_on(catch_up(&sync.inner, &cell)).unwrap();
    let retry = block_on(dir.share_target()).unwrap();
    assert_eq!(retry, child);
    assert_eq!(srv.state.borrow().spaces.len(), 2);
    assert!(matches!(
        block_on(file.share_target()),
        Err(Error::NotFound)
    ));
    let (id, _) = cell.recovered_mounts.borrow()[&dir.id()];
    let mount = block_on(parent.node_by_id(id)).unwrap().unwrap();
    block_on(mount.delete()).unwrap();
    block_on(sync.flush()).unwrap();
    block_on(parent.mkdir("/share")).unwrap();
    block_on(sync.flush()).unwrap();
    assert!(matches!(block_on(dir.share_target()), Err(Error::NotFound)));
    assert_eq!(srv.state.borrow().spaces.len(), 2);
}

#[test]
fn offline_counts_include_an_enqueue_cancelled_after_commit() {
    cancelled_enqueue(false);
}

#[test]
fn offline_status_recovers_while_waiting_to_reconnect() {
    cancelled_enqueue(true);
}

fn cancelled_enqueue(background: bool) {
    let srv = server();
    let store = CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("offline-count@example.org"));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    assert_eq!(sync.status().pending_batches, 0);
    srv.set_break_after(|_| true);
    let mut worker = sync.run();
    if background {
        block_on(async {
            for _ in 0..5 {
                assert!(futures::poll!(&mut worker).is_pending());
            }
        });
    }
    store.delay_outbox_reply.set(true);
    let handle = sync.transfer();
    block_on(async {
        let mut pending = Box::pin(handle.run(space.mkdir("/cancelled")));
        for _ in 0..100 {
            assert!(futures::poll!(&mut pending).is_pending());
            if store.outbox_waiting.get() {
                break;
            }
        }
        assert!(store.outbox_waiting.get());
    });
    store.delay_outbox_reply.set(false);
    assert_eq!(handle.progress().phase, crate::TransferPhase::Committing);
    assert!(block_on(space.node("/cancelled")).unwrap().is_some());
    if background {
        block_on(async {
            for _ in 0..10 {
                assert!(futures::poll!(&mut worker).is_pending());
                if sync.status().pending_batches == 1 {
                    break;
                }
            }
        });
        sync.shutdown();
        block_on(worker).unwrap();
    } else {
        // A scheduled retry holds the upload back, even if offline.
        let mut retries = FlushRetries::new();
        retries.insert(space.id(), (u64::MAX, Backoff::new()));
        block_on(flush_all(&sync.inner, &mut retries)).unwrap();
    }
    assert_eq!(sync.status().pending_batches, 1);
    let progress = handle.progress();
    assert_eq!(progress.phase, crate::TransferPhase::Pending);
    let intent = block_on(space.pending()).unwrap()[0].intent;
    assert_eq!(progress.intent, Some((space.id(), intent)));
    srv.set_break_after(|_| false);
    block_on(sync.flush()).unwrap();
    assert_eq!(sync.status().pending_batches, 0);
    assert!(matches!(
        handle.progress().phase,
        crate::TransferPhase::Synced(_)
    ));
}

/// Poll `run()` until `stop`. It must not return on its own.
async fn drive(worker: &mut (impl Future + Unpin), stop: impl Fn() -> bool) {
    for _ in 0..5_000 {
        assert!(futures::poll!(&mut *worker).is_pending(), "run() ended");
        if stop() {
            return;
        }
    }
    panic!("never got there");
}

#[test]
fn a_live_handshake_does_not_hide_a_failed_http_check() {
    let srv = server();
    srv.enable_realtime();
    let host = crate::Host::new(srv.clone(), CountingStore::default(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("reconnect@example.org"));
    let mut cfg = config("laptop");
    cfg.policy.use_realtime = true;
    let sync = block_on(crate::Sync::open(cfg, host)).unwrap();
    signed_up(&sync);
    block_on(sync.create_space("files")).unwrap();
    block_on(async {
        let mut worker = sync.run();
        drive(&mut worker, || !srv.state.borrow().subscriptions.is_empty()).await;
        assert!(sync.status().online && sync.status().realtime);
        srv.set_break_after(|r| r.url.contains("/v1/spaces?"));
        match select(Box::pin(sync.flush()), &mut worker).await {
            Either::Left((Err(Error::Offline), _)) => {}
            _ => panic!("expected the foreground check to go offline"),
        }
        let mut events = sync.events();
        let start = srv.rt_connects();
        for attempt in 0..3 {
            let before = srv.clock.now.get();
            drive(&mut worker, || srv.rt_connects() > start + attempt).await;
            assert!(srv.clock.now.get() - before >= crate::retry::delay(attempt, 0));
            while let Some(event) = events.try_next() {
                if let Event::StatusChanged(status) = event {
                    assert!(!status.online, "HTTP is still unavailable");
                }
            }
        }
        srv.set_break_after(|_| false);
        drive(&mut worker, || {
            sync.status().online && sync.status().realtime
        })
        .await;
        sync.shutdown();
        worker.await.unwrap();
    });
}

#[test]
fn a_full_disk_pauses_the_loop_and_keeps_queued_edits() {
    full_disk(false);
}

#[test]
fn a_full_disk_pauses_a_realtime_loop_too() {
    full_disk(true);
}

fn full_disk(realtime: bool) {
    let srv = server();
    let store = CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("owner@example.org"));
    let mut cfg = config("laptop");
    cfg.policy.use_realtime = realtime;
    let sync = block_on(crate::Sync::open(cfg, host)).unwrap();
    signed_up(&sync);
    let local = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    let (writer, remote) = crate::invites::tests::join(&srv, &sync, &local, "writer@example.org");
    if realtime {
        srv.enable_realtime();
    }
    block_on(async {
        sync.flush().await.unwrap();
        let mut worker = sync.run();
        drive(&mut worker, || sync.status().online).await;
        // Let the session settle, then fill the disk behind a queued edit.
        for _ in 0..200 {
            assert!(futures::poll!(&mut worker).is_pending());
        }
        local.mkdir("/mine").await.unwrap();
        store.commit_quota.set(true);
        remote.mkdir("/theirs").await.unwrap();
        writer.flush().await.unwrap();
        drive(&mut worker, || sync.status().storage_full).await;
        // Not a tight loop: attempts end up a minute apart.
        for _ in 0..500 {
            assert!(futures::poll!(&mut worker).is_pending());
        }
        assert!(sync.status().storage_full);
        assert_eq!(sync.status().pending_batches, 1);
        assert!(local.node("/mine").await.unwrap().is_some());
        // A new edit is refused instead of being half stored.
        assert!(matches!(
            local.mkdir("/refused").await,
            Err(Error::Store(StoreError::QuotaExceeded))
        ));
        assert!(local.node("/refused").await.unwrap().is_none());

        store.commit_quota.set(false);
        drive(&mut worker, || {
            let status = sync.status();
            !status.storage_full && status.pending_batches == 0
        })
        .await;
        assert!(local.node("/theirs").await.unwrap().is_some());
        sync.shutdown();
        worker.await.unwrap();
        writer.flush().await.unwrap();
        assert!(remote.node("/mine").await.unwrap().is_some());
    });
}

#[test]
fn a_commit_takes_room_from_the_cache_and_never_from_queued_uploads() {
    let srv = server();
    let store = CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("full@example.org"));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(async {
        let put = |path: &'static str, seed: u8, n: usize| {
            let bytes = crate::PutSource::Bytes(crate::objects::tests::data(seed, n));
            space.put(path, bytes, crate::PutOptions::default())
        };
        put("/old", 1, 3_000_000).await.unwrap();
        sync.flush().await.unwrap();
        srv.set_break_after(|_| true);
        let queued = put("/queued", 2, 2_000_000).await.unwrap();
        let mut pending = store.blob_list(crate::BlobKind::Pending).await.unwrap();
        let cached = sync.inner.cache_lru.borrow().total();
        assert!(cached > 3_000_000);

        store.capacity.set(Some(store.inner.blob_bytes()));
        space.mkdir("/new").await.unwrap();
        assert!(space.node("/new").await.unwrap().is_some());
        assert!(sync.inner.cache_lru.borrow().total() < cached);
        let mut left = store.blob_list(crate::BlobKind::Pending).await.unwrap();
        pending.sort_unstable();
        left.sort_unstable();
        assert_eq!(pending, left);

        // Someone who stopped polling a cache write cannot block an edit.
        let again = put("/cached", 3, 100_000).await;
        srv.set_break_after(|_| false);
        again.unwrap();
        sync.flush().await.unwrap();
        assert!(sync.inner.cache_lru.borrow().total() > 0);
        store.capacity.set(Some(store.inner.blob_bytes()));
        store.stall_cache.set(true);
        let held = [9; 32];
        let mut write = Box::pin(crate::objects::cache::put(&sync.inner, &held, b"held"));
        assert!(futures::poll!(&mut write).is_pending());
        let mut edit = Box::pin(space.mkdir("/late"));
        let mut refused = false;
        for _ in 0..100 {
            if let std::task::Poll::Ready(result) = futures::poll!(&mut edit) {
                refused = matches!(result, Err(Error::Store(StoreError::QuotaExceeded)));
                break;
            }
        }
        assert!(refused);
        drop((edit, write));
        store.stall_cache.set(false);
        space.mkdir("/late").await.unwrap();
        assert_eq!(
            queued.read_all().await.unwrap(),
            crate::objects::tests::data(2, 2_000_000)
        );
    });
}

#[test]
fn interrupted_discard_refreshes_counts_and_clears_the_signing_stop_offline() {
    let srv = server();
    let store = CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("offline-discard@example.org"));
    let sync = block_on(crate::Sync::open(config("laptop"), host)).unwrap();
    signed_up(&sync);
    block_on(async {
        let space = sync.create_space("files").await.unwrap();
        sync.flush().await.unwrap();
        srv.set_break_after(|_| true);
        space.mkdir("/discard").await.unwrap();
        assert!(space.node("/discard").await.unwrap().is_some());
        let id = space.pending().await.unwrap()[0].intent;
        let cell = space.cell().unwrap();
        sync.inner
            .signing_wait(&cell, id, Some(&Error::DocumentMemory));
        assert!(sync.status().waiting_for_memory.contains(&space.id()));
        assert_eq!(sync.status().pending_batches, 1);

        // Drop the call after the database applied the deletion but before
        // the caller could update status or wake the sender.
        store.delay_outbox_reply.set(true);
        {
            let mut discard = Box::pin(sync.discard_pending_write(space.id(), id));
            for _ in 0..100 {
                assert!(futures::poll!(&mut discard).is_pending());
                if store.outbox_waiting.get() {
                    break;
                }
            }
            assert!(store.outbox_waiting.get());
        }
        store.delay_outbox_reply.set(false);
        assert!(space.pending().await.unwrap().is_empty());
        let mut retries = FlushRetries::new();
        retries.insert(space.id(), (u64::MAX, Backoff::new()));
        flush_all(&sync.inner, &mut retries).await.unwrap();
        assert_eq!(sync.status().pending_batches, 0);
        assert!(sync.status().waiting_for_memory.is_empty());
        assert!(space.node("/discard").await.unwrap().is_none());
    });
}
