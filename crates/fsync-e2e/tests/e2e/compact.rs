//! Fast writes through the real HTTP server. Disable the background task
//! to control exactly when the durable outbox is sent.
use crate::util::{capture, data, put, read};
use fsync_client::{Event, HttpResponse, KeyChoice};
use fsync_e2e::{Action, DeviceOpts, Matcher, Pre, TestEnv, calls, run_local};
use fsync_proto::api::CommitRequest;

fn manual() -> DeviceOpts {
    DeviceOpts {
        run: false,
        ..DeviceOpts::http_only()
    }
}

#[test]
fn separate_file_receipts_share_one_verified_commit() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let user = env.person("files@example.org");
        let mut d = env.account(&user, "Desktop", manual()).await;
        let space = d.sync.space("work").await.unwrap();
        d.flush().await;
        let peer = env
            .second_device(&d, "Phone", manual(), KeyChoice::Primary)
            .await;
        d.flush().await;
        let payload = data("also test a non-inline file", 96_000);
        put(&space, "/a", b"an encrypted small file").await;
        put(&space, "/cancel", b"kept out of this commit").await;
        put(&space, "/b", &payload).await;
        let rows = space.pending().await.unwrap();
        assert_eq!(rows.len(), 3);
        space.cancel_pending(rows[1].intent).await.unwrap();
        d.net.clear_calls();
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        space.flush().await.unwrap();
        assert_eq!(d.calls().len(), 1, "{:?}", d.calls());
        let request: CommitRequest = fsync_proto::from_slice(&requests.borrow()[0].body).unwrap();
        assert_eq!(request.files.len(), 2);
        assert!(request.files.iter().any(|file| !file.parts.is_empty()));
        assert!(space.pending().await.unwrap().is_empty());
        let mut seq = None;
        for row in [&rows[0], &rows[2]] {
            let e = d
                .wait_event(
                    |e| matches!(e, Event::WriteCommitted { intent, .. } if *intent == row.intent),
                )
                .await;
            let Event::WriteCommitted { seq: confirmed, .. } = e else {
                unreachable!()
            };
            assert_eq!(*seq.get_or_insert(confirmed), confirmed);
        }
        assert!(d.net.heads().get(&space.id(), seq.unwrap()).is_some());
        peer.flush().await;
        let copy = peer.sync.space_by_id(space.id()).await.unwrap();
        assert_eq!(read(&copy, "/a").await.unwrap(), b"an encrypted small file");
        assert_eq!(read(&copy, "/b").await.unwrap(), payload);
        assert!(read(&copy, "/cancel").await.is_none());
    });
}

#[test]
fn lost_response_keeps_the_exact_group_across_a_restart() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("lost@example.org"), "Desktop", manual())
            .await;
        let s = d.sync.space("new").await.unwrap();
        d.flush().await;
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        let lost = d.net.on_http(Matcher::call(calls::COMMIT), |_, response| {
            assert_eq!(response.status, 200);
            Action::Drop
        });
        put(&s, "/one", b"one").await;
        put(&s, "/two", b"two").await;
        assert!(s.flush().await.is_err());
        let sent = s.pending().await.unwrap();
        assert_eq!(sent.len(), 2);
        for row in sent {
            assert_eq!(row.state, "sent");
            assert!(s.cancel_pending(row.intent).await.is_err());
        }
        let usage = d.sync.usage().await.unwrap().account;
        let id = s.id();
        drop(s);
        d.net.remove(lost);
        let d = d.restart(&env).await;
        let s = d.sync.space_by_id(id).await.unwrap();
        s.flush().await.unwrap();
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(d.sync.usage().await.unwrap().account, usage);
        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body);
    });
}

#[test]
fn conditional_commit_revalidates_an_intervening_write() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("race@example.org"), "Desktop", manual())
            .await;
        let s = d.sync.space("group").await.unwrap();
        d.flush().await;
        let other = env
            .second_device(&d, "Phone", manual(), KeyChoice::Primary)
            .await;
        d.flush().await;
        other.flush().await;
        let remote = other.sync.space_by_id(s.id()).await.unwrap();
        put(&s, "/one", b"local").await;
        put(&s, "/two", b"local").await;
        put(&remote, "/outside", b"other").await;
        remote.flush().await.unwrap();
        d.net.clear_calls();
        s.flush().await.unwrap();
        assert_eq!(d.net.count(calls::COMMIT), 2);
        assert!(d.net.count(calls::LOG_GET) >= 1);
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(read(&s, "/outside").await.unwrap(), b"other");
        other.flush().await;
        for path in ["/one", "/two"] {
            assert_eq!(read(&remote, path).await.unwrap(), b"local");
        }
    });
}

#[test]
fn a_stalled_commit_retries_the_same_write_without_manual_unblocking() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("uplink@example.org"), "Desktop", manual())
            .await;
        let space = d.sync.space("photos").await.unwrap();
        d.flush().await;
        put(&space, "/one", b"first").await;
        let start = space.info().await.unwrap().seq;
        d.net.clear_calls();
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        d.net.on_request(Matcher::call(calls::COMMIT), |_| {
            Some(Pre::Respond(HttpResponse {
                status: 503,
                headers: vec![],
                body: vec![],
            }))
        });
        // The background loop owns backoff. Do not flush or retry the
        // write by hand while waiting for it to recover.
        let worker = tokio::task::spawn_local(d.sync.run());
        fsync_e2e::eventually(&[], "retry after an upload timeout", || async {
            space.pending().await.unwrap().is_empty().then_some(())
        })
        .await;
        worker.abort();
        assert_eq!(d.net.count(calls::COMMIT), 2);
        assert_eq!(space.info().await.unwrap().seq, start + 1);
        assert!(space.pending().await.unwrap().is_empty());
        assert_eq!(read(&space, "/one").await.unwrap(), b"first");
        let sent = requests.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body, sent[1].body);
    })
}

#[test]
fn unsupported_commit_falls_back_to_staging_after_verification() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("old@example.org"), "Desktop", manual())
            .await;
        let s = d.sync.space("old").await.unwrap();
        d.flush().await;
        // Discovery came from a newer replica than the current API.
        d.net.on_request(Matcher::call(calls::COMMIT), |_| {
            Some(Pre::Respond(HttpResponse {
                status: 404,
                headers: vec![],
                body: vec![],
            }))
        });
        put(&s, "/one", b"first").await;
        put(&s, "/two", b"second").await;
        d.net.clear_calls();
        s.flush().await.unwrap();
        assert_eq!(d.net.count(calls::COMMIT), 1);
        assert_eq!(d.net.count(calls::LOG_APPEND), 2);
        assert_eq!(d.net.count(calls::CHUNKS_PUT), 2);
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(read(&s, "/one").await.unwrap(), b"first");
        assert_eq!(read(&s, "/two").await.unwrap(), b"second");
    });
}

#[test]
fn repeated_destination_and_staged_payload_are_batch_boundaries() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("stream@example.org"), "Desktop", manual())
            .await;
        let s = d.sync.space("work").await.unwrap();
        d.flush().await;
        d.net.clear_calls();
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        put(&s, "/one", b"before").await;
        put(&s, "/one", b"after").await;
        let large = data("larger than commit_bytes", 380_000);
        put(&s, "/large", &large).await;
        put(&s, "/two", b"last").await;
        s.flush().await.unwrap();
        assert_eq!(requests.borrow().len(), 3);
        for request in requests.borrow().iter() {
            let body: CommitRequest = fsync_proto::from_slice(&request.body).unwrap();
            assert_eq!(body.files.len(), 1);
        }
        assert!(d.net.count(calls::CHUNKS_PUT) >= 1);
        assert_eq!(d.net.count(calls::LOG_APPEND), 1);
        assert_eq!(read(&s, "/one").await.unwrap(), b"after");
        assert_eq!(read(&s, "/large").await.unwrap(), large);
    });
}

#[test]
fn damaged_receipts_require_a_verified_pull() {
    use fsync_proto::api::CommitResponse;
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("verify@example.org"), "Desktop", manual())
            .await;
        let s = d.sync.space("receipts").await.unwrap();
        d.flush().await;
        for n in 0..4 {
            d.net.clear_calls();
            d.net
                .on_http(Matcher::call(calls::COMMIT), move |_, response| {
                    assert_eq!(response.status, 200);
                    let mut reply: CommitResponse = serde_json::from_slice(&response.body).unwrap();
                    match n {
                        0 => reply.record = None,
                        1 => reply.record.as_mut().unwrap().0[0] ^= 1,
                        2 => reply.head.0[0] ^= 1,
                        _ => reply.seq += 1,
                    }
                    response.body = serde_json::to_vec(&reply).unwrap();
                    Action::Done
                });
            let path = format!("/receipt-{n}");
            put(&s, &path, b"check me").await;
            s.flush().await.unwrap();
            assert_eq!(d.net.count(calls::COMMIT), 1);
            assert!(d.net.count(calls::LOG_GET) >= 1, "case {n}");
            assert!(s.pending().await.unwrap().is_empty());
            assert_eq!(read(&s, &path).await.unwrap(), b"check me");
        }
    });
}

#[test]
fn quota_rejection_splits_the_group_without_losing_either_write() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("quota@example.org"), "Desktop", manual())
            .await;
        let s = d.sync.space("quota").await.unwrap();
        d.flush().await;
        let used = d.sync.usage().await.unwrap().account.used;
        env.server
            .set_account_quota(d.account().0, used + 64 * 1024)
            .await;
        let larger = data("beyond remaining capacity", 100_000);
        put(&s, "/fits", b"first").await;
        put(&s, "/too-large", &larger).await;
        let rows = s.pending().await.unwrap();
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        assert!(s.flush().await.is_err());
        let sizes = requests
            .borrow()
            .iter()
            .map(|r| {
                fsync_proto::from_slice::<CommitRequest>(&r.body)
                    .unwrap()
                    .files
                    .len()
            })
            .collect::<Vec<_>>();
        assert_eq!(sizes, vec![2, 1, 1]);
        let pending = s.pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].intent, rows[1].intent);
        assert_eq!(
            pending[0].blocked,
            Some(fsync_proto::ErrorCode::QuotaExceeded)
        );
        let usage = d.sync.usage().await.unwrap().account;
        assert_eq!(usage.reserved, 0);
        assert!(usage.used > used && usage.used <= usage.quota);

        env.server
            .set_account_quota(d.account().0, used + 512 * 1024)
            .await;
        d.sync.retry_blocked().await.unwrap();
        s.flush().await.unwrap();
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(read(&s, "/fits").await.unwrap(), b"first");
        assert_eq!(read(&s, "/too-large").await.unwrap(), larger);
        assert_eq!(d.sync.usage().await.unwrap().account.reserved, 0);
    });
}

#[test]
fn concurrent_native_puts_coalesce_with_the_background_sender_running() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("concurrent@example.org"),
                "Desktop",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("inbox").await.unwrap();
        d.flush().await;
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        let files = (0..8).map(|n| format!("/item-{n}")).collect::<Vec<_>>();
        futures::future::join_all(files.iter().map(|name| put(&s, name, name.as_bytes()))).await;
        s.flush().await.unwrap();
        assert_eq!(requests.borrow().len(), 1);
        let request: CommitRequest = fsync_proto::from_slice(&requests.borrow()[0].body).unwrap();
        assert_eq!(request.files.len(), files.len());
        assert!(s.pending().await.unwrap().is_empty());
        for path in files {
            assert_eq!(read(&s, &path).await.unwrap(), path.as_bytes());
        }
    });
}

// Lose the reply, then let a different device checkpoint the space and
// retire the log while the sender is away. A single covered record can
// be proved from the next signed anchor. A longer gap cannot.
async fn lost_group_across_checkpoint(ambiguous: bool) {
    let env = TestEnv::default_env().await;
    let desktop = env
        .account(&env.person("history@example.org"), "Desktop", manual())
        .await;
    let s = desktop.sync.space("archive").await.unwrap();
    put(&s, "/old", b"initial").await;
    desktop.flush().await;
    s.checkpoint_now().await.unwrap();
    let laptop = env
        .second_device(&desktop, "Laptop", manual(), KeyChoice::Primary)
        .await;
    let off = laptop.sync.space_by_id(s.id()).await.unwrap();
    desktop.flush().await;
    laptop.flush().await;
    let before = off.info().await.unwrap().seq;

    let lost = laptop
        .net
        .on_http(Matcher::call(calls::COMMIT), |_, response| {
            assert_eq!(response.status, 200);
            Action::Drop
        });
    put(&off, "/one", b"one").await;
    put(&off, "/two", b"two").await;
    assert!(off.flush().await.is_err());
    let rows = off.pending().await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.state == "sent"));
    laptop.net.remove(lost);
    drop(off);
    let stopped = laptop.stop().await;

    desktop.flush().await;
    assert_eq!(s.info().await.unwrap().seq, before + 1);
    assert_eq!(read(&s, "/two").await.unwrap(), b"two");
    if ambiguous {
        put(&s, "/later", b"after the group").await;
        desktop.flush().await;
    }
    let cp = s.checkpoint_now().await.unwrap();
    env.advance(std::time::Duration::from_secs(91 * 86_400));
    env.server.run_maintenance_once().await;
    env.server.run_maintenance_once().await;
    desktop.flush().await;

    let resumed = stopped.start(&env).await;
    resumed.flush().await;
    let copy = resumed.sync.space_by_id(s.id()).await.unwrap();
    assert!(resumed.net.count(calls::CHECKPOINTS) >= 1);
    assert_eq!(copy.info().await.unwrap().seq, cp.seq);
    let pending = copy.pending().await.unwrap();
    if ambiguous {
        assert_eq!(pending.len(), 2);
        for (i, row) in pending.iter().enumerate() {
            assert_eq!(row.intent, rows[i].intent);
            assert!(row.recovery_only);
            assert_eq!(
                row.blocked.as_ref().unwrap().as_str(),
                "confirmation_expired"
            );
            let files = resumed
                .sync
                .export_pending_files(s.id(), row.intent)
                .await
                .unwrap();
            assert_eq!(files[0].1, [b"one", b"two"][i]);
        }
    } else {
        assert!(pending.is_empty(), "{pending:?}");
    }
    for (path, data) in [("/one", b"one"), ("/two", b"two")] {
        assert_eq!(read(&copy, path).await.unwrap(), data);
    }
    desktop.flush().await;
    assert_eq!(s.info().await.unwrap().seq, cp.seq);
}

#[test]
fn lost_group_covered_by_a_checkpoint_confirms_both_files() {
    run_local(lost_group_across_checkpoint(false));
}

#[test]
fn lost_group_with_an_ambiguous_checkpoint_remains_exportable() {
    run_local(lost_group_across_checkpoint(true));
}

#[test]
fn a_long_selection_splits_at_the_advertised_file_count() {
    use fsync_proto::api::EDGE_BATCH;
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("selection@example.org"), "Desktop", manual())
            .await;
        let space = d.sync.space("selection").await.unwrap();
        d.flush().await;
        let limit = usize::from(EDGE_BATCH);
        let files = (0..limit + 3)
            .map(|n| format!("/item-{n}"))
            .collect::<Vec<_>>();
        for path in &files {
            put(&space, path, path.as_bytes()).await;
        }
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        d.net.clear_calls();
        space.flush().await.unwrap();
        assert_eq!(d.calls().len(), 2);
        let counts = requests
            .borrow()
            .iter()
            .map(|r| {
                assert!(r.body.len() <= fsync_proto::api::COMMIT_BYTES as usize);
                fsync_proto::from_slice::<CommitRequest>(&r.body)
                    .unwrap()
                    .files
                    .len()
            })
            .collect::<Vec<_>>();
        assert_eq!(counts, vec![limit, 3]);
        assert!(space.pending().await.unwrap().is_empty());
        for path in files {
            assert_eq!(read(&space, &path).await.unwrap(), path.as_bytes());
        }
    });
}

#[test]
fn a_lower_advertised_limit_keeps_large_files_on_the_staged_route() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(&env.person("bounds@example.org"), "Desktop", manual())
            .await;
        let space = d.sync.space("smaller").await.unwrap();
        d.flush().await;
        let requests = capture(&d.net, Matcher::call(calls::COMMIT));
        // Expire cached discovery and let the server lower the limit.
        d.net
            .on_http(Matcher::call(calls::DISCOVERY), |_, response| {
                let mut info: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
                info["limits"]["commit_bytes"] = 8_192.into();
                response.body = serde_json::to_vec(&info).unwrap();
                Action::Keep
            });
        let id = space.id();
        drop(space);
        d.net.clear_calls();
        env.advance(std::time::Duration::from_secs(25 * 3600));
        let d = d.restart(&env).await;
        assert!(d.net.count(calls::DISCOVERY) > 0);
        let space = d.sync.space_by_id(id).await.unwrap();
        let large = data("greater than the negotiated limit", 48_000);
        d.net.clear_calls();
        put(&space, "/small", b"small").await;
        put(&space, "/larger", &large).await;
        space.flush().await.unwrap();
        assert_eq!(d.net.count(calls::LOG_APPEND), 1);
        assert_eq!(d.net.count(calls::COMMIT), 1);
        assert!(requests.borrow().last().unwrap().body.len() <= 8_192);
        assert!(space.pending().await.unwrap().is_empty());
        assert_eq!(read(&space, "/larger").await.unwrap(), large);
    });
}
