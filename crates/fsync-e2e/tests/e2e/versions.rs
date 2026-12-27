//! Versions, conflicts, restore, space deletion and retention (C-20.3 E-17, E-18, E-19,
//! E-23).

use std::time::Duration;

use fsync_client::{Error, Event, KeyChoice, PutSource, Role, VersionKind};
use fsync_e2e::{DeviceOpts, Matcher, TestEnv, calls, coverage, eventually, run_local};
use fsync_proto::api::ChunkUpload;
use fsync_proto::codec::from_seq;

use crate::sharing::invite_and_join;
use crate::util::{capture, data, put, read};

const DAY: Duration = Duration::from_secs(86_400);

#[test]
fn expired_derivative_is_a_cache_miss_and_its_storage_is_collected() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("preview@example.org");
        let d = env.account(&alice, "Author", DeviceOpts::default()).await;
        let s = d.sync.space("files").await.unwrap();
        let n = put(&s, "/guide", b"first").await;
        d.flush().await;
        let version = n.conflicts().await.unwrap()[0].id;
        let log = s.derivative_stream(n.id(), 1).unwrap();
        let preview = data("cached-layout", 1_000_000);
        log.reader()
            .await
            .unwrap()
            .replace_derivative(n.id(), version, 1, &preview)
            .await
            .unwrap();
        d.flush().await;
        assert_eq!(
            log.reader()
                .await
                .unwrap()
                .latest(preview.len())
                .await
                .unwrap()
                .unwrap()
                .data
                .len(),
            preview.len()
        );
        for text in ["second", "third"] {
            n.write(
                PutSource::Bytes(text.as_bytes().to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
        }
        d.flush().await;
        let stored = env.server.blob_count().await;
        let used = d.sync.usage().await.unwrap().account.used;
        env.advance(32 * DAY);
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        let cold = env
            .second_device(&d, "New reader", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let space = cold.sync.space("files").await.unwrap();
        let copy = eventually(&[&cold], "guide on new reader", || async {
            space.node("/guide").await.ok()?
        })
        .await;
        assert_eq!(copy.read_all().await.unwrap(), b"third");
        let reader = space
            .derivative_stream(copy.id(), 1)
            .unwrap()
            .reader()
            .await
            .unwrap();
        assert!(reader.latest(preview.len()).await.unwrap().is_none());
        assert!(cold.sync.usage().await.unwrap().account.used + 900_000 < used);
        env.advance(31 * DAY);
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        assert!(env.server.blob_count().await < stored);
    });
}

/// C-20.3 E-17 `concurrent_writes_conflict`: spec 8.2 (concurrent heads, deterministic
/// winner = higher seq, `resolve` merges into one head with both parents), C-10.5.
#[test]
fn concurrent_writes_conflict() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let mut d1 = env.account(&alice, "D1", DeviceOpts::default()).await;
        let d2 = env
            .second_device(&d1, "D2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s1 = d1.sync.space("c").await.unwrap();
        put(&s1, "/doc.txt", b"base").await;
        d1.flush().await;
        let s2 = d2.sync.space("c").await.unwrap();
        let n2 = eventually(&[&d2], "D2 sees doc", || async {
            s2.node("/doc.txt").await.ok()?
        })
        .await;
        let n1 = s1.node("/doc.txt").await.unwrap().unwrap();
        assert_eq!(n1.id(), n2.id());

        d1.net.set_offline(true);
        d2.net.set_offline(true);
        n1.write(PutSource::Bytes(b"from D1".to_vec()), Default::default())
            .await
            .unwrap();
        n2.write(PutSource::Bytes(b"from D2".to_vec()), Default::default())
            .await
            .unwrap();
        d1.net.set_offline(false);
        d1.flush().await;
        d2.net.set_offline(false);
        d2.flush().await;
        d1.flush().await;

        let h1 = n1.conflicts().await.unwrap();
        let h2 = n2.conflicts().await.unwrap();
        assert_eq!(h1.len(), 2, "two heads");
        assert_eq!(
            h1.iter().map(|v| v.id).collect::<Vec<_>>(),
            h2.iter().map(|v| v.id).collect::<Vec<_>>()
        );
        // spec 8.2: the winner is the head with the higher seq, on every device.
        assert!(h1[0].seq > h1[1].seq);
        assert_eq!(
            n1.read_all().await.unwrap(),
            b"from D2",
            "D2 committed last"
        );
        assert_eq!(n2.read_all().await.unwrap(), b"from D2");
        d1.wait_event(|e| matches!(e, Event::Conflict { node, .. } if *node == n1.id()))
            .await;

        // Resolve keeping the loser: one head with two parents.
        let loser = h1[1].id;
        // A user who has only seen the winning edit cannot implicitly
        // discard another writer's head by restoring an earlier version.
        assert!(n1.restore_if_heads(loser, &[h1[0].id]).await.is_err());
        assert_eq!(n1.conflicts().await.unwrap().len(), 2);
        let v = n1.resolve(loser).await.expect("resolve");
        d1.flush().await;
        let heads = n1.conflicts().await.unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].id, v);
        let mut parents = heads[0].parents.clone();
        parents.sort();
        let mut both: Vec<_> = h1.iter().map(|h| h.id).collect();
        both.sort();
        assert_eq!(parents, both);
        assert_eq!(n1.read_all().await.unwrap(), b"from D1");
        eventually(&[&d2], "D2 sees the resolution", || async {
            (n2.conflicts().await.ok()?.len() == 1).then_some(())
        })
        .await;
        assert_eq!(n2.read_all().await.unwrap(), b"from D1");
    });
}

#[test]
fn version_restore_checks_the_reviewed_heads_before_publishing() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env
            .account(
                &alice,
                "Mac",
                DeviceOpts {
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let s = d.sync.space("Files").await.unwrap();
        let n = put(&s, "/Draft", b"first").await;
        let first = n.conflicts().await.unwrap()[0].id;
        let second = n
            .write(PutSource::Bytes(b"second".to_vec()), Default::default())
            .await
            .unwrap();
        d.flush().await;
        assert!(n.restore_if_heads(first, &[]).await.is_err());
        assert!(n.restore_if_heads(first, &[first]).await.is_err());
        assert!(n.restore_if_heads(first, &[second, second]).await.is_err());
        assert!(s.pending().await.unwrap().is_empty());
        let restored = n.restore_if_heads(first, &[second]).await.unwrap();
        d.flush().await;
        assert_eq!(n.read_all().await.unwrap(), b"first");
        let history = n.versions().await.unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].id, restored);
        assert_eq!(history[0].parents, [second]);
        assert!(n.restore_if_heads(second, &[second]).await.is_err());
        n.delete().await.unwrap();
        assert!(n.restore_if_heads(first, &[restored]).await.is_err());
    })
}

/// C-20.3 E-18 `versions_at_restore`: spec 8.1/8.4 (version DAG, `at`, restore references
/// the same manifest: no upload, no chunk bytes added), C-10.5.
#[test]
fn versions_at_restore() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env.account(&alice, "D1", DeviceOpts::default()).await;
        let s = d.sync.space("v").await.unwrap();
        let v1 = data("v1", 300_000);
        let n = put(&s, "/f.bin", &v1).await;
        n.write(PutSource::Bytes(data("v2", 300_000)), Default::default())
            .await
            .unwrap();
        n.write(PutSource::Bytes(data("v3", 300_000)), Default::default())
            .await
            .unwrap();
        d.flush().await;
        let vs = n.versions().await.unwrap();
        assert_eq!(vs.len(), 3);
        assert!(
            vs[0].is_head && !vs[1].is_head && !vs[2].is_head,
            "newest first"
        );
        assert_eq!(vs[0].parents, vec![vs[1].id]);
        let first = vs[2].id;
        assert_eq!(n.at(first).await.unwrap().read_all().await.unwrap(), v1);

        let usage_before = d.sync.usage().await.unwrap().account.used;
        let uploads = capture(&d.net, Matcher::call(calls::CHUNKS_PUT));
        let batches = capture(&d.net, Matcher::append());
        let r = n.restore(first).await.expect("restore");
        d.flush().await;
        let uploaded: usize = uploads
            .borrow()
            .iter()
            .map(|r| from_seq::<ChunkUpload>(&r.body).count())
            .sum();
        assert_eq!(uploaded, 0, "restore uploads no chunk");
        assert_eq!(n.read_all().await.unwrap(), v1);
        let vs = n.versions().await.unwrap();
        assert_eq!(vs.len(), 4);
        assert_eq!(vs[0].id, r);
        assert!(matches!(
            vs[0].kind,
            VersionKind::Content { size: 300_000, .. }
        ));
        // Only the batch itself is charged (server.md table 55: log bytes count).
        let mut logged: Vec<Vec<u8>> = batches
            .borrow()
            .iter()
            .map(|r| crate::util::batch_body(r).into_owned())
            .collect();
        logged.dedup();
        let batch_bytes: u64 = logged.iter().map(|b| b.len() as u64).sum();
        let usage_after = d.sync.usage().await.unwrap().account.used;
        assert_eq!(
            usage_after,
            usage_before + batch_bytes,
            "no chunk bytes added"
        );
    });
}

/// C-20.3 E-19 `delete_space`: API `DELETE /v1/spaces/{id}` (owner only; `202`), C-3.5.
#[test]
fn delete_space() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env
            .account(
                &env.person("alice@example.org"),
                "A1",
                DeviceOpts::default(),
            )
            .await;
        let bob = env
            .account(&env.person("bob@example.org"), "B1", DeviceOpts::default())
            .await;
        env.advance(31 * DAY);
        let s = alice.sync.space("gone").await.unwrap();
        put(&s, "/f.txt", b"to be deleted").await;
        alice.flush().await;
        let sid = invite_and_join(&alice, &s, "/", &bob, Role::Admin, "/f.txt").await;

        // An admin who is not the owner cannot delete.
        let bs = bob.sync.space_by_id(sid).await.unwrap();
        match bs.delete().await {
            Err(Error::Server { code, .. }) => {
                assert_eq!(code, fsync_proto::ErrorCode::NotAdmin)
            }
            other => panic!("expected not_admin, got {other:?}"),
        }
        // The owner deletes (202).
        let statuses = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let st2 = statuses.clone();
        alice
            .net
            .on_http(Matcher::call(calls::SPACE_DELETE), move |_, resp| {
                st2.borrow_mut().push(resp.status);
                fsync_e2e::Action::Keep
            });
        s.delete().await.expect("owner deletes");
        assert_eq!(statuses.borrow().as_slice(), [202]);
        let listed = alice.sync.spaces().await.unwrap();
        assert!(
            !listed.iter().any(|i| i.space_id == sid),
            "no longer listed"
        );
        // A fresh device cannot reach it.
        let a2 = env
            .second_device(&alice, "A2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        assert!(matches!(
            a2.sync.space_by_id(sid).await,
            Err(Error::NotFound)
        ));
        alice.assert_called(coverage::E19);
    });
}

/// C-20.3 E-23 `retention_fast_forward`: spec 8.5 (default retention: all for 30 days,
/// daily for 365; trash 30 days; `versions: none`), spec 10.6 (GC 30 days after the last
/// reference), C-10.4 step 6 (`VersionGone`).
#[test]
fn retention_fast_forward() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env.account(&alice, "D1", DeviceOpts::default()).await;
        let s = d.sync.space("r").await.unwrap();
        // v1..v5 the same day, v6 a day later; another file deleted.
        let n = put(&s, "/f.bin", &data("r1", 200_000)).await;
        for i in 2..=5 {
            n.write(
                PutSource::Bytes(data(&format!("r{i}"), 200_000)),
                Default::default(),
            )
            .await
            .unwrap();
        }
        let gone = put(&s, "/trash.bin", &data("trash", 200_000)).await;
        d.flush().await;
        let gone_v = gone.versions().await.unwrap()[0].id;
        gone.delete().await.unwrap();
        d.flush().await;
        env.advance(DAY);
        n.write(PutSource::Bytes(data("r6", 200_000)), Default::default())
            .await
            .unwrap();
        d.flush().await;
        let vs = n.versions().await.unwrap();
        assert_eq!(vs.len(), 6);
        let used_before = d.sync.usage().await.unwrap().account.used;
        let blobs_before = env.server.blob_count().await;

        env.advance(31 * DAY);
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        // Read from a fresh device so no local cache answers.
        let d2 = env
            .second_device(&d, "D2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s2 = d2.sync.space("r").await.unwrap();
        let n2 = eventually(&[&d2], "D2 sees f", || async {
            s2.node("/f.bin").await.ok()?
        })
        .await;
        assert_eq!(
            n2.read_all().await.unwrap(),
            data("r6", 200_000),
            "head kept"
        );
        // Day 0 thinned to one version (the newest of the day, v5).
        let mut readable = 0;
        let mut gone_versions = 0;
        for v in &vs[1..] {
            match n2.at(v.id).await {
                Ok(view) => match view.read_all().await {
                    Ok(_) => readable += 1,
                    Err(Error::VersionGone) => gone_versions += 1,
                    Err(e) => panic!("unexpected {e:?}"),
                },
                Err(Error::NotFound) => gone_versions += 1,
                Err(e) => panic!("{e:?}"),
            }
        }
        assert_eq!(readable, 1, "one version kept for day 0");
        assert_eq!(gone_versions, 4);
        // The deleted file's version is gone after the 30-day trash.
        if let Some(g) = s2.node_by_id(gone.id()).await.unwrap() {
            match g.at(gone_v).await {
                Ok(view) => assert!(matches!(view.read_all().await, Err(Error::VersionGone))),
                Err(e) => assert!(matches!(e, Error::NotFound | Error::VersionGone), "{e:?}"),
            }
        }
        let used_after = eventually(&[&d], "usage drops", || async {
            let u = d.sync.usage().await.ok()?.account.used;
            (u < used_before).then_some(u)
        })
        .await;
        assert!(used_after < used_before);

        // 30 more days: the unreferenced chunks are collected (spec 10.6).
        env.advance(31 * DAY);
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        let blobs_after = env.server.blob_count().await;
        assert!(
            blobs_after < blobs_before,
            "blob_count {blobs_before} → {blobs_after}"
        );

        // `versions: none`: a superseded version is gone after the next maintenance.
        let ns = "org.example.noversions";
        env.server
            .set_namespace_policy(
                ns,
                &serde_json::json!({"namespace": ns, "name": "NoVersions",
                    "retention": {"versions": "none", "trash_days": 0}})
                .to_string(),
            )
            .await;
        let o = DeviceOpts {
            namespace: ns.into(),
            ..DeviceOpts::default()
        };
        let e1 = env
            .account(&env.person("erin@example.org"), "E1", o.clone())
            .await;
        let es = e1.sync.space("nv").await.unwrap();
        let en = put(&es, "/x.bin", &data("x1", 100_000)).await;
        e1.flush().await;
        en.write(PutSource::Bytes(data("x2", 100_000)), Default::default())
            .await
            .unwrap();
        e1.flush().await;
        let old = en.versions().await.unwrap()[1].id;
        env.server.run_maintenance_once().await;
        let e2 = env.second_device(&e1, "E2", o, KeyChoice::Primary).await;
        let es2 = e2.sync.space("nv").await.unwrap();
        let en2 = eventually(&[&e2], "E2 sees x", || async {
            es2.node("/x.bin").await.ok()?
        })
        .await;
        assert_eq!(en2.read_all().await.unwrap(), data("x2", 100_000));
        match en2.at(old).await {
            Ok(v) => assert!(matches!(v.read_all().await, Err(Error::VersionGone))),
            Err(e) => assert!(matches!(e, Error::NotFound | Error::VersionGone), "{e:?}"),
        }
        let _ = read;
    });
}
