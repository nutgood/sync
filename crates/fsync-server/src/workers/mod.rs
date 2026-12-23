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

use crate::clock::{DAY, Ms};
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::tables::{self, MapTable};
use crate::store::{Dir, KeyRange, StoreError, WriteTx, run_write};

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
    NamespaceRefresh,
    Housekeeping,
}

impl Worker {
    pub const ALL: [Worker; 12] = [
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
            Worker::Housekeeping => Duration::from_secs(300),
            _ => Duration::from_secs(3600),
        }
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
pub struct Kicks([Notify; 12]);

impl Default for Kicks {
    fn default() -> Self {
        Kicks(std::array::from_fn(|_| Notify::new()))
    }
}

impl Kicks {
    pub fn kick(&self, w: Worker) {
        self.0[w.index()].notify_one();
    }

    async fn wait(&self, w: Worker) {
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
        for w in Worker::ALL {
            let one = self.run(w).await?;
            r.done.extend(one.done);
        }
        Ok(r)
    }

    /// Runs one worker to completion.
    pub async fn run(&self, w: Worker) -> Result<WorkReport, ApiError> {
        let n = match w {
            Worker::Resets => crate::domain::accounts::run_resets(&self.state).await?,
            Worker::NamespaceRefresh => crate::nsmanifest::run_refresh_worker(&self.state).await?,
            Worker::Housekeeping => housekeeping(&self.state).await?,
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
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(w.interval());
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            _ = tick.tick() => {}
                            _ = me.state.kicks.wait(w) => {}
                        }
                        if let Err(e) = me.run(w).await {
                            tracing::warn!(worker = w.name(), "worker failed: {e}");
                        }
                    }
                })
            })
            .collect()
    }
}

/// Rows examined per transaction by housekeeping.
const SWEEP_BATCH: usize = 1000;

/// Pages through a map table and, per page in one transaction, lets `f` delete the
/// expired rows (`f` returns whether it removed the row; the row itself is deleted here).
async fn sweep<V, F>(state: &AppState, t: MapTable<V>, f: F) -> Result<u64, ApiError>
where
    V: serde::Serialize + serde::de::DeserializeOwned + Send + 'static,
    F: Fn(&mut dyn WriteTx, &[u8], &V, Ms) -> Result<bool, StoreError>
        + Send
        + Sync
        + Copy
        + 'static,
{
    let mut after: Option<Vec<u8>> = None;
    let mut total = 0u64;
    loop {
        let now = state.now_ms();
        let start = after.clone();
        let (n, last, full) = run_write(state.meta.clone(), move |tx| {
            let r = match &start {
                Some(a) => KeyRange::after(a),
                None => KeyRange::all(),
            };
            let rows = t.scan(tx, r, SWEEP_BATCH, Dir::Asc)?;
            let mut n = 0u64;
            for (k, v) in &rows {
                if f(tx, k, v, now)? {
                    tx.delete(t.table, k)?;
                    n += 1;
                }
            }
            Ok::<_, ApiError>((
                n,
                rows.last().map(|(k, _)| k.clone()),
                rows.len() == SWEEP_BATCH,
            ))
        })
        .await?;
        total += n;
        match (last, full) {
            (Some(l), true) => after = Some(l),
            _ => break,
        }
    }
    Ok(total)
}

/// Housekeeping (S-12.1): expired sessions, pending sessions older than 60 s, enrollments
/// expired for more than a day, idempotency records older than 24 h, expired leases; idle
/// rate-limit buckets and unused hub entries.
pub async fn housekeeping(state: &AppState) -> Result<u64, ApiError> {
    let mut total = 0u64;
    total += sweep(state, tables::session::T, |tx, k, s, now| {
        if s.expires_ms > now {
            return Ok(false);
        }
        let th = tables::session::decode_key(k)?.token_hash;
        tables::session_by_device::T.delete(
            tx,
            &tables::session_by_device::key(&s.account_id, &s.device_id, &th),
        )?;
        Ok(true)
    })
    .await?;
    total += sweep(state, tables::pending_session::T, |_, _, p, now| {
        Ok(now - p.created_ms > crate::auth::session::PENDING_TTL_MS)
    })
    .await?;
    total += sweep(state, tables::enrollment::T, |tx, k, e, now| {
        if e.expires_ms + DAY > now {
            return Ok(false);
        }
        let id = tables::enrollment::decode_key(k)?.enrollment_id;
        tables::enrollment_by_account::T
            .delete(tx, &tables::enrollment_by_account::key(&e.account_id, &id))?;
        Ok(true)
    })
    .await?;
    total += sweep(state, tables::lease::T, |_, _, l, now| {
        Ok(l.expires_ms <= now)
    })
    .await?;
    loop {
        let now = state.now_ms();
        let n = run_write(state.meta.clone(), move |tx| {
            Ok::<_, ApiError>(crate::idempotency::sweep_tx(tx, now, SWEEP_BATCH)?)
        })
        .await?;
        total += n as u64;
        if n < SWEEP_BATCH {
            break;
        }
    }
    total += state.limits().sweep().await?;
    state.hub.sweep();
    Ok(total)
}

/// `true` when `at + ttl <= now` (shared expiry rule).
pub fn expired(at: Ms, ttl: Ms, now: Ms) -> bool {
    at.saturating_add(ttl) <= now
}
