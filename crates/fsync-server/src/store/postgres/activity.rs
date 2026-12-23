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
