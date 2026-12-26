//! SQLite implementation of [`MetaStore`] (server.md S-5).
//!
//! - One writer connection behind a mutex: `write()` runs `BEGIN IMMEDIATE`, the closure,
//!   then `COMMIT` (or `ROLLBACK`). A single writer makes every write transaction
//!   serializable (S-5.4).
//! - A pool of reader connections: `read()` runs a deferred `BEGIN`, the closure and
//!   `COMMIT`, i.e. one WAL snapshot (S-5.4).
//! - `SQLITE_BUSY` / `SQLITE_LOCKED` map to [`StoreError::Conflict`].

mod group;

use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, ToSql};

use super::{
    CounterRows, Dir, KeyRange, MetaStore, ReadFn, ReadTx, Rows, StoreError, Table, TableKind,
    WriteFn, WriteTx, check_limit, require_kind,
};

/// Schema version written to `_schema` (S-5.3).
// Version 2 requires new writers to maintain the expiry and purge indexes.
pub const SCHEMA_VERSION: i64 = 2;

/// Tunables of [`SqliteStore`]. `Default` is the S-5 configuration.
#[derive(Clone, Debug)]
pub struct SqliteOptions {
    /// `PRAGMA busy_timeout` in ms (S-5.2: 10,000).
    pub busy_timeout_ms: u32,
    /// Reader pool size (S-5.4: 4).
    pub readers: usize,
    /// Times `write()` re-runs a transaction that hit `SQLITE_BUSY`/`SQLITE_LOCKED`
    /// before returning `Conflict` (S-3.1 "its own retry budget"). Default 0: each attempt
    /// already waits up to `busy_timeout_ms`, and `run_write` applies the S-3.3 budget
    /// (8 retries), so retrying here as well would multiply the two.
    pub write_retries: u32,
}

impl Default for SqliteOptions {
    fn default() -> Self {
        SqliteOptions {
            busy_timeout_ms: 10_000,
            readers: 4,
            write_retries: 0,
        }
    }
}

/// The single-node metadata store (S-5).
pub struct SqliteStore {
    path: PathBuf,
    opts: SqliteOptions,
    writer: Mutex<Connection>,
    pending: group::Queue,
    readers: Mutex<Vec<Connection>>,
    reader_available: Condvar,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn map_err(e: rusqlite::Error) -> StoreError {
    match e.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy) | Some(ErrorCode::DatabaseLocked) => StoreError::Conflict,
        _ => StoreError::Backend(e.to_string()),
    }
}

/// S-5.2 pragmas, applied on every connection open, in this order.
fn apply_pragmas(conn: &Connection, opts: &SqliteOptions) -> Result<(), StoreError> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .map_err(map_err)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Backend(format!(
            "journal_mode is {mode:?}, expected \"wal\""
        )));
    }
    conn.execute_batch(&format!(
        "PRAGMA synchronous = FULL;
         PRAGMA busy_timeout = {};
         PRAGMA foreign_keys = OFF;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA wal_autocheckpoint = 1000;",
        opts.busy_timeout_ms
    ))
    .map_err(map_err)?;
    conn.set_prepared_statement_cache_capacity(512);
    Ok(())
}

fn open_conn(path: &Path, opts: &SqliteOptions) -> Result<Connection, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(map_err)?;
    apply_pragmas(&conn, opts)?;
    Ok(conn)
}

/// Creates the schema (S-5.3) in one transaction and checks the schema version.
fn init_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch("BEGIN IMMEDIATE").map_err(map_err)?;
    let r = (|| {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS _schema (version INTEGER NOT NULL)")
            .map_err(map_err)?;
        let versions: Vec<i64> = {
            let mut st = conn
                .prepare("SELECT version FROM _schema")
                .map_err(map_err)?;
            st.query_map([], |r| r.get(0))
                .map_err(map_err)?
                .collect::<Result<_, _>>()
                .map_err(map_err)?
        };
        match versions.as_slice() {
            [] => {
                conn.execute(
                    "INSERT INTO _schema (version) VALUES (?1)",
                    [SCHEMA_VERSION],
                )
                .map_err(map_err)?;
            }
            [v] if *v > SCHEMA_VERSION => {
                return Err(StoreError::Backend(format!(
                    "database schema version {v} is newer than this binary's {SCHEMA_VERSION}"
                )));
            }
            [1] => {
                conn.execute("UPDATE _schema SET version = ?1", [SCHEMA_VERSION])
                    .map_err(map_err)?;
            }
            [SCHEMA_VERSION] => {}
            [_] => return Err(StoreError::Backend("unknown SQLite schema version".into())),
            _ => return Err(StoreError::Backend("_schema has more than one row".into())),
        }
        for t in Table::ALL {
            let col = match t.kind() {
                TableKind::Map => "v BLOB NOT NULL",
                TableKind::Counter => "n INTEGER NOT NULL",
            };
            conn.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS \"{}\" (k BLOB PRIMARY KEY NOT NULL, {col}) STRICT, WITHOUT ROWID",
                t.name()
            ))
            .map_err(map_err)?;
        }
        Ok(())
    })();
    match r {
        Ok(()) => conn.execute_batch("COMMIT").map_err(map_err),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

impl SqliteStore {
    /// Opens (creating if needed) the database at `path` with the S-5 configuration.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with(path, SqliteOptions::default())
    }

    pub fn open_with(path: impl AsRef<Path>, opts: SqliteOptions) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        if opts.readers == 0 {
            return Err(StoreError::Backend("reader pool must not be empty".into()));
        }
        let writer = open_conn(&path, &opts)?;
        init_schema(&writer)?;
        let mut readers = Vec::with_capacity(opts.readers);
        for _ in 0..opts.readers {
            let c = open_conn(&path, &opts)?;
            // Readers never write; enforce it.
            c.execute_batch("PRAGMA query_only = ON").map_err(map_err)?;
            readers.push(c);
        }
        Ok(SqliteStore {
            path,
            opts,
            writer: Mutex::new(writer),
            pending: group::Queue::default(),
            readers: Mutex::new(readers),
            reader_available: Condvar::new(),
        })
    }

    /// Path of the database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock_writer(&self) -> MutexGuard<'_, Connection> {
        // A panic inside a closure is rolled back by `TxGuard`, so the connection is
        // usable even when the mutex was poisoned.
        self.writer.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Borrows a reader connection; it returns to the pool when the lease drops, also
    /// on panic.
    fn take_reader(&self) -> ReaderLease<'_> {
        let mut pool = self.readers.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(c) = pool.pop() {
                return ReaderLease {
                    store: self,
                    conn: Some(c),
                };
            }
            pool = self
                .reader_available
                .wait(pool)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    fn return_reader(&self, c: Connection) {
        let mut pool = self.readers.lock().unwrap_or_else(|p| p.into_inner());
        pool.push(c);
        drop(pool);
        self.reader_available.notify_one();
    }

    fn read_once(conn: &Connection, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        conn.execute_batch("BEGIN").map_err(map_err)?;
        let _guard = TxGuard { conn, open: true };
        let mut tx = SqlTx::new(conn);
        let r = f(&mut tx);
        // Read-only: ending the snapshot by rollback is equivalent to COMMIT and
        // cannot fail with BUSY. The guard does it, then the lease returns the
        // connection to the pool.
        match (r, tx.outcome()) {
            (_, Some(StoreError::Conflict)) => Err(StoreError::Conflict),
            (Ok(()), None) => Ok(()),
            (Ok(()), Some(e)) => Err(e),
            (Err(e), _) => Err(e),
        }
    }

    /// One attempt of a write transaction.
    fn write_once(conn: &Connection, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        if !conn.is_autocommit() {
            // Left open by an earlier failure; never build on it.
            let _ = conn.execute_batch("ROLLBACK");
        }
        conn.execute_batch("BEGIN IMMEDIATE").map_err(map_err)?;
        let mut guard = TxGuard { conn, open: true };
        Self::invoke(conn, f)?;
        conn.execute_batch("COMMIT").map_err(map_err)?;
        guard.open = false;
        Ok(())
    }

    fn invoke(conn: &Connection, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        let mut tx = SqlTx::new(conn);
        let result = f(&mut tx);
        match (result, tx.outcome()) {
            // A statement hit BUSY/LOCKED: the whole transaction is retryable, whatever
            // the closure made of that error (it usually turned it into a domain error
            // and returned `Aborted`).
            (_, Some(StoreError::Conflict)) => Err(StoreError::Conflict),
            (Ok(()), None) => Ok(()),
            // An operation failed but the closure swallowed the error: never commit a
            // transaction whose statements did not all apply.
            (Ok(()), Some(e)) => Err(e),
            (Err(e), _) => Err(e),
        }
    }

    fn write_locked(&self, conn: &Connection, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        let mut attempt = 0;
        loop {
            match Self::write_once(conn, f) {
                Err(StoreError::Conflict) if attempt < self.opts.write_retries => {
                    attempt += 1;
                    std::thread::sleep(super::write_backoff(attempt));
                }
                r => return r,
            }
        }
    }
}

/// A reader connection borrowed from the pool.
struct ReaderLease<'s> {
    store: &'s SqliteStore,
    conn: Option<Connection>,
}

impl Drop for ReaderLease<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            self.store.return_reader(c);
        }
    }
}

/// Rolls back an open transaction when dropped (error paths and panics).
struct TxGuard<'c> {
    conn: &'c Connection,
    open: bool,
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        if self.open && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

impl MetaStore for SqliteStore {
    fn sqlite(&self) -> Option<&SqliteStore> {
        Some(self)
    }

    fn stats(&self) -> Result<Option<super::StoreStats>, StoreError> {
        let lease = self.take_reader();
        let conn = lease
            .conn
            .as_ref()
            .ok_or_else(|| StoreError::Backend("reader lease without connection".into()))?;
        let bytes = conn
            .query_row(
                "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(map_err)?
            .try_into()
            .map_err(|_| StoreError::Backend("invalid database size".into()))?;
        Ok(Some(super::StoreStats::Sqlite {
            version: rusqlite::version(),
            bytes,
        }))
    }

    fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
        let lease = self.take_reader();
        let Some(conn) = lease.conn.as_ref() else {
            return Err(StoreError::Backend(
                "reader lease without connection".into(),
            ));
        };
        Self::read_once(conn, f)
    }

    fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        self.write_locked(&self.lock_writer(), f)
    }
}

/// A private SQLite database for an embedded server. In-memory SQLite does
/// not support WAL. All transactions share one connection and use the same
/// schema, SQL, rollback guard and conflict rules as the file-backed store.
pub struct EmbeddedSqlite(Mutex<Connection>);

impl EmbeddedSqlite {
    pub fn open() -> Result<Self, StoreError> {
        let db = Connection::open_in_memory().map_err(map_err)?;
        db.execute_batch("PRAGMA temp_store = MEMORY")
            .map_err(map_err)?;
        db.set_prepared_statement_cache_capacity(512);
        init_schema(&db)?;
        Ok(Self(Mutex::new(db)))
    }
}

impl MetaStore for EmbeddedSqlite {
    fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
        SqliteStore::read_once(&self.0.lock().unwrap_or_else(|e| e.into_inner()), f)
    }

    fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        SqliteStore::write_once(&self.0.lock().unwrap_or_else(|e| e.into_inner()), f)
    }
}

/// One open transaction on a connection.
struct SqlTx<'c> {
    conn: &'c Connection,
    /// First backend failure in this transaction (S-5.4: the transaction never commits
    /// after one).
    failed: Option<StoreError>,
    /// Some operation returned `Conflict` (it wins over every other outcome).
    conflict: bool,
}

/// `WHERE` clause and parameters for a key range.
fn range_clause<'a>(r: &KeyRange<'a>, params: &mut Vec<&'a [u8]>) -> String {
    let mut conds = Vec::new();
    match r.start {
        Bound::Included(s) => {
            params.push(s);
            conds.push(format!("k >= ?{}", params.len()));
        }
        Bound::Excluded(s) => {
            params.push(s);
            conds.push(format!("k > ?{}", params.len()));
        }
        Bound::Unbounded => {}
    }
    match r.end {
        Bound::Included(e) => {
            params.push(e);
            conds.push(format!("k <= ?{}", params.len()));
        }
        Bound::Excluded(e) => {
            params.push(e);
            conds.push(format!("k < ?{}", params.len()));
        }
        Bound::Unbounded => {}
    }
    if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    }
}

impl<'c> SqlTx<'c> {
    fn new(conn: &'c Connection) -> Self {
        SqlTx {
            conn,
            failed: None,
            conflict: false,
        }
    }

    /// Records the first failure so the transaction cannot commit.
    fn track<T>(&mut self, r: Result<T, StoreError>) -> Result<T, StoreError> {
        if let Err(e) = &r {
            if matches!(e, StoreError::Conflict) {
                self.conflict = true;
            }
            if self.failed.is_none() {
                self.failed = Some(e.clone());
            }
        }
        r
    }

    /// The failure recorded during the transaction: `Conflict` if any operation conflicted,
    /// else the first failure.
    fn outcome(&mut self) -> Option<StoreError> {
        if self.conflict {
            Some(StoreError::Conflict)
        } else {
            self.failed.take()
        }
    }

    fn get_inner(&self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(test)]
        if tests::take_injected_conflict() {
            return Err(StoreError::Conflict);
        }
        require_kind(t, TableKind::Map)?;
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT v FROM \"{}\" WHERE k = ?1", t.name()))
            .map_err(map_err)?;
        st.query_row([key], |r| r.get::<_, Vec<u8>>(0))
            .optional()
            .map_err(map_err)
    }

    fn counter_inner(&self, t: Table, key: &[u8]) -> Result<i64, StoreError> {
        require_kind(t, TableKind::Counter)?;
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT n FROM \"{}\" WHERE k = ?1", t.name()))
            .map_err(map_err)?;
        Ok(st
            .query_row([key], |r| r.get::<_, i64>(0))
            .optional()
            .map_err(map_err)?
            .unwrap_or(0))
    }

    fn scan_inner<V: rusqlite::types::FromSql>(
        &self,
        t: Table,
        col: &str,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        budget: Option<usize>,
    ) -> Result<Vec<(Vec<u8>, V)>, StoreError> {
        check_limit(limit)?;
        let limit = i64::try_from(limit).map_err(|e| StoreError::Backend(e.to_string()))?;
        let mut params: Vec<&[u8]> = Vec::with_capacity(2);
        let clause = range_clause(&r, &mut params);
        let order = match dir {
            Dir::Asc => "ASC",
            Dir::Desc => "DESC",
        };
        // The limit is bound (S-5.4 `LIMIT ?3`), so one cached statement serves every
        // limit for a given table, bound shape and direction.
        let sql = format!(
            "SELECT k, {col} FROM \"{}\"{clause} ORDER BY k {order} LIMIT ?{}",
            t.name(),
            params.len() + 1
        );
        let mut st = self.conn.prepare_cached(&sql).map_err(map_err)?;
        let mut p: Vec<&dyn ToSql> = params.iter().map(|b| b as &dyn ToSql).collect();
        p.push(&limit);
        let mut rows = st.query(p.as_slice()).map_err(map_err)?;
        let mut out = Vec::new();
        let mut used = 0usize;
        while let Some(row) = rows.next().map_err(map_err)? {
            if let Some(cap) = budget {
                let len = row
                    .get_ref(1)
                    .map_err(map_err)?
                    .as_blob()
                    .map_err(|e| StoreError::Backend(e.to_string()))?
                    .len();
                used = used.saturating_add(len);
                if used > cap && !out.is_empty() {
                    break;
                }
            }
            out.push((row.get(0).map_err(map_err)?, row.get(1).map_err(map_err)?));
        }
        Ok(out)
    }

    fn put_inner(&self, t: Table, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        require_kind(t, TableKind::Map)?;
        let mut st = self
            .conn
            .prepare_cached(&format!(
                "INSERT INTO \"{}\" (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                t.name()
            ))
            .map_err(map_err)?;
        st.execute([key, value]).map_err(map_err)?;
        Ok(())
    }

    fn delete_inner(&self, t: Table, key: &[u8]) -> Result<(), StoreError> {
        let mut st = self
            .conn
            .prepare_cached(&format!("DELETE FROM \"{}\" WHERE k = ?1", t.name()))
            .map_err(map_err)?;
        st.execute([key]).map_err(map_err)?;
        Ok(())
    }

    fn delete_range_inner(&self, t: Table, r: KeyRange<'_>) -> Result<(), StoreError> {
        let mut params: Vec<&[u8]> = Vec::with_capacity(2);
        let clause = range_clause(&r, &mut params);
        let sql = format!("DELETE FROM \"{}\"{clause}", t.name());
        let mut st = self.conn.prepare_cached(&sql).map_err(map_err)?;
        let p: Vec<&dyn ToSql> = params.iter().map(|b| b as &dyn ToSql).collect();
        st.execute(p.as_slice()).map_err(map_err)?;
        Ok(())
    }

    fn add_inner(&self, t: Table, key: &[u8], delta: i64) -> Result<(), StoreError> {
        require_kind(t, TableKind::Counter)?;
        if delta == 0 {
            return Ok(());
        }
        // Single writer: the read and the upsert are in the same serializable
        // transaction, so the overflow check is exact.
        let cur = self.counter_inner(t, key)?;
        if cur.checked_add(delta).is_none() {
            return Err(StoreError::Backend(format!(
                "counter overflow in {}: {cur} + {delta}",
                t.name()
            )));
        }
        let mut st = self
            .conn
            .prepare_cached(&format!(
                "INSERT INTO \"{}\" (k, n) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET n = n + excluded.n",
                t.name()
            ))
            .map_err(map_err)?;
        st.execute(rusqlite::params![key, delta]).map_err(map_err)?;
        let mut st = self
            .conn
            .prepare_cached(&format!(
                "DELETE FROM \"{}\" WHERE k = ?1 AND n = 0",
                t.name()
            ))
            .map_err(map_err)?;
        st.execute([key]).map_err(map_err)?;
        Ok(())
    }
}

impl ReadTx for SqlTx<'_> {
    fn get(&mut self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let r = self.get_inner(t, key);
        self.track(r)
    }

    fn scan(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Rows, StoreError> {
        let res = require_kind(t, TableKind::Map)
            .and_then(|_| self.scan_inner(t, "v", r, limit, dir, None));
        self.track(res)
    }

    fn scan_capped(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Rows, StoreError> {
        let res = require_kind(t, TableKind::Map)
            .and_then(|_| self.scan_inner(t, "v", r, limit, dir, Some(bytes)));
        self.track(res)
    }

    fn counter(&mut self, t: Table, key: &[u8]) -> Result<i64, StoreError> {
        let r = self.counter_inner(t, key);
        self.track(r)
    }

    fn scan_counters(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<CounterRows, StoreError> {
        let res = require_kind(t, TableKind::Counter)
            .and_then(|_| self.scan_inner(t, "n", r, limit, dir, None));
        self.track(res)
    }
}

impl WriteTx for SqlTx<'_> {
    fn put(&mut self, t: Table, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let r = self.put_inner(t, key, value);
        self.track(r)
    }

    fn delete(&mut self, t: Table, key: &[u8]) -> Result<(), StoreError> {
        let r = self.delete_inner(t, key);
        self.track(r)
    }

    fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<(), StoreError> {
        let res = self.delete_range_inner(t, r);
        self.track(res)
    }

    fn add(&mut self, t: Table, key: &[u8], delta: i64) -> Result<(), StoreError> {
        let r = self.add_inner(t, key, delta);
        self.track(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Number of upcoming `get`s on this thread that fail with a statement-level
        /// Conflict (as `SQLITE_BUSY` on a statement would).
        static INJECT_CONFLICTS: Cell<u32> = const { Cell::new(0) };
    }

    pub(super) fn take_injected_conflict() -> bool {
        INJECT_CONFLICTS.with(|c| {
            let n = c.get();
            c.set(n.saturating_sub(1));
            n > 0
        })
    }

    fn inject_conflicts(n: u32) {
        INJECT_CONFLICTS.with(|c| c.set(n));
    }

    /// Review fix (S-3.1/S-3.3): a Conflict from a statement inside the closure wins over
    /// whatever the closure returned: the transaction does not commit, `write` retries it
    /// within its own budget and otherwise returns `Conflict`; `read` returns `Conflict`.
    #[test]
    fn statement_level_conflict_wins() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("meta.sqlite3");
        let s = SqliteStore::open(&path).unwrap();
        assert_eq!(s.opts.write_retries, 0, "run_write owns the retry budget");

        // Converted to a domain error (Aborted) by the closure.
        inject_conflicts(1);
        let mut calls = 0;
        let r = s.write(&mut |tx| {
            calls += 1;
            tx.put(Table::Blob, b"a", b"1")?;
            tx.get(Table::Blob, b"a").map_err(|_| StoreError::Aborted)?;
            Ok(())
        });
        assert!(matches!(r, Err(StoreError::Conflict)), "{r:?}");
        assert_eq!(calls, 1);
        // Swallowed by the closure: still Conflict, nothing committed.
        inject_conflicts(1);
        let r = s.write(&mut |tx| {
            tx.put(Table::Blob, b"a", b"1")?;
            let _ = tx.get(Table::Blob, b"a");
            Ok(())
        });
        assert!(matches!(r, Err(StoreError::Conflict)), "{r:?}");
        let mut seen = Some(vec![]);
        s.read(&mut |tx| {
            seen = tx.get(Table::Blob, b"a")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, None, "a conflicted transaction never commits");

        // Read: converted error -> Conflict.
        inject_conflicts(1);
        let r = s.read(&mut |tx| {
            tx.get(Table::Blob, b"a").map_err(|_| StoreError::Aborted)?;
            Ok(())
        });
        assert!(matches!(r, Err(StoreError::Conflict)), "{r:?}");

        // With an own retry budget the store re-runs the transaction and commits.
        let s2 = SqliteStore::open_with(
            &path,
            SqliteOptions {
                write_retries: 1,
                ..SqliteOptions::default()
            },
        )
        .unwrap();
        inject_conflicts(1);
        let mut calls = 0;
        s2.write(&mut |tx| {
            calls += 1;
            tx.put(Table::Blob, b"a", b"2")?;
            tx.get(Table::Blob, b"a").map_err(|_| StoreError::Aborted)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 2);
        inject_conflicts(0);
        let mut seen = None;
        s2.read(&mut |tx| {
            seen = tx.get(Table::Blob, b"a")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, Some(b"2".to_vec()));
    }

    fn pragma(c: &Connection, name: &str) -> String {
        c.query_row(&format!("PRAGMA {name}"), [], |r| {
            let v: rusqlite::types::Value = r.get(0)?;
            Ok(match v {
                rusqlite::types::Value::Integer(i) => i.to_string(),
                rusqlite::types::Value::Text(t) => t,
                other => format!("{other:?}"),
            })
        })
        .unwrap()
    }

    /// server.md S-5.2: pragmas on every connection (writer and readers).
    #[test]
    fn embedded_transactions_share_the_schema_and_roll_back_atomically() {
        let db = EmbeddedSqlite::open().unwrap();
        let write = |tx: &mut dyn WriteTx| {
            tx.put(Table::Blob, b"a", b"x")?;
            tx.add(Table::ChunkRef, b"a", 2)
        };
        db.write(&mut |tx| write(tx)).unwrap();
        assert!(
            db.write(&mut |tx| {
                tx.put(Table::Blob, b"a", b"y")?;
                tx.add(Table::ChunkRef, b"a", -2)?;
                Err(StoreError::Aborted)
            })
            .is_err()
        );
        db.read(&mut |tx| {
            assert_eq!(tx.get(Table::Blob, b"a")?, Some(b"x".to_vec()));
            assert_eq!(tx.counter(Table::ChunkRef, b"a")?, 2);
            Ok(())
        })
        .unwrap();
        let other = EmbeddedSqlite::open().unwrap();
        other
            .read(&mut |tx| {
                assert_eq!(tx.get(Table::Blob, b"a")?, None);
                assert_eq!(tx.counter(Table::ChunkRef, b"a")?, 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn pragmas_applied_on_every_connection() {
        let d = tempfile::tempdir().unwrap();
        let s = SqliteStore::open(d.path().join("meta.sqlite3")).unwrap();
        let check = |c: &Connection| {
            assert_eq!(pragma(c, "journal_mode"), "wal");
            assert_eq!(pragma(c, "synchronous"), "2", "FULL");
            assert_eq!(pragma(c, "busy_timeout"), "10000");
            assert_eq!(pragma(c, "foreign_keys"), "0");
            assert_eq!(pragma(c, "temp_store"), "2", "MEMORY");
            assert_eq!(pragma(c, "cache_size"), "-65536");
            assert_eq!(pragma(c, "wal_autocheckpoint"), "1000");
        };
        check(&s.lock_writer());
        let readers = s.readers.lock().unwrap();
        assert_eq!(readers.len(), 4, "S-5.4: 4 readers");
        for r in readers.iter() {
            check(r);
            assert_eq!(pragma(r, "query_only"), "1");
        }
    }

    /// server.md S-5.3: every table is `(k BLOB PRIMARY KEY, v BLOB | n INTEGER)`,
    /// STRICT, WITHOUT ROWID.
    #[test]
    fn schema_shape() {
        let d = tempfile::tempdir().unwrap();
        let s = SqliteStore::open(d.path().join("meta.sqlite3")).unwrap();
        let c = s.lock_writer();
        for t in Table::ALL {
            let (strict, wr): (i64, i64) = c
                .query_row(
                    "SELECT strict, wr FROM pragma_table_list WHERE name = ?1",
                    [t.name()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((strict, wr), (1, 1), "{} STRICT, WITHOUT ROWID", t.name());
            let mut st = c
                .prepare(
                    "SELECT name, type, \"notnull\", pk FROM pragma_table_info(?1) ORDER BY cid",
                )
                .unwrap();
            let cols: Vec<(String, String, i64, i64)> = st
                .query_map([t.name()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let want_val = match t.kind() {
                TableKind::Map => ("v".to_string(), "BLOB".to_string(), 1, 0),
                TableKind::Counter => ("n".to_string(), "INTEGER".to_string(), 1, 0),
            };
            assert_eq!(
                cols,
                vec![("k".to_string(), "BLOB".to_string(), 1, 1), want_val],
                "{}",
                t.name()
            );
        }
        let v: i64 = c
            .query_row("SELECT version FROM _schema", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    /// A transaction left open on the writer (e.g. by a crash mid-closure) is rolled back
    /// before the next one starts.
    #[test]
    fn stale_open_transaction_is_rolled_back() {
        let d = tempfile::tempdir().unwrap();
        let s = SqliteStore::open(d.path().join("meta.sqlite3")).unwrap();
        {
            let c = s.lock_writer();
            c.execute_batch(
                "BEGIN IMMEDIATE; INSERT INTO \"blob_delete\" (k, v) VALUES (x'01', x'a0');",
            )
            .unwrap();
            assert!(!c.is_autocommit());
        }
        s.write(&mut |tx| tx.put(Table::BlobDelete, b"\x02", &[0xa0]))
            .unwrap();
        let mut seen = Vec::new();
        s.read(&mut |tx| {
            seen = tx.scan(Table::BlobDelete, KeyRange::all(), 10, Dir::Asc)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, vec![(vec![2u8], vec![0xa0])]);
    }
}
