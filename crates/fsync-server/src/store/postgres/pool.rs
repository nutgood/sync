//! Bounded PostgreSQL I/O for synchronous store callbacks on blocking threads.
//!
//! Like postgres::Client, each pooled connection drives tokio-postgres with
//! its own current-thread runtime. Here we also own the socket driver and can
//! discard it immediately. TCP keepalives cannot detect a proxy which still
//! acknowledges packets but cannot reach the primary.

use std::cell::Cell;
use std::future::Future;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use lru::LruCache;
use tokio::{sync::watch, time::timeout};
use tokio_postgres::{
    Client, IsolationLevel, Row, Statement,
    types::{ToSql, Type},
};

use super::connect::{Unreachable, connect};
use super::standby::Verdict;
use super::{Admission, MakeRustlsConnect, PgConfig, Result, StoreError, db_error, failure};

const CONNECT: Duration = Duration::from_secs(8);
pub(super) const PROBE: Duration = Duration::from_secs(3);
/// Cancel an attempt whose own deadline did not end it.
const GRACE: Duration = Duration::from_secs(1);
// Leave time for the database's own 60s statement deadline to fire first.
pub(super) const IO: Duration = Duration::from_secs(65);

pub(super) struct Manager {
    pub partitions: u16,
    pub target: (PgConfig, MakeRustlsConnect),
    pub epoch: watch::Sender<Admission>,
    /// Deadline of each exchange, [`IO`] outside tests.
    pub io: Duration,
}

pub(super) struct Connection {
    driver: Driver,
    client: Client,
}

pub(super) struct Driver {
    runtime: Runtime,
    io: Duration,
    epoch: watch::Receiver<Admission>,
    failed: bool,
    // An early return or panic can drop a transaction without driving
    // ROLLBACK. Do not return a session with outstanding locks to the pool.
    transaction_open: bool,
    statements: LruCache<String, Statement>,
}

/// Name lookups run on a blocking thread, which nothing can interrupt. An ordinary drop
/// waits for it, so a slow resolver would outlast every deadline of the driver.
struct Runtime(Option<tokio::runtime::Runtime>);

impl std::ops::Deref for Runtime {
    type Target = tokio::runtime::Runtime;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("live runtime")
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

impl Driver {
    fn new(epoch: watch::Receiver<Admission>, io: Duration) -> Result<Self> {
        Ok(Self {
            runtime: Runtime(Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| failure("PostgreSQL driver unavailable"))?,
            )),
            io,
            epoch,
            failed: false,
            transaction_open: false,
            statements: LruCache::new(NonZeroUsize::new(64).unwrap()),
        })
    }

    fn stale(&self) -> bool {
        self.failed || self.epoch.has_changed().unwrap_or(true)
    }

    fn wait<T>(
        &mut self,
        duration: Duration,
        task: impl Future<Output = Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        // A sent COMMIT may already have succeeded even if the socket
        // has gone silent. Never automatically replay an uncertain write.
        self.wait_with_timeout(duration, StoreError::Interrupted, task)
    }

    fn wait_with_timeout<T>(
        &mut self,
        duration: Duration,
        on_timeout: StoreError,
        task: impl Future<Output = Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        if self.stale() {
            return Err(StoreError::Interrupted);
        }
        let result = self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = self.epoch.changed() => Err(StoreError::Interrupted),
                response = timeout(duration, task) => response.map_err(|_| on_timeout),
            }
        });
        match result {
            Ok(reply) => reply.map_err(db_error),
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }

    fn prepare(&mut self, client: &Client, sql: &str) -> Result<Statement> {
        if let Some(statement) = self.statements.get(sql) {
            return Ok(statement.clone());
        }
        let statement = self.wait(self.io, client.prepare(sql))?;
        self.statements.put(sql.to_owned(), statement.clone());
        Ok(statement)
    }
}

impl Connection {
    fn open(
        target: &(PgConfig, MakeRustlsConnect),
        epoch: watch::Receiver<Admission>,
        limit: Duration,
        io: Duration,
    ) -> Result<Self, Unreachable> {
        let lost = |_| Unreachable::default();
        let mut driver = Driver::new(epoch, io).map_err(lost)?;
        let session = driver.wait(limit + GRACE, async { Ok(connect(target, limit).await) });
        let (client, wire) = session.map_err(lost)??;
        driver.runtime.spawn(async move {
            let _ = wire.await;
        });
        Ok(Self { driver, client })
    }
}

impl Manager {
    pub(super) fn bootstrap(&self) -> Result<Connection> {
        let epoch = self.epoch.subscribe();
        Connection::open(&self.target, epoch, CONNECT, self.io)
            .map_err(Unreachable::into_store_error)
    }
}

/// Ask for stalled commits on a connection outside the pool, since a stall can
/// occupy the whole pool.
pub(super) fn probe(
    target: &(PgConfig, MakeRustlsConnect),
    epoch: watch::Receiver<Admission>,
    until: Instant,
) -> Result<Verdict, Unreachable> {
    let left = || until.saturating_duration_since(Instant::now());
    let mut conn = Connection::open(target, epoch, left(), PROBE)?;
    conn.replication(left()).map_err(|_| Unreachable::default())
}

/// This primary does not hold the admission of the server, or no longer does. End that
/// admission, unless a newer one has already replaced it.
pub(super) fn revoke(epoch: &watch::Sender<Admission>, seen: Admission) {
    epoch.send_if_modified(|current| {
        let revoked = matches!(seen, Admission::Bound(_)) && *current == seen;
        if revoked {
            *current = Admission::Detached;
        }
        revoked
    });
}

thread_local! {
    /// r2d2 validates connections on the thread that asks for one, and tries every idle
    /// connection in turn. A replication check has less time than that can take.
    static VALIDATE_UNTIL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Run a checkout which does not validate connections beyond `until`.
pub(super) fn validate_until<T>(until: Instant, checkout: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            VALIDATE_UNTIL.set(None);
        }
    }
    let _reset = Reset;
    VALIDATE_UNTIL.set(Some(until));
    checkout()
}

impl r2d2::ManageConnection for Manager {
    type Connection = Connection;
    type Error = StoreError;

    fn connect(&self) -> Result<Connection> {
        if *self.epoch.borrow() == Admission::Detached {
            return Err(StoreError::PoolBusy);
        }
        let mut conn = self.bootstrap()?;
        let admission = *conn.driver.epoch.borrow();
        let token = match admission {
            Admission::Standalone => None,
            Admission::Detached => return Err(StoreError::PoolBusy),
            Admission::Bound(token) => Some(token),
        };
        let row = conn.driver.wait(
            PROBE,
            conn.client.query_typed_one(
                "SELECT version, EXISTS(SELECT FROM fsync_guard),
                     current_setting('max_locks_per_transaction')::int,
                     CASE WHEN $1::bigint IS NULL THEN true
                          ELSE NOT pg_try_advisory_xact_lock_shared($1) END
                 FROM fsync_schema WHERE singleton",
                &[(&token, Type::INT8)],
            ),
        )?;
        // Only the admitting session holds the token exclusively. Shared
        // probes never conflict with each other. On a promoted primary the
        // probe succeeds, so revoke this generation before returning a socket.
        if !row.try_get::<_, bool>(3).map_err(db_error)? {
            revoke(&self.epoch, admission);
            return Err(StoreError::PoolBusy);
        }
        if row.try_get::<_, i32>(0).map_err(db_error)? != super::VERSION {
            return Err(failure("unsupported PostgreSQL schema version"));
        }
        super::layout::lock_capacity(self.partitions, row.try_get(2).map_err(db_error)?)?;
        if !row.try_get::<_, bool>(1).map_err(db_error)? {
            super::locks::ensure_guards(&mut conn)?;
        }
        Ok(conn)
    }

    fn is_valid(&self, conn: &mut Connection) -> Result<()> {
        let limit = VALIDATE_UNTIL.get().map_or(PROBE, |until| {
            until.saturating_duration_since(Instant::now()).min(PROBE)
        });
        conn.driver.wait(limit, conn.client.batch_execute(""))
    }

    fn has_broken(&self, conn: &mut Connection) -> bool {
        conn.broken()
    }
}

pub(super) struct Transaction<'a> {
    driver: &'a mut Driver,
    transaction: tokio_postgres::Transaction<'a>,
}

impl Connection {
    pub(super) fn broken(&self) -> bool {
        self.driver.transaction_open || self.driver.stale() || self.client.is_closed()
    }

    // Inspect only this installation's sessions. A normal synchronous
    // commit can spend a few milliseconds in the same wait event.
    pub(super) fn replication(&mut self, limit: Duration) -> Result<Verdict> {
        let token = match *self.driver.epoch.borrow() {
            Admission::Standalone => None,
            Admission::Detached => return Ok(Verdict::Unknown),
            Admission::Bound(token) => Some(token),
        };
        let row = self.driver.wait(
            limit,
            self.client.query_typed_one(
                "SELECT EXISTS (SELECT FROM pg_stat_activity
                WHERE datname = current_database() AND usename = session_user
                  AND application_name = 'fsync-v5'
                  AND wait_event_type = 'IPC' AND wait_event = 'SyncRep'
                  AND query_start < statement_timestamp() - interval '1 second'),
                CASE WHEN $1::bigint IS NULL THEN true
                     ELSE NOT pg_try_advisory_xact_lock_shared($1) END",
                &[(&token, Type::INT8)],
            ),
        )?;
        Ok(if !row.try_get::<_, bool>(1).map_err(db_error)? {
            Verdict::Displaced
        } else if row.try_get(0).map_err(db_error)? {
            Verdict::Stalled
        } else {
            Verdict::Clear
        })
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        self.driver.transaction_open = true;
        let transaction = self
            .driver
            .wait(self.driver.io, self.client.transaction())?;
        Ok(Transaction {
            driver: &mut self.driver,
            transaction,
        })
    }

    pub fn store_transaction(&mut self, read_only: bool) -> Result<Transaction<'_>> {
        // Read-only callbacks observe a single snapshot. Writers acquire
        // transaction-scoped locks before each statement (see locks.rs).
        let start = self
            .client
            .build_transaction()
            .isolation_level(if read_only {
                IsolationLevel::Serializable
            } else {
                IsolationLevel::ReadCommitted
            })
            .read_only(read_only)
            .deferrable(false)
            .start();
        self.driver.transaction_open = true;
        let transaction = self.driver.wait(self.driver.io, start)?;
        Ok(Transaction {
            driver: &mut self.driver,
            transaction,
        })
    }
}

impl Transaction<'_> {
    pub fn discard(&mut self) {
        self.driver.failed = true;
    }

    /// Only a retry that encountered contention can wait on a lock. Cover
    /// all the ordered acquisitions with one deadline, including preparation
    /// and transport. PostgreSQL's lock_timeout restarts for each holder.
    pub fn prelock(
        &mut self,
        ordered: &[(i64, bool)],
        guard: bool,
        remaining: Duration,
    ) -> Result<()> {
        debug_assert!(!ordered.is_empty());
        debug_assert!(ordered.windows(2).all(|w| w[0].0 < w[1].0));
        let started = Instant::now();
        let (keys, writes): (Vec<_>, Vec<_>) = ordered.iter().copied().unzip();
        let (driver, client) = self.parts();
        let budget = remaining
            .checked_sub(started.elapsed())
            .ok_or(StoreError::Conflict)?;
        let ms = budget.as_millis().max(1) as i32;
        // Both requests include parsing and binding in the same deadline.
        // The server also needs a *single* statement deadline for the entire
        // ordered list. Disconnecting a client alone does not end a lock wait.
        const SETUP: &str = "WITH prior AS MATERIALIZED (
                SELECT current_setting('statement_timeout') old
            )
            SELECT old, set_config('statement_timeout',
                LEAST(NULLIF((EXTRACT(EPOCH FROM old::interval)*1000)::int,0), $1)::text,
                true) FROM prior";
        const ACQUIRE: &str = "WITH held AS MATERIALIZED (
                SELECT fsync_prelock($1,$2,$3) ok
            )
            SELECT ok, set_config('statement_timeout',$4,true) FROM held";
        let acquire = async {
            let setup = client.query_typed_one(SETUP, &[(&ms, Type::INT4)]).await?;
            let old: &str = setup.try_get(0)?;
            if started.elapsed() >= remaining {
                return Ok(None);
            }
            let row = client
                .query_typed_one(
                    ACQUIRE,
                    &[
                        (&keys, Type::INT8_ARRAY),
                        (&writes, Type::BOOL_ARRAY),
                        (&guard, Type::BOOL),
                        (&old, Type::TEXT),
                    ],
                )
                .await?;
            row.try_get::<_, bool>(0).map(Some)
        };
        // The write callback has not begun, so even a timeout before the
        // first lock is a conflict, not an ambiguous commit. Loss of the
        // admission epoch still interrupts the operation.
        // Allow time to receive a database cancellation and roll back a
        // clean intent wait without discarding a usable pool connection.
        let grace = Duration::from_millis(100);
        let result = driver.wait_with_timeout(budget + grace, StoreError::Conflict, async {
            match acquire.await {
                Err(e)
                    if matches!(
                        e.code(),
                        Some(
                            &super::SqlState::LOCK_NOT_AVAILABLE | &super::SqlState::QUERY_CANCELED
                        )
                    ) =>
                {
                    Ok(None)
                }
                res => res,
            }
        });
        // Session gates survive transaction rollback. Retire a connection
        // when a failed acquisition might have interrupted an unlock.
        if guard && !matches!(result, Ok(Some(true))) {
            driver.failed = true;
        }
        match result {
            Ok(Some(true)) if started.elapsed() <= remaining => Ok(()),
            Ok(Some(false)) => Err(failure("PostgreSQL guard gate was not held")),
            Ok(_) => Err(StoreError::Conflict),
            Err(e) => Err(e),
        }
    }

    pub fn commit(self) -> Result<()> {
        self.driver
            .wait(self.driver.io, self.transaction.commit())?;
        self.driver.transaction_open = false;
        Ok(())
    }

    pub fn rollback(self) -> Result<()> {
        self.driver
            .wait(self.driver.io, self.transaction.rollback())?;
        self.driver.transaction_open = false;
        Ok(())
    }
}

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

pub(super) trait Query {
    fn parts(&mut self) -> (&mut Driver, &Client);

    fn batch_execute(&mut self, sql: &str) -> Result<()> {
        let (driver, client) = self.parts();
        driver.wait(driver.io, client.batch_execute(sql))
    }

    fn execute(&mut self, sql: &str, params: Params<'_>) -> Result<u64> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(driver.io, client.execute(&statement, params))
    }

    fn query_one(&mut self, sql: &str, params: Params<'_>) -> Result<Row> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(driver.io, client.query_one(&statement, params))
    }

    fn query_typed_one(
        &mut self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> Result<Row> {
        let (driver, client) = self.parts();
        driver.wait(driver.io, client.query_typed_one(sql, params))
    }

    fn query_opt(&mut self, sql: &str, params: Params<'_>) -> Result<Option<Row>> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(driver.io, client.query_opt(&statement, params))
    }

    fn query(&mut self, sql: &str, params: Params<'_>) -> Result<Vec<Row>> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(driver.io, client.query(&statement, params))
    }
}

impl Query for Connection {
    fn parts(&mut self) -> (&mut Driver, &Client) {
        (&mut self.driver, &self.client)
    }
}

impl Query for Transaction<'_> {
    fn parts(&mut self) -> (&mut Driver, &Client) {
        (self.driver, self.transaction.client())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_name_lookup_does_not_outlast_the_deadline() {
        let epoch = watch::channel(Admission::Standalone).0;
        let mut driver = Driver::new(epoch.subscribe(), IO).unwrap();
        let started = Instant::now();
        // Like getaddrinfo with a resolver that does not answer.
        let lookup = driver.wait(Duration::from_millis(50), async {
            let blocked = || std::thread::sleep(Duration::from_secs(4));
            tokio::task::spawn_blocking(blocked).await.unwrap();
            Ok(())
        });
        assert!(matches!(lookup, Err(StoreError::Interrupted)));
        drop(driver);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn only_the_observed_admission_is_revoked() {
        let epoch = watch::channel(Admission::Bound(2)).0;
        revoke(&epoch, Admission::Bound(1));
        assert!(*epoch.borrow() == Admission::Bound(2));
        revoke(&epoch, Admission::Bound(2));
        assert!(*epoch.borrow() == Admission::Detached);
        epoch.send_replace(Admission::Standalone);
        revoke(&epoch, Admission::Standalone);
        assert!(*epoch.borrow() == Admission::Standalone);
    }
}
