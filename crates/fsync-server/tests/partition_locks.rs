//! Check lock capacity on a fresh database under concurrent wide reads.
//! Each transaction holds its relations until every client can read the
//! same two tables. A failure or insufficient connections cannot hang a peer.
use fsync_server::store::{
    DatabaseConfig, Dir, KeyRange, MetaStore, PostgresStore, StoreError, Table,
};
use std::{
    sync::{Condvar, Mutex, mpsc},
    time::{Duration, Instant},
};

#[test]
#[ignore = "dedicated PostgreSQL database and one free connection per FSYNC_BENCH_READERS"]
fn many_concurrent_partition_scans() {
    let n: usize = std::env::var("FSYNC_BENCH_READERS").map_or(32, |v| v.parse().unwrap());
    assert!((1..=128).contains(&n));
    let db = PostgresStore::open(&DatabaseConfig {
        url_file: Some(
            std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                .expect("use a test database")
                .into(),
        ),
        ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
        pool_size: n as u32,
        partitions: std::env::var("FSYNC_TEST_DATABASE_PARTITIONS")
            .ok()
            .map(|v| v.parse().unwrap()),
        ..Default::default()
    })
    .unwrap();
    let started = Instant::now();
    let (ready, done) = mpsc::channel();
    let released = Mutex::new(false);
    let wake = Condvar::new();
    std::thread::scope(|scope| {
        let mut all = Vec::new();
        for _ in 0..n {
            let signal = ready.clone();
            let (db, released, wake) = (&db, &released, &wake);
            all.push(scope.spawn(move || {
                db.read(&mut |tx| {
                    // Include both ordered scans and the real batched probe SQL.
                    // The database is disposable. No test records are required.
                    let mut samples = Vec::new();
                    for i in 0..64u8 {
                        samples.push((Table::Host, vec![i * 4, 1]));
                        samples.push((Table::NsReserved, vec![i * 4, 2]));
                    }
                    tx.prefetch(&mut samples.into_iter())?;
                    tx.scan(Table::Host, KeyRange::all(), 1, Dir::Asc)?;
                    tx.scan_counters(Table::NsReserved, KeyRange::all(), 1, Dir::Desc)?;
                    let _ = signal.send(());
                    let (go, _) = wake
                        .wait_timeout_while(
                            released.lock().unwrap(),
                            Duration::from_secs(25),
                            |r| !*r,
                        )
                        .unwrap();
                    if !*go {
                        return Err(StoreError::Backend("timed out holding test read".into()));
                    }
                    Ok(())
                })
            }));
        }
        drop(ready);
        let limit = started + Duration::from_secs(20);
        let count = (0..n)
            .take_while(|_| {
                done.recv_timeout(limit.saturating_duration_since(Instant::now()))
                    .is_ok()
            })
            .count();
        *released.lock().unwrap() = true;
        wake.notify_all();
        for reader in all {
            reader.join().unwrap().unwrap();
        }
        assert_eq!(count, n);
    });
    println!("{n} concurrent scans completed in {:?}", started.elapsed());
}
