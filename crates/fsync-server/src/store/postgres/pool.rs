//! Bounded PostgreSQL I/O for synchronous store callbacks on blocking threads.
//!
//! Like postgres::Client, each pooled connection drives tokio-postgres with
//! its own current-thread runtime. Here we also own the socket driver and can
//! discard it immediately. TCP keepalives cannot detect a proxy which still
//! acknowledges packets but cannot reach the primary.

use std::future::Future;
use std::num::NonZeroUsize;
use std::time::Duration;

use lru::LruCache;
use tokio::{runtime::Runtime, sync::watch, time::timeout};
use tokio_postgres::{
    Client, IsolationLevel, Row, Statement,
    types::{ToSql, Type},
};

use super::{Admission, MakeRustlsConnect, PgConfig, Result, StoreError, db_error, failure};

const CONNECT: Duration = Duration::from_secs(8);
const PROBE: Duration = Duration::from_secs(3);
// Leave time for the database's own 60s statement deadline to fire first.
const IO: Duration = Duration::from_secs(65);

pub(super) struct Manager {
    pub partitions: u16,
    pub config: PgConfig,
    pub tls: MakeRustlsConnect,
    pub epoch: watch::Sender<Admission>,
}

pub(super) struct Connection {
    driver: Driver,
    client: Client,
}

pub(super) struct Driver {
    runtime: Runtime,
    epoch: watch::Receiver<Admission>,
    failed: bool,
    // An early return or panic can drop a transaction without driving
    // ROLLBACK. Do not return a session with outstanding locks to the pool.
    transaction_open: bool,
    statements: LruCache<String, Statement>,
}

impl Driver {
    fn stale(&self) -> bool {
        self.failed || self.epoch.has_changed().unwrap_or(true)
    }

    fn wait<T>(
        &mut self,
        duration: Duration,
        task: impl Future<Output = Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        if self.stale() {
            return Err(StoreError::Interrupted);
        }
        let result = self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = self.epoch.changed() => None,
                response = timeout(duration, task) => response.ok(),
            }
        });
        match result {
            Some(reply) => reply.map_err(db_error),
            None => {
                // A sent COMMIT might still have succeeded. Never return a
                // serialization conflict or attempt an automatic replay here.
                self.failed = true;
                Err(StoreError::Interrupted)
            }
        }
    }

    fn prepare(&mut self, client: &Client, sql: &str) -> Result<Statement> {
        self.prepare_with_timeout(client, sql, IO)
    }

    fn prepare_with_timeout(
        &mut self,
        client: &Client,
        sql: &str,
        timeout: Duration,
    ) -> Result<Statement> {
        if let Some(statement) = self.statements.get(sql) {
            return Ok(statement.clone());
        }
        let statement = self.wait(timeout, client.prepare(sql))?;
        self.statements.put(sql.to_owned(), statement.clone());
        Ok(statement)
    }
}

impl Manager {
    pub(super) fn bootstrap(&self) -> Result<Connection> {
        let mut driver = Driver {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| failure("PostgreSQL driver unavailable"))?,
            epoch: self.epoch.subscribe(),
            failed: false,
            transaction_open: false,
            statements: LruCache::new(NonZeroUsize::new(64).unwrap()),
        };
        let (client, wire) = driver.wait(CONNECT, self.config.connect(self.tls.clone()))?;
        driver.runtime.spawn(async move {
            let _ = wire.await;
        });
        Ok(Connection { driver, client })
    }
}

impl r2d2::ManageConnection for Manager {
    type Connection = Connection;
    type Error = StoreError;

    fn connect(&self) -> Result<Connection> {
        if *self.epoch.borrow() == Admission::Detached {
            return Err(StoreError::PoolBusy);
        }
        let mut conn = self.bootstrap()?;
        let token = match *conn.driver.epoch.borrow() {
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
            self.epoch.send_if_modified(|v| {
                if matches!(*v,Admission::Bound(t) if Some(t)==token) {
                    *v = Admission::Detached;
                    true
                } else {
                    false
                }
            });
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
        conn.driver.wait(PROBE, conn.client.batch_execute(""))
    }

    fn has_broken(&self, conn: &mut Connection) -> bool {
        conn.driver.transaction_open || conn.driver.stale() || conn.client.is_closed()
    }
}

pub(super) struct Transaction<'a> {
    driver: &'a mut Driver,
    transaction: tokio_postgres::Transaction<'a>,
}

impl Connection {
    // Inspect only this installation's sessions. A normal synchronous
    // commit can spend a few milliseconds in the same wait event.
    pub(super) fn waiting_for_standby(&mut self) -> Result<bool> {
        self.driver
            .wait(
                PROBE,
                self.client.query_typed_one(
                    "SELECT EXISTS (SELECT FROM pg_stat_activity
                WHERE datname = current_database() AND usename = session_user
                  AND application_name = 'fsync-v4'
                  AND wait_event_type = 'IPC' AND wait_event = 'SyncRep'
                  AND query_start < statement_timestamp() - interval '1 second')",
                    &[],
                ),
            )?
            .try_get(0)
            .map_err(db_error)
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        self.driver.transaction_open = true;
        let transaction = self.driver.wait(IO, self.client.transaction())?;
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
        let transaction = self.driver.wait(IO, start)?;
        Ok(Transaction {
            driver: &mut self.driver,
            transaction,
        })
    }
}

/// tokio-postgres executes requests in first-poll order. Submit each
/// prepared query explicitly in ascending order, then drain that window
/// before submitting the next. The server still executes one statement at
/// a time, so a transaction never holds a gate while waiting for a later
/// slot. The final statement restores the operator's timeout.
async fn lock_in_order(
    client: &Client,
    queries: &[Statement; 2],
    ordered: &[(i64, bool)],
    limit: &str,
    old: &str,
) -> std::result::Result<bool, tokio_postgres::Error> {
    let mut left = ordered.len();
    for page in ordered.chunks(128) {
        let mut pending = Vec::with_capacity(page.len());
        for &(key, write) in page {
            let query = &queries[usize::from(write)];
            left -= 1;
            let next = if left == 0 { old } else { limit };
            let mut request = Box::pin(async move {
                client
                    .query_one(query, &[&key, &next])
                    .await?
                    .try_get::<_, bool>(0)
            });
            match futures_util::poll!(request.as_mut()) {
                std::task::Poll::Pending => pending.push(request),
                std::task::Poll::Ready(result) => {
                    if !result? {
                        return Ok(false);
                    }
                }
            }
        }
        for request in pending {
            if !request.await? {
                return Ok(false);
            }
        }
    }
    Ok(true)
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
        let started = std::time::Instant::now();
        let left = || {
            remaining
                .checked_sub(started.elapsed())
                .ok_or(StoreError::Conflict)
        };
        // Apply the shorter of the existing statement deadline and our
        // remaining budget *before* the first acquisition starts.
        let (driver, client) = self.parts();
        let setup = driver.prepare_with_timeout(
            client,
            "WITH prior AS MATERIALIZED (SELECT current_setting('statement_timeout') old)
             SELECT old, set_config('statement_timeout',
                LEAST(NULLIF((EXTRACT(EPOCH FROM old::interval)*1000)::int,0), $1::int)::text,
                true) FROM prior",
            left()?,
        )?;
        // Readers can join a row's existing share lock ahead of waiting
        // writers. Close a gate before waiting and release it as soon as
        // this statement holds the row. Negative bigint ids are disjoint
        // from the transaction and coordinator locks.
        let sql = if guard {
            [
                "WITH gate AS MATERIALIZED (SELECT $1::bigint k, pg_advisory_lock_shared(-$1::bigint)),
                held AS MATERIALIZED (SELECT g.slot FROM gate JOIN fsync_guard g ON g.slot=gate.k FOR SHARE OF g)
                SELECT pg_advisory_unlock_shared(-slot::bigint), set_config('statement_timeout',$2,true) FROM held",
                "WITH gate AS MATERIALIZED (SELECT $1::bigint k, pg_advisory_lock(-$1::bigint)),
                held AS MATERIALIZED (SELECT g.slot FROM gate JOIN fsync_guard g ON g.slot=gate.k FOR UPDATE OF g)
                SELECT pg_advisory_unlock(-slot::bigint), set_config('statement_timeout',$2,true) FROM held",
            ]
        } else {
            [
                "SELECT true, pg_advisory_xact_lock_shared($1), set_config('statement_timeout',$2,true)",
                "SELECT true, pg_advisory_xact_lock($1), set_config('statement_timeout',$2,true)",
            ]
        };
        let queries = [
            driver.prepare_with_timeout(client, sql[0], left()?)?,
            driver.prepare_with_timeout(client, sql[1], left()?)?,
        ];
        let budget = left()?;
        let ms = budget.as_millis().max(1) as i32;
        let result = driver.wait(budget + Duration::from_millis(100), async {
            let row = client.query_one(&setup, &[&ms]).await?;
            let old: &str = row.try_get(0)?;
            let limit: &str = row.try_get(1)?;
            match lock_in_order(client, &queries, ordered, limit, old).await {
                Ok(held) => Ok(Some(held)),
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
                Err(e) => Err(e),
            }
        });
        // Session-level gates survive a transaction rollback. If any error
        // could have interrupted the matching unlock, retire the connection.
        // The callback has not run yet, so only here can a timeout safely
        // become a conflict. Never retry an uncertain COMMIT.
        let interrupted = driver.failed;
        if guard && !matches!(result, Ok(Some(true))) {
            driver.failed = true;
        }
        match result {
            Ok(Some(true)) if started.elapsed() <= remaining => Ok(()),
            Ok(Some(false)) => Err(failure("PostgreSQL guard gate was not held")),
            Ok(_) => Err(StoreError::Conflict),
            Err(_) if interrupted => Err(StoreError::Conflict),
            Err(e) => Err(e),
        }
    }

    pub fn commit(self) -> Result<()> {
        self.driver.wait(IO, self.transaction.commit())?;
        self.driver.transaction_open = false;
        Ok(())
    }

    pub fn rollback(self) -> Result<()> {
        self.driver.wait(IO, self.transaction.rollback())?;
        self.driver.transaction_open = false;
        Ok(())
    }
}

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

pub(super) trait Query {
    fn parts(&mut self) -> (&mut Driver, &Client);

    fn batch_execute(&mut self, sql: &str) -> Result<()> {
        let (driver, client) = self.parts();
        driver.wait(IO, client.batch_execute(sql))
    }

    fn execute(&mut self, sql: &str, params: Params<'_>) -> Result<u64> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(IO, client.execute(&statement, params))
    }

    fn query_one(&mut self, sql: &str, params: Params<'_>) -> Result<Row> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(IO, client.query_one(&statement, params))
    }

    fn query_typed_one(
        &mut self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> Result<Row> {
        let (driver, client) = self.parts();
        driver.wait(IO, client.query_typed_one(sql, params))
    }

    fn query_opt(&mut self, sql: &str, params: Params<'_>) -> Result<Option<Row>> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(IO, client.query_opt(&statement, params))
    }

    fn query(&mut self, sql: &str, params: Params<'_>) -> Result<Vec<Row>> {
        let (driver, client) = self.parts();
        let statement = driver.prepare(client, sql)?;
        driver.wait(IO, client.query(&statement, params))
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
