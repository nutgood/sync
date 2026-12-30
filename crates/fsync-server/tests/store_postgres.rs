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
    for n in ["0", "3", "257", "65536", "auto"] {
        assert!(
            c.apply_env(|key| (key == "FSYNC_DATABASE_PARTITIONS").then(|| n.into()))
                .is_err()
        );
    }
    c.apply_env(|key| (key == "FSYNC_DATABASE_PARTITIONS").then(|| "16".into()))
        .unwrap();
    assert_eq!(c.partitions, Some(16));
    assert!(
        DatabaseConfig {
            partitions: Some(8),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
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
        partitions: std::env::var("FSYNC_TEST_DATABASE_PARTITIONS")
            .ok()
            .map(|v| v.parse().unwrap()),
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
    let activity = db.postgres().unwrap().activity();
    assert_eq!(activity.commits, 80);
    assert_eq!(activity.failures, 2);
    assert_eq!(activity.attempts, 82 + activity.conflicts);
    assert_eq!(activity.retries, activity.conflicts);
    assert!(activity.checkouts >= activity.attempts);
    assert!(activity.write_us > 0 && activity.capacity >= activity.open);
    assert!(
        !serde_json::to_string(&activity)
            .unwrap()
            .contains("postgres-conformance")
    );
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

#[tokio::test]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
async fn concurrent_writers_cannot_skew_a_cross_key_invariant() {
    let a = open().await;
    let b = open().await;
    let left = vec![0x2b; 32];
    let right = vec![0xaf; 32];
    let table = Table::AccountSpace;
    let setup = [left.clone(), right.clone()];
    run_write::<_, StoreError, _>(a.clone(), move |tx| {
        for k in &setup {
            tx.delete(table, k)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    // Each transaction tries to claim one key iff the other is absent.
    // Both first attempts must observe the empty state. A plain MVCC
    // snapshot would allow both transactions to commit.
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let contender = |db: Arc<dyn MetaStore>, read: Vec<u8>, claim: Vec<u8>| {
        let barrier = barrier.clone();
        let mut first = true;
        run_write::<_, StoreError, _>(db, move |tx| {
            let absent = tx.get(table, &read)?.is_none();
            if first {
                assert!(absent);
                first = false;
                barrier.wait();
            }
            if absent {
                tx.put(table, &claim, b"claimed")?;
            }
            Ok(absent)
        })
    };
    let (x, y) = tokio::join!(
        contender(a.clone(), left.clone(), right.clone()),
        contender(b, right.clone(), left.clone())
    );
    assert_ne!(x.unwrap(), y.unwrap());
    run_write::<_, StoreError, _>(a, move |tx| {
        assert_ne!(
            tx.get(table, &left)?.is_some(),
            tx.get(table, &right)?.is_some()
        );
        tx.delete(table, &left)?;
        tx.delete(table, &right)
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
async fn empty_ranges_exclude_phantoms_across_pools_but_leave_other_prefixes_free() {
    let a = open().await;
    let b = open().await;
    let table = Table::Medge;
    let counter = Table::MedgeRev;
    let prefix = [0xff; 32]; // its successor is unbounded
    let point = [0xff; 40];
    let other = [0x7a; 40];
    let (ready, started) = tokio::sync::oneshot::channel();
    let (done, release) = std::sync::mpsc::channel();
    let job = tokio::task::spawn_blocking(move || {
        let mut notify = Some(ready);
        a.write(&mut |tx| {
            let mut buf = vec![];
            let range = KeyRange::prefix(&prefix, &mut buf);
            assert!(tx.scan(table, range, 1, Dir::Desc)?.is_empty());
            assert!(tx.scan_counters(counter, range, 1, Dir::Asc)?.is_empty());
            let pages = tx.prefix_keys(table, &[vec![0x68; 32], vec![0x69; 32]], 8)?;
            assert_eq!(pages.len(), 2);
            assert!(pages.iter().all(Vec::is_empty));
            notify.take().unwrap().send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(tx.scan(table, range, 1, Dir::Asc)?.is_empty());
            assert_eq!(tx.counter(counter, &point)?, 0);
            Ok(())
        })
    });
    started.await.unwrap();
    tokio::task::spawn_blocking(move || {
        for mode in 0..7 {
            let denied = b.write(&mut |tx| {
                tx.put(table, &other, b"must roll back")?;
                let _ignored = match mode {
                    0 => tx.put(table, &point, b"phantom"),
                    1 => tx.add(counter, &point, 1),
                    2 => tx.delete_range(table, KeyRange::all()),
                    3 => tx.delete_range(counter, KeyRange::from(&[0xff; 8])),
                    6 => tx.put(table, &[0x69; 40], b"phantom"),
                    4 => tx.prefetch_for_update(
                        &mut [(table, point.to_vec()), (counter, other.to_vec())].into_iter(),
                    ),
                    _ => tx.prefetch_for_update(
                        &mut [(counter, point.to_vec()), (table, other.to_vec())].into_iter(),
                    ),
                };
                Ok(())
            });
            assert!(matches!(denied, Err(StoreError::Conflict)));
        }
        b.write(&mut |tx| {
            assert!(tx.get(table, &other)?.is_none());
            tx.put(table, &other, b"independent")?;
            tx.delete(table, &other)
        })
        .unwrap();
    })
    .await
    .unwrap();
    done.send(()).unwrap();
    job.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
async fn bulk_points_do_not_escalate_but_broad_ranges_still_exclude_other_writers() {
    let db = open().await;
    let mut jobs = tokio::task::JoinSet::new();
    for batch in 0..3u8 {
        let db = db.clone();
        jobs.spawn(async move {
            run_write::<_, StoreError, _>(db, move |tx| {
                for i in 0..160u8 {
                    tx.put(Table::ManifestSpace, &[batch, i, 1, 2, 3, 4, 5, 6], &[i])?;
                }
                Ok(())
            })
            .await
            .unwrap();
        });
    }
    while let Some(job) = jobs.join_next().await {
        job.unwrap();
    }
    // Hundreds of distinct keys never require a table-wide lock.
    assert_eq!(db.postgres().unwrap().activity().table_writes, 0);
    run_write::<_, StoreError, _>(db.clone(), |tx| {
        for batch in 0..3u8 {
            let prefix = [batch];
            let mut buf = vec![];
            let range = KeyRange::prefix(&prefix, &mut buf);
            assert_eq!(
                tx.scan(Table::ManifestSpace, range, 1000, Dir::Asc)?.len(),
                160
            );
            tx.delete_range(Table::ManifestSpace, range)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(db.postgres().unwrap().activity().table_writes, 1);
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn prefetched_rows_observe_updates_ranges_rollback_and_absence() -> Result<(), StoreError> {
    let db = open().await;
    const PREFIX: &[u8] = b"prefetch-test-transaction-boundaries";
    let k = |i: u32| [PREFIX, &i.to_be_bytes()].concat();
    let keys = move || {
        (0..2200).flat_map(move |i| [(MAP, k(i)), (COUNTER, k(i)), (Table::Transient, k(i))])
    };
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        for i in 0..2200 {
            tx.put(MAP, &k(i), &i.to_be_bytes())?;
            tx.put(Table::Transient, &k(i), b"t")?;
            tx.add(COUNTER, &k(i), i64::from(i) + 1)?;
        }
        tx.put(MAP, &k(0), &vec![42; 8192])?;
        Ok(())
    })
    .await?;
    let failed = run_write::<_, StoreError, _>(db.clone(), move |tx| {
        tx.put(MAP, &k(1), b"pending")?;
        tx.delete(Table::Transient, &k(2))?;
        tx.add(COUNTER, &k(3), -4)?;
        tx.prefetch(&mut keys().chain([(MAP, k(1)), (MAP, k(2200)), (COUNTER, k(3))]))?;
        assert_eq!(tx.get(MAP, &k(0))?, Some(vec![42; 8192]));
        assert_eq!(tx.get(MAP, &k(1))?, Some(b"pending".to_vec()));
        assert_eq!(tx.get(MAP, &k(2200))?, None);
        assert_eq!(tx.get(Table::Transient, &k(2))?, None);
        assert_eq!(tx.counter(COUNTER, &k(3))?, 0);
        assert_eq!(tx.counter(COUNTER, &k(2199))?, 2200);
        tx.put(MAP, &k(2200), b"new")?;
        tx.add(COUNTER, &k(3), -7)?;
        assert_eq!(
            tx.scan(MAP, KeyRange::prefix(PREFIX, &mut vec![]), 3000, Dir::Desc)?
                .len(),
            2201
        );
        assert_eq!(
            tx.scan_counters(COUNTER, KeyRange::between(&k(3), &k(4)), 2, Dir::Asc)?,
            vec![(k(3), -7)]
        );
        tx.prefetch(&mut keys())?;
        for t in [MAP, COUNTER, Table::Transient] {
            tx.delete_range(t, KeyRange::prefix(PREFIX, &mut vec![]))?;
        }
        assert_eq!(tx.get(MAP, &k(1))?, None);
        assert_eq!(tx.counter(COUNTER, &k(3))?, 0);
        assert_eq!(tx.get(Table::Transient, &k(4))?, None);
        Err::<(), _>(StoreError::Aborted)
    })
    .await;
    assert!(matches!(failed, Err(StoreError::Aborted)));
    run_read::<_, StoreError, _>(db.clone(), move |tx| {
        tx.prefetch(&mut keys())?;
        assert_eq!(tx.get(MAP, &k(0))?, Some(vec![42; 8192]));
        assert_eq!(tx.get(MAP, &k(2200))?, None);
        for i in 1..2200 {
            assert_eq!(tx.get(MAP, &k(i))?, Some(i.to_be_bytes().to_vec()));
            assert_eq!(tx.get(Table::Transient, &k(i))?, Some(b"t".to_vec()));
            assert_eq!(tx.counter(COUNTER, &k(i))?, i64::from(i) + 1);
        }
        Ok(())
    })
    .await?;
    run_write(db, |tx| {
        for t in [MAP, COUNTER, Table::Transient] {
            tx.delete_range(t, KeyRange::prefix(PREFIX, &mut vec![]))?;
        }
        Ok(())
    })
    .await
}

async fn capped_pages(db: Arc<dyn MetaStore>) -> Result<(), StoreError> {
    const PREFIX: &[u8] = b"sized-pages/";
    let row = |n| [PREFIX, &[n]].concat();
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        for (n, len) in [3, 2, 1_000_000, 0, 4].into_iter().enumerate() {
            tx.put(MAP, &row(n as u8), &vec![n as u8; len])?;
        }
        let mut top = Vec::new();
        let range = KeyRange::prefix(PREFIX, &mut top);
        let head = tx.scan_capped(MAP, range, 10, Dir::Asc, 5)?;
        assert_eq!(head.len(), 2);
        assert_eq!(head.last().unwrap().0, row(1));
        let tail = tx.scan_capped(MAP, range, 10, Dir::Desc, 4)?;
        assert_eq!(tail.len(), 2);
        assert_eq!(tail.last().unwrap().0, row(3));
        Ok(())
    })
    .await?;
    run_read::<_, StoreError, _>(db, move |tx| {
        let mut top = Vec::new();
        let range = KeyRange::prefix(PREFIX, &mut top);
        let mut after: Option<Vec<u8>> = None;
        let mut sizes = Vec::new();
        loop {
            let r = if let Some(k) = &after {
                range.with_start(Bound::Excluded(k))
            } else {
                range
            };
            let page = tx.scan_capped(MAP, r, 20, Dir::Asc, 5)?;
            let Some((k, _)) = page.last() else { break };
            sizes.push(page.len());
            after = Some(k.clone());
        }
        assert_eq!(sizes, [2, 1, 2]);
        assert_eq!(tx.scan_capped(MAP, range, 10, Dir::Asc, 0)?.len(), 1);
        assert_eq!(
            tx.scan_capped(MAP, range, 1, Dir::Desc, usize::MAX)?.len(),
            1
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn sqlite_caps_payloads_before_decoding() {
    let tmp = tempfile::tempdir().unwrap();
    let db = fsync_server::store::SqliteStore::open(tmp.path().join("pages")).unwrap();
    capped_pages(Arc::new(db)).await.unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn postgres_caps_payloads_before_decoding() {
    capped_pages(open().await).await.unwrap();
}

async fn prefix_pages(db: Arc<dyn MetaStore>) -> Result<(), StoreError> {
    let table = Table::SpaceChild;
    let start = vec![0x25; 16];
    let missing = vec![0x35; 16];
    let trailing = vec![0xff; 16];
    let mut overlapping = start.clone();
    overlapping.push(3);
    let prefixes = vec![overlapping.clone(), missing, start.clone(), start.clone()];
    let row = |k: &[u8], n: u8| [k, &[n]].concat();
    run_write::<_, StoreError, _>(db.clone(), {
        let start = start.clone();
        let trailing = trailing.clone();
        let prefixes = prefixes.clone();
        move |tx| {
            for i in (1..=4).rev() {
                tx.put(table, &row(&start, i), &[i])?;
            }
            tx.put(table, &row(&trailing, 1), b"last")?;
            let a = tx.prefix_keys(table, &prefixes, 2)?;
            assert_eq!(a[0], [row(&start, 3)]);
            assert!(a[1].is_empty());
            assert_eq!(a[2], [row(&start, 1), row(&start, 2)]);
            assert_eq!(a[3], a[2]);
            let reverse = Table::MedgeRev;
            tx.add(reverse, &row(&start, 2), 1)?;
            tx.add(reverse, &row(&start, 1), 1)?;
            tx.add(reverse, &row(&start, 2), -1)?;
            let p = tx.prefix_keys(reverse, &prefixes, 2)?;
            assert!(p[0].is_empty() && p[1].is_empty());
            assert_eq!(p[2], [row(&start, 1)]);
            assert_eq!(p[3], p[2]);
            assert_eq!(tx.counter(reverse, &row(&start, 2))?, 0);
            tx.delete(reverse, &row(&start, 1))?;
            assert!(
                tx.prefix_keys(reverse, &prefixes, 1)?
                    .iter()
                    .all(Vec::is_empty)
            );
            tx.delete(table, &row(&start, 1))?;
            assert_eq!(tx.prefix_keys(table, &prefixes, 1)?[2], [row(&start, 2)]);
            Ok(())
        }
    })
    .await?;
    let too_many = prefixes.clone();
    let invalid =
        run_read::<_, StoreError, _>(db.clone(), move |tx| tx.prefix_keys(table, &too_many, 2501))
            .await;
    assert!(matches!(invalid, Err(StoreError::Backend(_))));
    run_read::<_, StoreError, _>(db, move |tx| {
        let grouped = tx.prefix_keys(table, &prefixes, 4)?;
        assert_eq!(grouped[2], [row(&start, 2), row(&start, 3), row(&start, 4)]);
        // Short and overlapping prefixes use one read-only index query.
        let short = tx.prefix_keys(table, &[vec![0x25], vec![0x35], start.clone()], 2)?;
        assert_eq!(short[0], grouped[2][..2]);
        assert!(short[1].is_empty());
        assert_eq!(short[2], short[0]);
        let edges = tx.prefix_keys(table, &[start.clone(), trailing.clone()], 3)?;
        assert_eq!(edges[0], grouped[2]);
        assert_eq!(edges[1], [row(&trailing, 1)]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn sqlite_prefix_pages_observe_independent_limits_and_cached_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let db = fsync_server::store::SqliteStore::open(tmp.path().join("prefixes")).unwrap();
    prefix_pages(Arc::new(db)).await.unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn postgres_prefix_pages_observe_independent_limits_and_cached_writes() {
    prefix_pages(open().await).await.unwrap();
}

/// Overlapping upload checks read SpaceHead inside write transactions. A
/// queued commit must be able to drain that stream across different pools.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
async fn overlapping_readers_in_writers_cannot_starve_a_commit() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::time::Instant;
    let readers = open().await;
    let writer = open().await;
    const K: &[u8] = b"fairness-space-1";
    run_write::<_, StoreError, _>(writer.clone(), |tx| tx.put(Table::SpaceHead, K, b"before"))
        .await
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicUsize::new(0));
    let mut joins = vec![];
    for i in 0..8 {
        let db = readers.clone();
        let live = active.clone();
        let end = stop.clone();
        joins.push(tokio::task::spawn_blocking(move || {
            let until = Instant::now() + Duration::from_secs(7);
            while !end.load(SeqCst) && Instant::now() < until {
                let result = db.write(&mut |tx| {
                    if i % 2 == 0 {
                        tx.prefetch(&mut std::iter::once((Table::SpaceHead, K.to_vec())))?;
                    }
                    let row = tx.get(Table::SpaceHead, K)?;
                    if row.as_deref() == Some(b"after".as_slice()) {
                        return Ok(());
                    }
                    assert_eq!(row.as_deref(), Some(b"before".as_slice()));
                    live.fetch_add(1, SeqCst);
                    std::thread::sleep(Duration::from_millis(65 + i * 7));
                    live.fetch_sub(1, SeqCst);
                    assert_eq!(tx.get(Table::SpaceHead, K)?, row);
                    Ok(())
                });
                match result {
                    Ok(()) => (),
                    Err(StoreError::Conflict) => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("reader: {e}"),
                }
            }
        }));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while active.load(SeqCst) < 5 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("readers did not overlap");
    let start = Instant::now();
    let result =
        run_write::<_, StoreError, _>(writer.clone(), |tx| tx.put(Table::SpaceHead, K, b"after"))
            .await;
    let elapsed = start.elapsed();
    stop.store(true, SeqCst);
    for j in joins {
        j.await.unwrap();
    }
    result.unwrap();
    println!("queued commit under eight readers: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "waited {elapsed:?}");
    run_write::<_, StoreError, _>(writer, |tx| tx.delete(Table::SpaceHead, K))
        .await
        .unwrap();
}

/// Exercise every small prepared statement shape and the larger lateral
/// lookup. Tagged keys intentionally overlap. Padded parameters, duplicates,
/// absent counters and values over the inline cap must stay distinguishable.
#[tokio::test]
#[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
async fn point_batches_preserve_input_order_absence_and_large_values() -> Result<(), StoreError> {
    let db = open().await;
    fn width(i: usize) -> usize {
        [4096, 5000, 65536, 65537][i % 4]
    }
    let keys: Vec<_> = (0u8..33)
        .map(|i| [&[i.wrapping_mul(17)][..], b"point-batch", &[0, 0xff]].concat())
        .collect();
    for n in [1, 2, 3, 4, 5, 6, 7, 8, 9, 16, 32, 33] {
        let keys = keys[..n].to_vec();
        let seed = keys.clone();
        run_write::<_, StoreError, _>(db.clone(), move |tx| {
            for (i, k) in seed.iter().enumerate() {
                tx.put(MAP, k, &vec![i as u8; width(i)])?;
                tx.add(COUNTER, k, -(i as i64) - 1)?;
                tx.put(Table::Transient, k, b"")?;
            }
            Ok(())
        })
        .await?;
        let verify = keys.clone();
        run_write::<_, StoreError, _>(db.clone(), move |tx| {
            let ks = || {
                verify.iter().rev().flat_map(|k| {
                    [
                        (MAP, k.clone()),
                        (COUNTER, k.clone()),
                        (Table::Transient, k.clone()),
                    ]
                })
            };
            tx.prefetch_for_update(&mut ks())?;
            tx.prefetch(&mut ks().chain(ks()))?;
            for (i, k) in verify.iter().enumerate() {
                assert_eq!(tx.get(MAP, k)?, Some(vec![i as u8; width(i)]));
                assert_eq!(tx.counter(COUNTER, k)?, -(i as i64) - 1);
                assert_eq!(tx.get(Table::Transient, k)?, Some(vec![]));
                for t in [MAP, COUNTER, Table::Transient] {
                    tx.delete(t, k)?;
                }
            }
            Ok(())
        })
        .await?;
        run_read::<_, StoreError, _>(db.clone(), move |tx| {
            tx.prefetch(&mut keys.iter().flat_map(|k| {
                [
                    (MAP, k.clone()),
                    (COUNTER, k.clone()),
                    (MAP, k.clone()),
                    (Table::Transient, k.clone()),
                ]
            }))?;
            for k in &keys {
                assert_eq!(tx.get(MAP, k)?, None);
                assert_eq!(tx.get(Table::Transient, k)?, None);
                assert_eq!(tx.counter(COUNTER, k)?, 0);
            }
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// Position updates for different devices can proceed together. Reads of
/// a device and scans of a space must still exclude competing updates.
#[tokio::test]
#[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
async fn position_updates_allow_distinct_devices_and_exclude_truncation() {
    use fsync_server::store::tables::position;
    let db = open().await;
    let other = open().await;
    tokio::task::spawn_blocking(move || {
        const T: Table = Table::Position;
        let key = position::key(&[1; 16], &[2; 16]);
        let independent = position::key(&[1; 16], &[3; 16]);
        let same_device = position::key(&[9; 16], &[2; 16]);
        let prefix = position::prefix1(&[1; 16]);
        let conflicts = |result| assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
        for batched in [false, true] {
            db.write(&mut |tx| {
                if batched {
                    tx.prefetch_for_update(&mut std::iter::once((T, key.clone())))?;
                }
                tx.put(T, &key, b"first")?;
                other.write(&mut |other| {
                    other.prefetch_for_update(&mut std::iter::once((T, independent.clone())))?;
                    other.put(T, &independent, b"second")?;
                    other.put(T, &same_device, b"independent")
                })?;
                conflicts(other.write(&mut |tx| tx.delete(T, &key)));
                conflicts(other.write(&mut |tx| tx.get(T, &key).map(drop)));
                conflicts(
                    other.write(&mut |tx| tx.prefetch(&mut std::iter::once((T, key.clone())))),
                );
                conflicts(other.write(&mut |tx| {
                    tx.scan(T, KeyRange::prefix(&prefix, &mut vec![]), 1, Dir::Asc)
                        .map(drop)
                }));
                conflicts(
                    other.write(&mut |tx| {
                        tx.delete_range(T, KeyRange::prefix(&prefix, &mut vec![]))
                    }),
                );
                Ok(())
            })
            .unwrap();
            db.write(&mut |tx| {
                if batched {
                    tx.prefetch(&mut std::iter::once((T, key.clone())))?;
                }
                assert_eq!(tx.get(T, &key)?.as_deref(), Some(b"first".as_slice()));
                other.write(&mut |tx| tx.get(T, &key).map(drop))?;
                conflicts(other.write(&mut |tx| tx.put(T, &key, b"raced")));
                Ok(())
            })
            .unwrap();
            db.write(&mut |tx| {
                let rows = tx.scan(T, KeyRange::prefix(&prefix, &mut vec![]), 10, Dir::Asc)?;
                assert_eq!(rows.len(), 2);
                let new = position::key(&[1; 16], &[4; 16]);
                conflicts(other.write(&mut |tx| {
                    if batched {
                        tx.prefetch_for_update(&mut std::iter::once((T, new.clone())))?;
                    }
                    tx.put(T, &new, b"phantom")
                }));
                Ok(())
            })
            .unwrap();
        }
        db.write(&mut |tx| {
            tx.delete(T, &same_device)?;
            tx.delete_range(T, KeyRange::prefix(&prefix, &mut vec![]))
        })
        .unwrap();
    })
    .await
    .unwrap();
}

/// A reverse link mutation needs exclusive access to its space and shared
/// intent on its chunk. All probes below are in a second pool with no retries.
#[tokio::test]
#[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
async fn reverse_link_writes_exclude_predicates_and_competing_mutations() {
    use fsync_server::store::tables::chunk_space;
    let db = open().await;
    let other = open().await;
    tokio::task::spawn_blocking(move || {
        const T: Table = Table::ChunkSpace;
        let key = chunk_space::key(&[1; 32], &[2; 16]);
        let independent = chunk_space::key(&[1; 32], &[3; 16]);
        let prefixes = [[1; 32].to_vec(), [4; 32].to_vec()];
        let conflicts = |result| assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
        for batched in [false, true] {
            db.write(&mut |tx| {
                if batched {
                    tx.prepare_writes(&mut std::iter::once((T, key.clone())))?;
                }
                tx.put(T, &key, b"link")?;
                std::thread::scope(|s| {
                    s.spawn(|| {
                        other
                            .write(&mut |tx| tx.put(T, &independent, b"distinct"))
                            .unwrap();
                        conflicts(other.write(&mut |tx| tx.delete(T, &key)));
                        conflicts(other.write(&mut |tx| tx.get(T, &key).map(drop)));
                        conflicts(
                            other.write(&mut |tx| {
                                tx.prefetch(&mut std::iter::once((T, key.clone())))
                            }),
                        );
                        conflicts(other.write(&mut |tx| {
                            tx.prefetch_for_update(&mut std::iter::once((T, key.clone())))
                        }));
                        conflicts(other.write(&mut |tx| tx.prefix_keys(T, &prefixes, 2).map(drop)));
                        conflicts(other.write(&mut |tx| {
                            tx.scan(T, KeyRange::prefix(&prefixes[0], &mut vec![]), 1, Dir::Asc)
                                .map(drop)
                        }));
                        conflicts(other.write(&mut |tx| {
                            tx.delete_range(T, KeyRange::prefix(&prefixes[0], &mut vec![]))
                        }));
                        conflicts(other.write(&mut |tx| tx.delete_range(T, KeyRange::all())));
                    })
                    .join()
                    .unwrap()
                });
                Ok(())
            })
            .unwrap();
            // A prefix read protects the absence of links too.
            db.write(&mut |tx| {
                let pages = tx.prefix_keys(T, &prefixes, 10)?;
                assert_eq!(pages[0].len(), 2);
                assert!(pages[1].is_empty());
                std::thread::scope(|s| {
                    s.spawn(|| {
                        let new = chunk_space::key(&[4; 32], &[5; 16]);
                        conflicts(other.write(&mut |tx| {
                            if batched {
                                tx.prepare_writes(&mut std::iter::once((T, new.clone())))?;
                            }
                            tx.put(T, &new, b"phantom")
                        }));
                    })
                    .join()
                    .unwrap()
                });
                Ok(())
            })
            .unwrap();
        }
        // A short key requires the same chunk guard exclusively. Test both
        // orders within a page. Neither may lose the exclusive mode.
        for reverse in [false, true] {
            let mut page = [(T, key.clone()), (T, prefixes[0].clone())];
            if reverse {
                page.reverse();
            }
            db.write(&mut |tx| {
                tx.prepare_writes(&mut page.clone().into_iter())?;
                std::thread::scope(|s| {
                    s.spawn(|| {
                        conflicts(other.write(&mut |tx| tx.put(T, &independent, b"raced")));
                    })
                    .join()
                    .unwrap()
                });
                Ok(())
            })
            .unwrap();
        }
        db.write(&mut |tx| {
            tx.delete(T, &key)?;
            tx.delete(T, &independent)
        })
        .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn namespace_totals_include_pending_changes_and_respect_pages() -> Result<(), StoreError> {
    use fsync_server::store::tables::{ns_reserved, ns_used};
    let db = open().await;
    let owner = [73; 32];
    let other = [74; 32];
    let a = ns_used::key(&owner, "a");
    let b = ns_used::key(&owner, "b");
    let c = ns_used::key(&owner, "c");
    let other_key = ns_used::key(&other, "a");
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        tx.add(Table::NsUsed, &ns_used::key(&owner, "a"), 5)?;
        tx.add(Table::NsUsed, &ns_used::key(&owner, "b"), 7)?;
        tx.add(Table::NsReserved, &ns_reserved::key(&owner, "b"), 2)?;
        tx.add(Table::NsUsed, &other_key, 11)
    })
    .await?;
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        let prefix = ns_used::prefix1(&owner);
        let mut end = vec![];
        let range = KeyRange::prefix(&prefix, &mut end);
        // Removing the first row brings a previously unseen row onto page one.
        tx.delete(Table::NsUsed, &a)?;
        assert_eq!(
            tx.scan_counters(Table::NsUsed, range, 1, Dir::Asc)?,
            [(b.clone(), 7)]
        );
        // The database and the transaction's own writes contribute to the first total.
        tx.add(Table::NsUsed, &b, 4)?;
        tx.add(Table::NsUsed, &c, 6)?;
        assert_eq!(
            tx.scan_counters(Table::NsUsed, range, 1000, Dir::Asc)?,
            [(b.clone(), 11), (c.clone(), 6)]
        );
        assert_eq!(
            tx.scan_counters(Table::NsReserved, range, 1000, Dir::Asc)?,
            [(b.clone(), 2)]
        );
        tx.add(Table::NsUsed, &b, -11)?;
        tx.add(Table::NsUsed, &a, 3)?;
        tx.delete(Table::NsReserved, &b)?;
        assert_eq!(
            tx.scan_counters(Table::NsUsed, range, 1, Dir::Asc)?,
            [(a.clone(), 3)]
        );
        assert_eq!(
            tx.scan_counters(Table::NsUsed, range, 1000, Dir::Asc)?,
            [(a.clone(), 3), (c.clone(), 6)]
        );
        assert!(
            tx.scan_counters(Table::NsReserved, range, 1000, Dir::Asc)?
                .is_empty()
        );
        tx.delete_range(Table::NsUsed, range)?;
        assert!(
            tx.scan_counters(Table::NsUsed, range, 1000, Dir::Asc)?
                .is_empty()
        );
        tx.add(Table::NsUsed, &c, 1)?;
        assert_eq!(
            tx.scan_counters(Table::NsUsed, range, 1000, Dir::Asc)?,
            [(c.clone(), 1)]
        );
        Ok(())
    })
    .await?;
    run_read::<_, StoreError, _>(db, move |tx| {
        assert_eq!(tx.counter(Table::NsUsed, &ns_used::key(&other, "a"))?, 11);
        assert_eq!(tx.counter(Table::NsUsed, &ns_used::key(&owner, "c"))?, 1);
        assert_eq!(
            tx.counter(Table::NsReserved, &ns_reserved::key(&owner, "b"))?,
            0
        );
        Ok(())
    })
    .await
}
