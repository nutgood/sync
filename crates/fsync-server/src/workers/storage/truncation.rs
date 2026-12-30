//! Truncation execution (server.md S-9.7.2, S-9.7.3; spec 6.7).
//!
//! For every space whose truncation point may have moved: compute the truncation point, delete log batches at or before
//! it (≤ 1,000 per transaction), uncharge their bytes, advance `oldest_seq`, then release
//! checkpoints that are no longer retained (unreferencing their manifests). Each transaction
//! runs under the space's sequencer (S-2.3) because it rewrites `space_head`. The sequencer
//! is free between them, so a long backlog does not hold up commits.
//!
//! [`next_visit`] derives from the same rows when that happens again. The last transaction
//! of a visit reads all of them and schedules the next one, so a concurrent checkpoint,
//! position or membership change either is seen here or finds the new schedule.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use fsync_proto::codec::Decode;
use fsync_proto::log::Batch;

use crate::clock::{DAY, Ms};
use crate::domain::manifests::{sub_clamped, unref_manifest};
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::deadlines::wake::{self, Queue, Task};
use crate::store::tables::{self, CheckpointRow, PositionRow, decode_row};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, Table, WriteTx};

use super::BATCH;

/// Verification window: 7 days after a checkpoint entry (spec 6.7).
pub const CHECKPOINT_WINDOW_MS: Ms = 7 * DAY;
/// Device activity window for the truncation floor: 90 days (spec 6.7).
pub const DEVICE_ACTIVITY_MS: Ms = 90 * DAY;

/// Every checkpoint that may allow truncation now or later: unreleased, without an
/// objection. Spec 6.7: "MUST NOT truncate behind a checkpoint that has an objection".
fn each_checkpoint(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    mut f: impl FnMut(&CheckpointRow),
) -> Result<(), StoreError> {
    let prefix = tables::checkpoint::prefix1(space);
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::checkpoint::T.scan(tx, r, BATCH, Dir::Asc)?;
        for (k, c) in &rows {
            if c.released {
                continue;
            }
            let n = tables::checkpoint::decode_key(k)?.keyring_n;
            let mut op = tables::objection::key(space, n, 0, &[0; 32]);
            op.truncate(20);
            let mut buf = Vec::new();
            if tables::objection::T
                .scan_keys(tx, KeyRange::prefix(&op, &mut buf), 1, Dir::Asc)?
                .is_empty()
            {
                f(c);
            }
        }
        if rows.len() < BATCH {
            return Ok(());
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
}

/// Every position presented in the last 90 days by a device of a current member.
fn each_position(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    now: Ms,
    mut f: impl FnMut(&PositionRow),
) -> Result<(), StoreError> {
    let prefix = tables::position::prefix1(space);
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::position::T.scan(tx, r, BATCH, Dir::Asc)?;
        for (_, p) in &rows {
            if p.at_ms >= now.saturating_sub(DEVICE_ACTIVITY_MS)
                && tables::member::T
                    .get(tx, &tables::member::key(space, &p.account_id))?
                    .is_some_and(|m| m.kind != "link")
            {
                f(p);
            }
        }
        if rows.len() < BATCH {
            return Ok(());
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
}

fn in_window(c: &CheckpointRow, now: Ms) -> bool {
    c.signed_ms.saturating_add(CHECKPOINT_WINDOW_MS) > now
}

/// The truncation point of S-9.7.2 at `now`: `min(ckpt_floor, dev_floor)`, where
/// `ckpt_floor` is the greatest `seq` of an unreleased checkpoint past its 7-day window
/// with no objection (none → no truncation), and `dev_floor` the least position presented
/// in the last 90 days by a device of a current member (none → unbounded). Never beyond
/// the head.
pub fn truncation_point(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    now: Ms,
) -> Result<Option<u64>, StoreError> {
    let mut ckpt_floor: Option<u64> = None;
    each_checkpoint(tx, space, |c| {
        if !in_window(c, now) {
            ckpt_floor = ckpt_floor.max(Some(c.seq));
        }
    })?;
    let Some(ckpt_floor) = ckpt_floor else {
        return Ok(None);
    };
    let mut t = ckpt_floor;
    each_position(tx, space, now, |p| t = t.min(p.seq))?;
    let head_seq = tables::space_head::T
        .get(tx, &tables::space_head::key(space))?
        .map_or(0, |h| h.seq);
    Ok(Some(t.min(head_seq)))
}

/// The next time [`truncation_point`] can reach `oldest_seq` without a new checkpoint,
/// position or membership change, or `None` if it takes one. Not after `now` if there is
/// something to truncate or release already.
///
/// A checkpoint waits for the end of its window, then for every active device behind
/// `oldest_seq`. The space is free once the last of those has been idle for 90 days. One
/// that keeps presenting the same position only leads to another look at that time.
fn next_visit(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    now: Ms,
) -> Result<Option<Ms>, StoreError> {
    if !tables::space::T
        .get(tx, &tables::space::key(space))?
        .is_some_and(|s| s.status == "active")
    {
        return Ok(None);
    }
    let Some(head) = tables::space_head::T.get(tx, &tables::space_head::key(space))? else {
        return Ok(None);
    };
    if !releasable(tx, space, head.oldest_seq)?.is_empty() {
        return Ok(Some(now));
    }
    let mut next: Option<Ms> = None;
    let mut ripe = false;
    each_checkpoint(tx, space, |c| {
        if c.seq < head.oldest_seq || head.seq < head.oldest_seq {
            // Everything up to this checkpoint is already gone.
        } else if in_window(c, now) {
            let ends = c.signed_ms.saturating_add(CHECKPOINT_WINDOW_MS);
            next = Some(next.map_or(ends, |n| n.min(ends)));
        } else {
            ripe = true;
        }
    })?;
    if ripe {
        let mut free = now;
        each_position(tx, space, now, |p| {
            if p.seq < head.oldest_seq {
                free = free.max(p.at_ms.saturating_add(DEVICE_ACTIVITY_MS + 1));
            }
        })?;
        next = Some(next.map_or(free, |n| n.min(free)));
    }
    Ok(next)
}

/// One truncation transaction: deletes up to [`BATCH`] log batches with `seq <= t`, with
/// their `devbatch` rows (never `log_head`), uncharges their bytes, and advances
/// `oldest_seq`. Returns `(batches deleted, more remain)`.
pub fn truncate_step(
    tx: &mut (impl WriteTx + ?Sized),
    space_id: &[u8; 16],
    now: Ms,
) -> Result<(u64, bool), StoreError> {
    let Some(space) = tables::space::T
        .get(tx, &tables::space::key(space_id))?
        .filter(|s| s.status == "active")
    else {
        return Ok((0, false));
    };
    let hk = tables::space_head::key(space_id);
    let Some(mut head) = tables::space_head::T.get(tx, &hk)? else {
        return Ok((0, false));
    };
    let Some(t) = truncation_point(tx, space_id, now)? else {
        return Ok((0, false));
    };
    if t < head.oldest_seq {
        return Ok((0, false));
    }
    let start = tables::log::prefix1(space_id);
    let end = tables::log::key(space_id, t);
    let rows = tables::log::T.scan_capped(
        tx,
        KeyRange::new(
            std::ops::Bound::Included(start.as_slice()),
            std::ops::Bound::Included(end.as_slice()),
        ),
        BATCH,
        Dir::Asc,
        16 << 20,
    )?;
    let sent = rows
        .iter()
        .map(|(_, row)| {
            let b = Batch::decode_canonical(&row.batch).ok()?;
            Some(tables::devbatch::key(
                space_id,
                &b.device_id.0,
                b.device_seq,
            ))
        })
        .collect::<Vec<_>>();
    tx.prefetch_for_update(
        &mut sent
            .iter()
            .flatten()
            .map(|dk| (Table::Devbatch, dk.clone())),
    )?;
    let mut last = None;
    for ((k, row), dk) in rows.iter().zip(&sent) {
        let seq = tables::log::decode_key(k)?.seq;
        let len = row.batch.len() as u64;
        sub_clamped(
            tx,
            tables::ns_used::T,
            &tables::ns_used::key(&space.owner, &space.namespace),
            len,
        )?;
        sub_clamped(
            tx,
            tables::writer_used::T,
            &tables::writer_used::key(space_id, &row.account_id),
            len,
        )?;
        if let Some(dk) = dk
            && tables::devbatch::T
                .get(tx, dk)?
                .is_some_and(|d| d.seq == seq)
        {
            tables::devbatch::T.delete(tx, dk)?;
        }
        tx.delete(crate::store::Table::Log, k)?;
        last = Some(seq);
    }
    // A byte-capped page may be short even though older records remain.
    let more = last.is_some_and(|seq| seq < t);
    let new_oldest = if more {
        last.map_or(head.oldest_seq, |s| s.saturating_add(1))
    } else {
        t.saturating_add(1)
    };
    if new_oldest > head.oldest_seq {
        head.oldest_seq = new_oldest;
        tables::space_head::T.put(tx, &hk, &head)?;
    }
    Ok((rows.len() as u64, more))
}

/// Checkpoints no longer retained (S-9.7.3): neither the newest of the space nor needed
/// to start reading at `oldest_seq`.
fn releasable(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    oldest_seq: u64,
) -> Result<Vec<(Vec<u8>, CheckpointRow)>, StoreError> {
    let prefix = tables::checkpoint::prefix1(space);
    let mut buf = Vec::new();
    let newest = tables::checkpoint::T
        .scan_keys(tx, KeyRange::prefix(&prefix, &mut buf), 1, Dir::Desc)?
        .pop();
    let mut out = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::checkpoint::T.scan(tx, r, BATCH, Dir::Asc)?;
        let full = rows.len() == BATCH;
        after = rows.last().map(|(k, _)| k.clone());
        out.extend(rows.into_iter().filter(|(k, c)| {
            !c.released && Some(k) != newest.as_ref() && c.seq.saturating_add(1) < oldest_seq
        }));
        if !full {
            return Ok(out);
        }
    }
}

/// S-9.7.3: a checkpoint is retained while it is the newest of the space or `seq + 1 >=
/// oldest_seq`; any other unreleased checkpoint is released, its objections deleted and
/// its manifest unreferenced. Returns the number released.
pub fn release_checkpoints(
    tx: &mut (impl WriteTx + ?Sized),
    space_id: &[u8; 16],
    now: Ms,
) -> Result<u64, StoreError> {
    let Some(space) = tables::space::T.get(tx, &tables::space::key(space_id))? else {
        return Ok(0);
    };
    let Some(head) = tables::space_head::T.get(tx, &tables::space_head::key(space_id))? else {
        return Ok(0);
    };
    let rows = releasable(tx, space_id, head.oldest_seq)?;
    for (k, c) in &rows {
        let mut row = *c;
        row.released = true;
        tables::checkpoint::T.put(tx, k, &row)?;
        let n = tables::checkpoint::decode_key(k)?.keyring_n;
        let mut op = tables::objection::key(space_id, n, 0, &[0; 32]);
        op.truncate(20);
        let mut buf = Vec::new();
        tables::objection::T.delete_range(tx, KeyRange::prefix(&op, &mut buf))?;
        unref_manifest(tx, &space.owner, space_id, &c.manifest_id, now)?;
    }
    Ok(rows.len() as u64)
}

/// Truncation for one space: batches, then checkpoint release and the next visit in the
/// same transaction as the last batch.
pub async fn truncate_space(state: &AppState, space: [u8; 16]) -> Result<u64, ApiError> {
    let done = AtomicU64::new(0);
    truncate(state, space, None, &done).await?;
    Ok(done.into_inner())
}

/// With a `task`, stop if another process settled it first.
///
/// Every page checks the task and computes the truncation point again, so commits, new
/// positions and objections may come between two pages. A commit that waits for the
/// sequencer goes first. The transaction owns the sequencer until its outcome is known,
/// even if this worker is dropped.
async fn truncate(
    state: &AppState,
    space: [u8; 16],
    task: Option<Task>,
    done: &AtomicU64,
) -> Result<(), ApiError> {
    loop {
        let guard = state.hub.lock_spaces(&[space]).await;
        let now = state.now_ms();
        let task = task.clone();
        let step = move |tx: &mut dyn WriteTx| {
            if let Some(task) = &task
                && !task.current(tx)?
            {
                return Ok::<_, StoreError>(((0, 0, false), Vec::new()));
            }
            let (deleted, more) = truncate_step(tx, &space, now)?;
            if more {
                return Ok(((deleted, 0, true), Vec::new()));
            }
            let released = release_checkpoints(tx, &space, now)?;
            let next = next_visit(tx, &space, now)?;
            wake::settle(tx, Queue::Truncation, &space, next)?;
            Ok(((deleted, released, false), Vec::new()))
        };
        let (deleted, released, more) = state.write_effects_locked(guard, step).await?;
        done.fetch_add(deleted + released, Relaxed);
        if released > 0 {
            state.kicks.kick(crate::workers::Worker::ManifestDrops);
        }
        if !more {
            return Ok(());
        }
    }
}

/// Truncation worker (S-12.1): every space whose visit is due; disabled by
/// `truncation.enabled = false` (S-9.7.2). One failing space is retried later and does
/// not stop the others. The run still reports an error.
pub async fn run(state: &AppState) -> Result<u64, ApiError> {
    if !state.cfg.truncation.enabled {
        return Ok(0);
    }
    let now = state.now_ms();
    let done = Arc::new(AtomicU64::new(0));
    let visit_due = || {
        wake::drain(
            &state.meta,
            Queue::Truncation,
            now,
            || state.now_ms(),
            |task| {
                let (state, done) = (state.clone(), done.clone());
                async move {
                    let space = task
                        .row
                        .as_slice()
                        .try_into()
                        .map_err(|_| StoreError::corrupt(Table::Due, "expected a space id"))?;
                    truncate(&state, space, Some(task), &done).await
                }
            },
        )
    };
    let mut failed = visit_due().await?;
    let swept = wake::sweep(
        &state.meta,
        Queue::Truncation,
        Table::Checkpoint,
        [0; 16],
        now,
        |row| decode_row::<CheckpointRow>(Table::Checkpoint, row).map_or(true, |c| !c.released),
        move |tx, space| next_visit(tx, space, now),
    )
    .await;
    failed += visit_due().await?;
    swept?;
    if failed > 0 {
        return Err(ApiError::unavailable());
    }
    Ok(done.load(Relaxed))
}
