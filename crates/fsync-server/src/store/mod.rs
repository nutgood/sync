//! The transactional metadata store (spec 3.1, server.md S-3).
//!
//! Spec 3.1 asks for serializable multi-key transactions, ordered range scans and atomic
//! counters. [`MetaStore`] is exactly that: an ordered key-value store partitioned into
//! named [`Table`]s, some of which are counter tables. All protocol logic is written once
//! against it; [`sqlite::SqliteStore`] is the single-node implementation (S-5).

mod activity;
mod admission;
pub use admission::Work;
pub(crate) use admission::{admit, inherit, maintenance};
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // No distributed lock retries.
mod retry;
pub use crate::cluster::ClusterStore;
pub use activity::DatabaseActivity;
pub(crate) mod deadlines;
pub mod foundation;
pub mod keys;
#[cfg(not(target_arch = "wasm32"))]
pub mod postgres;
pub mod sqlite;
pub mod tables;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod volume;
#[cfg(not(target_arch = "wasm32"))]
pub use volume::{check_mount, migrate_postgres, verify_volume};

use std::ops::Bound;
use std::sync::Arc;
use std::time::Duration;

pub use foundation::FoundationConfig;
#[cfg(feature = "foundationdb")]
pub use foundation::FoundationStore;
pub use keys::{K, KeyReader};
#[cfg(not(target_arch = "wasm32"))]
pub use postgres::{DatabaseConfig, PostgresStore};
pub(crate) use retry::WriteBudget;
pub use retry::WriteRetry;
pub use sqlite::{SqliteOptions, SqliteStore};

/// Kind of a table (server.md S-3.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TableKind {
    /// Byte keys to byte values.
    Map,
    /// Byte keys to `i64` counters with atomic ADD; a counter at 0 has no row.
    Counter,
}

macro_rules! define_tables {
    ($( $variant:ident = $id:literal, $name:literal, $kind:ident; )*) => {
        /// Every table of server.md S-4.4.
        #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Table { $( $variant, )* }

        impl Table {
            /// All tables, in `id()` order.
            pub const ALL: &'static [Table] = &[ $( Table::$variant, )* ];

            /// SQL table name (S-4.4).
            pub const fn name(self) -> &'static str {
                match self { $( Table::$variant => $name, )* }
            }

            /// Fixed kind of the table (S-4.4).
            pub const fn kind(self) -> TableKind {
                match self { $( Table::$variant => TableKind::$kind, )* }
            }

            /// Stable id (S-3.1: S-4.4 numbering, starting at 1; FDB key prefixes).
            pub const fn id(self) -> u8 {
                match self { $( Table::$variant => $id, )* }
            }

            /// The table with the given id.
            pub fn from_id(id: u8) -> Option<Table> {
                match id { $( $id => Some(Table::$variant), )* _ => None }
            }
        }
    };
}

define_tables! {
    // Accounts and sessions
    Account = 1, "account", Map;
    Identity = 2, "identity", Map;
    IdentityReset = 3, "identity_reset", Map;
    Chain = 4, "chain", Map;
    ChainState = 5, "chain_state", Map;
    DeviceSignin = 6, "device_signin", Map;
    EmailIndex = 7, "email_index", Map;
    Enrollment = 8, "enrollment", Map;
    EnrollmentByAccount = 9, "enrollment_by_account", Map;
    PendingSession = 10, "pending_session", Map;
    Session = 11, "session", Map;
    SessionByDevice = 12, "session_by_device", Map;
    // Spaces, keyrings, logs
    Space = 13, "space", Map;
    SpaceHead = 14, "space_head", Map;
    Keyring = 15, "keyring", Map;
    KeyringState = 16, "keyring_state", Map;
    Log = 17, "log", Map;
    Devseq = 18, "devseq", Map;
    Devbatch = 19, "devbatch", Map;
    Member = 20, "member", Map;
    AccountSpace = 21, "account_space", Map;
    SpaceChild = 22, "space_child", Map;
    SpaceByOwner = 23, "space_by_owner", Map;
    LinkToken = 24, "link_token", Map;
    Lease = 25, "lease", Map;
    Position = 26, "position", Map;
    Checkpoint = 27, "checkpoint", Map;
    Objection = 28, "objection", Map;
    Version = 29, "version", Map;
    VersionId = 30, "version_id", Map;
    RetentionCursor = 31, "retention_cursor", Map;
    OverquotaDay = 32, "overquota_day", Counter;
    Invite = 33, "invite", Map;
    InviteBySpace = 34, "invite_by_space", Map;
    InviteByEmail = 35, "invite_by_email", Map;
    // Storage and accounting
    Blob = 36, "blob", Map;
    OwnerChunk = 37, "owner_chunk", Map;
    ChunkOwner = 38, "chunk_owner", Map;
    ChunkRef = 39, "chunk_ref", Counter;
    OwnerChunkStaged = 40, "owner_chunk_staged", Map;
    OwnerChunkDel = 41, "owner_chunk_del", Map;
    SpaceChunk = 42, "space_chunk", Map;
    ChunkSpace = 43, "chunk_space", Map;
    Mstate = 44, "mstate", Map;
    MstatePending = 45, "mstate_pending", Map;
    Mroot = 46, "mroot", Counter;
    Medge = 47, "medge", Map;
    MedgeSet = 48, "medge_set", Counter;
    SpaceManifest = 49, "space_manifest", Counter;
    ManifestSpace = 50, "manifest_space", Map;
    ManifestDrop = 51, "manifest_drop", Map;
    BlobDelete = 52, "blob_delete", Map;
    Reservation = 53, "reservation", Map;
    ReservationExpiry = 54, "reservation_expiry", Map;
    NsUsed = 55, "ns_used", Counter;
    NsReserved = 56, "ns_reserved", Counter;
    AcctReserved = 57, "acct_reserved", Counter;
    WriterUsed = 58, "writer_used", Counter;
    WriterReserved = 59, "writer_reserved", Counter;
    // Namespaces and misc
    NsManifest = 60, "ns_manifest", Map;
    NsSpaces = 61, "ns_spaces", Counter;
    Idem = 62, "idem", Map;
    IdemExpiry = 63, "idem_expiry", Map;
    // Listed with their neighbours in S-4.4 for readability.
    MedgeRev = 64, "medge_rev", Counter;
    LogHead = 65, "log_head", Map;
    // Instance-local state owned by the embedding application.
    Host = 66, "host", Map;
    // Time-ordered, durable object upload intents and deferred deletes.
    ObjectReap = 67, "object_reap", Map;
    // Disposable coordination state. Must be safe to lose on failover.
    Transient = 68, "transient", Map;
    // Time-ordered index for scheduled maintenance and its backfill cursors.
    Due = 69, "due", Map;
    // Purge reverse indexes, removed with their corresponding source rows.
    ReservationBySpace = 70, "reservation_by_space", Map;
    LinkTokenBySpace = 71, "link_token_by_space", Map;
    // Optional shared object graph, delivery and reverse indexes.
    Reference = 72, "reference", Map;
}

/// Maximum rows per scan (server.md S-3.1: `limit` in 1..=10_000).
pub const MAX_SCAN_LIMIT: usize = 10_000;

/// Values up to this size MUST be accepted (server.md S-3.1).
pub const MAX_VALUE_BYTES: usize = 40 * 1024 * 1024;

/// A range of keys (byte-lexicographic order).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct KeyRange<'a> {
    pub start: Bound<&'a [u8]>,
    pub end: Bound<&'a [u8]>,
}

/// The smallest byte string greater than every string with prefix `p`, written into
/// `out` (server.md S-4.1: strip trailing `0xFF`, increment the last byte). Empty `out`
/// means "unbounded".
pub fn prefix_successor(p: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(p);
    while out.last() == Some(&0xFF) {
        out.pop();
    }
    if let Some(last) = out.last_mut() {
        *last += 1;
    }
}

impl<'a> KeyRange<'a> {
    pub fn new(start: Bound<&'a [u8]>, end: Bound<&'a [u8]>) -> Self {
        KeyRange { start, end }
    }

    /// `[p, successor(p))`: every key starting with `p` (server.md S-4.1).
    pub fn prefix(p: &'a [u8], buf: &'a mut Vec<u8>) -> Self {
        prefix_successor(p, buf);
        let end = if buf.is_empty() {
            Bound::Unbounded
        } else {
            Bound::Excluded(&buf[..])
        };
        KeyRange {
            start: Bound::Included(p),
            end,
        }
    }

    /// Every key.
    pub fn all() -> Self {
        KeyRange {
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        }
    }

    /// `[start, end)`.
    pub fn between(start: &'a [u8], end: &'a [u8]) -> Self {
        KeyRange {
            start: Bound::Included(start),
            end: Bound::Excluded(end),
        }
    }

    /// `[start, ∞)`.
    pub fn from(start: &'a [u8]) -> Self {
        KeyRange {
            start: Bound::Included(start),
            end: Bound::Unbounded,
        }
    }

    /// `(after, ∞)`: pagination continuation.
    pub fn after(after: &'a [u8]) -> Self {
        KeyRange {
            start: Bound::Excluded(after),
            end: Bound::Unbounded,
        }
    }

    /// Same range with a new start bound (continuation inside a prefix).
    pub fn with_start(self, start: Bound<&'a [u8]>) -> Self {
        KeyRange { start, ..self }
    }

    /// Same range with a new end bound.
    pub fn with_end(self, end: Bound<&'a [u8]>) -> Self {
        KeyRange { end, ..self }
    }

    /// Whether `k` lies in the range.
    pub fn contains(&self, k: &[u8]) -> bool {
        let lo = match self.start {
            Bound::Included(s) => k >= s,
            Bound::Excluded(s) => k > s,
            Bound::Unbounded => true,
        };
        let hi = match self.end {
            Bound::Included(e) => k <= e,
            Bound::Excluded(e) => k < e,
            Bound::Unbounded => true,
        };
        lo && hi
    }
}

/// Rows of a Map scan: `(key, value)` in scan order.
pub type Rows = Vec<(Vec<u8>, Vec<u8>)>;
/// Rows of a Counter scan: `(key, n)` in scan order.
pub type CounterRows = Vec<(Vec<u8>, i64)>;

/// Scan direction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Dir {
    Asc,
    Desc,
}

/// Store errors (server.md S-3.1).
#[derive(Clone, Debug, thiserror::Error)]
pub enum StoreError {
    /// Retryable: serialization failure, `SQLITE_BUSY`/`SQLITE_LOCKED`.
    #[error("transaction conflict")]
    Conflict,
    /// No database connection was available before the checkout deadline.
    /// Surface as temporary unavailability without multiplying the wait.
    #[error("database pool is busy")]
    PoolBusy,
    /// The logical write exceeds the backend's atomic transaction limit.
    #[error("transaction too large")]
    TooLarge,
    /// A lost connection can leave the commit outcome unknown. Report
    /// temporary unavailability, but never replay the transaction here.
    #[error("database operation interrupted")]
    Interrupted,
    /// An operation lost its claim. Retrying the same transaction cannot
    /// regain ownership. The client may retry the entire request.
    #[error("request was superseded")]
    Superseded,
    /// The closure asked to roll back (S-3.3).
    #[error("aborted by caller")]
    Aborted,
    /// An operation not allowed on the table's kind (a bug, mapped to 500).
    #[error("wrong table kind")]
    WrongKind,
    /// Not retryable.
    #[error("backend: {0}")]
    Backend(String),
    #[error("corrupt value in {table}: {msg}")]
    Corrupt { table: &'static str, msg: String },
}

impl StoreError {
    /// Whether retrying the whole transaction may succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(self, StoreError::Conflict)
    }

    /// A decision about this one request. The storage itself worked, so operators
    /// should not see a storage failure.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // Only used by server metrics.
    pub(crate) fn is_rejection(&self) -> bool {
        matches!(
            self,
            StoreError::Aborted | StoreError::TooLarge | StoreError::Superseded
        )
    }

    pub fn corrupt(table: Table, msg: impl Into<String>) -> Self {
        StoreError::Corrupt {
            table: table.name(),
            msg: msg.into(),
        }
    }
}

/// One page of ordered map or counter keys per supplied prefix. The combined
/// result is bounded by MAX_SCAN_LIMIT even if prefixes overlap.
pub type KeyPages = Vec<Vec<Vec<u8>>>;

fn prefix_pages_slow(
    tx: &mut (impl ReadTx + ?Sized),
    table: Table,
    prefixes: &[Vec<u8>],
    per_prefix: usize,
) -> Result<KeyPages, StoreError> {
    check_limit(prefixes.len().max(1).saturating_mul(per_prefix))?;
    prefixes
        .iter()
        .map(|prefix| {
            let mut buf = Vec::new();
            let range = KeyRange::prefix(prefix, &mut buf);
            match table.kind() {
                TableKind::Map => tx
                    .scan(table, range, per_prefix, Dir::Asc)
                    .map(|rows| rows.into_iter().map(|(k, _)| k).collect()),
                TableKind::Counter => tx
                    .scan_counters(table, range, per_prefix, Dir::Asc)
                    .map(|rows| rows.into_iter().map(|(k, _)| k).collect()),
            }
        })
        .collect()
}

/// Read operations of one transaction.
pub trait ReadTx {
    /// Optional hint for a set of upcoming point reads. Implementations
    /// must still honor writes, deletes and range scans in this transaction.
    /// Backends without network round trips need not consume the iterator.
    fn prefetch(
        &mut self,
        _keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    /// The value at `key` of a Map table.
    fn get(&mut self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
    /// Ordered scan (byte-lexicographic on keys) of a Map table, at most `limit`
    /// (1..=10_000) rows.
    fn scan(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Rows, StoreError>;
    /// First ascending map or counter keys for each prefix, including empty
    /// pages. The total of all requested page sizes must not exceed
    /// MAX_SCAN_LIMIT. Writers retain locks for the complete predicates.
    fn prefix_keys(
        &mut self,
        t: Table,
        prefixes: &[Vec<u8>],
        per_prefix: usize,
    ) -> Result<KeyPages, StoreError> {
        prefix_pages_slow(self, t, prefixes, per_prefix)
    }
    /// An ordered map page bounded by both rows and encoded value bytes.
    /// Always include the first row, even when it exceeds the budget. A
    /// short page can mean the byte limit was reached. Resume after its
    /// last key until the scan returns an empty page.
    fn scan_capped(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Rows, StoreError> {
        let mut total = 0usize;
        let mut page = self.scan(t, r, limit, dir)?;
        if let Some(i) = page.iter().position(|(_, v)| {
            total = total.saturating_add(v.len());
            total > bytes
        }) {
            page.truncate(i.max(1));
        }
        Ok(page)
    }
    /// Counter tables: 0 when absent.
    fn counter(&mut self, t: Table, key: &[u8]) -> Result<i64, StoreError>;
    /// Ordered scan of a Counter table, at most `limit` (1..=10_000) rows.
    fn scan_counters(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<CounterRows, StoreError>;
}

/// Transaction-ordered effects for the active cluster relay. Ephemeral messages
/// may only travel via the notification channel, never in a database row.
pub enum Signal<'a> {
    Ordered(&'a [Vec<u8>]),
    Live {
        message: &'a [u8],
        // LISTEN/NOTIFY uses an extra session-bound envelope. A direct
        // authenticated connection can send the original frame instead.
        seal: &'a dyn Fn(i32) -> Result<Vec<String>, StoreError>,
    },
}

/// Write operations of one transaction.
pub trait WriteTx: ReadTx {
    /// Clamp the page of an already resumable worker to a safe number of
    /// multi-index changes. User requests remain one atomic transaction.
    fn maintenance_page(&self, requested: usize) -> usize {
        requested
    }

    /// Hint that these point reads will be followed by writes. The same
    /// data must be returned if the backend chooses to ignore the hint.
    fn prefetch_for_update(
        &mut self,
        _keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    /// Hint for upcoming blind writes. Unlike prefetch_for_update the
    /// caller will not need the previous values. Every write must remain
    /// safe if the implementation ignores this hint.
    fn prepare_writes(
        &mut self,
        _keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Charge one unit of the same short-lived HTTP allowance used by
    /// the cluster. Only supported when transactional_traffic is true.
    fn charge_request(
        &mut self,
        _key: &[u8; 32],
        _rate: crate::ratelimit::Rate,
    ) -> Result<std::time::Duration, StoreError> {
        Err(StoreError::Backend(
            "no transactional traffic budget".into(),
        ))
    }

    /// Queue one ordered, transaction-scoped notification on a shared deployment.
    /// Only called by the clustered runtime. A rollback also discards the event.
    fn broadcast(&mut self, _signal: Signal<'_>) -> Result<(), StoreError> {
        Err(StoreError::Backend("no shared event channel".into()))
    }

    /// Insert or replace (Map tables).
    fn put(&mut self, t: Table, key: &[u8], value: &[u8]) -> Result<(), StoreError>;
    /// No-op if absent (both kinds).
    fn delete(&mut self, t: Table, key: &[u8]) -> Result<(), StoreError>;
    /// Deletes every key in `r` (both kinds).
    fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<(), StoreError>;
    /// Atomic ADD (spec 10.4 "atomic ADD"). Creates the row at 0 first. A row whose value
    /// becomes 0 is deleted in the same transaction. Overflow of `i64` is `Backend`.
    fn add(&mut self, t: Table, key: &[u8], delta: i64) -> Result<(), StoreError>;
}

/// Closure type of a read transaction.
pub type ReadFn<'a> = dyn FnMut(&mut dyn ReadTx) -> Result<(), StoreError> + 'a;
/// Closure type of a write transaction.
pub type WriteFn<'a> = dyn FnMut(&mut dyn WriteTx) -> Result<(), StoreError> + 'a;

/// Live operator measurements. Avoid identifying information such as database
/// names, server addresses, paths and connection strings.
#[derive(Debug, serde::Serialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum StoreStats {
    FoundationDb {
        api_version: i32,
        read_version: i64,
    },
    Sqlite {
        version: &'static str,
        /// Logical main database size, including pages currently in the WAL.
        bytes: u64,
    },
    Postgres {
        version: String,
        /// Total size of the connected database, if the role can inspect it.
        bytes: Option<u64>,
        /// The sampled connection's transaction mode, without a test write.
        writable: bool,
        /// Negotiated TLS version, "off" or unknown when statistics are restricted.
        tls: Option<String>,
        pool_open: u32,
        pool_idle: u32,
    },
}

/// A transactional ordered key-value store (spec 3.1, server.md S-3.1).
pub trait MetaStore: Send + Sync + 'static {
    /// Optional async admission queues. Backends with their own connection
    /// or request queues keep using them.
    fn slots(&self, _work: Work) -> Option<Arc<tokio::sync::Semaphore>> {
        None
    }

    /// A local SQLite store can group queued writes behind one durable commit.
    fn sqlite(&self) -> Option<&SqliteStore> {
        None
    }

    /// Shared deployments must use the same transactional authority for
    /// admission, effects, operator samples and request limits.
    fn cluster_store(&self) -> Option<&dyn ClusterStore> {
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.postgres().map(|db| db as &dyn ClusterStore)
    }

    /// PostgreSQL-specific administrative access.
    #[cfg(not(target_arch = "wasm32"))]
    fn postgres(&self) -> Option<&PostgresStore> {
        None
    }

    /// Best-effort diagnostics for authenticated operators on a blocking thread.
    fn stats(&self) -> Result<Option<StoreStats>, StoreError> {
        Ok(None)
    }

    /// One serializable read-only transaction (a consistent snapshot). A
    /// backend may retry a serialization conflict with a fresh snapshot.
    /// Only use the result after commit. Keep all callbacks free of side
    /// effects, including on a successful attempt.
    fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError>;
    /// Read a monitoring report. Backends may renew the snapshot between
    /// reads. Never use this for authorization, mutations or protocol data.
    fn read_report(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
        self.read(f)
    }
    /// One serializable read-write transaction. Commits iff `f` returns Ok and every
    /// operation in the transaction succeeded. If any operation returned `Conflict`, the
    /// transaction does not commit and `write` returns `Conflict` whatever `f` returned
    /// (so callers that turned it into a domain error are still retried). MAY call `f`
    /// more than once (after rolling back) when the backend reports Conflict; returns
    /// Conflict to the caller only when its own retry budget is exhausted.
    fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError>;
    /// A retried callback may queue on a specific conflicting lock.
    fn write_attempt(
        &self,
        _retry: &mut WriteRetry,
        f: &mut WriteFn<'_>,
    ) -> Result<(), StoreError> {
        self.write(f)
    }
}

/// Checks the table kind for an operation (server.md S-3.2).
pub(crate) fn require_kind(t: Table, kind: TableKind) -> Result<(), StoreError> {
    if t.kind() == kind {
        Ok(())
    } else {
        Err(StoreError::WrongKind)
    }
}

/// Validates a scan limit (server.md S-3.1).
pub(crate) fn check_limit(limit: usize) -> Result<(), StoreError> {
    if (1..=MAX_SCAN_LIMIT).contains(&limit) {
        Ok(())
    } else {
        Err(StoreError::Backend(format!(
            "scan limit {limit} outside 1..={MAX_SCAN_LIMIT}"
        )))
    }
}

// ---------------------------------------------------------------------------------------
// Async helpers (server.md S-3.3)
// ---------------------------------------------------------------------------------------

/// Retries of `run_write` after the first attempt (S-3.3).
pub const WRITE_RETRIES: u32 = 8;
/// Base of the jittered backoff `5 * 2^k` ms (S-3.3).
pub const WRITE_BACKOFF_BASE_MS: u64 = 5;

/// Backoff before retry `k` (0-based): uniformly random in `[b/2, 3b/2)` with
/// `b = 5 * 2^k` ms.
pub fn write_backoff(k: u32) -> Duration {
    let base = WRITE_BACKOFF_BASE_MS << k.min(20);
    let jitter = crate::ids::random_u64().unwrap_or(0) % base.max(1);
    Duration::from_millis(base / 2 + jitter)
}

fn join_error(e: tokio::task::JoinError) -> StoreError {
    match e.try_into_panic() {
        Ok(payload) => std::panic::resume_unwind(payload),
        Err(e) => StoreError::Backend(format!("store task cancelled: {e}")),
    }
}

/// Runs `f` on a blocking thread (server.md S-3.3). PostgreSQL may retry a
/// conflicting snapshot. A domain error ends the transaction and is returned as is.
pub async fn run_read<T, E, F>(store: Arc<dyn MetaStore>, f: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<StoreError> + Send + 'static,
    F: FnMut(&mut dyn ReadTx) -> Result<T, E> + Send + 'static,
{
    read_on_worker(store, false, f).await
}

/// Best-effort monitoring across a large directory. Unlike `run_read`, the
/// rows may span several snapshots. Restricted to read-only operator reports.
pub async fn run_report<T, E, F>(store: Arc<dyn MetaStore>, f: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<StoreError> + Send + 'static,
    F: FnMut(&mut dyn ReadTx) -> Result<T, E> + Send + 'static,
{
    read_on_worker(store, true, f).await
}

async fn read_on_worker<T, E, F>(store: Arc<dyn MetaStore>, report: bool, mut f: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<StoreError> + Send + 'static,
    F: FnMut(&mut dyn ReadTx) -> Result<T, E> + Send + 'static,
{
    let permit = admit(
        store.as_ref(),
        if report { Work::Report } else { Work::Read },
    )
    .await?;
    let res = crate::runtime::blocking(move || {
        let _permit = permit;
        let mut slot_err: Option<E> = None;
        let mut slot_ok: Option<T> = None;
        let mut callback = |tx: &mut dyn ReadTx| {
            slot_err = None;
            slot_ok = None;
            let mut spy = ConflictSpy {
                inner: tx,
                conflict: false,
            };
            let out = f(&mut spy);
            if spy.conflict {
                return Err(StoreError::Conflict);
            }
            match out {
                Ok(v) => {
                    slot_ok = Some(v);
                    Ok(())
                }
                Err(e) => {
                    slot_err = Some(e);
                    Err(StoreError::Aborted)
                }
            }
        };
        let r = if report {
            store.read_report(&mut callback)
        } else {
            store.read(&mut callback)
        };
        finish(r, slot_ok, slot_err)
    })
    .await;
    match res {
        Ok(r) => r,
        Err(e) => Err(E::from(join_error(e))),
    }
}

fn finish<T, E: From<StoreError>>(
    r: Result<(), StoreError>,
    ok: Option<T>,
    err: Option<E>,
) -> Result<T, E> {
    match r {
        Ok(()) => ok.ok_or_else(|| {
            E::from(StoreError::Backend(
                "transaction committed without a result".into(),
            ))
        }),
        Err(StoreError::Aborted) => match err {
            Some(e) => Err(e),
            None => Err(E::from(StoreError::Aborted)),
        },
        Err(e) => Err(E::from(e)),
    }
}

/// Forwards to a transaction and remembers whether any operation returned `Conflict`,
/// so `run_read`/`run_write` treat the call as a conflict even when `f` converted the
/// error into a domain error (backends are required to do the same, see [`MetaStore`];
/// this makes the helpers independent of that).
struct ConflictSpy<'a, X: ?Sized> {
    inner: &'a mut X,
    conflict: bool,
}

impl<X: ?Sized> ConflictSpy<'_, X> {
    fn see<V>(&mut self, r: Result<V, StoreError>) -> Result<V, StoreError> {
        if matches!(r, Err(StoreError::Conflict)) {
            self.conflict = true;
        }
        r
    }
}

impl<X: ReadTx + ?Sized> ReadTx for ConflictSpy<'_, X> {
    fn prefix_keys(
        &mut self,
        t: Table,
        prefixes: &[Vec<u8>],
        per_prefix: usize,
    ) -> Result<KeyPages, StoreError> {
        let res = self.inner.prefix_keys(t, prefixes, per_prefix);
        self.see(res)
    }
    fn prefetch(
        &mut self,
        keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        let result = self.inner.prefetch(keys);
        self.see(result)
    }
    fn get(&mut self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let r = self.inner.get(t, key);
        self.see(r)
    }
    fn scan(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Rows, StoreError> {
        let res = self.inner.scan(t, r, limit, dir);
        self.see(res)
    }
    fn scan_capped(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Rows, StoreError> {
        let res = self.inner.scan_capped(t, r, limit, dir, bytes);
        self.see(res)
    }
    fn counter(&mut self, t: Table, key: &[u8]) -> Result<i64, StoreError> {
        let r = self.inner.counter(t, key);
        self.see(r)
    }
    fn scan_counters(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<CounterRows, StoreError> {
        let res = self.inner.scan_counters(t, r, limit, dir);
        self.see(res)
    }
}

impl<X: WriteTx + ?Sized> WriteTx for ConflictSpy<'_, X> {
    fn charge_request(
        &mut self,
        key: &[u8; 32],
        rate: crate::ratelimit::Rate,
    ) -> Result<std::time::Duration, StoreError> {
        let result = self.inner.charge_request(key, rate);
        self.see(result)
    }
    fn maintenance_page(&self, requested: usize) -> usize {
        self.inner.maintenance_page(requested)
    }
    fn prepare_writes(
        &mut self,
        keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        let result = self.inner.prepare_writes(keys);
        self.see(result)
    }
    fn prefetch_for_update(
        &mut self,
        keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        let result = self.inner.prefetch_for_update(keys);
        self.see(result)
    }
    fn broadcast(&mut self, signal: Signal<'_>) -> Result<(), StoreError> {
        let r = self.inner.broadcast(signal);
        self.see(r)
    }
    fn put(&mut self, t: Table, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let r = self.inner.put(t, key, value);
        self.see(r)
    }
    fn delete(&mut self, t: Table, key: &[u8]) -> Result<(), StoreError> {
        let r = self.inner.delete(t, key);
        self.see(r)
    }
    fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<(), StoreError> {
        let res = self.inner.delete_range(t, r);
        self.see(res)
    }
    fn add(&mut self, t: Table, key: &[u8], delta: i64) -> Result<(), StoreError> {
        let r = self.inner.add(t, key, delta);
        self.see(r)
    }
}

enum WriteOutcome<T, E> {
    Done(Result<T, E>),
    Conflict { prepared: bool },
}

// Keep the callback and its typed result together until the backend has
// either committed or rolled back. Only a conflict returns it for replay.
struct WriteCall<T, E, F> {
    f: F,
    ok: Option<T>,
    err: Option<E>,
}

impl<T, E, F> WriteCall<T, E, F>
where
    E: From<StoreError>,
    F: FnMut(&mut dyn WriteTx) -> Result<T, E>,
{
    fn apply(&mut self, tx: &mut dyn WriteTx) -> Result<(), StoreError> {
        self.ok = None;
        self.err = None;
        let mut spy = ConflictSpy {
            inner: tx,
            conflict: false,
        };
        let out = (self.f)(&mut spy);
        if spy.conflict {
            // Retry whatever the caller made of a statement-level conflict.
            return Err(StoreError::Conflict);
        }
        match out {
            Ok(v) => {
                self.ok = Some(v);
                Ok(())
            }
            Err(e) => {
                self.err = Some(e);
                Err(StoreError::Aborted)
            }
        }
    }

    fn outcome(self, r: Result<(), StoreError>) -> (F, WriteOutcome<T, E>) {
        let out = match r {
            Err(StoreError::Conflict) => WriteOutcome::Conflict {
                prepared: self.ok.is_some(),
            },
            r => WriteOutcome::Done(finish(r, self.ok, self.err)),
        };
        (self.f, out)
    }
}

/// Runs `f` in one write transaction on a blocking thread (server.md S-3.3). A domain
/// error from `f` rolls the transaction back and is returned as is. When the store
/// reports `Conflict` the default is [`WRITE_RETRIES`] retries. A queued
/// FoundationDB counter update instead uses up to 32 retries in its 4s budget.
/// Ordinary conflicts use jittered exponential backoff before returning
/// `E::from(StoreError::Conflict)` (the
/// HTTP layer maps it to 503). `f` may therefore run more than once and MUST NOT have
/// side effects outside the transaction.
pub async fn run_write<T, E, F>(store: Arc<dyn MetaStore>, f: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<StoreError> + Send + 'static,
    F: FnMut(&mut dyn WriteTx) -> Result<T, E> + Send + 'static,
{
    run_write_retries(store, f, WriteBudget::Standard).await
}

/// Best-effort traffic can opt out of retries. A reconnect can reserve
/// extra time for confirmed conflicts on a busy position.
pub(crate) async fn run_write_retries<T, E, F>(
    store: Arc<dyn MetaStore>,
    f: F,
    budget: WriteBudget,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<StoreError> + Send + 'static,
    F: FnMut(&mut dyn WriteTx) -> Result<T, E> + Send + 'static,
{
    let mut f = f;
    let mut attempt: u32 = 0;
    let mut retry = WriteRetry::default();
    loop {
        if budget.expired(attempt) {
            return Err(E::from(StoreError::Conflict));
        }
        let st = Arc::clone(&store);
        retry.enter().await.map_err(E::from)?;
        let permit = admit(st.as_ref(), Work::Write).await?;
        let res = crate::runtime::blocking(move || {
            let _permit = permit;
            if budget.expired(attempt) {
                return (
                    f,
                    WriteOutcome::Done(Err(E::from(StoreError::Conflict))),
                    retry,
                );
            }
            #[cfg(feature = "foundationdb")]
            let start = crate::runtime::Instant::now();
            let mut call = WriteCall {
                f,
                ok: None,
                err: None,
            };
            let (f, out) = if let Some(db) = st.sqlite() {
                db.submit(call)
            } else {
                let result = st.write_attempt(&mut retry, &mut |tx| call.apply(tx));
                call.outcome(result)
            };
            // A failed prelock can still own the turn. Never wait for our
            // own queue on the next attempt. Counters account for the commit
            // before passing their turn on to the next writer.
            #[cfg(not(feature = "foundationdb"))]
            retry.release_turn();
            #[cfg(feature = "foundationdb")]
            retry.completed(start.elapsed(), matches!(out, WriteOutcome::Done(Ok(_))));
            (f, out, retry)
        })
        .await;
        match res {
            Ok((_, WriteOutcome::Done(r), _)) => return r,
            Ok((back, WriteOutcome::Conflict { prepared }, plan)) => {
                let Some(delay) = plan.delay(attempt, budget, prepared) else {
                    return Err(E::from(StoreError::Conflict));
                };
                f = back;
                retry = plan;
                crate::runtime::time::sleep(delay).await;
                attempt += 1;
            }
            Err(e) => return Err(E::from(join_error(e))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// server.md S-3.1/S-4.4: ids are the S-4.4 numbers 1..=65 and extensions 66 through 71, unique, names unique,
    /// `ALL` in id order, counter tables exactly the ones marked Counter.
    #[test]
    fn table_catalogue() {
        assert_eq!(Table::ALL.len(), 72);
        let mut names = HashSet::new();
        for (i, t) in Table::ALL.iter().enumerate() {
            assert_eq!(usize::from(t.id()), i + 1);
            assert_eq!(Table::from_id(t.id()), Some(*t));
            assert!(names.insert(t.name()));
            assert!(
                t.name()
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c == b'_')
            );
        }
        assert_eq!(Table::from_id(0), None);
        assert_eq!(Table::from_id(73), None);
        let counters: Vec<&str> = Table::ALL
            .iter()
            .filter(|t| t.kind() == TableKind::Counter)
            .map(|t| t.name())
            .collect();
        assert_eq!(
            counters,
            [
                "overquota_day",
                "chunk_ref",
                "mroot",
                "medge_set",
                "space_manifest",
                "ns_used",
                "ns_reserved",
                "acct_reserved",
                "writer_used",
                "writer_reserved",
                "ns_spaces",
                "medge_rev"
            ]
        );
        assert_eq!(Table::MedgeRev.id(), 64);
        assert_eq!(Table::LogHead.id(), 65);
        assert_eq!(Table::Log.id(), 17);
        assert_eq!(Table::Blob.id(), 36);
    }

    /// server.md S-4.1: succ strips trailing 0xFF and increments the last byte; empty
    /// result = unbounded.
    #[test]
    fn prefix_successor_rules() {
        let mut b = Vec::new();
        prefix_successor(b"ab", &mut b);
        assert_eq!(b, b"ac");
        prefix_successor(&[1, 0xFF, 0xFF], &mut b);
        assert_eq!(b, [2]);
        prefix_successor(&[0xFF, 0xFF], &mut b);
        assert!(b.is_empty());
        prefix_successor(&[], &mut b);
        assert!(b.is_empty());
        prefix_successor(&[0x00], &mut b);
        assert_eq!(b, [1]);

        let mut buf = Vec::new();
        let r = KeyRange::prefix(&[1, 0xFF], &mut buf);
        assert_eq!(r.start, Bound::Included(&[1u8, 0xFF][..]));
        assert_eq!(r.end, Bound::Excluded(&[2u8][..]));
        assert!(r.contains(&[1, 0xFF]));
        assert!(r.contains(&[1, 0xFF, 0xFF, 0xFF, 7]));
        assert!(!r.contains(&[1, 0xFE, 0xFF]));
        assert!(!r.contains(&[2]));
        let mut buf = Vec::new();
        let r = KeyRange::prefix(&[0xFF], &mut buf);
        assert_eq!(r.end, Bound::Unbounded);
        assert!(r.contains(&[0xFF, 0xFF, 0xFF]));
        assert!(KeyRange::all().contains(b""));
        assert!(!KeyRange::after(b"a").contains(b"a"));
        assert!(KeyRange::after(b"a").contains(b"a\0"));
        assert!(!KeyRange::between(b"a", b"b").contains(b"b"));
    }

    #[test]
    fn limit_validation() {
        assert!(check_limit(0).is_err());
        assert!(check_limit(1).is_ok());
        assert!(check_limit(10_000).is_ok());
        assert!(check_limit(10_001).is_err());
    }

    #[test]
    fn backoff_is_jittered_exponential() {
        for k in 0..8 {
            let b = 5u64 << k;
            for _ in 0..20 {
                let d = write_backoff(k).as_millis() as u64;
                assert!(d >= b / 2 && d < b / 2 + b, "k={k} d={d}");
            }
        }
    }

    /// A store that reports Conflict a configurable number of times, then runs the closure
    /// against a trivial transaction.
    struct FlakyStore {
        conflicts_left: AtomicU32,
        calls: AtomicU32,
        committed: Mutex<Vec<i64>>,
    }

    struct NullTx<'a> {
        staged: &'a mut Vec<i64>,
    }
    impl ReadTx for NullTx<'_> {
        fn get(&mut self, _: Table, _: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            Ok(None)
        }
        fn scan(
            &mut self,
            _: Table,
            _: KeyRange<'_>,
            _: usize,
            _: Dir,
        ) -> Result<Rows, StoreError> {
            Ok(vec![])
        }
        fn counter(&mut self, _: Table, _: &[u8]) -> Result<i64, StoreError> {
            Ok(0)
        }
        fn scan_counters(
            &mut self,
            _: Table,
            _: KeyRange<'_>,
            _: usize,
            _: Dir,
        ) -> Result<CounterRows, StoreError> {
            Ok(vec![])
        }
    }
    impl WriteTx for NullTx<'_> {
        fn put(&mut self, _: Table, _: &[u8], _: &[u8]) -> Result<(), StoreError> {
            Ok(())
        }
        fn delete(&mut self, _: Table, _: &[u8]) -> Result<(), StoreError> {
            Ok(())
        }
        fn delete_range(&mut self, _: Table, _: KeyRange<'_>) -> Result<(), StoreError> {
            Ok(())
        }
        fn add(&mut self, _: Table, _: &[u8], d: i64) -> Result<(), StoreError> {
            self.staged.push(d);
            Ok(())
        }
    }

    impl MetaStore for FlakyStore {
        fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
            let mut v = Vec::new();
            f(&mut NullTx { staged: &mut v })
        }
        fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut staged = Vec::new();
            f(&mut NullTx {
                staged: &mut staged,
            })?;
            let left = self.conflicts_left.load(Ordering::SeqCst);
            if left > 0 {
                self.conflicts_left.store(left - 1, Ordering::SeqCst);
                return Err(StoreError::Conflict);
            }
            self.committed.lock().unwrap().extend(staged);
            Ok(())
        }
    }

    #[derive(Debug, PartialEq)]
    enum DomErr {
        Store(String),
        Rule(&'static str),
    }
    impl From<StoreError> for DomErr {
        fn from(e: StoreError) -> Self {
            DomErr::Store(e.to_string())
        }
    }

    fn flaky(conflicts: u32) -> Arc<FlakyStore> {
        Arc::new(FlakyStore {
            conflicts_left: AtomicU32::new(conflicts),
            calls: AtomicU32::new(0),
            committed: Mutex::new(vec![]),
        })
    }

    /// server.md S-3.3: run_write retries the whole call on Conflict (up to 8 retries).
    #[tokio::test]
    async fn run_write_retries_conflicts() {
        let s = flaky(3);
        let runs = Arc::new(AtomicU32::new(0));
        let r2 = Arc::clone(&runs);
        let out: Result<u32, DomErr> = run_write(s.clone(), move |tx| {
            let n = r2.fetch_add(1, Ordering::SeqCst);
            tx.add(Table::NsUsed, b"k", 1)?;
            Ok(n)
        })
        .await;
        assert_eq!(out, Ok(3), "fourth run's result is returned");
        assert_eq!(s.calls.load(Ordering::SeqCst), 4);
        assert_eq!(*s.committed.lock().unwrap(), vec![1], "only one commit");
    }

    /// server.md S-3.3: after the retry budget the caller gets Conflict (-> 503).
    #[tokio::test]
    async fn run_write_gives_up_after_budget() {
        let s = flaky(100);
        let out: Result<(), DomErr> = run_write(s.clone(), |_tx| Ok(())).await;
        assert_eq!(out, Err(DomErr::Store("transaction conflict".into())));
        assert_eq!(s.calls.load(Ordering::SeqCst), 1 + WRITE_RETRIES);
        assert!(s.committed.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_survives_nine_commit_conflicts_and_commits_once() {
        let s = flaky(WRITE_RETRIES + 1);
        let out: Result<(), DomErr> = run_write_retries(
            s.clone(),
            |tx| Ok(tx.add(Table::NsUsed, b"k", 1)?),
            WriteBudget::Reconnect(crate::runtime::Instant::now() + Duration::from_secs(4)),
        )
        .await;
        assert_eq!(out, Ok(()));
        assert_eq!(s.calls.load(Ordering::SeqCst), WRITE_RETRIES + 2);
        assert_eq!(*s.committed.lock().unwrap(), vec![1]);
    }

    #[test]
    fn reconnect_only_extends_confirmed_commit_conflicts_with_time_left() {
        let plan = WriteRetry::default();
        let now = crate::runtime::Instant::now();
        let expired = WriteBudget::Reconnect(now);
        let live = WriteBudget::Reconnect(now + Duration::from_secs(4));
        assert!(plan.delay(WRITE_RETRIES, live, true).is_some());
        assert!(plan.delay(WRITE_RETRIES, live, false).is_none());
        assert!(plan.delay(WRITE_RETRIES, expired, true).is_none());
        assert!(plan.delay(32, live, true).is_none());
        assert!(!expired.expired(WRITE_RETRIES));
        assert!(expired.expired(WRITE_RETRIES + 1));
        assert!(plan.delay(0, WriteBudget::Once, true).is_none());
    }

    /// server.md S-3.3: a domain error aborts (rolls back) and is returned verbatim, no
    /// retry.
    #[tokio::test]
    async fn run_write_domain_error_rolls_back() {
        let s = flaky(0);
        let out: Result<(), DomErr> = run_write(s.clone(), |tx| {
            tx.add(Table::NsUsed, b"k", 5)?;
            Err(DomErr::Rule("quota_exceeded"))
        })
        .await;
        assert_eq!(out, Err(DomErr::Rule("quota_exceeded")));
        assert_eq!(s.calls.load(Ordering::SeqCst), 1);
        assert!(s.committed.lock().unwrap().is_empty());
    }

    /// A store whose `get` reports a statement-level Conflict the first `n` times and
    /// whose `write` just returns what the closure returned (i.e. it does not itself
    /// honour the "Conflict wins" contract).
    struct MidTxConflictStore {
        conflicts_left: AtomicU32,
        calls: AtomicU32,
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_does_not_extend_statement_conflicts() {
        let s = Arc::new(MidTxConflictStore {
            conflicts_left: AtomicU32::new(WRITE_RETRIES + 1),
            calls: AtomicU32::new(0),
        });
        let out: Result<(), DomErr> = run_write_retries(
            s.clone(),
            |tx| {
                // Even an accidentally swallowed conflict prevents commit.
                let _ = tx.get(Table::Blob, b"k");
                Ok(())
            },
            WriteBudget::Reconnect(crate::runtime::Instant::now() + Duration::from_secs(4)),
        )
        .await;
        assert_eq!(out, Err(DomErr::Store("transaction conflict".into())));
        assert_eq!(s.calls.load(Ordering::SeqCst), WRITE_RETRIES + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn later_reconnect_pages_keep_only_normal_retries_after_the_cutoff() {
        let budget = WriteBudget::Reconnect(crate::runtime::Instant::now());
        for conflicts in [WRITE_RETRIES, WRITE_RETRIES + 1] {
            let s = flaky(conflicts);
            let out: Result<(), DomErr> = run_write_retries(s.clone(), |_| Ok(()), budget).await;
            assert_eq!(out.is_ok(), conflicts == WRITE_RETRIES);
            assert_eq!(s.calls.load(Ordering::SeqCst), WRITE_RETRIES + 1);
        }
    }

    struct MidTx<'a>(&'a MidTxConflictStore, NullTx<'a>);
    impl ReadTx for MidTx<'_> {
        fn get(&mut self, t: Table, k: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            let left = self.0.conflicts_left.load(Ordering::SeqCst);
            if left > 0 {
                self.0.conflicts_left.store(left - 1, Ordering::SeqCst);
                return Err(StoreError::Conflict);
            }
            self.1.get(t, k)
        }
        fn scan(
            &mut self,
            t: Table,
            r: KeyRange<'_>,
            l: usize,
            d: Dir,
        ) -> Result<Rows, StoreError> {
            self.1.scan(t, r, l, d)
        }
        fn counter(&mut self, t: Table, k: &[u8]) -> Result<i64, StoreError> {
            self.1.counter(t, k)
        }
        fn scan_counters(
            &mut self,
            t: Table,
            r: KeyRange<'_>,
            l: usize,
            d: Dir,
        ) -> Result<CounterRows, StoreError> {
            self.1.scan_counters(t, r, l, d)
        }
    }
    impl WriteTx for MidTx<'_> {
        fn put(&mut self, t: Table, k: &[u8], v: &[u8]) -> Result<(), StoreError> {
            self.1.put(t, k, v)
        }
        fn delete(&mut self, t: Table, k: &[u8]) -> Result<(), StoreError> {
            self.1.delete(t, k)
        }
        fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<(), StoreError> {
            self.1.delete_range(t, r)
        }
        fn add(&mut self, t: Table, k: &[u8], d: i64) -> Result<(), StoreError> {
            self.1.add(t, k, d)
        }
    }
    impl MetaStore for MidTxConflictStore {
        fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
            let mut v = Vec::new();
            f(&mut MidTx(self, NullTx { staged: &mut v }))
        }
        fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut v = Vec::new();
            f(&mut MidTx(self, NullTx { staged: &mut v }))
        }
    }

    /// Review fix (S-3.3): a Conflict raised by a statement inside the closure, which the
    /// closure turned into a domain error, still makes run_write retry the whole call.
    #[tokio::test]
    async fn run_write_retries_statement_level_conflict() {
        let s = Arc::new(MidTxConflictStore {
            conflicts_left: AtomicU32::new(2),
            calls: AtomicU32::new(0),
        });
        let out: Result<bool, DomErr> = run_write(s.clone(), |tx| {
            // `?` converts the Conflict into a domain error, as domain code does.
            Ok(tx.get(Table::Blob, b"k")?.is_none())
        })
        .await;
        assert_eq!(out, Ok(true));
        assert_eq!(s.calls.load(Ordering::SeqCst), 3);

        // Even when the closure swallows the error and returns Ok.
        s.conflicts_left.store(1, Ordering::SeqCst);
        s.calls.store(0, Ordering::SeqCst);
        let out: Result<u8, DomErr> = run_write(s.clone(), |tx| {
            let _ = tx.get(Table::Blob, b"k");
            Ok(1)
        })
        .await;
        assert_eq!(out, Ok(1));
        assert_eq!(s.calls.load(Ordering::SeqCst), 2);

        // run_read does not retry, but reports Conflict rather than the domain error.
        s.conflicts_left.store(1, Ordering::SeqCst);
        let out: Result<(), DomErr> = run_read(s.clone(), |tx| {
            tx.get(Table::Blob, b"k")
                .map_err(|_| DomErr::Rule("not_found"))?;
            Ok(())
        })
        .await;
        assert_eq!(out, Err(DomErr::Store("transaction conflict".into())));
    }

    #[tokio::test]
    async fn run_read_returns_value_and_domain_errors() {
        let s = flaky(0);
        let v: Result<i64, DomErr> =
            run_read(s.clone(), |tx| Ok(tx.counter(Table::NsUsed, b"x")? + 7)).await;
        assert_eq!(v, Ok(7));
        let e: Result<(), DomErr> = run_read(s, |_tx| Err(DomErr::Rule("not_found"))).await;
        assert_eq!(e, Err(DomErr::Rule("not_found")));
    }
}
