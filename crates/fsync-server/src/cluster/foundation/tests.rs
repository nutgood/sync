use super::*;
use crate::cluster::start;
use crate::{
    Config, Effect, Server, ServerDeps, StoreError, Table,
    blob::S3Config,
    hub::{NotifyKind, SpaceEvent},
    ratelimit::Rate,
    run_write,
};
use std::path::Path;

async fn node(root: &Path, name: &str, namespace: &str, cluster: bool) -> AppState {
    let mut cfg = Config {
        data_dir: root.join(name),
        cluster,
        replica_name: Some(name.to_string()),
        ..Default::default()
    };
    cfg.oidc.dev_issuer = false;
    cfg.foundationdb.cluster_file = Some(
        std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
            .expect("disposable cluster")
            .into(),
    );
    cfg.foundationdb.prefix = Some(namespace.to_string());
    if cluster {
        cfg.foundationdb.live_addr = Some(
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap(),
        );
    }
    S3Config::apply_env(&mut cfg.s3, |name| {
        let suffix = name.strip_prefix("FSYNC_S3_")?;
        std::env::var(format!("FSYNC_TEST_S3_{suffix}")).ok()
    })
    .unwrap();
    cfg.s3
        .as_mut()
        .unwrap()
        .prefix
        .push_str(&format!("/{namespace}"));
    let deps = ServerDeps::from_config(&cfg).await.unwrap();
    Server::new(cfg, deps).await.unwrap().state().clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE and FSYNC_TEST_S3_*"]
async fn live_foundation_cluster_admission_handoff_relay_limits() {
    let root = tempfile::tempdir().unwrap();
    let prefix = hex::encode(crate::ids::random_bytes::<8>().unwrap());
    let a = node(root.path(), "a", &prefix, true).await;
    let b = node(root.path(), "b", &prefix, true).await;
    let single = node(root.path(), "private", &prefix, false).await;
    let one = start(&a).await.unwrap();
    let _two = start(&b).await.unwrap();
    assert!(a.serving() && a.worker_leader() && b.serving() && !b.worker_leader());
    assert!(start(&single).await.is_err());
    timeout(SECOND * 6, async {
        loop {
            let rows = b.replicas().unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows.iter().filter(|r| r.leader).count(), 1);
            if rows.iter().any(|r| {
                r.leader
                    && !r.local
                    && r.sample.as_ref().and_then(|s| s.name.as_deref()) == Some("a")
            }) {
                break;
            }
            sleep(SECOND / 20).await;
        }
    })
    .await
    .expect("operator did not receive replica sample");

    let account = [6; 32];
    let mut rx_a = a.hub.account_bus(account);
    let mut rx_b = b.hub.account_bus(account);
    let rolled = run_write(a.meta.clone(), move |tx| {
        let mut effects = vec![Effect::notify(account, NotifyKind::InviteAccepted, "never")];
        crate::cluster::enqueue(tx, &mut effects)?;
        Err::<(), StoreError>(StoreError::Aborted)
    })
    .await;
    assert!(rolled.is_err());
    for i in 0..12 {
        let node = if i % 2 == 0 { &a } else { &b };
        node.write_effects(move |tx| {
            tx.put(Table::Host, b"note", &[i])?;
            Ok::<_, StoreError>((
                (),
                vec![Effect::notify(
                    account,
                    NotifyKind::InviteAccepted,
                    i.to_string(),
                )],
            ))
        })
        .await
        .unwrap();
    }
    for rx in [&mut rx_a, &mut rx_b] {
        for i in 0..12 {
            let event = timeout(SECOND * 3, rx.recv()).await.unwrap().unwrap();
            assert_eq!(event.r#ref, i.to_string());
        }
    }

    // Exercise actual loopback TLS sockets in both directions.
    for (publisher, receiver) in [(&a, &b), (&b, &a)] {
        let space = [42; 16];
        let mut local = publisher.hub.space_bus(space);
        let mut remote = receiver.hub.space_bus(space);
        let origin = publisher.clone();
        let frame = vec![79u8; 65536];
        let marker = frame.clone();
        run_write(publisher.meta.clone(), move |tx| {
            origin.coordination.send_live(tx, space, 3, &frame)
        })
        .await
        .unwrap();
        let ev = timeout(SECOND * 3, remote.recv())
            .await
            .expect("remote LIVE")
            .unwrap();
        assert!(matches!(&*ev,SpaceEvent::Live{from:0,frame} if frame.as_ref()==marker));
        let ev = timeout(SECOND * 3, local.recv())
            .await
            .expect("local LIVE")
            .unwrap();
        assert!(matches!(&*ev,SpaceEvent::Live{from:3,frame} if frame.as_ref()==marker));
    }

    let mut jobs = tokio::task::JoinSet::new();
    for i in 0..1000 {
        let node = if i % 2 == 0 { a.clone() } else { b.clone() };
        jobs.spawn(async move {
            node.limits()
                .request("shared", Rate::per(1., 3600., 10.))
                .await
        });
    }
    let mut granted = 0;
    while let Some(job) = jobs.join_next().await {
        match job.unwrap() {
            Ok(()) => granted += 1,
            Err(e) => assert_eq!(*e.code(), fsync_proto::ErrorCode::RateLimited),
        }
    }
    assert_eq!(granted, 10);
    a.coordination.stop();
    drop(one);
    timeout(SECOND * 14, async {
        while !b.worker_leader() {
            assert!(b.serving());
            sleep(SECOND / 20).await;
        }
    })
    .await
    .expect("missing handoff");
    assert!(
        a.meta
            .write(&mut |tx| tx.put(Table::Host, b"stale", b"stale"))
            .is_err()
    );
    let rows = b.replicas().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].local && rows[0].leader);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE and FSYNC_TEST_S3_*"]
async fn live_foundation_cluster_graceful_restart_reuses_address_and_exclusive_slot() {
    let root = tempfile::tempdir().unwrap();
    for cluster in [false, true] {
        let prefix = hex::encode(crate::ids::random_bytes::<8>().unwrap());
        let cfg = node(root.path(), "restart", &prefix, cluster)
            .await
            .cfg
            .clone();
        for _ in 0..3 {
            let deps = ServerDeps::from_config(&cfg).await.unwrap();
            let server = Server::new(cfg.clone(), deps).await.unwrap();
            let state = server.state().clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            // A new server instance and connection, just as on a process
            // restart. Never wait for an eight-second stale peer expiry.
            let shutdown = async move {
                while !(state.serving() && state.worker_leader()) {
                    sleep(Duration::from_millis(5)).await;
                }
            };
            timeout(SECOND * 4, server.serve(listener, shutdown))
                .await
                .expect("the previous registration survived shutdown")
                .unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE and FSYNC_TEST_S3_*"]
async fn live_foundation_cluster_simultaneous_starts_preserve_active_replicas() {
    let root = tempfile::tempdir().unwrap();
    let prefix = hex::encode(crate::ids::random_bytes::<8>().unwrap());
    let first = node(root.path(), "first", &prefix, true).await;
    let _original = start(&first).await.unwrap();
    let restarts = first.coordination.restarts();
    let mut joins = tokio::task::JoinSet::new();
    let mut addresses = std::collections::HashSet::from([first.cfg.foundationdb.live_addr]);
    let mut queued = Vec::new();
    for i in 0..32 {
        loop {
            let n = node(root.path(), &format!("api-{i}"), &prefix, true).await;
            if addresses.insert(n.cfg.foundationdb.live_addr) {
                queued.push(n);
                break;
            }
        }
    }
    for n in queued {
        joins.spawn(async move { (start(&n).await, n) });
    }
    let mut started = Vec::new();
    let mut errors = Vec::new();
    let start = Instant::now();
    while let Some(job) = joins.join_next().await {
        match job.unwrap() {
            (Ok(tasks), state) => started.push((tasks, state)),
            (Err(error), _) => errors.push(error),
        }
    }
    eprintln!(
        "{} members ready in {:?}, {} failed",
        started.len(),
        start.elapsed(),
        errors.len()
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(first.replicas().unwrap().len(), 33);
    assert!(!restarts.has_changed().unwrap());
    assert!(first.serving() && first.worker_leader());
    assert!(
        started
            .iter()
            .all(|(_, n)| n.serving() && !n.worker_leader())
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE and FSYNC_TEST_S3_*"]
async fn live_foundation_cluster_parallel_bucket() {
    let root = tempfile::tempdir().unwrap();
    let prefix = hex::encode(crate::ids::random_bytes::<8>().unwrap());
    let mut nodes = vec![];
    let mut tasks = vec![];
    for i in 0..4 {
        let h = node(root.path(), &format!("api-{i}"), &prefix, true).await;
        tasks.push(start(&h).await.unwrap());
        nodes.push(h);
    }
    for i in 0..6 {
        let mut jobs = tokio::task::JoinSet::new();
        let hot = i >= 3;
        let rate = if hot {
            Rate::new(50., 200.)
        } else {
            Rate::per(1., 3600., 200.)
        };
        let key = format!("burst:{i}");
        let start = Instant::now();
        // Give each replica a chance to prepay some of the same burst
        // before all four contend for the rest of it.
        let warm = if hot { 8 } else { 0 };
        for j in 0..warm {
            nodes[j % nodes.len()]
                .limits()
                .request(&key, rate)
                .await
                .unwrap();
        }
        for j in warm..240 {
            let key = key.clone();
            let node = nodes[j % nodes.len()].clone();
            jobs.spawn(async move { node.limits().request(&key, rate).await });
        }
        let (mut granted, mut denied, mut unavailable) = (warm, 0, 0);
        while let Some(result) = jobs.join_next().await {
            match result.unwrap() {
                Ok(()) => granted += 1,
                Err(e) if *e.code() == fsync_proto::ErrorCode::RateLimited => denied += 1,
                Err(_) => unavailable += 1,
            }
        }
        eprintln!(
            "4 replicas, 240 requests, 200 tokens in {:?}: {granted} ok, {denied} denied, {unavailable} unavailable",
            start.elapsed()
        );
        if hot {
            let maximum = 200 + (start.elapsed().as_millis() as usize + 1).div_ceil(20);
            // Expiry, cancellations and conflicting transactions may
            // discard prepaid credits. They may never add to the burst.
            assert_eq!(unavailable, 0);
            assert!(
                (188..=maximum).contains(&granted),
                "{granted} exceeds {maximum} or lost too many credits"
            );
        } else {
            assert_eq!((granted, denied, unavailable), (200, 40, 0));
        }
    }
}
