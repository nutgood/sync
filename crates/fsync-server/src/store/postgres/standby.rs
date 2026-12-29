//! A client dropping a socket cannot make PostgreSQL abandon a local
//! commit. In synchronous mode its backend may still be waiting for a
//! standby. Avoid feeding more writes to replacement connections throughout
//! a long outage. Correctness must not depend on this overload protection.

use super::{PostgresStore, Result, StoreError};
use std::{
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Pause between probes that did not clear the suspicion.
const BACKOFF: Duration = Duration::from_secs(1);
/// How long the first probe may wait for a pool connection. A busy pool says
/// nothing about replication.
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
    /// No connection was available to ask.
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
    /// time. `probe` gets the longest time to wait for a connection, if limited.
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
                    // A busy pool neither proves a stall nor the end of one.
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
                "pausing PostgreSQL writes while a commit waits for synchronous replication"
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
            let mut conn = match self.checkout(budget) {
                Ok(conn) => conn,
                Err(StoreError::Conflict | StoreError::PoolBusy) => return Ok(Verdict::Unknown),
                Err(e) => return Err(e),
            };
            Ok(if conn.waiting_for_standby()? {
                Verdict::Stalled
            } else {
                Verdict::Clear
            })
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
    use super::*;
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
    fn a_busy_pool_does_not_pause_writes() {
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
        // A full pool is likely during a real stall. It is not a recovery.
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

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn queued_writes_survive_a_suspicion_on_a_busy_pool() {
        use crate::store::{DatabaseConfig, MetaStore, Table};
        let db = PostgresStore::open(&DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .expect("test database")
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size: 1,
            ..Default::default()
        })
        .unwrap();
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
