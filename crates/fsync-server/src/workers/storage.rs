//! Storage and space workers (server.md S-12.1, S-12.2): `Reservations`, `Purge`,
//! `Retention`, `Truncation`, `PendingManifests`, `ManifestDrops`, `StagedChunks`, `Gc`,
//! `BlobDeletes`.
//!
//! The scheduler ([`super::Workers`]) calls [`run`] for every worker it does not
//! implement itself. Every decision reads the server `Clock`; each unit of work is one
//! transaction; every worker is idempotent and crash-safe (re-running continues).

mod sweep;
use sweep::{ChunkIndex, sweep_chunks};
mod purge;
mod truncation;

use std::ops::Bound;

use crate::blob::BlobKey;
use crate::clock::{DAY, Ms};
use crate::domain::manifests::{DropStep, drop_manifest_step, enqueue_drop};
use crate::domain::quota::release_reservation;
use crate::domain::retention::retention_page;
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::tables;
use crate::store::{Dir, KeyRange, run_read, run_write};

pub use purge::{PURGE_AFTER_MS, purge_space};
pub use truncation::{CHECKPOINT_WINDOW_MS, DEVICE_ACTIVITY_MS, truncate_space, truncation_point};

use super::Worker;

/// Unreferenced staged chunk and pending manifest lifetime: 7 days (spec 10.1, 10.4).
pub const STAGED_TTL_MS: Ms = 7 * DAY;
/// GC grace period: 30 days (spec 10.4).
pub const GC_GRACE_MS: Ms = 30 * DAY;
/// Rows examined per transaction.
pub const BATCH: usize = 1_000;

/// Runs one storage/space worker to completion; returns the units of work done.
pub async fn run(state: &AppState, w: Worker) -> Result<u64, ApiError> {
    match w {
        Worker::Reservations => expire_reservations(state).await,
        Worker::Purge => purge::run(state).await,
        Worker::Retention => run_retention(state).await,
        Worker::Truncation => truncation::run(state).await,
        Worker::PendingManifests => expire_pending_manifests(state).await,
        Worker::ManifestDrops => run_manifest_drops(state).await,
        Worker::StagedChunks => expire_staged_chunks(state).await,
        Worker::Gc => run_gc(state).await,
        Worker::BlobDeletes => run_blob_deletes(state).await,
        Worker::Resets | Worker::NamespaceRefresh | Worker::Housekeeping => Ok(0),
    }
}

/// Key range of an index whose first component is a time, for times `<= t`.
fn upto(end: &[u8]) -> KeyRange<'_> {
    KeyRange::new(Bound::Unbounded, Bound::Excluded(end))
}

/// Keep at most one page, regardless of the number of spaces on the server.
#[derive(Default)]
struct ActiveSpaces {
    after: Option<Vec<u8>>,
    pending: std::vec::IntoIter<[u8; 16]>,
    complete: bool,
}

impl ActiveSpaces {
    async fn next(&mut self, state: &AppState) -> Result<Option<[u8; 16]>, ApiError> {
        loop {
            if let Some(s) = self.pending.next() {
                return Ok(Some(s));
            }
            if self.complete {
                return Ok(None);
            }
            let start = self.after.take();
            let (page, after, complete) = run_read(state.meta.clone(), move |tx| {
                let r = match &start {
                    Some(a) => KeyRange::after(a),
                    None => KeyRange::all(),
                };
                let rows = tables::space::T.scan(tx, r, BATCH, Dir::Asc)?;
                let complete = rows.len() < BATCH;
                let after = rows.last().map(|(k, _)| k.clone());
                let mut page = Vec::new();
                for (k, row) in rows {
                    if row.status == "active" {
                        page.push(tables::space::decode_key(&k)?.space_id);
                    }
                }
                Ok::<_, ApiError>((page, after, complete))
            })
            .await?;
            self.pending = page.into_iter();
            self.after = after;
            self.complete = complete;
        }
    }
}

/// Reservations (S-12.1; spec 11.2 "24-hour expiry"): every reservation whose
/// `expires_ms <= now` releases `bytes - consumed` and is deleted.
pub async fn expire_reservations(state: &AppState) -> Result<u64, ApiError> {
    use tables::{reservation, reservation_expiry};
    Ok(crate::store::deadlines::drain_index(
        &state.meta,
        reservation_expiry::T,
        reservation_expiry::prefix1(state.now_ms().saturating_add(1)),
        8,
        reservation_expiry::decode_key,
        |d| [(reservation::TABLE, reservation::key(&d.reservation_id))],
        |tx, d| {
            let id = &d.reservation_id;
            if let Some(row) = reservation::T.get(tx, &reservation::key(id))?
                && row.expires_ms == d.expires_ms
            {
                release_reservation(tx, id, &row)?;
                return Ok(true);
            }
            Ok(false)
        },
    )
    .await?)
}

/// Retention (S-9.6.4) for every active space: pages until the space's pass wraps.
pub async fn run_retention(state: &AppState) -> Result<u64, ApiError> {
    let mut removed = 0u64;
    let mut spaces = ActiveSpaces::default();
    while let Some(s) = spaces.next(state).await? {
        loop {
            let st = state.clone();
            let page = run_write(state.meta.clone(), move |tx| {
                let now = st.now_ms();
                Ok::<_, ApiError>(retention_page(&st, tx, &s, now)?)
            })
            .await?;
            removed += page.removed;
            if page.wrapped {
                break;
            }
        }
    }
    if removed > 0 {
        state.kicks.kick(Worker::ManifestDrops);
    }
    Ok(removed)
}

/// PendingManifests (S-12.1; spec 10.4 "A pending manifest that is not made live within
/// 7 days is removed and its edges rolled back"): `mstate_pending` rows with
/// `created_ms + 7 d <= now`, not live and unreferenced → `manifest_drop`. A pending
/// manifest that is an edge of another manifest stays (SI-12); it is dropped through the
/// cascade when its last parent goes.
pub async fn expire_pending_manifests(state: &AppState) -> Result<u64, ApiError> {
    use tables::{chunk_ref, manifest_drop, mroot, mstate, mstate_pending};
    let now = state.now_ms();
    let total = crate::store::deadlines::drain_index(
        &state.meta,
        mstate_pending::T,
        mstate_pending::prefix1(now.saturating_sub(STAGED_TTL_MS).saturating_add(1)),
        8,
        mstate_pending::decode_key,
        |d| {
            [
                (mstate::TABLE, mstate::key(&d.owner, &d.manifest_id)),
                (chunk_ref::TABLE, chunk_ref::key(&d.owner, &d.manifest_id)),
                (mroot::TABLE, mroot::key(&d.owner, &d.manifest_id)),
                (
                    manifest_drop::TABLE,
                    manifest_drop::key(&d.owner, &d.manifest_id),
                ),
            ]
        },
        move |tx, d| {
            let (owner, manifest) = (&d.owner, &d.manifest_id);
            let Some(st) = mstate::T.get(tx, &mstate::key(owner, manifest))? else {
                return Ok(false);
            };
            if st.live
                || st.created_ms != d.created_ms
                || chunk_ref::T.get(tx, &chunk_ref::key(owner, manifest))? > 0
                || mroot::T.get(tx, &mroot::key(owner, manifest))? > 0
            {
                return Ok(false);
            }
            enqueue_drop(tx, owner, manifest, now)
        },
    )
    .await?;
    if total > 0 {
        run_manifest_drops(state).await?;
    }
    Ok(total)
}

/// ManifestDrops (S-9.4.5): processes `manifest_drop` until the queue is empty
/// (cascades add rows while it runs). Returns the number of drop transactions.
pub async fn run_manifest_drops(state: &AppState) -> Result<u64, ApiError> {
    let mut total = 0u64;
    let mut failure = None;
    let mut after: Option<Vec<u8>> = None;
    let mut changed = false;
    loop {
        let cursor = after.take();
        let queued = run_read(state.meta.clone(), move |tx| {
            let range = cursor
                .as_deref()
                .map_or_else(KeyRange::all, KeyRange::after);
            tables::manifest_drop::T.scan_keys(tx, range, BATCH, Dir::Asc)
        })
        .await?;
        if queued.is_empty() {
            // A cascade may have inserted a new key before the cursor.
            // Only wrap while making progress, so a bad record cannot spin.
            if changed {
                changed = false;
                continue;
            }
            return failure.map_or(Ok(total), Err);
        }
        after = queued.last().cloned();
        for k in queued {
            let key = match tables::manifest_drop::decode_key(&k) {
                Ok(key) => key,
                Err(e) => {
                    failure.get_or_insert_with(|| ApiError::from(e));
                    continue;
                }
            };
            loop {
                let now = state.now_ms();
                let (o, m) = (key.owner, key.manifest_id);
                let step = run_write(state.meta.clone(), move |tx| {
                    drop_manifest_step(tx, &o, &m, now)
                })
                .await;
                match step {
                    Ok(step) => {
                        total += 1;
                        changed |= step != DropStep::Absent;
                        if !matches!(step, DropStep::Progress(_)) {
                            break;
                        }
                    }
                    Err(e @ (crate::StoreError::Corrupt { .. } | crate::StoreError::Conflict)) => {
                        failure.get_or_insert_with(|| ApiError::from(e));
                        break;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
}

/// StagedChunks (S-12.1).
pub async fn expire_staged_chunks(state: &AppState) -> Result<u64, ApiError> {
    sweep_chunks(state, ChunkIndex::Staged).await
}

/// Gc (S-12.1): marked chunks past the 30-day grace.
pub async fn run_gc(state: &AppState) -> Result<u64, ApiError> {
    sweep_chunks(state, ChunkIndex::Deleted).await
}

/// BlobDeletes (S-12.1): for each `blob_delete[C]`, under the stripe lock, re-check
/// that no `blob[C]` row came back (a concurrent upload), delete the file, then the queue
/// row. Runs until the queue is empty.
pub async fn run_blob_deletes(state: &AppState) -> Result<u64, ApiError> {
    if state.blobs.shared() {
        return crate::domain::objects::reap(
            state.meta.clone(),
            state.blobs.clone(),
            state.now_ms(),
        )
        .await;
    }
    let mut total = 0u64;
    let mut after: Option<Vec<u8>> = None;
    let mut failure = None;

    loop {
        let cursor = after.take();
        let wrapped = cursor.is_none();
        let keys = run_read(state.meta.clone(), move |tx| {
            let range = cursor
                .as_deref()
                .map_or_else(KeyRange::all, KeyRange::after);
            tables::blob_delete::T.scan_keys(tx, range, BATCH, Dir::Asc)
        })
        .await?;
        if keys.is_empty() {
            if let Some(error) = failure {
                return Err(error);
            }
            if !wrapped {
                continue;
            }
            return Ok(total);
        }
        after = keys.last().cloned();

        for page in keys.chunks(16) {
            let mut chunks = Vec::with_capacity(page.len());
            for key in page {
                match tables::blob_delete::decode_key(key) {
                    Ok(k) => chunks.push(k.chunk_id),
                    Err(e) => {
                        failure.get_or_insert_with(|| ApiError::from(e));
                    }
                }
            }
            if !chunks.is_empty() {
                let (n, err) = delete_files(state, chunks).await?;
                total += n;
                if failure.is_none() {
                    failure = err;
                }
            }
        }
    }
}

/// Keep the stripes through the acknowledgement. Even after an ambiguous
/// error on disk, another upload cannot slip between the last metadata
/// check and a DELETE. Only successful or already revived rows leave the
/// queue. The next pass checks failures again from the beginning.
async fn delete_files(
    state: &AppState,
    ids: Vec<[u8; 32]>,
) -> Result<(u64, Option<ApiError>), ApiError> {
    use crate::store::Table;
    let _guards = state.chunk_locks.lock_many(&ids).await;
    let check = ids.clone();
    let candidates = run_read(state.meta.clone(), move |tx| {
        tx.prefetch(&mut check.iter().map(|c| (Table::Blob, tables::blob::key(c))))?;
        check
            .iter()
            .map(|c| tables::blob::T.exists(tx, &tables::blob::key(c)))
            .collect::<Result<Vec<_>, _>>()
    })
    .await?;
    let results = futures_util::future::join_all(ids.iter().copied().zip(candidates).map(
        |(c, revived)| async move {
            if !revived {
                state.blobs.delete(BlobKey(c)).await?;
            }
            Ok::<_, crate::BlobError>((c, !revived))
        },
    ))
    .await;
    let mut error = None;
    let mut deleted = 0;
    let mut finished = vec![];
    for result in results {
        match result {
            Ok((c, removed)) => {
                deleted += u64::from(removed);
                finished.push((Table::BlobDelete, tables::blob_delete::key(&c)));
            }
            Err(e) if error.is_none() => error = Some(ApiError::from(e)),
            Err(_) => {}
        }
    }
    if !finished.is_empty() {
        run_write(state.meta.clone(), move |tx| {
            tx.prepare_writes(&mut finished.iter().cloned())?;
            for (_, k) in &finished {
                tables::blob_delete::T.delete(tx, k)?;
            }
            Ok::<_, ApiError>(())
        })
        .await?;
    }
    Ok((deleted, error))
}
