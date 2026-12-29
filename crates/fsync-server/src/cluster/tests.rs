use super::postgres::{HEARTBEAT, TIMEOUT, participate};
use super::*;
use crate::{Config, DatabaseConfig, Server, ServerDeps, blob::S3Config};
use std::path::Path;
use tokio::{sync::mpsc, time::timeout};

// The exclusive admission test needs the database to itself.
static DATABASE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn node(root: &Path, name: &str, cluster: bool) -> AppState {
    let mut s3 = None;
    S3Config::apply_env(&mut s3, |key| {
        let suffix = key.strip_prefix("FSYNC_S3_")?;
        std::env::var(format!("FSYNC_TEST_S3_{suffix}")).ok()
    })
    .unwrap();
    let mut cfg = Config {
        data_dir: root.join(name),
        database: DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            ..Default::default()
        },
        s3: Some(s3.expect("set FSYNC_TEST_S3_BUCKET and credentials")),
        cluster,
        replica_name: Some(name.to_owned()),
        ..Default::default()
    };
    cfg.oidc.dev_issuer = false;
    let deps = ServerDeps::from_config(&cfg).await.unwrap();
    Server::new(cfg, deps).await.unwrap().state().clone()
}

async fn wait_for(test: impl Fn() -> bool) {
    timeout(Duration::from_secs(10), async {
        while !test() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("state did not converge");
}

#[tokio::test]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn live_cluster_reconnect_refuses_a_newer_schema() {
    let _db = DATABASE.lock().await;
    let root = tempfile::tempdir().unwrap();
    let node = node(root.path(), "paused", true).await;
    // Shadow the real table only for the reconnecting session. It will
    // acquire the deployment lock but must not begin serving or electing.
    let (config, tls) = node.meta.postgres().unwrap().target();
    let (client, driver) = config.connect(tls).await.unwrap();
    let task = tokio::spawn(driver);
    client
        .batch_execute(
            "CREATE TEMP TABLE fsync_schema(singleton bool, version integer);
        INSERT INTO fsync_schema VALUES (true, 9999)",
        )
        .await
        .unwrap();
    let (_, rx) = mpsc::channel(1);
    let error = timeout(TIMEOUT, participate(&node, &mut None, &client, rx))
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported PostgreSQL schema version")
    );
    assert!(!node.serving() && !node.worker_leader());
    drop(client);
    task.await.unwrap().unwrap();
    let _tasks = start(&node).await.unwrap();
    assert!(node.serving());
}

#[tokio::test]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn live_cluster_leadership_and_reconnect() {
    let _db = DATABASE.lock().await;
    let root = tempfile::tempdir().unwrap();
    let a = node(root.path(), "a", true).await;
    let b = node(root.path(), "b", true).await;
    let single = node(root.path(), "single", false).await;
    let _a = start(&a).await.unwrap();
    let _b = start(&b).await.unwrap();
    assert!(a.serving() && b.serving() && a.worker_leader() && !b.worker_leader());
    assert!(
        start(&single).await.is_err(),
        "must not mix deployment modes"
    );

    let peers = |node: &AppState| {
        let st = node.clone();
        async move {
            tokio::task::spawn_blocking(move || st.replicas().unwrap())
                .await
                .unwrap()
        }
    };
    timeout(TIMEOUT, async {
        loop {
            let current = peers(&b).await;
            assert_eq!(current.len(), 2);
            assert_eq!(current.iter().filter(|r| r.leader).count(), 1);
            if let Some(peer) = current.iter().find(|r| !r.local)
                && let Some(s) = &peer.sample
            {
                assert!(peer.leader);
                assert_eq!(s.name.as_deref(), Some("a"));
                assert!(s.database.is_some());
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    // Terminate only the test server's dedicated coordination session.
    // A healthy transaction pool must not hide loss of this connection.
    let (config, tls) = a.meta.postgres().unwrap().target();
    let (client, driver) = config.connect(tls).await.unwrap();
    let task = tokio::spawn(driver);
    let pid = a.coordination.pid.load(Ordering::Acquire);
    let mut restarts = a.coordination.restarts();
    let row = client
        .query_one(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE
          pid = $1 AND datname = current_database() AND application_name='fsync-coordination'",
            &[&pid],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0));
    timeout(TIMEOUT, restarts.changed()).await.unwrap().unwrap();
    assert!(!a.serving() && !a.worker_leader());
    assert!(b.serving());
    wait_for(|| a.serving() && a.worker_leader() != b.worker_leader()).await;
    assert_ne!(a.coordination.pid.load(Ordering::Acquire), pid);
    let current = peers(&a).await;
    assert_eq!(current.len(), 2);
    assert!(!current.iter().any(|r| r.id == pid));
    assert_eq!(current.iter().filter(|r| r.leader).count(), 1);
    let local = current.iter().find(|r| r.local).unwrap();
    assert!(local.sample.as_ref().unwrap().reconnects >= 1);

    drop((_a, _b));
    let _single = timeout(TIMEOUT, async {
        loop {
            if let Ok(s) = start(&single).await {
                return s;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        start(&b).await.is_err(),
        "an exclusive session blocks replicas"
    );
    assert!(start(&a).await.is_err());
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn live_cluster_commit_order_rollback_and_no_live_rows() {
    use crate::{
        Effect, StoreError,
        hub::{NotifyKind, SpaceEvent},
        run_write,
    };
    let _db = DATABASE.lock().await;
    let root = tempfile::tempdir().unwrap();
    let a = node(root.path(), "a", true).await;
    let b = node(root.path(), "b", true).await;
    let _a = start(&a).await.unwrap();
    let _b = start(&b).await.unwrap();
    let (config, tls) = a.meta.postgres().unwrap().target();
    let (client, driver) = config.connect(tls).await.unwrap();
    let task = tokio::spawn(driver);
    let account = crate::ids::random_bytes().unwrap();
    let space = crate::ids::random_bytes().unwrap();
    let mut one = a.hub.account_bus(account);
    let mut two = b.hub.account_bus(account);
    let rolled_back = run_write(a.meta.clone(), move |tx| {
        let mut fx = vec![Effect::notify(
            account,
            NotifyKind::InviteAccepted,
            "rollback",
        )];
        super::enqueue(tx, &mut fx)?;
        Err::<(), StoreError>(StoreError::Aborted)
    })
    .await;
    assert!(rolled_back.is_err());
    for i in 0..12 {
        let server = if i % 2 == 0 { &a } else { &b };
        server
            .write_effects(move |_| {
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
    for rx in [&mut one, &mut two] {
        for i in 0..12 {
            let note = timeout(TIMEOUT, rx.recv()).await.unwrap().unwrap();
            assert_eq!(note.r#ref, i.to_string());
        }
    }
    let mut live = b.hub.space_bus(space);
    let origin = a.clone();
    // A unique frame must reach a peer but never enter either transient
    // storage or the event table. Other tests may use the same database.
    let marker = crate::ids::random_bytes::<48>().unwrap();
    run_write(a.meta.clone(), move |tx| {
        origin.coordination.send_live(tx, space, 1, &marker)
    })
    .await
    .unwrap();
    let ev = timeout(TIMEOUT, live.recv()).await.unwrap().unwrap();
    assert!(matches!(&*ev, SpaceEvent::Live { from:0, frame } if frame.as_ref() == &marker[..]));
    let row = client
        .query_one(
            "SELECT NOT EXISTS (SELECT FROM fsync_relay WHERE position($1::bytea in payload) > 0)
            AND NOT EXISTS (SELECT FROM fsync_transient WHERE position($1::bytea in v) > 0)",
            &[&&marker[..]],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0));
    // LIVE is deliberately absent from the table codec even on misuse.
    let mut buf = Vec::new();
    assert!(ciborium::into_writer(&*ev, &mut buf).is_err());
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn live_cluster_late_commit_survives_cleanup_and_live_flood() {
    use crate::{Effect, StoreError, hub::NotifyKind};
    let _db = DATABASE.lock().await;
    let root = tempfile::tempdir().unwrap();
    let a = node(root.path(), "a", true).await;
    let b = node(root.path(), "b", true).await;
    let _a = start(&a).await.unwrap();
    let _b = start(&b).await.unwrap();
    let (config, tls) = a.meta.postgres().unwrap().target();
    let (mut client, driver) = config.connect(tls).await.unwrap();
    let task = tokio::spawn(driver);
    let account = crate::ids::random_bytes().unwrap();
    let mut notes = b.hub.account_bus(account);
    let mut restart = b.coordination.restarts();
    let mut payload = vec![1];
    ciborium::into_writer(
        &[Effect::notify(account, NotifyKind::SpaceAdded, "late")],
        &mut payload,
    )
    .unwrap();
    let tx = client.transaction().await.unwrap();
    let id: i64 = tx.query_one(
        "INSERT INTO fsync_relay (payload, created) VALUES ($1, now() - interval '3 minutes') RETURNING id",
        &[&payload],
    ).await.unwrap().get(0);
    // A different backend takes the cleanup snapshot while the old row is
    // still invisible. Other commits must reach subscribers in the meantime.
    let meta = a.meta.clone();
    let horizon =
        tokio::task::spawn_blocking(move || meta.postgres().unwrap().relay_snapshot().unwrap())
            .await
            .unwrap();
    a.write_effects(move |_| {
        Ok::<_, StoreError>((
            (),
            (0..140)
                .map(|i| Effect::notify(account, NotifyKind::SpaceAdded, i.to_string()))
                .collect(),
        ))
    })
    .await
    .unwrap();
    for i in 0..140 {
        assert_eq!(
            timeout(TIMEOUT, notes.recv()).await.unwrap().unwrap().r#ref,
            i.to_string()
        );
    }
    tx.commit().await.unwrap();
    let meta = a.meta.clone();
    tokio::task::spawn_blocking(move || {
        meta.postgres()
            .unwrap()
            .expire_relay(&horizon, 2048)
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        client
            .query_opt("SELECT FROM fsync_relay WHERE id=$1", &[&id])
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        timeout(TIMEOUT, notes.recv()).await.unwrap().unwrap().r#ref,
        "late"
    );
    // Far more ephemeral messages than fit in the bounded LIVE queue.
    // They must never evict a durable revocation or restart the node.
    let handle = b.hub.register_conn(account, [9; 16], [7; 32]);
    client
        .batch_execute(
            "SELECT pg_notify('fsync_live_v1', i::text) FROM generate_series(1, 12000) AS s(i)",
        )
        .await
        .unwrap();
    a.write_effects(move |_| {
        Ok::<_, StoreError>((
            (),
            vec![Effect::Kill(crate::hub::KillSelector::Account(account))],
        ))
    })
    .await
    .unwrap();
    wait_for(|| handle.is_killed()).await;
    assert!(!restart.has_changed().unwrap());
    assert!(
        notes.try_recv().is_err(),
        "late row must be delivered only once"
    );
    // Prove a subsequent horizon does release the old committed row.
    let meta = a.meta.clone();
    tokio::task::spawn_blocking(move || {
        let pg = meta.postgres().unwrap();
        let horizon = pg.relay_snapshot().unwrap();
        pg.expire_relay(&horizon, 2048).unwrap()
    })
    .await
    .unwrap();
    assert!(
        client
            .query_opt("SELECT FROM fsync_relay WHERE id=$1", &[&id])
            .await
            .unwrap()
            .is_none()
    );

    // An incompatible event cannot be skipped on an open socket. The new
    // connection starts with a fresh snapshot, so the bad row cannot loop.
    client
        .execute(
            "INSERT INTO fsync_relay(payload) VALUES ($1)",
            &[&vec![255u8]],
        )
        .await
        .unwrap();
    timeout(TIMEOUT, restart.changed()).await.unwrap().unwrap();
    wait_for(|| b.serving()).await;
    sleep(Duration::from_millis(250)).await;
    assert!(!restart.has_changed().unwrap());
    b.coordination.stop();
    sleep(HEARTBEAT + Duration::from_millis(100)).await;
    assert!(!b.serving());
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn live_cluster_one_budget_during_a_denial_burst() {
    use crate::ratelimit::Rate;
    let _db = DATABASE.lock().await;
    let root = tempfile::tempdir().unwrap();
    let a = node(root.path(), "a", true).await;
    let b = node(root.path(), "b", true).await;
    let key = hex::encode(crate::ids::random_bytes::<32>().unwrap());
    let mut attempts = tokio::task::JoinSet::new();
    for i in 0..1_000 {
        let node = if i % 2 == 0 { a.clone() } else { b.clone() };
        let id = key.clone();
        attempts.spawn(async move { node.limits().request(&id, Rate::per(1., 3600., 10.)).await });
    }
    let mut passed = 0;
    while let Some(result) = attempts.join_next().await {
        match result.unwrap() {
            Ok(_) => passed += 1,
            Err(err) => assert_eq!(*err.code(), fsync_proto::ErrorCode::RateLimited),
        }
    }
    assert_eq!(passed, 10);
    // The same key with a different rate or a different cost cannot
    // inherit a stale local denial. Subsecond waits stay subsecond.
    let key = format!("{key}-small");
    let rate = Rate::new(5., 4.);
    let r = a.limits();
    r.request_cost(&key, rate, 3.).await.unwrap();
    assert!(r.request_cost(&key, rate, 4.).await.is_err());
    r.request(&key, rate).await.unwrap();
    assert!(r.request(&key, rate).await.is_err());
    sleep(Duration::from_millis(260)).await;
    r.request(&key, rate).await.unwrap();
}

/// The admission session must outlive the shutdown signal for as long as a request
/// runs, and keep every other server out until then.
#[tokio::test]
#[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
async fn live_postgres_drain_keeps_admission_for_a_running_write() {
    use crate::{StoreError, Table, run_write};
    let _db = DATABASE.lock().await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = Config {
        data_dir: root.path().to_owned(),
        database: DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            ..Default::default()
        },
        ..Default::default()
    };
    cfg.oidc.dev_issuer = false;
    let open = async || {
        let deps = ServerDeps::from_config(&cfg).await.unwrap();
        Server::new(cfg.clone(), deps).await.unwrap()
    };
    let server = open().await;
    let next = open().await.state().clone();
    let state = server.state().clone();
    let gates = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let (shared, meta) = (gates.clone(), state.meta.clone());
    let app = axum::Router::new().route(
        "/write",
        axum::routing::get(async move || {
            shared.0.notify_one();
            shared.1.notified().await;
            run_write(meta, |tx| tx.put(Table::Host, b"drain-test", b"stored"))
                .await
                .map(|()| "stored")
                .map_err(|e: StoreError| e.to_string())
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/write", listener.local_addr().unwrap());
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(server.serve_router(app, listener, async {
        let _ = stopped.await;
    }));
    wait_for(|| state.serving() && state.worker_leader()).await;
    let request = tokio::spawn(async move { reqwest::get(url).await.unwrap() });
    gates.0.notified().await;
    stop.send(()).unwrap();
    wait_for(|| !state.serving() && !state.worker_leader()).await;
    // More than one heartbeat later the session still holds the exclusive lock.
    sleep(HEARTBEAT * 2).await;
    let refused = start(&next).await.err().expect("admission is still held");
    assert!(refused.to_string().contains("another server"), "{refused}");
    gates.1.notify_one();
    let reply = request.await.unwrap();
    assert_eq!(reply.text().await.unwrap(), "stored");
    timeout(TIMEOUT, task).await.unwrap().unwrap().unwrap();
    // No detached work can use the old pool once another server may start.
    let stale = run_write(state.meta.clone(), |tx| {
        tx.put(Table::Host, b"drain-test", b"stale")
    })
    .await;
    assert!(matches!(stale, Err(StoreError::PoolBusy)), "{stale:?}");
    let _next = timeout(TIMEOUT, async {
        loop {
            if let Ok(tasks) = start(&next).await {
                return tasks;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    run_write::<_, StoreError, _>(next.meta.clone(), |tx| {
        assert_eq!(
            tx.get(Table::Host, b"drain-test")?.as_deref(),
            Some(&b"stored"[..])
        );
        tx.delete(Table::Host, b"drain-test")
    })
    .await
    .unwrap();
}
