//! PostgreSQL conformance tests. The live test needs a disposable database
//! specified by FSYNC_TEST_DATABASE_URL_FILE, never the deployment URL.
use fsync_server::store::{
    DatabaseConfig, Dir, KeyRange, MetaStore, PostgresStore, StoreError, Table, run_read, run_write,
};
use std::{ops::Bound, sync::Arc, time::Duration};

#[test]
fn configuration_is_explicit_and_redacted() {
    let mut c = DatabaseConfig::default();
    assert!(!c.enabled());
    assert!(
        c.apply_env(|k| (k == "FSYNC_DATABASE_CA_FILE").then(|| "ca.pem".into()))
            .is_err()
    );
    let mut c = DatabaseConfig::default();
    c.apply_env(|k| (k == "FSYNC_DATABASE_URL").then(|| "postgres://app:private@db/sync".into()))
        .unwrap();
    assert!(c.enabled());
    assert!(!format!("{c:?}").contains("private"));
    assert!(!serde_json::to_string(&c).unwrap().contains("private"));
    c.url_file = Some("another".into());
    assert!(c.validate().is_err());
    c.url_file = None;
    c.pool_size = 0;
    assert!(c.validate().is_err());
}

#[tokio::test]
async fn startup_deadline_covers_a_stalled_postgres_handshake() {
    let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = DatabaseConfig {
        url: Some(format!(
            "postgres://app@{}/sync",
            stalled.local_addr().unwrap()
        )),
        ..Default::default()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        cfg.wait_for_primary(Duration::from_millis(100)),
    )
    .await
    .expect("startup must remain bounded");
    assert!(result.unwrap_err().to_string().contains("timed out"));
}

async fn open() -> Arc<dyn MetaStore> {
    let cfg = DatabaseConfig {
        url_file: Some(
            std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                .expect("test database")
                .into(),
        ),
        ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
        ..Default::default()
    };
    cfg.wait_for_primary(Duration::from_secs(10)).await.unwrap();
    Arc::new(
        tokio::task::spawn_blocking(move || PostgresStore::open(&cfg))
            .await
            .unwrap()
            .unwrap(),
    )
}

const MAP: Table = Table::Host;
const COUNTER: Table = Table::NsReserved;
const KEY: &[u8] = b"postgres-conformance\0";
fn key(end: u8) -> Vec<u8> {
    [KEY, &[end]].concat()
}

#[tokio::test]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
async fn postgresql_binary_keys_durability_rollback_and_contention() -> Result<(), StoreError> {
    let db = open().await;
    run_write::<_, StoreError, _>(db.clone(), |tx| {
        for t in [MAP, COUNTER] {
            tx.delete_range(t, KeyRange::prefix(KEY, &mut vec![]))?;
        }
        for i in [255, 0, 127, 128, 1] {
            tx.put(MAP, &key(i), &[i])?;
            tx.add(COUNTER, &key(i), i64::from(i))?;
        }
        tx.put(MAP, &key(127), b"updated")?;
        tx.add(COUNTER, &key(127), -127)?;
        let rows = tx.scan(
            MAP,
            KeyRange::new(Bound::Excluded(&key(0)), Bound::Included(&key(128))),
            2,
            Dir::Desc,
        )?;
        assert_eq!(
            rows,
            [(key(128), vec![128]), (key(127), b"updated".to_vec())]
        );
        let rows = tx.scan_counters(COUNTER, KeyRange::prefix(KEY, &mut vec![]), 20, Dir::Asc)?;
        assert_eq!(rows, [(key(1), 1), (key(128), 128), (key(255), 255)]);
        tx.delete_range(MAP, KeyRange::between(&key(1), &key(255)))?;
        tx.add(COUNTER, &key(254), i64::MAX)?;
        Ok(())
    })
    .await?;
    // Disposable coordination records are visible to other pools but
    // independent of the durable map and have the same transaction semantics.
    let peer = open().await;
    run_write::<_, StoreError, _>(db.clone(), |tx| {
        tx.delete_range(Table::Transient, KeyRange::prefix(KEY, &mut vec![]))?;
        tx.put(Table::Transient, &key(0), b"pending")?;
        tx.put(Table::Transient, &key(1), b"unused")?;
        Ok(())
    })
    .await?;
    run_write::<_, StoreError, _>(peer, |tx| {
        assert_eq!(
            tx.get(Table::Transient, &key(0))?.as_deref(),
            Some(&b"pending"[..])
        );
        assert_eq!(tx.get(MAP, &key(0))?, Some(vec![0]));
        tx.delete(Table::Transient, &key(1))?;
        let rows = tx.scan(
            Table::Transient,
            KeyRange::prefix(KEY, &mut vec![]),
            2,
            Dir::Desc,
        )?;
        assert_eq!(rows, [(key(0), b"pending".to_vec())]);
        tx.delete_range(Table::Transient, KeyRange::prefix(KEY, &mut vec![]))
    })
    .await?;
    run_read::<_, StoreError, _>(db.clone(), |tx| {
        assert!(tx.get(Table::Transient, &key(0))?.is_none());
        Ok(())
    })
    .await?;
    drop(db);
    let db = open().await;
    let error = run_write::<_, StoreError, _>(db.clone(), |tx| {
        tx.delete(MAP, &key(0))?;
        let _ = tx.get(COUNTER, KEY);
        Ok(())
    })
    .await;
    assert!(matches!(error, Err(StoreError::WrongKind)));
    let error = run_write::<_, StoreError, _>(db.clone(), |tx| {
        tx.delete(MAP, &key(255))?;
        tx.add(COUNTER, &key(254), 1)
    })
    .await;
    assert!(matches!(error, Err(StoreError::Backend(_))));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let db = db.clone();
        tasks.spawn(async move {
            for _ in 0..20 {
                run_write::<_, StoreError, _>(db.clone(), |tx| {
                    let n = tx.counter(COUNTER, KEY)?;
                    tx.add(COUNTER, KEY, 1)?;
                    assert_eq!(tx.counter(COUNTER, KEY)?, n + 1);
                    Ok(())
                })
                .await?;
            }
            Ok::<_, StoreError>(())
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap()?;
    }
    run_read::<_, StoreError, _>(db.clone(), |tx| {
        let rows = tx.scan(MAP, KeyRange::prefix(KEY, &mut vec![]), 10, Dir::Asc)?;
        assert_eq!(rows, [(key(0), vec![0]), (key(255), vec![255])]);
        assert_eq!(tx.counter(COUNTER, KEY)?, 80);
        assert_eq!(tx.counter(COUNTER, &key(254))?, i64::MAX);
        Ok(())
    })
    .await?;
    run_write(db, |tx| {
        for t in [MAP, COUNTER] {
            tx.delete_range(t, KeyRange::prefix(KEY, &mut vec![]))?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
async fn serializable_read_does_not_wait_for_an_open_writer() {
    let db = open().await;
    let writer = db.clone();
    let (ready, started) = tokio::sync::oneshot::channel();
    let (finish, release) = std::sync::mpsc::channel();
    const K: &[u8] = b"postgres-uncommitted";
    let job = tokio::task::spawn_blocking(move || {
        let mut ready = Some(ready);
        writer.write(&mut |tx| {
            tx.put(MAP, K, b"pending")?;
            ready.take().unwrap().send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
            Err(StoreError::Aborted)
        })
    });
    started.await.unwrap();
    let value = tokio::time::timeout(
        Duration::from_secs(2),
        run_read::<_, StoreError, _>(db, |tx| tx.get(MAP, K)),
    )
    .await;
    finish.send(()).unwrap();
    assert!(matches!(job.await.unwrap(), Err(StoreError::Aborted)));
    assert_eq!(value.expect("blocked behind writer").unwrap(), None);
}
