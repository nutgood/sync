//! Per-process diagnostics. Counters never participate in admission, retries
//! or leader election. No transaction keys, account ids or SQL are recorded.
use super::{Locks, PostgresStore, StoreError, Table};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Totals {
    pub attempts: AtomicU64,
    pub commits: AtomicU64,
    pub failures: AtomicU64,
    pub conflicts: AtomicU64,
    pub retries: AtomicU64,
    pub wait_us: AtomicU64,
    pub write_us: AtomicU64,
    pub pool_us: AtomicU64,
    pub checkouts: AtomicU64,
    pub timeouts: AtomicU64,
    pub escalations: AtomicU64,
    tables: Vec<AtomicU64>,
}

fn micros(d: Duration) -> u64 {
    d.as_micros().try_into().unwrap_or(u64::MAX)
}

impl Totals {
    pub fn new() -> Self {
        Self {
            tables: (0..=Table::ALL.len()).map(|_| AtomicU64::new(0)).collect(),
            ..Self::default()
        }
    }

    fn table(&self, t: Table) -> &AtomicU64 {
        &self.tables[usize::from(t.id())]
    }

    pub fn checkout(&self, elapsed: Duration, ok: bool) {
        self.checkouts.fetch_add(1, Relaxed);
        self.pool_us.fetch_add(micros(elapsed), Relaxed);
        if !ok {
            self.timeouts.fetch_add(1, Relaxed);
        }
    }

    pub fn queued(&self, wait: Duration) {
        self.retries.fetch_add(1, Relaxed);
        self.wait_us.fetch_add(micros(wait), Relaxed);
    }

    pub fn locked(&self, locks: &Locks) {
        if let Some(t) = locks.contested() {
            self.table(t).fetch_add(1, Relaxed);
        }
        if locks.covers_table() {
            self.escalations.fetch_add(1, Relaxed);
        }
    }

    pub fn finished(&self, elapsed: Duration, outcome: &Result<(), StoreError>) {
        self.attempts.fetch_add(1, Relaxed);
        self.write_us.fetch_add(micros(elapsed), Relaxed);
        let counter = match outcome {
            Ok(()) => &self.commits,
            Err(StoreError::Conflict) => &self.conflicts,
            Err(StoreError::Aborted) => return,
            Err(_) => &self.failures,
        };
        counter.fetch_add(1, Relaxed);
    }
}

/// Totals since this API process started. A rejected domain operation can
/// abort a transaction intentionally and does not count as a database error.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DatabaseActivity {
    pub attempts: u64,
    pub commits: u64,
    pub failures: u64,
    pub conflicts: u64,
    pub retries: u64,
    pub wait_us: u64,
    pub write_us: u64,
    pub pool_us: u64,
    pub checkouts: u64,
    pub timeouts: u64,
    pub table_writes: u64,
    pub conflicts_by_table: BTreeMap<String, u64>,
    pub open: u32,
    pub idle: u32,
    pub capacity: u32,
}

impl PostgresStore {
    pub fn activity(&self) -> DatabaseActivity {
        let t = &self.totals;
        let pool = self.pool.as_ref().expect("live pool");
        let state = pool.state();
        let mut conflicts_by_table = BTreeMap::new();
        for &table in Table::ALL {
            let n = t.table(table).load(Relaxed);
            if n > 0 {
                conflicts_by_table.insert(table.name().to_owned(), n);
            }
        }
        DatabaseActivity {
            attempts: t.attempts.load(Relaxed),
            commits: t.commits.load(Relaxed),
            failures: t.failures.load(Relaxed),
            conflicts: t.conflicts.load(Relaxed),
            retries: t.retries.load(Relaxed),
            wait_us: t.wait_us.load(Relaxed),
            write_us: t.write_us.load(Relaxed),
            pool_us: t.pool_us.load(Relaxed),
            checkouts: t.checkouts.load(Relaxed),
            timeouts: t.timeouts.load(Relaxed),
            table_writes: t.escalations.load(Relaxed),
            conflicts_by_table,
            open: state.connections,
            idle: state.idle_connections,
            capacity: pool.max_size(),
        }
    }
}

impl PostgresStore {
    /// Reports are advisory and disposable. Never wait in the pool queue for one.
    pub(crate) fn report(&self, pid: i32, sample: &str) -> super::Result<()> {
        use super::pool::Query;
        if self.standby.suspect() {
            return Ok(());
        }
        if let Some(mut conn) = self.pool.as_ref().expect("live pool").try_get() {
            conn.execute(
                "WITH expired AS (
                  DELETE FROM fsync_replica_stats
                  WHERE pid<>$1 AND reported < statement_timestamp() - interval '5 minutes'
                )
                INSERT INTO fsync_replica_stats(pid, reported, sample) VALUES ($1,clock_timestamp(),$2)
                ON CONFLICT(pid) DO UPDATE SET reported=excluded.reported,sample=excluded.sample",
                &[&pid,&sample],
            )?;
        }
        Ok(())
    }

    /// Read pg_locks only for an explicit operator request. A dead node's
    /// last report is excluded as soon as its admission lock disappears.
    pub(crate) fn replicas(&self, local: i32) -> super::Result<Vec<crate::Replica>> {
        use super::pool::Query;
        self.get()?.query(
            "WITH nodes AS (
                SELECT pid, bool_or(objid=3) AS leader
                FROM pg_catalog.pg_locks
                WHERE locktype='advisory' AND granted AND objsubid=2
                  AND classid=65109 AND objid IN (2,3)
                  AND database=(SELECT oid FROM pg_catalog.pg_database WHERE datname=current_database())
                GROUP BY pid HAVING bool_or(objid=2)
            )
            SELECT n.pid, n.leader,
              (extract(epoch FROM clock_timestamp()-s.reported)*1000)::bigint, s.sample
            FROM nodes n LEFT JOIN fsync_replica_stats s USING(pid)
            ORDER BY n.pid",
            &[],
        )?.into_iter().map(|row| {
            let id: i32 = row.try_get(0).map_err(super::db_error)?;
            let age_ms: Option<i64> = row.try_get(2).map_err(super::db_error)?;
            let body: Option<&str> = row.try_get(3).map_err(super::db_error)?;
            Ok(crate::Replica {
                id,
                local: local == id,
                leader: row.try_get(1).map_err(super::db_error)?,
                age_ms: age_ms.map(|n| n.max(0)),
                sample: body.and_then(|s| serde_json::from_str(s).ok()),
            })
        }).collect()
    }
}
