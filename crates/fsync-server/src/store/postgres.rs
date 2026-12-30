//! PostgreSQL storage for the same ordered binary keys as SQLite.
//!
//! The driver is synchronous, like the transaction callbacks. Call it from
//! the blocking pool via run_read/run_write, never from an async executor.
mod activity;
pub use super::DatabaseActivity;
mod batch;
pub(crate) mod connect;
mod layout;
mod limits;
mod locks;
pub use super::WriteRetry;
use locks::{Access, Locks};
mod pool;
mod relay;
mod standby;

use super::{
    CounterRows, Dir, KeyRange, MetaStore, ReadFn, ReadTx, Rows, StoreError, Table, TableKind,
    WriteFn, WriteTx, check_limit, require_kind,
};
use pool::{Manager, Query, Transaction};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};
use std::path::{Path, PathBuf};
use std::{ops::Bound, sync::Arc, time::Duration};
use tokio_postgres::error::SqlState;
use tokio_postgres::{
    Config as PgConfig,
    config::{SslMode, TargetSessionAttrs},
};
use tokio_postgres_rustls::MakeRustlsConnect;
use zeroize::Zeroizing;

type Result<T, E = StoreError> = std::result::Result<T, E>;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    /// libpq URI or connection string. Prefer a mounted secret in deployments.
    #[serde(skip_serializing)]
    pub url: Option<String>,
    pub url_file: Option<PathBuf>,
    pub password_file: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
    pub pool_size: u32,
    /// Optional fixed metadata layout for new databases. Existing layouts
    /// are detected automatically and can never be changed in place.
    pub partitions: Option<u16>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: None,
            url_file: None,
            password_file: None,
            ca_file: None,
            pool_size: 12,
            partitions: None,
        }
    }
}

impl std::fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("postgres", &self.enabled())
            .field("pool_size", &self.pool_size)
            .field("partitions", &self.partitions)
            .field("custom_ca", &self.ca_file.is_some())
            .finish()
    }
}

/// Server-side limits for every session, before the operator's own options.
///
/// The client's TCP settings do not tell PostgreSQL that a node has vanished. With the
/// usual system defaults its admission and maintenance locks could survive for two hours.
/// These settings release them after about 16 seconds without any sign of the peer. A
/// partitioned server stops serving on its own within 10 seconds, before that. Unix
/// sockets ignore them.
const SESSION: &str = "-c statement_timeout=60000 -c idle_in_transaction_session_timeout=60000 \
    -c tcp_keepalives_idle=10 -c tcp_keepalives_interval=3 -c tcp_keepalives_count=3 \
    -c tcp_user_timeout=15000";

fn failure(s: impl Into<String>) -> StoreError {
    StoreError::Backend(s.into())
}

fn secret(path: &Path) -> Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new(
        std::fs::read_to_string(path).map_err(|_| failure("cannot read database secret file"))?,
    );
    let n = bytes.trim_end_matches(['\r', '\n']).len();
    bytes.truncate(n);
    if bytes.is_empty() {
        return Err(failure("empty database secret file"));
    }
    Ok(bytes)
}

impl DatabaseConfig {
    pub fn enabled(&self) -> bool {
        self.url.is_some() || self.url_file.is_some()
    }

    pub fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<()> {
        if let Some(v) = env("FSYNC_DATABASE_URL") {
            self.url = Some(v);
        }
        if let Some(v) = env("FSYNC_DATABASE_URL_FILE") {
            self.url_file = Some(v.into());
        }
        if let Some(v) = env("FSYNC_DATABASE_PASSWORD_FILE") {
            self.password_file = Some(v.into());
        }
        if let Some(v) = env("FSYNC_DATABASE_CA_FILE") {
            self.ca_file = Some(v.into());
        }
        if let Some(v) = env("FSYNC_DATABASE_PARTITIONS") {
            self.partitions = Some(
                v.parse()
                    .map_err(|_| failure("invalid FSYNC_DATABASE_PARTITIONS"))?,
            );
        }
        if let Some(v) = env("FSYNC_DATABASE_POOL_SIZE") {
            self.pool_size = v
                .parse()
                .map_err(|_| failure("invalid FSYNC_DATABASE_POOL_SIZE"))?;
        }
        self.validate()
    }

    pub fn validate(&self) -> Result<()> {
        if self.url.is_some() && self.url_file.is_some() {
            return Err(failure("use only one of database url and url_file"));
        }
        if !self.enabled() && (self.password_file.is_some() || self.ca_file.is_some()) {
            return Err(failure("database credentials require a PostgreSQL URL"));
        }
        if let Some(n) = self.partitions {
            if !self.enabled() {
                return Err(failure("metadata partitions require PostgreSQL"));
            }
            layout::validate(n)?;
        }
        if !(1..=128).contains(&self.pool_size) {
            return Err(failure("database pool_size must be 1..=128"));
        }
        Ok(())
    }

    /// Wait for a new primary without creating tables or claiming a volume.
    /// A fresh connection on each retry resolves a moved read/write endpoint.
    pub async fn wait_for_primary(&self, wait: Duration) -> Result<()> {
        use tokio::time::{sleep, timeout};

        let target = self.connection()?;
        // Include DNS, TLS and authentication in the deadline, even if the
        // endpoint accepts a TCP connection and never sends a response.
        let ready = async {
            while connect::connect(&target, Duration::from_secs(5))
                .await
                .is_err()
            {
                sleep(Duration::from_secs(2)).await;
            }
        };
        timeout(wait, ready).await.map_err(|_| {
            failure("timed out waiting for a writable PostgreSQL primary, check credentials, routing and TLS")
        })
    }

    fn connection(&self) -> Result<(PgConfig, MakeRustlsConnect)> {
        self.validate()?;
        let dsn = match &self.url_file {
            Some(p) => secret(p)?,
            None => Zeroizing::new(
                self.url
                    .clone()
                    .ok_or_else(|| failure("missing PostgreSQL URL"))?,
            ),
        };
        // The Rust driver spells authenticated TLS "require". The Rustls
        // connector checks the host and chain even when no CA file is given.
        let mut parsed: PgConfig = dsn.parse().map_err(|_| failure("invalid PostgreSQL URL"))?;
        if parsed.get_hosts().is_empty() {
            return Err(failure("PostgreSQL URL needs a host"));
        }
        let hosts = parsed.get_hosts().len();
        if ![0, hosts].contains(&parsed.get_hostaddrs().len())
            || ![0, 1, hosts].contains(&parsed.get_ports().len())
        {
            return Err(failure(
                "PostgreSQL URL needs one hostaddr and port per host",
            ));
        }
        if let Some(path) = &self.password_file {
            if parsed.get_password().is_some() {
                return Err(failure("password configured twice"));
            }
            parsed.password(secret(path)?.as_bytes());
        }
        if parsed.get_ssl_mode() == SslMode::Disable {
            if self.ca_file.is_some() {
                return Err(failure("sslmode=disable conflicts with a database CA"));
            }
        } else {
            parsed.ssl_mode(SslMode::Require);
        }
        if parsed.get_target_session_attrs() == TargetSessionAttrs::ReadOnly {
            return Err(failure("Sync requires a writable PostgreSQL primary"));
        }
        // Bound the time spent talking to a vanished primary. An explicit
        // DSN still takes precedence, including keepalives=0.
        if parsed.get_tcp_user_timeout().is_none() {
            parsed.tcp_user_timeout(Duration::from_secs(15));
        }
        if parsed.get_keepalives() {
            if parsed.get_keepalives_idle() == PgConfig::new().get_keepalives_idle() {
                parsed.keepalives_idle(Duration::from_secs(10));
            }
            if parsed.get_keepalives_interval().is_none() {
                parsed.keepalives_interval(Duration::from_secs(3));
            }
            if parsed.get_keepalives_retries().is_none() {
                parsed.keepalives_retries(3);
            }
        }
        let options = format!("{SESSION} {}", parsed.get_options().unwrap_or(""));
        parsed
            .options(&options)
            // Have the driver verify transaction_read_only for every new
            // connection, including pool replacements after a failover.
            .target_session_attrs(TargetSessionAttrs::ReadWrite)
            .application_name("fsync-v5")
            .connect_timeout(Duration::from_secs(5));
        let mut roots = RootCertStore::empty();
        if let Some(path) = &self.ca_file {
            for cert in CertificateDer::pem_file_iter(path)
                .map_err(|_| failure("cannot open PostgreSQL CA file"))?
            {
                roots
                    .add(cert.map_err(|_| failure("malformed PostgreSQL CA file"))?)
                    .map_err(|_| failure("invalid PostgreSQL CA certificate"))?;
            }
            if roots.is_empty() {
                return Err(failure("no certificates in PostgreSQL CA file"));
            }
        } else {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        let tls = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| failure("PostgreSQL TLS initialization failed"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok((parsed, MakeRustlsConnect::new(tls)))
    }
}

/// The database session that admitted a shared-storage API owns a random
/// exclusive advisory lock. A pool socket must see that lock on its own
/// primary before use. A plain store or an offline command has no listener.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Standalone,
    Detached,
    Bound(i64),
}

/// A bounded pool shared by HTTP handlers, the maintenance workers and the
/// host identity service. Tables are segregated by their stable numeric id.
pub struct PostgresStore {
    pool: Option<r2d2::Pool<Manager>>,
    queues: locks::Queues,
    totals: activity::Totals,
    standby: standby::Standby,
    // Keep the dedicated listener on the pool's endpoint, even if a
    // mounted DSN is replaced before the next rolling restart.
    target: (PgConfig, MakeRustlsConnect),
    epoch: tokio::sync::watch::Sender<Admission>,
}

fn db_error(err: tokio_postgres::Error) -> StoreError {
    match err.code() {
        Some(&SqlState::T_R_SERIALIZATION_FAILURE | &SqlState::T_R_DEADLOCK_DETECTED) => {
            StoreError::Conflict
        }
        Some(
            &SqlState::ADMIN_SHUTDOWN
            | &SqlState::CRASH_SHUTDOWN
            | &SqlState::CANNOT_CONNECT_NOW
            | &SqlState::TOO_MANY_CONNECTIONS
            // A session deadline, or a primary that became read-only.
            | &SqlState::QUERY_CANCELED
            | &SqlState::IDLE_IN_TRANSACTION_SESSION_TIMEOUT
            | &SqlState::READ_ONLY_SQL_TRANSACTION,
        ) => StoreError::Interrupted,
        Some(code) if code.code().starts_with("08") => StoreError::Interrupted,
        None if err.is_closed()
            || std::error::Error::source(&err).is_some_and(|e| e.is::<std::io::Error>()) =>
        {
            StoreError::Interrupted
        }
        Some(code) => failure(format!(
            "PostgreSQL statement failed (SQLSTATE {})",
            code.code()
        )),
        None => failure("PostgreSQL connection or protocol error"),
    }
}

pub(crate) const VERSION_SQL: &str = "SELECT version FROM fsync_schema WHERE singleton";
pub(crate) const VERSION: i32 = 5;
const SCHEMA: &str = concat!(
    "
    CREATE UNLOGGED TABLE IF NOT EXISTS fsync_transient (
      t smallint NOT NULL, k bytea NOT NULL, v bytea NOT NULL, PRIMARY KEY (t,k)
    );
    CREATE UNLOGGED TABLE IF NOT EXISTS fsync_replica_stats (
      pid integer PRIMARY KEY, reported timestamptz NOT NULL, sample text NOT NULL
    );
    CREATE UNLOGGED TABLE IF NOT EXISTS fsync_relay (
      id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
      xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
      created timestamptz NOT NULL DEFAULT clock_timestamp(), payload bytea NOT NULL
    );
    CREATE INDEX IF NOT EXISTS fsync_relay_xid ON fsync_relay (xid);
    CREATE INDEX IF NOT EXISTS fsync_relay_expiry ON fsync_relay (created);
    CREATE TABLE IF NOT EXISTS fsync_rate (
      k bytea PRIMARY KEY, tokens double precision NOT NULL, at_ms bigint NOT NULL,
      sweep_hour bigint NOT NULL
    ) WITH (fillfactor=75);
    CREATE INDEX IF NOT EXISTS fsync_rate_expiry ON fsync_rate (sweep_hour);
    CREATE UNLOGGED TABLE IF NOT EXISTS fsync_traffic (
      k bytea PRIMARY KEY, tokens double precision NOT NULL, at_ms bigint NOT NULL,
      sweep_hour bigint NOT NULL
    ) WITH (fillfactor=75);
    CREATE INDEX IF NOT EXISTS fsync_traffic_expiry ON fsync_traffic (sweep_hour);
    CREATE UNLOGGED TABLE IF NOT EXISTS fsync_guard (slot integer PRIMARY KEY);",
    include_str!("postgres/prelock.sql")
);

/// The database version also identifies the locking and relay protocols.
/// Version 1 used SSI. Versions 2 and 3 used older prefix locks. Version 4
/// locks reverse links by both chunk and space. Version 5 locks positions
/// by both space and device. The migration lock serializes startup. An
/// older server refuses a higher version.
fn check_schema(tx: &mut Transaction<'_>) -> Result<()> {
    let version: i32 = tx.query_one(VERSION_SQL, &[])?.get(0);
    match version {
        VERSION => Ok(()),
        1..=4 => {
            // Pre-cluster builds have no admission session. Check for their
            // pool as an additional safeguard. Operators still have to stop
            // every old process, including disconnected or paused nodes.
            let ok: bool = tx
                .query_one(
                    "SELECT pg_try_advisory_xact_lock(65109, 2) AND NOT EXISTS (
                    SELECT FROM pg_stat_activity WHERE datname = current_database()
                    AND application_name IN ('fsync', 'fsync-v2', 'fsync-v3', 'fsync-v4') AND pid <> pg_backend_pid()
                )",
                    &[],
                )?
                .get(0);
            if !ok {
                return Err(failure(
                    "stop all older Sync servers before the PostgreSQL schema 5 upgrade",
                ));
            }
            tx.batch_execute(SCHEMA)?;
            // No guard row contains application data. A version 2 table,
            // when present, had fewer rows. Rebuild on first pool checkout.
            tx.batch_execute("TRUNCATE fsync_guard")?;
            tx.execute(
                "UPDATE fsync_schema SET version=$1 WHERE singleton",
                &[&VERSION],
            )?;
            Ok(())
        }
        _ => Err(failure("unsupported PostgreSQL schema version")),
    }
}

impl PostgresStore {
    /// Open and migrate in one transaction. Must be called on a blocking thread.
    pub fn open(options: &DatabaseConfig) -> Result<Self> {
        Self::open_with(options, pool::IO)
    }

    fn open_with(options: &DatabaseConfig, io: Duration) -> Result<Self> {
        let target = options.connection()?;
        let epoch = tokio::sync::watch::channel(Admission::Standalone).0;
        let mut manager = Manager {
            partitions: 1,
            target: target.clone(),
            epoch: epoch.clone(),
            io,
        };
        // Only a bootstrap connection can access or migrate an older schema.
        // No unchecked or pre-migration session can enter the ordinary pool.
        {
            let mut conn = manager.bootstrap()?;
            let mut tx = conn.transaction()?;
            tx.batch_execute(
                "SET LOCAL lock_timeout = '10s'; SELECT pg_advisory_xact_lock(65109, 1);",
            )?;
            manager.partitions = layout::ensure(&mut tx, options.partitions)?;
            check_schema(&mut tx)?;
            layout::check_auxiliary(&mut tx)?;
            let durability: String = tx
                .query_one("SELECT current_setting('synchronous_commit')", &[])?
                .get(0);
            tx.commit()?;
            if durability == "off" {
                tracing::warn!(
                    "PostgreSQL synchronous_commit is off for Sync. A database crash can lose \
                     acknowledged changes and the records of files already removed."
                );
            }
        }
        let pool = r2d2::Pool::builder()
            .max_size(options.pool_size)
            .min_idle(Some(1))
            .connection_timeout(Duration::from_secs(10))
            .error_handler(Box::new(r2d2::NopErrorHandler))
            .build(manager)
            .map_err(|_| {
                failure(
                    "cannot connect to PostgreSQL, check host, credentials and TLS configuration",
                )
            })?;
        Ok(Self {
            pool: Some(pool),
            queues: locks::Queues::new(),
            totals: activity::Totals::new(),
            standby: standby::Standby::default(),
            epoch,
            target,
        })
    }

    pub(crate) fn scan_lanes(&self) -> usize {
        (self.pool.as_ref().expect("live pool").max_size() as usize / 3).max(1)
    }

    pub(crate) fn target(&self) -> (PgConfig, MakeRustlsConnect) {
        self.target.clone()
    }

    fn get(&self) -> Result<r2d2::PooledConnection<Manager>> {
        self.checkout(None)
    }

    fn checkout(&self, budget: Option<Duration>) -> Result<r2d2::PooledConnection<Manager>> {
        // A blocking task can outlive the request that queued it. Do not
        // let a pending checkout silently migrate to a different admission.
        let epoch = self.epoch.subscribe();
        if *epoch.borrow() == Admission::Detached {
            return Err(StoreError::PoolBusy);
        }
        let pool = self.pool.as_ref().expect("live pool");
        let started = std::time::Instant::now();
        let result = match budget {
            Some(t) => pool.get_timeout(t),
            None => pool.get(),
        };
        self.totals.checkout(started.elapsed(), result.is_ok());
        if epoch.has_changed().unwrap_or(true) {
            return Err(StoreError::PoolBusy);
        }
        result.map_err(|_| {
            if budget.is_some() {
                StoreError::Conflict
            } else {
                StoreError::PoolBusy
            }
        })
    }

    /// Retire all pre-admission sockets, including those opened while a
    /// previous primary still accepted TCP connections at the service name.
    pub(crate) fn bind_session(&self, token: i64) -> tokio::sync::watch::Receiver<Admission> {
        self.epoch.send_replace(Admission::Bound(token));
        self.epoch.subscribe()
    }

    /// Interrupt in-flight I/O. A coordinated pool must be explicitly
    /// readmitted before another generation of connections can do work.
    pub(crate) fn disconnect(&self) {
        self.epoch.send_modify(|v| {
            if matches!(v, Admission::Bound(_)) {
                *v = Admission::Detached;
            }
        });
    }

    pub(crate) fn verify_primary(&self) -> Result<()> {
        let alive: bool = self.get()?.query_one(
            "SELECT NOT (pg_is_in_recovery() OR current_setting('transaction_read_only')::boolean)",
            &[],
        )?.get(0);
        if alive {
            Ok(())
        } else {
            Err(failure("pool has no writable primary"))
        }
    }

    fn execute(
        &self,
        read: bool,
        retry: &mut WriteRetry,
        f: impl FnOnce(&mut PgTx<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut conn = if retry.contended() {
            self.checkout(Some(retry.remaining()?))?
        } else {
            self.get()?
        };
        if !read {
            self.recheck(&mut conn)?;
        }
        let mut transaction = conn.store_transaction(read)?;
        let locks = if read {
            None
        } else {
            let started = std::time::Instant::now();
            let result = Locks::start(&mut transaction, retry);
            if retry.contended() {
                self.totals.queued(retry.local_wait + started.elapsed());
            }
            match result {
                Ok(held) => {
                    // Keep the database lock through commit, but let one
                    // successor block on it now. Its PostgreSQL gate stops
                    // fresh try-locks from passing the queue at every commit.
                    // Keep small pools and shared guards at one local turn.
                    if retry.exclusive_guard
                        && self.pool.as_ref().expect("live pool").max_size() >= 4
                    {
                        retry.release_turn();
                    }
                    Some(held)
                }
                Err(e) => {
                    // Dropping tokio-postgres's transaction only queues the
                    // rollback. Drive it now instead of waiting for reuse.
                    let _ = transaction.rollback();
                    return Err(e);
                }
            }
        };
        let mut tx = PgTx {
            pending: batch::Batch::default(),
            locks,
            transaction,
            error: None,
        };
        let result = f(&mut tx);
        if let Some(locks) = &tx.locks {
            self.totals.locked(locks);
        }
        // A callback may have mapped a storage conflict to a domain error.
        // Always roll back failed transactions, even if the caller returned Ok.
        let result = tx
            .error
            .map_or(result, Err)
            .and_then(|()| tx.pending.flush(&mut tx.transaction));
        if let Err(e) = result {
            let _ = tx.transaction.rollback();
            if let Some(locks) = tx.locks {
                self.queues.record(retry, &locks);
            }
            return Err(e);
        }
        tx.transaction.commit()
    }
}

impl Drop for PostgresStore {
    fn drop(&mut self) {
        // Each pooled connection owns a private current-thread runtime.
        // The last Arc can be released inside the server's async runtime.
        if tokio::runtime::Handle::try_current().is_ok() {
            let pool = self.pool.take();
            let _ = std::thread::spawn(move || drop(pool)).join();
        }
    }
}

impl MetaStore for PostgresStore {
    fn postgres(&self) -> Option<&Self> {
        Some(self)
    }

    fn stats(&self) -> Result<Option<super::StoreStats>> {
        // Sample the live connection before setting a read-only transaction.
        // A read-only transaction would hide a writable primary.
        let mut conn = self.get()?;
        let status = conn.query_one(
            "SELECT current_setting('server_version_num')::int4,
                    NOT (pg_is_in_recovery() OR current_setting('transaction_read_only')::boolean)",
            &[],
        )?;
        let n: i32 = status.get(0);
        let version = format!("{}.{}", n / 10000, n % 10000);
        let writable = status.get(1);

        // A managed service can restrict statistics. Keep reporting version
        // and transaction mode even if one of the optional queries is denied.
        let tls = conn
            .query_one(
                "SELECT CASE WHEN ssl THEN coalesce(version, 'TLS') WHEN NOT ssl THEN 'off' END
             FROM pg_catalog.pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .ok()
            .and_then(|row| row.get(0));
        let bytes = conn
            .query_one("SELECT pg_database_size(current_database())", &[])
            .ok()
            .and_then(|row| row.get::<_, Option<i64>>(0))
            .and_then(|bytes| bytes.try_into().ok());
        drop(conn);
        let pool = self.pool.as_ref().expect("live pool").state();
        Ok(Some(super::StoreStats::Postgres {
            version,
            bytes,
            writable,
            tls,
            pool_open: pool.connections,
            pool_idle: pool.idle_connections,
        }))
    }

    fn read(&self, f: &mut ReadFn<'_>) -> Result<()> {
        for attempt in 0..=3 {
            let result = self.execute(true, &mut WriteRetry::default(), |tx| f(tx));
            if !matches!(result, Err(StoreError::Conflict)) || attempt == 3 {
                return result;
            }
            // Already on a blocking thread, with no pool connection held.
            std::thread::sleep(super::write_backoff(attempt));
        }
        unreachable!()
    }
    fn write(&self, f: &mut WriteFn<'_>) -> Result<()> {
        self.write_attempt(&mut WriteRetry::default(), f)
    }
    fn write_attempt(&self, retry: &mut WriteRetry, f: &mut WriteFn<'_>) -> Result<()> {
        let started = std::time::Instant::now();
        let result = self.guarded_write(|| self.execute(false, retry, |tx| f(tx)));
        self.totals.finished(started.elapsed(), &result);
        result
    }
}

struct PgTx<'a> {
    pending: batch::Batch,
    locks: Option<Locks>,
    transaction: Transaction<'a>,
    error: Option<StoreError>,
}

fn table(t: Table) -> &'static str {
    match t.kind() {
        TableKind::Map if t == Table::Transient => "fsync_transient",
        TableKind::Map => "fsync_kv",
        TableKind::Counter => "fsync_counter",
    }
}

// Only constant identifiers, operators and parameter numbers reach SQL.
// Keep bytea range predicates indexable, including arbitrary 0xff prefixes.
fn bounds<'a>(t: Table, range: KeyRange<'a>) -> (String, Vec<&'a [u8]>) {
    let mut sql = format!("{} WHERE t=$1", table(t));
    let mut args = vec![];
    for (b, op) in [(range.start, ">"), (range.end, "<")] {
        if let Bound::Included(key) | Bound::Excluded(key) = b {
            args.push(key);
            let eq = if matches!(b, Bound::Included(_)) {
                "="
            } else {
                ""
            };
            sql += &format!(" AND k{op}{eq}${}", args.len() + 1);
        }
    }
    (sql, args)
}

impl PgTx<'_> {
    fn protected<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let result = f(self);
        if let Err(e) = &result {
            self.error = Some(e.clone());
        }
        result
    }

    fn acquire(&mut self, access: Access<'_>) -> Result<()> {
        if let Some(locks) = &mut self.locks {
            locks.acquire(&mut self.transaction, access)?;
        }
        Ok(())
    }

    fn op<T>(
        &mut self,
        access: Access<'_>,
        f: impl FnOnce(&mut Transaction<'_>, &mut batch::Batch) -> Result<T>,
    ) -> Result<T> {
        self.protected(|this| {
            this.acquire(access)?;
            this.pending.limit(&mut this.transaction)?;
            f(&mut this.transaction, &mut this.pending)
        })
    }

    fn range<T: tokio_postgres::types::FromSqlOwned>(
        &mut self,
        t: Table,
        range: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        kind: TableKind,
        budget: Option<usize>,
    ) -> Result<Vec<(Vec<u8>, T)>> {
        self.op(Access::Range(t, range, false), |tx, pending| {
            pending.flush(tx)?;
            require_kind(t, kind)?;
            check_limit(limit)?;
            let (predicate, values) = bounds(t, range);
            let column = if kind == TableKind::Map { "v" } else { "n" };
            let order = match dir {
                Dir::Asc => "ASC",
                Dir::Desc => "DESC",
            };
            let id = i16::from(t.id());
            let mut args: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&id];
            for k in &values {
                args.push(k);
            }
            let limit = limit as i64;
            args.push(&limit);
            let page = format!(
                "SELECT k,{column} FROM {predicate} ORDER BY k {order} LIMIT ${}",
                args.len()
            );
            // Bound the ordered candidate set before the window. The
            // database filters out excess payloads before network I/O.
            let cap;
            let sql = if let Some(bytes) = budget {
                cap = i64::try_from(bytes).unwrap_or(i64::MAX);
                args.push(&cap);
                format!(
                    "SELECT k, v FROM (
                    SELECT k, v, sum(octet_length(v)) OVER w AS used, row_number() OVER w AS i
                    FROM ({page}) AS page
                    WINDOW w AS (ORDER BY k {order} ROWS UNBOUNDED PRECEDING)
                ) AS sized WHERE i=1 OR used<=${} ORDER BY k {order}",
                    args.len()
                )
            } else {
                page
            };
            tx.query(&sql, &args)?
                .iter()
                .map(|row| {
                    Ok((
                        row.try_get(0).map_err(db_error)?,
                        row.try_get(1).map_err(db_error)?,
                    ))
                })
                .collect()
        })
    }
    fn fetch(
        &mut self,
        keys: &mut dyn Iterator<Item = batch::Key>,
        write: bool,
        fetch: bool,
    ) -> Result<()> {
        self.protected(|this| {
            let mut page = Vec::new();
            loop {
                page.extend((&mut *keys).take(batch::PAGE));
                if page.is_empty() {
                    break;
                }
                if let Some(locks) = &mut this.locks {
                    locks.acquire_page(&mut this.transaction, &page, write)?;
                }
                if fetch {
                    this.pending.limit(&mut this.transaction)?;
                    this.pending.prefetch(&mut this.transaction, &page)?;
                }
                page.clear();
            }
            Ok(())
        })
    }
}

impl ReadTx for PgTx<'_> {
    fn prefix_keys(
        &mut self,
        t: Table,
        prefixes: &[Vec<u8>],
        per_prefix: usize,
    ) -> Result<super::KeyPages> {
        // A writer can use point locks only when each prefix contains
        // the full lock key. Read-only snapshots need no predicate locks
        // and can batch short prefixes such as the expiry queue IDs.
        if prefixes.len() < 2
            || prefixes.iter().any(|p| {
                (self.locks.is_some() && p.len() < locks::prefix_len(t))
                    || p.iter().all(|&b| b == 0xff)
            })
        {
            return super::prefix_pages_slow(self, t, prefixes, per_prefix);
        }
        self.protected(|this|{
            check_limit(prefixes.len().saturating_mul(per_prefix))?;
            if let Some(locks)=&mut this.locks{
                let keys:Vec<_>=prefixes.iter().map(|p| (t,p.clone())).collect();
                locks.acquire_page(&mut this.transaction,&keys,false)?;
            }
            this.pending.flush(&mut this.transaction)?;
            let upper:Vec<_>=prefixes.iter().map(|p|{
                let mut end=Vec::new();
                super::prefix_successor(p,&mut end);
                end
            }).collect();
            // Each prefix gets an independent ordered index seek and
            // limit, including for missing, overlapping or repeated keys.
            let sql=format!("SELECT n, part.k FROM unnest($2::bytea[], $3::bytea[]) WITH ORDINALITY AS p(lo,hi,n)
                 CROSS JOIN LATERAL (SELECT k FROM {} WHERE t=$1 AND k>=p.lo AND k<p.hi ORDER BY k LIMIT $4) part
                 ORDER BY n, part.k",table(t));
            let rows=this.transaction.query(&sql,&[&i16::from(t.id()),&prefixes,&upper,&(per_prefix as i64)])?;
            let mut pages=vec![vec![];prefixes.len()];
            for row in rows{
                let n:i64=row.try_get(0).map_err(db_error)?;
                pages[n as usize-1].push(row.try_get(1).map_err(db_error)?);
            }
            Ok(pages)
        })
    }

    fn prefetch(&mut self, keys: &mut dyn Iterator<Item = batch::Key>) -> Result<()> {
        self.fetch(keys, false, true)
    }

    fn get(&mut self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.op(Access::Key(t, key, false), |tx, pending| {
            require_kind(t, TableKind::Map)?;
            pending.get(tx, t, key)
        })
    }
    fn scan(&mut self, t: Table, r: KeyRange<'_>, limit: usize, dir: Dir) -> Result<Rows> {
        self.range(t, r, limit, dir, TableKind::Map, None)
    }
    fn scan_capped(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Rows> {
        self.range(t, r, limit, dir, TableKind::Map, Some(bytes))
    }
    fn counter(&mut self, t: Table, key: &[u8]) -> Result<i64> {
        self.op(Access::Key(t, key, false), |tx, pending| {
            require_kind(t, TableKind::Counter)?;
            pending.counter(tx, t, key)
        })
    }
    fn scan_counters(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<CounterRows> {
        // Only cache complete owner prefixes in a writer. As with point
        // reads, acquire the lock before either the SQL or the cache hit.
        if self.locks.is_some()
            && matches!(t, Table::NsUsed | Table::NsReserved)
            && dir == Dir::Asc
            && (1..=1000).contains(&limit)
            && let (Bound::Included(owner), Bound::Excluded(end)) = (r.start, r.end)
            && owner.len() == 32
            && r == KeyRange::prefix(owner, &mut Vec::new())
            && let Some(rows) = self.op(Access::Range(t, r, false), |tx, pending| {
                pending.namespace_counters(tx, t, owner, end, limit)
            })?
        {
            return Ok(rows);
        }
        self.range(t, r, limit, dir, TableKind::Counter, None)
    }
}

impl WriteTx for PgTx<'_> {
    fn charge_request(
        &mut self,
        key: &[u8; 32],
        rate: crate::ratelimit::Rate,
    ) -> Result<std::time::Duration> {
        // The same atomic upsert as standalone traffic checks. The rate
        // table is separate from the staged KV writes and has its own
        // row locking, including for concurrent debits on other replicas.
        self.protected(|this| {
            limits::take(
                &mut this.transaction,
                key,
                rate,
                1.,
                crate::ratelimit::Budget::Traffic,
            )
        })
    }

    fn prefetch_for_update(&mut self, keys: &mut dyn Iterator<Item = batch::Key>) -> Result<()> {
        self.fetch(keys, true, true)
    }

    fn prepare_writes(&mut self, keys: &mut dyn Iterator<Item = batch::Key>) -> Result<()> {
        self.fetch(keys, true, false)
    }
    fn broadcast(&mut self, signal: super::Signal<'_>) -> Result<()> {
        self.op(Access::Relay, |tx, _| {
            let payload = match signal {
                super::Signal::Ordered(data) => data,
                super::Signal::Live { seal, .. } => {
                    let pid = tx.query_one("SELECT pg_backend_pid()", &[])?.get(0);
                    let fragments = seal(pid)?;
                    tx.query(
                        "SELECT pg_notify('fsync_live_v1', part)
                                FROM unnest($1::text[]) WITH ORDINALITY AS p(part, n)
                                ORDER BY n",
                        &[&fragments],
                    )?;
                    return Ok(());
                }
            };
            // Never issue NOTIFY on the WAL-flushing path. Committing writers
            // must remain able to group their WAL and standby flushes.
            tx.execute(
                "INSERT INTO fsync_relay(payload)
                 SELECT part FROM unnest($1::bytea[]) WITH ORDINALITY AS p(part,n) ORDER BY n",
                &[&payload],
            )?;
            Ok(())
        })
    }

    fn put(&mut self, t: Table, key: &[u8], value: &[u8]) -> Result<()> {
        self.op(Access::Key(t, key, true), |_, pending| {
            require_kind(t, TableKind::Map)?;
            pending.put(t, key, value);
            Ok(())
        })
    }
    fn delete(&mut self, t: Table, key: &[u8]) -> Result<()> {
        self.op(Access::Key(t, key, true), |_, pending| {
            pending.delete(t, key);
            Ok(())
        })
    }
    fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<()> {
        self.op(Access::Range(t, r, true), |tx, pending| {
            pending.flush(tx)?;
            pending.clear();
            let (predicate, values) = bounds(t, r);
            let id = i16::from(t.id());
            let mut args: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&id];
            for k in &values {
                args.push(k);
            }
            tx.execute(&format!("DELETE FROM {predicate}"), &args)?;
            Ok(())
        })
    }
    fn add(&mut self, t: Table, key: &[u8], delta: i64) -> Result<()> {
        self.op(Access::Key(t, key, true), |tx, pending| {
            require_kind(t, TableKind::Counter)?;
            pending.add(tx, t, key, delta)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private current-thread runtime does not run an implicit ROLLBACK
    /// until the next checkout. An abandoned transaction must close its
    /// connection even if nobody ever borrows from this pool again.
    #[test]
    #[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
    fn live_drop_before_commit_releases_guards_without_a_checkout() {
        let cfg = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            pool_size: 2,
            ..Default::default()
        };
        let db = PostgresStore::open(&cfg).unwrap();
        let mut observer = db.get().unwrap();
        let mut holder = db.get().unwrap();
        let mut tx = holder.store_transaction(false).unwrap();
        tx.prelock(&[(123, true)], true, Duration::from_secs(2))
            .unwrap();
        let mut available = || {
            observer
                .query_opt(
                    "SELECT 1 FROM fsync_guard WHERE slot=123 FOR UPDATE SKIP LOCKED",
                    &[],
                )
                .unwrap()
                .is_some()
        };
        assert!(!available());
        drop(tx);
        drop(holder);
        let start = std::time::Instant::now();
        while !available() {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "guard remained locked after returning to the pool"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Opening a CLI or adding an API server cannot wait on an unrelated
    /// transaction which holds RowExclusiveLock on the relay or a rate table.
    #[test]
    #[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
    fn live_open_while_events_and_matching_rate_updates_are_pending() {
        use std::{sync::mpsc, time::Instant};
        let cfg = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size: 2,
            ..Default::default()
        };
        let db = PostgresStore::open(&cfg).unwrap();
        let mut conn = db.get().unwrap();
        let mut writer = conn.transaction().unwrap();
        writer
            .batch_execute(
                "INSERT INTO fsync_relay(payload) VALUES ('before');
            INSERT INTO fsync_rate VALUES ('test-open', 1, 1, 1);
            INSERT INTO fsync_traffic VALUES ('test-open', 1, 1, 1);",
            )
            .unwrap();
        let (send, recv) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let start = Instant::now();
            let second = PostgresStore::open(&cfg).unwrap();
            send.send(start.elapsed()).unwrap();
            drop(second);
        });
        let opened = recv.recv_timeout(Duration::from_secs(2));
        writer.rollback().unwrap();
        thread.join().unwrap();
        println!(
            "concurrent open: {:?}",
            opened.expect("startup blocked writers")
        );
    }

    #[test]
    #[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
    fn live_migration_refuses_active_admission_sessions_and_old_pools() {
        let cfg = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size: 2,
            ..Default::default()
        };
        let db = PostgresStore::open(&cfg).unwrap();
        let mut old = db.get().unwrap();
        let mut current = db.get().unwrap();
        // Shadow the version table only on this connection.
        current
            .batch_execute(
                "CREATE TEMP TABLE fsync_guard(slot integer PRIMARY KEY);
            INSERT INTO fsync_guard VALUES (42);
            CREATE TEMP TABLE fsync_schema(singleton boolean, version integer);
            INSERT INTO fsync_schema VALUES(true, 1)",
            )
            .unwrap();
        old.batch_execute("SELECT pg_advisory_lock_shared(65109,2)")
            .unwrap();
        for test in 0..2 {
            let mut tx = current.transaction().unwrap();
            let err = check_schema(&mut tx).unwrap_err();
            assert!(err.to_string().contains("stop all older"));
            tx.rollback().unwrap();
            if test == 0 {
                old.batch_execute(
                    "SELECT pg_advisory_unlock_shared(65109,2);
                    SET application_name='fsync'",
                )
                .unwrap();
            }
        }
        for version in [2, 3, 4] {
            old.batch_execute(&format!("SET application_name='fsync-v{version}'"))
                .unwrap();
            current
                .batch_execute(&format!("UPDATE fsync_schema SET version={version}"))
                .unwrap();
            let mut tx = current.transaction().unwrap();
            assert!(
                check_schema(&mut tx)
                    .unwrap_err()
                    .to_string()
                    .contains("stop all older")
            );
            tx.rollback().unwrap();
        }
        old.batch_execute("SET application_name='fsync-v5'")
            .unwrap();
        let mut tx = current.transaction().unwrap();
        check_schema(&mut tx).unwrap();
        assert!(
            !tx.query_one("SELECT EXISTS (SELECT FROM fsync_guard)", &[])
                .unwrap()
                .get::<_, bool>(0)
        );
        let version: i32 = tx
            .query_one("SELECT version FROM fsync_schema", &[])
            .unwrap()
            .get(0);
        assert_eq!(version, VERSION);
        check_schema(&mut tx).unwrap();
        tx.execute("UPDATE fsync_schema SET version=$1", &[&(VERSION + 1)])
            .unwrap();
        assert!(check_schema(&mut tx).is_err());
        tx.rollback().unwrap();
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn live_cancelled_prelock_leaves_no_gate_and_restores_deadlines() {
        let cfg = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size: 3,
            ..Default::default()
        };
        let db = PostgresStore::open(&cfg).unwrap();
        let mut held = db.get().unwrap();
        let mut tx = held.transaction().unwrap();
        tx.query_one(
            "SELECT slot FROM fsync_guard WHERE slot=5823 FOR SHARE",
            &[],
        )
        .unwrap();
        {
            let mut reader = db.get().unwrap();
            let mut query = reader.transaction().unwrap();
            query
                .batch_execute("SET LOCAL statement_timeout='125ms'")
                .unwrap();
            query
                .prelock(
                    &[(5822, true), (5823, false), (5824, true)],
                    true,
                    Duration::from_secs(4),
                )
                .unwrap();
            let timeout: String = query
                .query_one("SHOW statement_timeout", &[])
                .unwrap()
                .get(0);
            assert_eq!(timeout, "125ms");
            // This waiter already holds a share lock, but is blocked on
            // another backend's lock. Timeout after obtaining its gate.
            let started = std::time::Instant::now();
            let error = query
                .prelock(
                    &[(5822, true), (5823, true), (5824, true)],
                    true,
                    Duration::from_secs(4),
                )
                .unwrap_err();
            assert!(matches!(error, StoreError::Conflict));
            assert!(started.elapsed() < Duration::from_secs(2));
        }
        // A transaction rollback by itself would keep a session gate.
        // A reused backend would also pass a recursive lock test. Check
        // with the original, distinct backend instead.
        tx.batch_execute("SET LOCAL statement_timeout='2s'")
            .unwrap();
        for slot in 5822_i64..=5824 {
            tx.query_one("SELECT pg_advisory_xact_lock(-$1::bigint)", &[&slot])
                .unwrap();
        }
        tx.rollback().unwrap();
        let mut fresh = db.get().unwrap();
        let mut lock = fresh.transaction().unwrap();
        // Cover a large mixed list and verify the session gates were released.
        let keys = (5822_i64..=6078)
            .map(|k| (k, k % 2 != 0))
            .collect::<Vec<_>>();
        lock.batch_execute("SET LOCAL statement_timeout='8s'")
            .unwrap();
        lock.prelock(&keys, true, Duration::from_secs(2)).unwrap();
        let timeout: String = lock
            .query_one("SHOW statement_timeout", &[])
            .unwrap()
            .get(0);
        assert_eq!(timeout, "8s");
        // A different connection can share the even rows and cannot
        // update any of them until the transaction commits.
        let visible = held
            .query(
                "SELECT slot FROM fsync_guard WHERE slot BETWEEN 5822 AND 6078
             ORDER BY slot FOR SHARE SKIP LOCKED",
                &[],
            )
            .unwrap();
        let shared = visible
            .iter()
            .map(|row| row.get::<_, i32>(0))
            .collect::<Vec<_>>();
        assert_eq!(shared, (5822..=6078).step_by(2).collect::<Vec<_>>());
        assert!(
            held.query(
                "SELECT slot FROM fsync_guard WHERE slot BETWEEN 5822 AND 6078
             FOR UPDATE SKIP LOCKED",
                &[]
            )
            .unwrap()
            .is_empty()
        );
        let n: i64 = lock
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='advisory'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(n, 0);
        lock.commit().unwrap();
    }

    /// A retry holds the row until commit. Its successor must already be
    /// waiting in PostgreSQL so fresh try-locks cannot keep passing it.
    #[test]
    #[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
    fn live_retry_hands_off_before_commit() {
        use crate::store::run_write;
        use std::{sync::mpsc, time::Instant};

        const KEY: &[u8] = b"retry handoff";
        const WAIT: Duration = Duration::from_secs(2);
        let db = Arc::new(
            PostgresStore::open(&DatabaseConfig {
                url_file: std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").map(Into::into),
                ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
                pool_size: 6,
                ..Default::default()
            })
            .unwrap(),
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut observer = db.get().unwrap();
        let mut wait_for_queue = |conflicts| {
            const BLOCKED: &str = "SELECT count(*) FROM pg_stat_activity
                WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0";
            let start = Instant::now();
            loop {
                let waiting: i64 = observer.query_one(BLOCKED, &[]).unwrap().get(0);
                let activity = db.activity();
                if activity.conflicts == conflicts && waiting == 1 {
                    return;
                }
                assert!(
                    start.elapsed() < WAIT,
                    "blocked backends: {waiting}, {activity:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let pause_writer = || {
            let (held, ready) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            let job = rt.spawn(run_write::<_, StoreError, _>(db.clone(), move |tx| {
                tx.put(Table::Host, KEY, b"held")?;
                held.send(()).unwrap();
                resume.recv_timeout(WAIT * 2).unwrap();
                Ok(())
            }));
            (ready, release, job)
        };

        let (ready, release, first) = pause_writer();
        ready.recv_timeout(WAIT).unwrap();
        let (ready, resume, retry) = pause_writer();
        wait_for_queue(1);
        release.send(()).unwrap();
        rt.block_on(first).unwrap().unwrap();
        ready.recv_timeout(WAIT).unwrap();

        let before = db.activity().checkouts;
        let followers: Vec<_> = (0..4)
            .map(|_| {
                rt.spawn(run_write::<_, StoreError, _>(db.clone(), |tx| {
                    tx.delete(Table::Host, KEY)
                }))
            })
            .collect();
        wait_for_queue(5);
        // Just one successor needs a connection. Other keys can still commit.
        assert_eq!(db.activity().checkouts - before, followers.len() as u64 + 1);
        db.write(&mut |tx| tx.delete(Table::Host, b"independent"))
            .unwrap();
        resume.send(()).unwrap();
        rt.block_on(retry).unwrap().unwrap();
        for job in followers {
            rt.block_on(job).unwrap().unwrap();
        }
    }

    #[test]
    #[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
    fn live_prelock_budget_covers_setup_and_successive_blockers() {
        use futures_util::FutureExt;
        use std::time::Instant;
        let db = PostgresStore::open(&DatabaseConfig {
            url_file: std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").map(Into::into),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size: 3,
            ..Default::default()
        })
        .unwrap();
        // Stall the wire before the first response on a fresh connection.
        // A timeout in setup is still before the callback or COMMIT.
        let expired = db.guarded_write(|| {
            let mut conn = db.get()?;
            let mut tx = conn.transaction()?;
            assert!(
                tx.parts()
                    .1
                    .simple_query("SELECT pg_sleep(0.4)")
                    .now_or_never()
                    .is_none()
            );
            tx.prelock(&[(6601, true)], true, Duration::from_millis(60))
        });
        assert!(matches!(expired, Err(StoreError::Conflict)));
        assert!(!db.standby.suspect());

        let mut first = db.get().unwrap();
        let mut second = db.get().unwrap();
        let mut waiting = db.get().unwrap();
        let pid: i32 = waiting
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let mut a = first.transaction().unwrap();
        let mut b = second.transaction().unwrap();
        a.query_one(
            "SELECT slot FROM fsync_guard WHERE slot=6601 FOR UPDATE",
            &[],
        )
        .unwrap();
        b.query_one(
            "SELECT slot FROM fsync_guard WHERE slot=6602 FOR UPDATE",
            &[],
        )
        .unwrap();
        let blocked = |tx: &mut Transaction<'_>| {
            let until = Instant::now() + Duration::from_secs(2);
            while !tx
                .query_one(
                    "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
                    &[&pid],
                )
                .unwrap()
                .get::<_, bool>(0)
            {
                assert!(Instant::now() < until, "waiter did not reach blocker");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let budget = Duration::from_millis(1200);
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            let mut tx = waiting.transaction().unwrap();
            tx.prelock(&[(6601, true), (6602, true)], true, budget)
        });
        blocked(&mut a);
        std::thread::sleep(Duration::from_millis(550));
        a.rollback().unwrap();
        blocked(&mut b);
        assert!(matches!(worker.join().unwrap(), Err(StoreError::Conflict)));
        // Keep B locked. A backend with a fresh deadline per acquisition
        // could keep A locked for another half second after the client left.
        let until = started + budget + Duration::from_millis(300);
        while first
            .query_opt(
                "SELECT slot FROM fsync_guard WHERE slot=6601 FOR UPDATE SKIP LOCKED",
                &[],
            )
            .unwrap()
            .is_none()
        {
            assert!(Instant::now() < until, "backend still holds the first row");
            std::thread::sleep(Duration::from_millis(5));
        }
        b.rollback().unwrap();
    }

    #[test]
    #[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
    fn live_pool_loss_interrupts_queries_and_invalidates_idle_connections() {
        let cfg = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size: 3,
            ..Default::default()
        };
        let db = PostgresStore::open(&cfg).unwrap();
        let idle = db.get().unwrap();
        let mut working = db.get().unwrap();
        let mut observer = db.get().unwrap();
        let pid: i32 = working
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        drop(idle);
        let job = std::thread::spawn(move || working.batch_execute("SELECT pg_sleep(30)"));
        let start = std::time::Instant::now();
        loop {
            let running: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT FROM pg_stat_activity
                    WHERE pid=$1 AND state='active' AND query LIKE 'SELECT pg_sleep%')",
                    &[&pid],
                )
                .unwrap()
                .get(0);
            if running {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(10));
        }
        let lost = std::time::Instant::now();
        db.disconnect();
        // A stale checkout must not be reused, even for a read. Never mark
        // an interrupted operation as a retryable serialization failure.
        assert!(matches!(
            observer.query_one("SELECT 1", &[]),
            Err(StoreError::Interrupted)
        ));
        assert!(matches!(job.join().unwrap(), Err(StoreError::Interrupted)));
        assert!(!StoreError::Interrupted.is_retryable());
        db.verify_primary().unwrap();
        assert!(lost.elapsed() < Duration::from_secs(3));
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn live_pool_rejects_a_primary_without_its_coordinator() {
        use r2d2::ManageConnection;

        let cfg = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            ..Default::default()
        };
        let db = PostgresStore::open(&cfg).unwrap();
        let coordinator = PostgresStore::open(&cfg).unwrap();
        let mut session = coordinator.get().unwrap();
        let token = 0x2456_7ace_abcd_0001_i64;
        session
            .query_one("SELECT pg_advisory_lock($1::bigint)", &[&token])
            .unwrap();
        let lease = db.bind_session(token);
        db.verify_primary().unwrap();
        let pool = Manager {
            io: pool::IO,
            target: db.target(),
            partitions: 1,
            epoch: db.epoch.clone(),
        };
        let mut old = pool.connect().unwrap();
        assert!(
            session
                .query_one("SELECT pg_advisory_unlock($1::bigint)", &[&token])
                .unwrap()
                .get::<_, bool>(0)
        );

        // A successful *shared* probe means coordination is absent. It
        // cannot make another shared probe believe the token is present.
        let mut guard = session.transaction().unwrap();
        guard
            .query_one("SELECT pg_advisory_xact_lock_shared($1::bigint)", &[&token])
            .unwrap();
        // The store's own pool refills in the background. If it notices first, it
        // interrupts this attempt.
        assert!(matches!(
            pool.connect(),
            Err(StoreError::PoolBusy | StoreError::Interrupted)
        ));
        assert!(lease.has_changed().unwrap());
        assert!(matches!(db.get(), Err(StoreError::PoolBusy)));
        assert!(old.batch_execute("SELECT 1").is_err());
        guard.rollback().unwrap();

        // A different identity must restore the pool without restarting it.
        let next = token + 1;
        session
            .query_one("SELECT pg_advisory_lock($1::bigint)", &[&next])
            .unwrap();
        let _lease = db.bind_session(next);
        db.verify_primary().unwrap();
        assert!(
            session
                .query_one("SELECT pg_advisory_unlock($1::bigint)", &[&next])
                .unwrap()
                .get::<_, bool>(0)
        );
    }

    #[test]
    fn tcp_defaults_allow_fast_failover_and_respect_overrides() {
        let config = |opts: &str| {
            DatabaseConfig {
                url: Some(format!("postgresql://localhost/sync{opts}")),
                ..Default::default()
            }
            .connection()
            .unwrap()
            .0
        };
        let c = config("");
        assert_eq!(c.get_tcp_user_timeout(), Some(&Duration::from_secs(15)));
        assert_eq!(c.get_keepalives_idle(), Duration::from_secs(10));
        assert_eq!(c.get_keepalives_interval(), Some(Duration::from_secs(3)));
        assert_eq!(c.get_keepalives_retries(), Some(3));
        let c = config(
            "?tcp_user_timeout=4000&keepalives_idle=20&keepalives_interval=9&keepalives_retries=6",
        );
        assert_eq!(c.get_tcp_user_timeout(), Some(&Duration::from_secs(4)));
        assert_eq!(c.get_keepalives_idle(), Duration::from_secs(20));
        assert_eq!(c.get_keepalives_interval(), Some(Duration::from_secs(9)));
        assert_eq!(c.get_keepalives_retries(), Some(6));
        assert!(!config("?keepalives=0").get_keepalives());
    }

    #[test]
    fn sessions_detect_a_vanished_node_unless_the_operator_decides_otherwise() {
        let options = |url: &str| {
            let config = DatabaseConfig {
                url: Some(url.into()),
                ..Default::default()
            };
            let (parsed, _) = config.connection().unwrap();
            parsed.get_options().unwrap().to_owned()
        };
        let standard = options("postgresql://app@db.example/sync");
        for setting in [
            "tcp_keepalives_idle=10",
            "tcp_keepalives_interval=3",
            "tcp_keepalives_count=3",
            "tcp_user_timeout=15000",
        ] {
            assert!(standard.contains(&format!("-c {setting}")), "{standard}");
        }
        // PostgreSQL applies options in order, so the last one wins.
        let custom =
            options("postgresql://app@db.example/sync?options=-c%20tcp_keepalives_idle%3D60");
        assert!(custom.ends_with(" -c tcp_keepalives_idle=60"), "{custom}");
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE reached over TCP"]
    fn live_session_limits_and_retryable_errors() {
        let url = std::fs::read_to_string(
            std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").expect("test database"),
        )
        .unwrap();
        let config = DatabaseConfig {
            url: Some(url.trim().into()),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            ..Default::default()
        };
        let db = PostgresStore::open(&config).unwrap();
        for (name, value) in [
            ("tcp_keepalives_idle", "10"),
            ("tcp_keepalives_interval", "3"),
            ("tcp_keepalives_count", "3"),
            ("tcp_user_timeout", "15000"),
        ] {
            let mut conn = db.get().unwrap();
            let row = conn
                .query_one("SELECT current_setting($1)", &[&name])
                .unwrap();
            assert_eq!(row.get::<_, &str>(0), value, "{name}");
        }
        for (setting, failing) in [
            ("SET statement_timeout = 20", "SELECT pg_sleep(5)"),
            (
                "SET default_transaction_read_only = on",
                "CREATE TABLE refused()",
            ),
        ] {
            let mut conn = db.get().unwrap();
            // Separately, since the second setting starts with the next transaction.
            conn.batch_execute(setting).unwrap();
            let error = conn.batch_execute(failing).unwrap_err();
            assert!(matches!(error, StoreError::Interrupted), "{error}");
            conn.batch_execute("RESET ALL").unwrap();
        }
    }
}
