use super::*;
use crate::{Config, DatabaseConfig, Server, ServerDeps, blob::S3Config};
use std::path::Path;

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
