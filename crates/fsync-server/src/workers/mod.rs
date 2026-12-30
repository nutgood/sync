//! Background workers (server.md S-12).
//!
//! [`Workers`] runs each [`Worker`] once on demand (`run`, `run_all_once` in enum order,
//! each to completion) and, when `workers.enabled`, periodically on its own interval
//! ([`Workers::spawn_periodic`]); [`Workers::kick`] wakes a worker's loop early. Every
//! decision uses the server `Clock`; only the scheduling ticks use `tokio::time`. Each
//! unit of work is one transaction; workers are idempotent and crash-safe.
//!
//! This module owns the scheduler and the account/session/namespace workers (`Resets`,
//! `Housekeeping`, `NamespaceRefresh`). The storage and space workers (`Reservations`,
//! `Purge`, `Retention`, `Truncation`, `PendingManifests`, `ManifestDrops`,
//! `StagedChunks`, `Gc`, `BlobDeletes`) are implemented in [`storage`].

pub mod storage;

use std::time::Duration;

use tokio::sync::Notify;

use crate::clock::Ms;
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::{deadlines::expire, tables};

/// The workers of S-12.1, in `run_all_once` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Worker {
    Reservations,
    Resets,
    Purge,
    Retention,
    Truncation,
    PendingManifests,
    ManifestDrops,
    StagedChunks,
    Gc,
    BlobDeletes,
    StorageMoves,
    NativeFiles,
    SharedReferences,
    NamespaceRefresh,
    Housekeeping,
}

impl Worker {
    pub const ALL: [Worker; 15] = [
        Worker::Reservations,
        Worker::Resets,
        Worker::Purge,
        Worker::Retention,
        Worker::Truncation,
        Worker::PendingManifests,
        Worker::ManifestDrops,
        Worker::StagedChunks,
        Worker::Gc,
        Worker::BlobDeletes,
        Worker::StorageMoves,
        Worker::NativeFiles,
        Worker::SharedReferences,
        Worker::NamespaceRefresh,
        Worker::Housekeeping,
    ];

    fn index(self) -> usize {
        Worker::ALL.iter().position(|w| *w == self).unwrap_or(0)
    }

    /// Periodic interval (S-12.1 table).
    pub fn interval(self) -> Duration {
        match self {
            Worker::Reservations | Worker::Resets => Duration::from_secs(60),
            Worker::ManifestDrops => Duration::from_secs(10),
            Worker::BlobDeletes => Duration::from_secs(60),
            Worker::NativeFiles | Worker::SharedReferences => Duration::from_secs(5),
            Worker::StorageMoves => Duration::from_secs(15),
            Worker::Housekeeping => Duration::from_secs(300),
            _ => Duration::from_secs(3600),
        }
    }

    // The initial pass runs immediately. Spread subsequent checks across
    // the minute so the minute, ten-second and fifteen-second workers do
    // not all open database transactions together. Kicks keep their place.
    fn timer(self) -> tokio::time::Interval {
        let delay = match self {
            Worker::Reservations => Duration::from_secs(7),
            Worker::Resets => Duration::from_secs(27),
            Worker::BlobDeletes => Duration::from_secs(47),
            Worker::ManifestDrops => Duration::from_secs(3),
            _ => self.interval(),
        };
        let mut timer =
            tokio::time::interval_at(tokio::time::Instant::now() + delay, self.interval());
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        timer
    }

    pub fn name(self) -> &'static str {
        match self {
            Worker::Reservations => "reservations",
            Worker::Resets => "resets",
            Worker::Purge => "purge",
            Worker::Retention => "retention",
            Worker::Truncation => "truncation",
            Worker::PendingManifests => "pending_manifests",
            Worker::ManifestDrops => "manifest_drops",
            Worker::StagedChunks => "staged_chunks",
            Worker::Gc => "gc",
            Worker::BlobDeletes => "blob_deletes",
            Worker::StorageMoves => "storage_moves",
            Worker::NativeFiles => "native_files",
            Worker::SharedReferences => "shared_references",
            Worker::NamespaceRefresh => "namespace_refresh",
            Worker::Housekeeping => "housekeeping",
        }
    }
}

/// Units of work done, per worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkReport {
    pub done: Vec<(Worker, u64)>,
}

impl WorkReport {
    /// Units done by `w`.
    pub fn count(&self, w: Worker) -> u64 {
        self.done
            .iter()
            .filter(|(x, _)| *x == w)
            .map(|(_, n)| n)
            .sum()
    }
}

/// One wake-up handle per worker.
pub struct Kicks([Notify; Worker::ALL.len()]);

impl Default for Kicks {
    fn default() -> Self {
        Kicks(std::array::from_fn(|_| Notify::new()))
    }
}

impl Kicks {
    pub fn kick(&self, w: Worker) {
        self.0[w.index()].notify_one();
    }

    pub(crate) async fn wait(&self, w: Worker) {
        self.0[w.index()].notified().await;
    }
}

/// The scheduler (cheap to clone).
#[derive(Clone)]
pub struct Workers {
    state: AppState,
}

impl Workers {
    pub fn new(state: AppState) -> Self {
        Workers { state }
    }

    /// Runs every worker once, in enum order, each to completion (S-12.1).
    pub async fn run_all_once(&self) -> Result<WorkReport, ApiError> {
        let mut r = WorkReport::default();
        let mut failure = None;
        for w in Worker::ALL {
            match self.run(w).await {
                Ok(one) => r.done.extend(one.done),
                Err(error) => {
                    tracing::warn!(worker = w.name(), "maintenance pass failed");
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(r), Err)
    }

    /// Runs one worker to completion.
    pub async fn run(&self, w: Worker) -> Result<WorkReport, ApiError> {
        crate::store::maintenance(self.run_pass(w)).await
    }

    async fn run_pass(&self, w: Worker) -> Result<WorkReport, ApiError> {
        let n = match w {
            Worker::Resets => crate::domain::accounts::run_resets(&self.state).await?,
            Worker::NamespaceRefresh => crate::nsmanifest::run_refresh_worker(&self.state).await?,
            Worker::Housekeeping => housekeeping(&self.state).await?,
            Worker::SharedReferences => crate::domain::references::maintain(&self.state).await?,
            other => storage::run(&self.state, other).await?,
        };
        Ok(WorkReport { done: vec![(w, n)] })
    }

    /// Wakes `w`'s periodic loop early.
    pub fn kick(&self, w: Worker) {
        self.state.kicks.kick(w);
    }

    /// Spawns the periodic loops (only when `workers.enabled`, S-1.3). Each worker runs on
    /// its interval or when kicked; failures are logged and retried next tick.
    pub fn spawn_periodic(&self) -> Vec<tokio::task::JoinHandle<()>> {
        Worker::ALL
            .iter()
            .map(|&w| {
                let me = self.clone();
                // Passes over slow storage overlap instead of taking turns.
                #[cfg(not(target_arch = "wasm32"))]
                if w == Worker::NativeFiles {
                    return tokio::spawn(crate::pools::native::serve(me.state));
                }
                tokio::spawn(async move {
                    let mut tick = w.timer();
                    loop {
                        if let Err(e) = me.run(w).await {
                            tracing::warn!(worker = w.name(), "worker failed: {e}");
                        }
                        tokio::select! {
                            _ = tick.tick() => {}
                            _ = me.state.kicks.wait(w) => {}
                        }
                    }
                })
            })
            .collect()
    }
}

/// Housekeeping (S-12.1): expired sessions, pending sessions older than 60 s, enrollments
/// expired for more than a day, idempotency records older than 24 h, expired leases; idle
/// rate-limit buckets and unused hub entries.
pub async fn housekeeping(state: &AppState) -> Result<u64, ApiError> {
    let mut total = 0u64;
    let now = state.now_ms();
    let db = &state.meta;
    // One damaged queue must not prevent other deadlines from firing.
    let mut failure = None;
    let mut record = |result: Result<u64, ApiError>| match result {
        Ok(n) => total += n,
        Err(e) => {
            failure.get_or_insert(e);
        }
    };
    record(
        expire(db, tables::session::T, now, |tx, k, s| {
            let th = tables::session::decode_key(k)?.token_hash;
            tables::session_by_device::T.delete(
                tx,
                &tables::session_by_device::key(&s.account_id, &s.device_id, &th),
            )
        })
        .await
        .map_err(ApiError::from),
    );
    record(
        expire(db, tables::pending_session::T, now, |_, _, _| Ok(()))
            .await
            .map_err(ApiError::from),
    );
    record(
        expire(db, tables::enrollment::T, now, |tx, k, e| {
            let id = tables::enrollment::decode_key(k)?.enrollment_id;
            tables::enrollment_by_account::T
                .delete(tx, &tables::enrollment_by_account::key(&e.account_id, &id))
        })
        .await
        .map_err(ApiError::from),
    );
    record(
        expire(db, tables::lease::T, now, |_, _, _| Ok(()))
            .await
            .map_err(ApiError::from),
    );
    record(
        crate::idempotency::sweep(db, now)
            .await
            .map_err(ApiError::from),
    );
    record(state.limits().sweep().await);
    failure.map_or(Ok(total), Err)
}

/// `true` when `at + ttl <= now` (shared expiry rule).
pub fn expired(at: Ms, ttl: Ms, now: Ms) -> bool {
    at.saturating_add(ttl) <= now
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn frequent_sweeps_keep_their_period_without_waking_together() {
        use tokio::time::Instant;
        let mut wakes = std::collections::BTreeMap::new();
        for worker in [
            Worker::Reservations,
            Worker::Resets,
            Worker::BlobDeletes,
            Worker::ManifestDrops,
            Worker::StorageMoves,
        ] {
            let start = Instant::now();
            let mut timer = worker.timer();
            let mut previous = start;
            for i in 0..120 / worker.interval().as_secs() {
                let wake = timer.tick().await;
                let gap = wake - previous;
                if i == 0 {
                    assert!(!gap.is_zero() && gap <= worker.interval());
                } else {
                    assert_eq!(gap, worker.interval());
                }
                let second = (wake - start).as_secs();
                assert_eq!(
                    wakes.insert(second, worker),
                    None,
                    "{worker:?} at {second}s"
                );
                previous = wake;
            }
        }
    }
}
