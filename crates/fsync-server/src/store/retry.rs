use super::StoreError;
use crate::runtime::Instant;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// If two replicas always start in the same commit window, the faster one
/// can win every time. After a short run of local wins offer its peer one
/// window. Only contended counter writes use this. The wait happens before
/// opening a transaction, without occupying a blocking thread.
#[derive(Default)]
pub(super) struct Schedule {
    #[cfg(feature = "foundationdb")]
    wins: u8,
    #[cfg(feature = "foundationdb")]
    resume: Option<Instant>,
}

pub(super) type Queue = Arc<Mutex<Schedule>>;
pub(super) type Turn = OwnedMutexGuard<Schedule>;

// All retries share one queueing budget, including time in the local queue.
const LOCK_BUDGET: Duration = Duration::from_secs(4);

#[derive(Clone, Copy)]
pub(crate) enum WriteBudget {
    Once,
    Standard,
    /// After the usual retries, keep trying a narrowed optimistic
    /// transaction only until this deadline, shared across all its pages.
    Reconnect(Instant),
}

impl WriteBudget {
    pub(super) fn expired(self, attempt: u32) -> bool {
        attempt > super::WRITE_RETRIES
            && matches!(self, Self::Reconnect(until) if Instant::now() >= until)
    }
}

/// Hints carried across retries of exactly one callback. Never reuse them
/// for another request. These process-local queues reduce contention only.
/// Database transactions still enforce all cross-replica invariants.
#[derive(Default)]
pub struct WriteRetry {
    // A successful staging transaction can outlive a rejected publication.
    // Only the original request can reuse it, with a fresh ticket check.
    #[cfg(feature = "foundationdb")]
    pub(super) staged: std::collections::HashMap<blake3::Hash, ([u8; 16], i64)>,
    pub(super) needed: BTreeMap<i64, bool>,
    /// The last attempt stopped at a busy local queue, before reaching the database.
    #[cfg(feature = "foundationdb")]
    pub(super) local_miss: bool,
    local: Option<Queue>,
    turn: Option<Turn>,
    /// The PostgreSQL guard that selected this queue must exclude its successor.
    pub(super) exclusive_guard: bool,
    pub(super) local_wait: Duration,
    until: Option<Instant>,
}

impl WriteRetry {
    pub(super) fn queue(&mut self, gate: Queue) {
        self.until
            .get_or_insert_with(|| Instant::now() + LOCK_BUDGET);
        self.local = Some(gate);
    }

    #[cfg(feature = "foundationdb")]
    pub(super) fn queued(&self) -> bool {
        self.local.is_some()
    }

    /// A local FIFO queue can have one active writer per replica.
    /// A counter can therefore conflict several times even with perfect
    /// local scheduling. Use the queue's wall-clock budget, with small
    /// jitter between turns. Never expand a caller's explicit zero budget.
    pub(super) fn delay(
        &self,
        attempt: u32,
        budget: WriteBudget,
        prepared: bool,
    ) -> Option<Duration> {
        if matches!(budget, WriteBudget::Once) {
            return None;
        }
        #[cfg(feature = "foundationdb")]
        if self.queued() && !self.contended() {
            let left = self.remaining().ok()?;
            return (attempt < 32).then(|| super::write_backoff(attempt.min(3)).min(left));
        }
        if attempt < super::WRITE_RETRIES {
            return Some(super::write_backoff(attempt));
        }
        // Only a conflict after the callback completed can extend a
        // reconnect. Never extend lock acquisition or a rejected callback.
        if let WriteBudget::Reconnect(until) = budget
            && prepared
            && !self.contended()
            && attempt < 32
        {
            let left = until.checked_duration_since(Instant::now())?;
            let delay = super::write_backoff(5);
            return (delay < left).then_some(delay);
        }
        None
    }

    pub(super) fn remaining(&self) -> Result<Duration, StoreError> {
        self.until.map_or(Ok(LOCK_BUDGET), |until| {
            until
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(StoreError::Conflict)
        })
    }

    pub(super) async fn enter(&mut self) -> Result<(), StoreError> {
        let Some(lock) = self.local.clone() else {
            return Ok(());
        };
        let start = Instant::now();
        let guard = tokio::time::timeout(self.remaining()?, lock.lock_owned())
            .await
            .map_err(|_| StoreError::Conflict)?;
        #[cfg(feature = "foundationdb")]
        if let Some(resume) = guard.resume {
            tokio::time::sleep_until(resume.into()).await;
            self.remaining()?;
        }
        self.local_wait = start.elapsed();
        self.turn = Some(guard);
        Ok(())
    }

    pub(super) fn release_turn(&mut self) {
        self.turn = None;
    }

    #[cfg(feature = "foundationdb")]
    pub(super) fn completed(&mut self, elapsed: Duration, ok: bool) {
        let Some(mut gate) = self.turn.take() else {
            return;
        };
        if self.contended() {
            return;
        }
        gate.resume = None;
        if !ok {
            gate.wins = 0;
            return;
        }
        gate.wins += 1;
        if gate.wins >= 4 {
            gate.wins = 0;
            gate.resume = Some(
                Instant::now() + elapsed.clamp(Duration::from_millis(1), Duration::from_millis(25)),
            );
        }
    }

    pub(super) fn contended(&self) -> bool {
        !self.needed.is_empty()
    }
}
