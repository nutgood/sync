//! A client dropping a socket cannot make PostgreSQL abandon a local
//! commit. In synchronous mode its backend may still be waiting for a
//! standby. Avoid feeding more writes to replacement connections throughout
//! a long outage. Correctness must not depend on this overload protection.

use super::{PostgresStore, Result, StoreError};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Standby {
    // Only a successful probe can clear the generation it observed.
    interrupted: AtomicU64,
    next: Mutex<Option<Instant>>,
}

impl Standby {
    pub(super) fn suspect(&self) -> bool {
        self.interrupted.load(Ordering::Acquire) != 0
    }
}

impl PostgresStore {
    /// Check for stalled synchronous commits after interrupted writes. No
    /// query on the healthy path. Use a blocking thread, like `stats`.
    pub fn check_replication(&self) -> Result<()> {
        let health = &self.standby;
        let observed = health.interrupted.load(Ordering::Acquire);
        if observed == 0 {
            return Ok(());
        }
        let mut next = health
            .next
            .try_lock()
            .map_err(|_| StoreError::Interrupted)?;
        if next.is_some_and(|t| t > Instant::now()) {
            return Err(StoreError::Interrupted);
        }
        // One probe at a time. A timed-out probe also backs off, so a
        // disconnected pool cannot accumulate a queue of health checks.
        let first = next.is_none();
        *next = Some(Instant::now() + Duration::from_secs(1));
        if self.get()?.waiting_for_standby()? {
            if first {
                tracing::warn!(
                    "pausing PostgreSQL writes while a commit waits for synchronous replication"
                );
            }
            return Err(StoreError::Interrupted);
        }
        health
            .interrupted
            .compare_exchange(observed, 0, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| StoreError::Interrupted)?;
        if !first {
            tracing::info!("PostgreSQL writes resumed after replication check");
        }
        *next = None;
        Ok(())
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
