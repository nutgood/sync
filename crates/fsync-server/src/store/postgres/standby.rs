//! A client dropping a socket cannot make PostgreSQL abandon a local
//! commit. In synchronous mode its backend may still be waiting for a
//! standby. Avoid feeding more writes to replacement connections throughout
//! a long outage. Correctness must not depend on this overload protection.
//!
//! An interrupted write only raises a suspicion. A write asks about it twice.
//! Before it queues for a connection, one caller probes for everyone. The
//! stalled commits can hold the whole pool, so that probe can use a connection
//! of its own. Once a write has a connection, it asks on that one, without
//! waiting for anybody else. Only evidence of a stall pauses writes, and only a
//! later check without such evidence resumes them.

use super::{Admission, PostgresStore, Result, StoreError, pool};
use std::{
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Pause between probes that did not clear the suspicion.
const BACKOFF: Duration = Duration::from_secs(1);
/// Everything one probe may take. A readiness check has 3 s for all its parts.
const PROBE: Duration = Duration::from_secs(2);
/// The part of it for an idle pool connection, normally a single round trip.
const IDLE: Duration = Duration::from_millis(500);
/// The least time left for a busy pool to free a connection, and again to ask on it. A
/// server that refuses a connection at once leaves more, since a healthy commit can be slow.
const CHECKOUT: Duration = Duration::from_millis(250);
/// Longer than a probe.
const VERDICT: Duration = Duration::from_millis(2500);

#[derive(Default)]
pub(super) struct Standby {
    /// Interrupted writes so far.
    interrupted: AtomicU64,
    /// How many of those a check has cleared. Never more than `interrupted`.
    cleared: AtomicU64,
    state: Mutex<State>,
    done: Condvar,
}

#[derive(Default)]
struct State {
    probing: bool,
    /// Writes stay paused until a check clears the suspicion.
    stalled: bool,
    /// Findings that paused writes, to recognize an answer from before one.
    stalls: u64,
    /// Set once a probe has ended without clearing the suspicion.
    next: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Clear,
    Stalled,
    /// Neither the server nor the pool had a connection left to ask on. Stalled
    /// commits can cause this, so it counts as a stall unless a write got an answer.
    Full,
    /// This primary does not hold the admission of this server. It says nothing
    /// about the commits that were interrupted here.
    Displaced,
    /// The database could not be asked, or did not answer in time.
    Unknown,
}

/// What was known when a check began.
#[derive(Clone, Copy)]
struct Asked {
    interrupted: u64,
    stalls: u64,
}

impl State {
    fn admit(&self) -> Result<()> {
        if self.stalled {
            Err(StoreError::Interrupted)
        } else {
            Ok(())
        }
    }

    /// Nothing is known about this suspicion yet, but a probe is running.
    fn undecided(&self) -> bool {
        self.probing && !self.stalled && self.next.is_none()
    }
}

impl Standby {
    pub(super) fn suspect(&self) -> bool {
        self.cleared.load(Ordering::Acquire) < self.interrupted.load(Ordering::Acquire)
    }

    fn interrupt(&self) {
        self.interrupted.fetch_add(1, Ordering::Release);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn asking(&self, state: &State) -> Asked {
        Asked {
            interrupted: self.interrupted.load(Ordering::Acquire),
            stalls: state.stalls,
        }
    }

    fn settle(&self, state: &mut State, asked: Asked, verdict: Verdict) {
        let paused = state.stalled;
        let answered = self.cleared.load(Ordering::Acquire) >= asked.interrupted;
        match verdict {
            // An answer from before the stall was found says nothing about it.
            Verdict::Clear if state.stalls == asked.stalls => {
                // Keep a newer interruption for the next caller to check.
                self.cleared.fetch_max(asked.interrupted, Ordering::AcqRel);
                state.stalled = false;
                state.next = None;
            }
            Verdict::Full if answered => {}
            Verdict::Stalled | Verdict::Full => {
                state.stalled = true;
                state.stalls += 1;
                state.next = Some(Instant::now() + BACKOFF);
                if !self.suspect() {
                    self.interrupt();
                }
            }
            Verdict::Clear | Verdict::Displaced | Verdict::Unknown => {
                state.next = Some(Instant::now() + BACKOFF);
            }
        }
        self.done.notify_all();
        match (paused, state.stalled) {
            (false, true) if verdict == Verdict::Full => tracing::warn!(
                "pausing PostgreSQL writes because neither the server nor the pool has a \
                 connection left to check synchronous replication"
            ),
            (false, true) => tracing::warn!(
                "pausing PostgreSQL writes while a commit waits for synchronous replication"
            ),
            (true, false) => {
                tracing::info!("PostgreSQL writes resumed after replication check");
            }
            _ => {}
        }
    }

    /// Let a caller without a connection proceed unless a stall was found. Only one caller
    /// probes at a time, and the others wait at most for the first answer about a suspicion.
    fn check(&self, probe: impl FnOnce() -> Verdict) -> Result<()> {
        if !self.suspect() {
            return Ok(());
        }
        let mut state = self.lock();
        if state.undecided() {
            // One dropped connection does not mean a stall. Wait for the answer
            // instead of rejecting every write that arrives in the meantime.
            state = self
                .done
                .wait_timeout_while(state, VERDICT, |s| s.undecided())
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if !self.suspect() {
            return Ok(());
        }
        if state.probing || state.next.is_some_and(|t| t > Instant::now()) {
            return state.admit();
        }
        state.probing = true;
        let asked = self.asking(&state);
        drop(state);

        // Finish even if the probe panics, or nobody would probe again.
        struct Finish<'a>(&'a Standby, Asked, Verdict);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock();
                state.probing = false;
                self.0.settle(&mut state, self.1, self.2);
            }
        }
        let mut finish = Finish(self, asked, Verdict::Unknown);
        finish.2 = probe();
        drop(finish);
        self.lock().admit()
    }

    /// Let a write that already has a connection proceed. It must never wait for another
    /// caller, which may itself need a connection.
    fn check_held(&self, ask: impl FnOnce() -> Result<Verdict>) -> Result<()> {
        if !self.suspect() {
            return Ok(());
        }
        let asked = {
            let state = self.lock();
            state.admit()?;
            self.asking(&state)
        };
        match ask()? {
            // The database does not answer such questions. That is no reason to pause.
            Verdict::Unknown => Ok(()),
            verdict => {
                let mut state = self.lock();
                self.settle(&mut state, asked, verdict);
                state.admit()
            }
        }
    }
}

impl PostgresStore {
    /// Check for stalled synchronous commits after interrupted writes. No
    /// query on the healthy path. Use a blocking thread, like `stats`.
    pub fn check_replication(&self) -> Result<()> {
        self.standby.check(|| self.probe())
    }

    fn probe(&self) -> Verdict {
        if *self.epoch.borrow() == Admission::Detached {
            return Verdict::Unknown;
        }
        let started = Instant::now();
        let until = started + PROBE;
        // The cheapest source. It needs neither a free slot on the server nor a route to it,
        // and an idle connection means that stalled commits do not hold the whole pool.
        let pool = self.pool.as_ref().expect("live pool");
        let idle = started + IDLE;
        if let Some(mut conn) = pool::validate_until(idle, || pool.try_get())
            && let Ok(verdict) = self.ask(&mut conn, idle)
        {
            return verdict;
        }
        let apart = until - 2 * CHECKOUT;
        let failed = match pool::probe(&self.target, self.epoch.subscribe(), apart) {
            Ok(verdict) if verdict != Verdict::Displaced => return verdict,
            // The pool stays on the primary that admitted this server.
            Ok(_) => Default::default(),
            Err(failed) => failed,
        };
        // A connection limit may just fit the pool, for example.
        let wait = (until - CHECKOUT).saturating_duration_since(Instant::now());
        match pool::validate_until(until, || self.checkout(Some(wait))) {
            Ok(mut conn) => self.ask(&mut conn, until).unwrap_or(Verdict::Unknown),
            Err(_) if failed.full => Verdict::Full,
            Err(_) => Verdict::Unknown,
        }
    }

    /// Ask on a connection of the pool, which was admitted when it was opened.
    fn ask(&self, conn: &mut pool::Connection, until: Instant) -> Result<Verdict> {
        let admission = *self.epoch.borrow();
        let verdict = conn.replication(until.saturating_duration_since(Instant::now()))?;
        if verdict == Verdict::Displaced {
            // The admitting session is gone, so another server may already be admitted.
            pool::revoke(&self.epoch, admission);
        }
        Ok(verdict)
    }

    /// Check again once a write has its connection. An interrupted commit may have freed
    /// it, and a write should not stall the replacement as well. The write has not started
    /// yet, so the refusal is not ambiguous.
    pub(super) fn recheck(&self, conn: &mut pool::Connection) -> Result<()> {
        let ask = || match self.ask(conn, Instant::now() + pool::PROBE) {
            Ok(Verdict::Displaced) => Err(StoreError::PoolBusy),
            Err(_) if conn.broken() => Err(StoreError::PoolBusy),
            answer => Ok(answer.unwrap_or(Verdict::Unknown)),
        };
        self.standby
            .check_held(ask)
            .map_err(|_| StoreError::PoolBusy)
    }

    pub(super) fn guarded_write<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        self.check_replication()?;
        let result = operation();
        if matches!(result, Err(StoreError::Interrupted)) {
            self.standby.interrupt();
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

    fn stalled(standby: &Standby) -> bool {
        standby.lock().stalled
    }

    #[test]
    fn an_unreachable_database_does_not_pause_writes() {
        let standby = suspicious();
        for verdict in [Verdict::Unknown, Verdict::Displaced] {
            let mut probes = 0;
            for _ in 0..3 {
                let probe = || {
                    probes += 1;
                    verdict
                };
                standby.check(probe).unwrap();
            }
            assert_eq!(probes, 1, "writes must not all wait for another probe");
            assert!(standby.suspect());
            expire_backoff(&standby);
        }
        standby.check(|| Verdict::Clear).unwrap();
        assert!(!standby.suspect());
        standby.check(|| panic!("healthy path")).unwrap();
    }

    /// Start a probe and return its thread and the channel for its verdict.
    fn probing(standby: &Arc<Standby>) -> (thread::JoinHandle<Result<()>>, mpsc::Sender<Verdict>) {
        let (entered, started) = mpsc::channel();
        let (answer, wait) = mpsc::channel();
        let shared = standby.clone();
        let probe = thread::spawn(move || {
            shared.check(|| {
                entered.send(()).unwrap();
                wait.recv().unwrap()
            })
        });
        started.recv().unwrap();
        (probe, answer)
    }

    #[test]
    fn writers_wait_for_the_first_verdict_only() {
        for verdict in [
            Verdict::Clear,
            Verdict::Unknown,
            Verdict::Stalled,
            Verdict::Full,
        ] {
            let standby = suspicious();
            let (first, answer) = probing(&standby);
            let shared = standby.clone();
            let second = thread::spawn(move || shared.check(|| panic!("only one probe")));
            thread::sleep(Duration::from_millis(50));
            assert!(!second.is_finished());
            answer.send(verdict).unwrap();
            for result in [first.join().unwrap(), second.join().unwrap()] {
                assert_eq!(result.is_err(), stalled(&standby));
            }
            assert_eq!(
                stalled(&standby),
                matches!(verdict, Verdict::Stalled | Verdict::Full)
            );
            if verdict == Verdict::Unknown {
                expire_backoff(&standby);
                let (again, answer) = probing(&standby);
                standby.check(|| panic!("only one probe")).unwrap();
                answer.send(Verdict::Clear).unwrap();
                again.join().unwrap().unwrap();
            }
        }
    }

    #[test]
    fn a_stall_pauses_writes_until_a_probe_clears_it() {
        let standby = suspicious();
        assert!(standby.check(|| Verdict::Stalled).is_err());
        assert!(standby.check(|| panic!("backing off")).is_err());
        // Losing the database during a stall is not a recovery.
        for verdict in [Verdict::Unknown, Verdict::Displaced, Verdict::Full] {
            expire_backoff(&standby);
            assert!(standby.check(|| verdict).is_err());
            assert!(standby.check(|| panic!("backing off")).is_err());
            let held = standby.check_held(|| panic!("paused"));
            assert!(held.is_err());
        }
        expire_backoff(&standby);
        // Nobody waits for a probe while writes are paused.
        let (probe, answer) = probing(&standby);
        assert!(standby.check(|| panic!("only one probe")).is_err());
        answer.send(Verdict::Clear).unwrap();
        probe.join().unwrap().unwrap();
        standby.check(|| panic!("healthy path")).unwrap();
        assert!(!stalled(&standby));
    }

    #[test]
    fn a_failed_probe_leaves_the_state_alone() {
        let standby = suspicious();
        let panics = |standby: &Arc<Standby>| {
            let shared = standby.clone();
            let probe = thread::spawn(move || shared.check(|| panic!("probe failed")));
            assert!(probe.join().is_err());
        };
        panics(&standby);
        assert!(!stalled(&standby) && standby.suspect());
        expire_backoff(&standby);
        assert!(standby.check(|| Verdict::Stalled).is_err());
        expire_backoff(&standby);
        panics(&standby);
        assert!(stalled(&standby));
        expire_backoff(&standby);
        standby.check(|| Verdict::Clear).unwrap();
    }

    #[test]
    fn a_newer_interruption_is_checked_again() {
        let standby = suspicious();
        let interrupted = || {
            standby.interrupt();
            Verdict::Clear
        };
        standby.check(interrupted).unwrap();
        assert!(standby.suspect());
        standby.check_held(|| Ok(interrupted())).unwrap();
        assert!(standby.suspect());
        assert!(standby.check(|| Verdict::Stalled).is_err());
    }

    /// A probe may itself be waiting for a connection that such a write holds.
    #[test]
    fn a_write_with_a_connection_answers_for_everyone() {
        let standby = suspicious();
        let (probe, answer) = probing(&standby);
        let shared = standby.clone();
        let waiting = thread::spawn(move || shared.check(|| panic!("already answered")));
        standby.check_held(|| Ok(Verdict::Clear)).unwrap();
        waiting.join().unwrap().unwrap();
        // Having found no free connection now means nothing.
        answer.send(Verdict::Full).unwrap();
        probe.join().unwrap().unwrap();
        assert!(!stalled(&standby) && !standby.suspect());

        // No answer of its own, so the first verdict is still pending.
        standby.interrupt();
        standby.check_held(|| Ok(Verdict::Unknown)).unwrap();
        assert!(standby.suspect() && standby.lock().next.is_none());
        assert!(standby.check_held(|| Err(StoreError::PoolBusy)).is_err());
        assert!(!stalled(&standby));
    }

    #[test]
    fn evidence_of_a_stall_wins_over_an_older_answer() {
        let standby = suspicious();
        let (probe, answer) = probing(&standby);
        assert!(standby.check_held(|| Ok(Verdict::Stalled)).is_err());
        answer.send(Verdict::Clear).unwrap();
        assert!(probe.join().unwrap().is_err());
        assert!(stalled(&standby) && standby.suspect());
        expire_backoff(&standby);
        standby.check(|| Verdict::Clear).unwrap();

        // The other way round, a cleared suspicion has to come back.
        standby.interrupt();
        let (probe, answer) = probing(&standby);
        standby.check_held(|| Ok(Verdict::Clear)).unwrap();
        answer.send(Verdict::Stalled).unwrap();
        assert!(probe.join().unwrap().is_err());
        assert!(standby.check(|| panic!("backing off")).is_err());
    }

    fn url() -> String {
        let file = std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").expect("test database");
        std::fs::read_to_string(file).unwrap().trim().to_owned()
    }

    fn open(pool_size: u32, io: Duration) -> PostgresStore {
        open_url(url(), pool_size, io)
    }

    fn open_url(url: String, pool_size: u32, io: Duration) -> PostgresStore {
        let options = DatabaseConfig {
            url: Some(url),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size,
            ..Default::default()
        };
        PostgresStore::open_with(&options, io).unwrap()
    }

    /// An address in front of the real one that accepts connections and never answers.
    fn behind_silence() -> (std::net::TcpListener, String) {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("@{},", silent.local_addr().unwrap());
        let url = url();
        assert!(url.contains('@'), "the test needs a URL with a user");
        (silent, url.replacen('@', &address, 1))
    }

    fn quickly(check: impl FnOnce() -> Result<()>) {
        let started = Instant::now();
        check().unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    /// A connection of the test itself, outside the pool under test.
    fn connect(db: &PostgresStore) -> pool::Connection {
        let manager = pool::Manager {
            partitions: 1,
            target: db.target.clone(),
            epoch: db.epoch.clone(),
            io: pool::IO,
        };
        manager.bootstrap().unwrap()
    }

    /// The first interrupted commits must pause writes, although commits that wait for the
    /// missing standby and queued writes keep every pool connection busy. The primary is
    /// not the first address either.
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
        let (_silent, url) = behind_silence();
        let db = open_url(url, POOL, Duration::from_secs(2));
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
        let suspect = || db.standby.interrupt();

        // Otherwise a limit that just fits the pool would pause writes for good.
        suspect();
        db.check_replication().unwrap();
        assert!(!db.standby.suspect());

        let busy = db.get().unwrap();
        suspect();
        assert!(db.check_replication().is_err());
        drop(busy);
        expire_backoff(&db.standby);
        db.check_replication().unwrap();
        assert!(!db.standby.suspect());

        // Queued writes hold the only connection in turn. Their own answers count.
        thread::scope(|scope| {
            let writers: Vec<_> = (0..8u8)
                .map(|i| {
                    let db = &db;
                    scope.spawn(move || {
                        for _ in 0..15 {
                            db.standby.interrupt();
                            let key = [b"probe-", &[i][..]].concat();
                            db.write(&mut |tx| tx.put(Table::Host, &key, b"stored"))
                                .unwrap();
                        }
                        db.write(&mut |tx| tx.delete(Table::Host, &[b"probe-", &[i][..]].concat()))
                            .unwrap();
                    })
                })
                .collect();
            for writer in writers {
                writer.join().unwrap();
            }
        });
        drop(only);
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
            db.standby.interrupt();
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

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn a_silent_first_address_does_not_hold_up_checks() {
        let (_silent, url) = behind_silence();
        let db = open_url(url, 1, pool::IO);
        for busy in [false, true] {
            // Without an idle connection the check needs one of its own.
            let held = busy.then(|| db.get().unwrap());
            db.standby.interrupt();
            quickly(|| db.check_replication());
            assert!(!db.standby.suspect());

            db.standby.interrupt();
            assert!(db.standby.check(|| Verdict::Stalled).is_err());
            expire_backoff(&db.standby);
            quickly(|| db.check_replication());
            assert!(!db.standby.suspect() && !stalled(&db.standby));
            drop(held);
        }
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn blocked_new_connections_do_not_hold_up_a_working_pool() {
        let mut db = open(1, pool::IO);
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        db.target = super::super::connect::tests::listing(&[port])
            .connection()
            .unwrap();
        db.standby.interrupt();
        quickly(|| db.check_replication());
        assert!(!db.standby.suspect());

        let mut held = db.get().unwrap();
        db.standby.interrupt();
        let started = Instant::now();
        db.check_replication().unwrap();
        // The readiness probe has three seconds for this and its other checks.
        assert!(started.elapsed() < Duration::from_millis(2500));
        assert!(db.standby.suspect() && !stalled(&db.standby));
        // The next write asks on the connection it uses anyway.
        quickly(|| db.recheck(&mut held));
        assert!(!db.standby.suspect());
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn relay_cleanup_rechecks_a_stall_after_waiting_for_the_pool() {
        let db = open(1, pool::IO);
        let horizon = db.relay_snapshot().unwrap();
        thread::scope(|scope| {
            let only = db.get().unwrap();
            let baseline = db.epoch.receiver_count();
            let cleanup = scope.spawn(|| db.expire_relay(&horizon, 1));
            // Checkout subscribes to the admission before waiting for a
            // connection. The worker has passed the first check by then.
            let deadline = Instant::now() + Duration::from_secs(3);
            while db.epoch.receiver_count() == baseline {
                assert!(Instant::now() < deadline, "cleanup did not queue");
                thread::sleep(Duration::from_millis(1));
            }
            db.standby.interrupt();
            assert!(db.standby.check(|| Verdict::Stalled).is_err());
            drop(only);
            assert!(matches!(cleanup.join().unwrap(), Err(StoreError::PoolBusy)));
        });
        expire_backoff(&db.standby);
        assert_eq!(db.expire_relay(&horizon, 1).unwrap(), 0);
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn a_write_is_refused_once_its_admission_is_gone() {
        let db = open(1, pool::IO);
        // Binding a session retires earlier connections of the same store.
        let coordinator = open(1, pool::IO);
        let mut session = coordinator.get().unwrap();
        let token = 0x2456_7ace_abcd_1001_i64;
        let mut lock = |sql: &str| {
            session.query_one(sql, &[&token]).unwrap();
        };
        lock("SELECT pg_advisory_lock($1::bigint)");
        let lease = db.bind_session(token);
        let mut conn = db.get().unwrap();
        db.standby.interrupt();
        db.recheck(&mut conn).unwrap();
        assert!(!db.standby.suspect() && !lease.has_changed().unwrap());

        lock("SELECT pg_advisory_unlock($1::bigint)");
        db.standby.interrupt();
        assert!(matches!(db.recheck(&mut conn), Err(StoreError::PoolBusy)));
        assert!(*lease.borrow() == Admission::Detached);
        drop(conn);
        let write = db.write(&mut |_| panic!("no admission"));
        assert!(matches!(write, Err(StoreError::PoolBusy)));
        assert!(!stalled(&db.standby));
    }
}
