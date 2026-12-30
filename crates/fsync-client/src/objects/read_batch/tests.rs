use super::*;
use crate::host::HttpResponse;
use crate::objects::tests::setup;
use crate::testing::fake::FakeServer;
use fsync_proto::{
    Problem,
    codec::{Bytes, Encode},
    ids::{ChunkId, ManifestId},
};
use futures::{channel::oneshot, future::join_all};
use pollster::block_on;

fn request(i: u8) -> WholeChunk {
    WholeChunk {
        chunk_id: ChunkId([i; 32]),
        manifest_id: ManifestId([i; 32]),
    }
}

fn frame(i: u8, len: usize) -> Vec<u8> {
    ChunkRead {
        chunk_id: request(i).chunk_id,
        ciphertext: Bytes(vec![i; len]),
    }
    .to_cbor()
}

fn record(server: &FakeServer, fail: Option<ErrorCode>) -> Rc<RefCell<Vec<Vec<u8>>>> {
    let groups = Rc::new(RefCell::new(Vec::new()));
    let got = groups.clone();
    server.set_intercept(move |req| {
        if !req.url.ends_with("/chunks/read-batch") {
            return None;
        }
        let batch: ReadBatch = serde_json::from_slice(&req.body).unwrap();
        let entries: Vec<_> = batch.reads.iter().map(|r| r.chunk_id.0[0]).collect();
        let body = entries.iter().flat_map(|&i| frame(i, 1)).collect();
        got.borrow_mut().push(entries);
        if let Some(code) = fail.clone() {
            let problem = Problem::new(code, "read rejected");
            return Some(HttpResponse {
                status: problem.status,
                headers: vec![],
                body: serde_json::to_vec(&problem).unwrap(),
            });
        }
        Some(HttpResponse {
            status: 200,
            headers: vec![],
            body,
        })
    });
    groups
}

#[test]
fn frames_require_exact_shape_order_and_budget() {
    let tickets = [1, 2].map(|i| {
        Rc::new(Ticket {
            request: request(i),
            result: RefCell::default(),
        })
    });
    let good = [frame(1, 1), frame(2, 2)].concat();
    for bad in [
        vec![],
        frame(1, 1),
        [frame(2, 2), frame(1, 1)].concat(),
        [good.clone(), frame(3, 3)].concat(),
        [good.clone(), vec![255]].concat(),
        good[..good.len() - 1].to_vec(),
        [frame(1, READ_BATCH_BYTES as usize), frame(2, 1)].concat(),
        vec![0; READ_BATCH_BYTES as usize + 129],
    ] {
        assert!(matches!(
            distribute(&tickets, &bad),
            Err(Error::Protocol(_))
        ));
    }
    distribute(&tickets, &good).unwrap();
    assert_eq!(tickets[0].result.take(), Some(vec![1]));
    assert_eq!(tickets[1].result.take(), Some(vec![2, 2]));
}

#[test]
fn never_combine_different_origins_or_spaces_and_obey_the_server_limit() {
    let (server, sync, space) = setup("ordered@example.org");
    let api = &sync.inner.api;
    let reads = &sync.inner.small_reads;
    let groups = record(&server, None);
    let id = space.id();
    let other = SpaceId([9; 16]);
    let result = block_on(join_all([
        reads.get(api, id, None, request(1), 2),
        reads.get(api, other, None, request(2), 2),
        reads.get(
            api,
            other,
            Some("https://other.example".into()),
            request(3),
            2,
        ),
        reads.get(api, id, None, request(4), 2),
        reads.get(api, id, None, request(5), 2),
        reads.get(api, id, None, request(6), 2),
        reads.get(api, id, None, request(7), 2),
        reads.get(api, id, None, request(8), 2),
    ]));
    let results = result
        .into_iter()
        .map(|r| match r.unwrap() {
            Transfer::Ready(bytes) => Some(bytes),
            Transfer::Direct => None,
            Transfer::Retry(_) => panic!("unexpected retry"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [
            None,
            None,
            None,
            Some(vec![4]),
            Some(vec![5]),
            Some(vec![6]),
            Some(vec![7]),
            None
        ]
    );
    assert_eq!(*groups.borrow(), [vec![4, 5], vec![6, 7]]);
}

#[test]
fn cancellation_while_fetching_releases_only_the_cancelled_caller() {
    let (server, sync, space) = setup("cancelled@example.org");
    let api = &sync.inner.api;
    let reads = &sync.inner.small_reads;
    let groups = record(&server, None);
    let get = |i| reads.get(api, space.id(), None, request(i), 24);
    block_on(async {
        let (stop, signal) = oneshot::channel();
        let mut first = Box::pin(
            api.host
                .with_cancellable_reads(async { signal.await.unwrap() }, get(1)),
        );
        let mut second = Box::pin(get(2));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(*groups.borrow(), [vec![1, 2]]);
        stop.send(()).unwrap();
        assert!(matches!(
            first.await,
            Err(Error::Host(HostError::Cancelled))
        ));
        assert!(matches!(second.await.unwrap(), Transfer::Ready(v) if v == [2]));
        assert!(reads.collecting.borrow().upgrade().is_none());
        // Abandon the entire in-flight group. A fresh request must not join it.
        let mut a = Box::pin(get(3));
        let mut b = Box::pin(get(4));
        assert!(futures::poll!(&mut a).is_pending());
        assert!(futures::poll!(&mut b).is_pending());
        drop((a, b));
        assert!(reads.collecting.borrow().upgrade().is_none());
        assert!(matches!(get(5).await.unwrap(), Transfer::Direct));
        assert_eq!(*groups.borrow(), [vec![1, 2], vec![3, 4]]);
    });
}

#[test]
fn cancelling_one_preview_during_a_rate_limit_keeps_its_sibling_alive() {
    let (server, sync, space) = setup("limited-batch@example.org");
    let api = &sync.inner.api;
    let bodies = Rc::new(RefCell::new(Vec::new()));
    let sent = bodies.clone();
    server.set_intercept(move |req| {
        if !req.url.ends_with("/chunks/read-batch") {
            return None;
        }
        sent.borrow_mut().push(req.body.clone());
        Some(if sent.borrow().len() == 1 {
            HttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "1".into())],
                body: Vec::new(),
            }
        } else {
            HttpResponse {
                status: 200,
                headers: vec![],
                body: [frame(1, 1), frame(2, 1)].concat(),
            }
        })
    });
    let get = |i| {
        sync.inner
            .small_reads
            .get(api, space.id(), None, request(i), 24)
    };
    block_on(async {
        let (stop, signal) = oneshot::channel();
        let mut first = Box::pin(
            api.host
                .with_cancellable_reads(async { signal.await.unwrap() }, get(1)),
        );
        let mut second = Box::pin(get(2));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        // The first preview polls the shared future into the delay.
        // A signal captured here would cancel both readers on resumption.
        let sent_at = server.clock.now.get();
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(server.clock.now.get() - sent_at, 1_000);
        assert_eq!(bodies.borrow().len(), 1);
        stop.send(()).unwrap();
        assert!(matches!(
            first.await,
            Err(Error::Host(HostError::Cancelled))
        ));
        assert!(matches!(second.await.unwrap(), Transfer::Ready(v) if v == [2]));
        let sent = bodies.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1]);
    });
}

#[test]
fn a_transport_or_member_failure_isolated_without_retrying_policy_errors() {
    let (server, sync, space) = setup("fallback@example.org");
    let api = &sync.inner.api;
    let get = |i| {
        sync.inner
            .small_reads
            .get(api, space.id(), None, request(i), 24)
    };
    for (code, retry) in [
        (ErrorCode::NotFound, true),
        (ErrorCode::BatchTooLarge, true),
        (ErrorCode::Unavailable, true),
        (ErrorCode::Internal, true),
        (ErrorCode::InvalidRequest, false),
    ] {
        let groups = record(&server, Some(code.clone()));
        for result in block_on(join_all([get(1), get(2)])) {
            if retry {
                assert!(matches!(result.unwrap(), Transfer::Retry(_)));
            } else {
                assert_eq!(result.unwrap_err().code(), Some(&code));
            }
        }
        assert_eq!(*groups.borrow(), [vec![1, 2]]);
    }
    // A rate limit applies to the entire group. Keep it together even
    // if the caller will ultimately have to try again later.
    let groups = record(&server, Some(ErrorCode::RateLimited));
    for result in block_on(join_all([get(1), get(2)])) {
        assert_eq!(result.unwrap_err().code(), Some(&ErrorCode::RateLimited));
    }
    assert_eq!(*groups.borrow(), vec![vec![1, 2]; 3]);

    // The first member appears complete. No part of a truncated group
    // should escape the window before the full response has validated.
    server.set_intercept(|req| {
        req.url
            .ends_with("/chunks/read-batch")
            .then(|| HttpResponse {
                status: 200,
                headers: vec![],
                body: frame(1, 8),
            })
    });
    for result in block_on(join_all([get(1), get(2)])) {
        assert!(matches!(result.unwrap(), Transfer::Retry(_)));
    }
}

#[test]
fn fallback_slots_are_shared_bounded_and_cancellable() {
    let (_, sync, _) = setup("singles@example.org");
    let reads = &sync.inner.small_reads;
    let api = &sync.inner.api;
    block_on(async {
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(reads.single(api).await.unwrap());
        }
        let waiting = reads.single(api);
        futures::pin_mut!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        let result = api
            .host
            .with_cancellable_reads(std::future::ready(()), reads.single(api))
            .await;
        assert!(matches!(result, Err(Error::Host(HostError::Cancelled))));
        drop(held.pop());
        let _next = waiting.await.unwrap();
    });
}

#[test]
fn staggered_first_attempts_bypass_saturated_retries() {
    let (server, sync, space) = setup("staggered@example.org");
    let groups = record(&server, None);
    let reads = &sync.inner.small_reads;
    let api = &sync.inner.api;
    block_on(async {
        let _first = reads.first.lock().await;
        let _occupied = join_all(reads.fallback.iter().map(Mutex::lock)).await;
        for i in 1..=8 {
            // The test clock yields once per sleep. Finish the collecting
            // window without completing the real first attempt.
            let mut get = Box::pin(reads.get(api, space.id(), None, request(i), 24));
            assert!(futures::poll!(&mut get).is_pending());
            assert!(matches!(
                futures::poll!(&mut get),
                std::task::Poll::Ready(Ok(Transfer::Direct))
            ));
        }
        assert!(groups.borrow().is_empty());
    });
}

#[test]
fn a_stalled_retry_stops_the_rest_of_one_failed_group() {
    let (server, sync, space) = setup("stalled@example.org");
    let groups = record(&server, Some(ErrorCode::Unavailable));
    let reads = &sync.inner.small_reads;
    let api = &sync.inner.api;
    block_on(async {
        let calls = Cell::new(0);
        let id = space.id();
        // The fake host advances the collection timer after one yield.
        // Capture a failed window and drive its full 24-member retry queue.
        let failed = async |offset| {
            let (a, b) = futures::join!(
                reads.get(api, id, None, request(offset), 24),
                reads.get(api, id, None, request(offset + 1), 24)
            );
            let (Ok(Transfer::Retry(a)), Ok(Transfer::Retry(b))) = (a, b) else {
                panic!("expected failed batch")
            };
            assert!(Rc::ptr_eq(&a, &b));
            a
        };
        let retry = async |group| {
            reads
                .retry(api, group, async {
                    calls.set(calls.get() + 1);
                    api.host.clock.sleep_ms(60_000).await;
                    Err::<(), _>(Error::Offline)
                })
                .await
        };
        let first = failed(1).await;
        let one = reads
            .retry(api, first.clone(), async { Err::<(), _>(Error::Offline) })
            .await;
        assert!(matches!(one, Err(Error::Offline)));
        assert!(!first.get(), "a quick drop must be isolated to its file");
        let result = join_all((1..=24).map(|_| retry(first.clone()))).await;
        assert!(result.iter().all(|r| matches!(r, Err(Error::Offline))));
        assert_eq!(calls.get(), 4);
        assert_eq!(groups.borrow().len(), 1);
        // Other windows must still be able to retry.
        let other = failed(25).await;
        let more = join_all((25..=26).map(|_| retry(other.clone()))).await;
        assert!(more.iter().all(|r| matches!(r, Err(Error::Offline))));
        assert_eq!(calls.get(), 6);
    })
}
