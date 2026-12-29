//! A client dropping a socket cannot make PostgreSQL abandon a local
//! commit. In synchronous mode its backend may still be waiting for a
//! standby. Avoid feeding more writes to replacement connections throughout
//! a long outage. Correctness must not depend on this overload protection.
//!
//! The stalled commits can hold the whole pool, and queued writes take its
//! replacement connections before a probe would. So ask on a separate one.

use super::{PostgresStore, Result, StoreError, pool};
use std::{
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Pause between probes that did not clear the suspicion.
const BACKOFF: Duration = Duration::from_secs(1);
/// How long the first probe may wait for a pool connection, once the server
/// refuses a separate one.
const CHECKOUT: Duration = Duration::from_millis(250);
/// Longer than a first probe, including its query deadline.
const VERDICT: Duration = Duration::from_secs(4);

#[derive(Default)]
pub(super) struct Standby {
    // Only a successful probe can clear the generation it observed.
    interrupted: AtomicU64,
    state: Mutex<State>,
    done: Condvar,
}

#[derive(Default)]
struct State {
    probing: bool,
    /// The last probe found a stall or failed. Writes stay paused.
    stalled: bool,
    next: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Clear,
    Stalled,
    /// The database could not be reached to ask.
    Unknown,
}

impl Standby {
    pub(super) fn suspect(&self) -> bool {
        self.interrupted.load(Ordering::Acquire) != 0
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Let a write proceed unless a probe found a stall. Only one caller probes at a
    /// time. `probe` gets the longest time to wait for the pool, if limited.
    fn check(&self, probe: impl FnOnce(Option<Duration>) -> Result<Verdict>) -> Result<()> {
        if !self.suspect() {
            return Ok(());
        }
        let mut state = self.lock();
        if state.probing && !state.stalled {
            // One dropped connection does not mean a stall. Wait for the answer
            // instead of rejecting every write that arrives in the meantime.
            state = self
                .done
                .wait_timeout_while(state, VERDICT, |s| s.probing && !s.stalled)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if !self.suspect() {
                return Ok(());
            }
        }
        if state.probing || state.next.is_some_and(|t| t > Instant::now()) {
            return if state.stalled {
                Err(StoreError::Interrupted)
            } else {
                Ok(())
            };
        }
        state.probing = true;
        let paused = state.stalled;
        let observed = self.interrupted.load(Ordering::Acquire);
        drop(state);

        // Finish even if the probe panics, or writes would stay paused.
        struct Finish<'a>(&'a Standby, Verdict);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock();
                state.probing = false;
                state.next = (self.1 != Verdict::Clear).then(|| Instant::now() + BACKOFF);
                match self.1 {
                    Verdict::Clear => state.stalled = false,
                    Verdict::Stalled => state.stalled = true,
                    // This neither proves a stall nor the end of one.
                    Verdict::Unknown => {}
                }
                self.0.done.notify_all();
            }
        }
        let mut finish = Finish(self, Verdict::Stalled);
        let verdict = probe((!paused).then_some(CHECKOUT))?;
        if verdict == Verdict::Clear {
            // Keep a newer interruption for the next caller to check.
            let _ =
                self.interrupted
                    .compare_exchange(observed, 0, Ordering::AcqRel, Ordering::Acquire);
        }
        finish.1 = verdict;
        drop(finish);
        match verdict {
            Verdict::Stalled if !paused => tracing::warn!(
                "pausing PostgreSQL writes while a commit waits for synchronous replication, \
                 or while the server has no connection left to check for one"
            ),
            Verdict::Clear if paused => {
                tracing::info!("PostgreSQL writes resumed after replication check");
            }
            _ => {}
        }
        if verdict == Verdict::Stalled || (paused && verdict == Verdict::Unknown) {
            Err(StoreError::Interrupted)
        } else {
            Ok(())
        }
    }
}

impl PostgresStore {
    /// Check for stalled synchronous commits after interrupted writes. No
    /// query on the healthy path. Use a blocking thread, like `stats`.
    pub fn check_replication(&self) -> Result<()> {
        self.standby.check(|budget| {
            if let Some(verdict) = pool::probe(&self.target, self.epoch.subscribe())? {
                return Ok(verdict);
            }
            // Abandoned commits can use up every connection of the server. But the limit
            // may also just fit the pool, which is then idle while writes are paused.
            match self.checkout(budget) {
                Ok(mut conn) => conn.replication(pool::PROBE),
                Err(_) => Ok(Verdict::Stalled),
            }
        })
    }

    pub(super) fn guarded_write<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        self.check_replication()?;
        let result = operation();
        if matches!(result, Err(StoreError::Interrupted)) {
            self.standby.interrupted.fetch_add(1, Ordering::Release);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::pool::Query;
    use super::*;
    use crate::store::{DatabaseConfig, MetaStore, Table};
    use std::{
        sync::{Arc, mpsc},
        thread,
    };

    fn suspicious() -> Arc<Standby> {
        let standby = Standby::default();
        standby.interrupted.store(1, Ordering::Release);
        Arc::new(standby)
    }

    fn expire_backoff(standby: &Standby) {
        standby.lock().next = Some(Instant::now());
    }

    #[test]
    fn an_unreachable_database_does_not_pause_writes() {
        let standby = suspicious();
        let mut probes = 0;
        for _ in 0..3 {
            standby
                .check(|budget| {
                    probes += 1;
                    assert_eq!(budget, Some(CHECKOUT));
                    Ok(Verdict::Unknown)
                })
                .unwrap();
        }
        assert_eq!(probes, 1, "writes must not all wait for another probe");
        assert!(standby.suspect());
        expire_backoff(&standby);
        standby.check(|_| Ok(Verdict::Clear)).unwrap();
        assert!(!standby.suspect());
    }

    #[test]
    fn writers_wait_for_the_first_verdict() {
        for verdict in [Verdict::Clear, Verdict::Unknown, Verdict::Stalled] {
            let standby = suspicious();
            let (entered, probing) = mpsc::channel();
            let (answer, wait) = mpsc::channel();
            let shared = standby.clone();
            let first = thread::spawn(move || {
                shared.check(|_| {
                    entered.send(()).unwrap();
                    Ok(wait.recv().unwrap())
                })
            });
            probing.recv().unwrap();
            let shared = standby.clone();
            let second = thread::spawn(move || shared.check(|_| panic!("only one probe")));
            thread::sleep(Duration::from_millis(50));
            assert!(!second.is_finished());
            answer.send(verdict).unwrap();
            for result in [first.join().unwrap(), second.join().unwrap()] {
                assert_eq!(result.is_err(), verdict == Verdict::Stalled);
            }
        }
    }

    #[test]
    fn a_stall_pauses_writes_until_a_probe_clears_it() {
        let standby = suspicious();
        assert!(standby.check(|_| Ok(Verdict::Stalled)).is_err());
        assert!(standby.check(|_| panic!("backing off")).is_err());
        expire_backoff(&standby);
        // Losing the database during a stall is not a recovery.
        assert!(standby.check(|_| Ok(Verdict::Unknown)).is_err());
        assert!(standby.check(|_| panic!("backing off")).is_err());
        expire_backoff(&standby);
        assert!(standby.check(|_| Err(StoreError::Interrupted)).is_err());
        expire_backoff(&standby);
        standby
            .check(|budget| {
                assert_eq!(budget, None);
                Ok(Verdict::Clear)
            })
            .unwrap();
        standby.check(|_| panic!("healthy path")).unwrap();
    }

    #[test]
    fn a_newer_interruption_is_checked_again() {
        let standby = suspicious();
        standby
            .check(|_| {
                standby.interrupted.fetch_add(1, Ordering::Release);
                Ok(Verdict::Clear)
            })
            .unwrap();
        assert!(standby.suspect());
        assert!(standby.check(|_| Ok(Verdict::Stalled)).is_err());
    }

    fn open(pool_size: u32, io: Duration) -> PostgresStore {
        let options = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .expect("test database")
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size,
            ..Default::default()
        };
        PostgresStore::open_with(&options, io).unwrap()
    }

    /// A connection of the test itself, outside the pool under test.
    fn connect(db: &PostgresStore) -> pool::Connection {
        let (config, tls) = db.target.clone();
        let epoch = db.epoch.clone();
        let manager = pool::Manager {
            partitions: 1,
            config,
            tls,
            epoch,
            io: pool::IO,
        };
        manager.bootstrap().unwrap()
    }

    /// The first interrupted commits must pause writes, although commits that wait for the
    /// missing standby and queued writes keep every pool connection busy.
    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE as superuser and --test-threads=1"]
    fn a_missing_standby_pauses_writes_on_a_saturated_pool() {
        const POOL: u32 = 2;
        const WAITS: &str = "SELECT count(*) FROM pg_stat_activity
            WHERE datname = current_database() AND wait_event = 'SyncRep'";
        struct Restore(pool::Connection);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = self
                    .0
                    .batch_execute("ALTER SYSTEM RESET synchronous_standby_names");
                let _ = self.0.batch_execute("SELECT pg_reload_conf()");
            }
        }
        let db = open(POOL, Duration::from_secs(2));
        let mut observer = connect(&db);
        let mut waits = || -> i64 { observer.query_one(WAITS, &[]).unwrap().get(0) };
        let restore = Restore(connect(&db));
        let stop = std::sync::atomic::AtomicBool::new(false);
        let key = |i: u8| [b"standby-", &[i][..]].concat();
        let write = |i| db.write(&mut |tx| tx.put(Table::Host, &key(i), b"stored"));
        thread::scope(|scope| {
            // Leave the writers' loops even if an assertion fails.
            struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            let mut restore = restore;
            let stopping = Stop(&stop);
            let admin = &mut restore.0;
            admin
                .batch_execute("ALTER SYSTEM SET synchronous_standby_names = 'missing'")
                .unwrap();
            admin.batch_execute("SELECT pg_reload_conf()").unwrap();
            for i in 0..8 {
                let (stop, write) = (&stop, &write);
                scope.spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        if write(i).is_err() {
                            thread::sleep(Duration::from_millis(20));
                        }
                    }
                });
            }
            let started = Instant::now();
            while !db.standby.lock().stalled {
                assert!(started.elapsed() < Duration::from_secs(8), "never paused");
                thread::sleep(Duration::from_millis(20));
            }
            // Longer than several driver deadlines, which used to add a group each.
            let paused = Instant::now();
            while paused.elapsed() < Duration::from_secs(8) {
                assert!(waits() <= i64::from(2 * POOL), "stalled commits pile up");
                thread::sleep(Duration::from_millis(100));
            }
            assert!(waits() > 0 && db.check_replication().is_err());
            drop(stopping);
            drop(restore);
        });
        let started = Instant::now();
        while db.check_replication().is_err() {
            assert!(started.elapsed() < Duration::from_secs(8), "never resumed");
            thread::sleep(Duration::from_millis(50));
        }
        db.write(&mut |tx| (0..8).try_for_each(|i| tx.delete(Table::Host, &key(i))))
            .unwrap();
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE as superuser"]
    fn a_server_without_spare_connections_is_asked_through_the_pool() {
        let mut db = open(1, pool::IO);
        let mut admin = connect(&db);
        let drop_role = "DROP ROLE IF EXISTS fsync_probe_test";
        admin.batch_execute(drop_role).unwrap();
        admin
            .batch_execute(
                "CREATE ROLE fsync_probe_test LOGIN PASSWORD 'probe-test' CONNECTION LIMIT 1",
            )
            .unwrap();
        db.target.0.user("fsync_probe_test").password("probe-test");
        let only = connect(&db);
        let suspect = || db.standby.interrupted.store(1, Ordering::Release);

        // Otherwise a limit that just fits the pool would pause writes for good.
        suspect();
        db.check_replication().unwrap();
        assert!(!db.standby.suspect());

        let busy = db.get().unwrap();
        suspect();
        assert!(db.check_replication().is_err());
        drop((busy, only));
        expire_backoff(&db.standby);
        db.check_replication().unwrap();
        assert!(!db.standby.suspect());
        admin.batch_execute(drop_role).unwrap();
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn queued_writes_survive_a_suspicion_on_a_busy_pool() {
        let db = open(1, pool::IO);
        thread::scope(|scope| {
            let (holding, held) = mpsc::channel();
            let shared = &db;
            scope.spawn(move || {
                shared
                    .read(&mut |_| {
                        holding.send(()).unwrap();
                        thread::sleep(Duration::from_millis(500));
                        Ok(())
                    })
                    .unwrap();
            });
            held.recv().unwrap();
            db.standby.interrupted.store(1, Ordering::Release);
            let writers = [&b"probe-a"[..], b"probe-b"].map(|key| {
                scope.spawn(move || shared.write(&mut |tx| tx.put(Table::Host, key, b"stored")))
            });
            for writer in writers {
                writer.join().unwrap().unwrap();
            }
        });
        expire_backoff(&db.standby);
        db.write(&mut |tx| {
            for key in [b"probe-a", b"probe-b"] {
                assert!(tx.get(Table::Host, key)?.is_some());
                tx.delete(Table::Host, key)?;
            }
            Ok(())
        })
        .unwrap();
        assert!(!db.standby.suspect());
    }
}
