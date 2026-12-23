//! Truncation execution (server.md S-9.7.2, S-9.7.3; spec 6.7).
//!
//! For every active space: compute the truncation point, delete log batches at or before
//! it (≤ 1,000 per transaction), uncharge their bytes, advance `oldest_seq`, then release
//! checkpoints that are no longer retained (unreferencing their manifests). Runs under the
//! space's sequencer (S-2.3) because it rewrites `space_head`.

use fsync_proto::codec::Decode;
use fsync_proto::log::Batch;

use crate::clock::{DAY, Ms};
use crate::domain::manifests::{sub_clamped, unref_manifest};
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::tables;
use crate::store::{Dir, KeyRange, ReadTx, StoreError, WriteTx, run_write};

use super::{ActiveSpaces, BATCH};

/// Verification window: 7 days after a checkpoint entry (spec 6.7).
pub const CHECKPOINT_WINDOW_MS: Ms = 7 * DAY;
/// Device activity window for the truncation floor: 90 days (spec 6.7).
pub const DEVICE_ACTIVITY_MS: Ms = 90 * DAY;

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
            if c.released || c.signed_ms.saturating_add(CHECKPOINT_WINDOW_MS) > now {
                continue;
            }
            let n = tables::checkpoint::decode_key(k)?.keyring_n;
            let op = {
                let mut k = tables::objection::key(space, n, 0, &[0; 32]);
                k.truncate(20);
                k
            };
            let mut b2 = Vec::new();
            if !tables::objection::T
                .scan_keys(tx, KeyRange::prefix(&op, &mut b2), 1, Dir::Asc)?
                .is_empty()
            {
                // Spec 6.7: "MUST NOT truncate behind a checkpoint that has an objection".
                continue;
            }
            ckpt_floor = Some(ckpt_floor.map_or(c.seq, |f| f.max(c.seq)));
        }
        if rows.len() < BATCH {
            break;
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
    let Some(ckpt_floor) = ckpt_floor else {
        return Ok(None);
    };
    let mut dev_floor: Option<u64> = None;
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
            if p.at_ms < now.saturating_sub(DEVICE_ACTIVITY_MS) {
                continue;
            }
            let member = tables::member::T
                .get(tx, &tables::member::key(space, &p.account_id))?
                .is_some_and(|m| m.kind != "link");
            if member {
                dev_floor = Some(dev_floor.map_or(p.seq, |f| f.min(p.seq)));
            }
        }
        if rows.len() < BATCH {
            break;
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
    let head_seq = tables::space_head::T
        .get(tx, &tables::space_head::key(space))?
        .map_or(0, |h| h.seq);
    let t = dev_floor.map_or(ckpt_floor, |d| d.min(ckpt_floor));
    Ok(Some(t.min(head_seq)))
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
    let mut last = None;
    for (k, row) in &rows {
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
        if let Ok(b) = Batch::decode_canonical(&row.batch) {
            let dk = tables::devbatch::key(space_id, &b.device_id.0, b.device_seq);
            if tables::devbatch::T
                .get(tx, &dk)?
                .is_some_and(|d| d.seq == seq)
            {
                tables::devbatch::T.delete(tx, &dk)?;
            }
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
    let prefix = tables::checkpoint::prefix1(space_id);
    let mut buf = Vec::new();
    let newest = tables::checkpoint::T
        .scan_keys(tx, KeyRange::prefix(&prefix, &mut buf), 1, Dir::Desc)?
        .first()
        .map(|k| tables::checkpoint::decode_key(k))
        .transpose()?
        .map(|k| k.keyring_n);
    let mut released = 0u64;
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::checkpoint::T.scan(tx, r, BATCH, Dir::Asc)?;
        for (k, c) in &rows {
            let n = tables::checkpoint::decode_key(k)?.keyring_n;
            if c.released || Some(n) == newest || c.seq.saturating_add(1) >= head.oldest_seq {
                continue;
            }
            let mut row = *c;
            row.released = true;
            tables::checkpoint::T.put(tx, k, &row)?;
            let op = {
                let mut k = tables::objection::key(space_id, n, 0, &[0; 32]);
                k.truncate(20);
                k
            };
            let mut b2 = Vec::new();
            tables::objection::T.delete_range(tx, KeyRange::prefix(&op, &mut b2))?;
            unref_manifest(tx, &space.owner, space_id, &c.manifest_id, now)?;
            released += 1;
        }
        if rows.len() < BATCH {
            return Ok(released);
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
}

/// Truncation for one space under its sequencer: batches, then checkpoint release.
pub async fn truncate_space(state: &AppState, space: [u8; 16]) -> Result<u64, ApiError> {
    let _g = state.hub.lock_spaces(&[space]).await;
    let mut total = 0u64;
    loop {
        let now = state.now_ms();
        let (n, more) = run_write(state.meta.clone(), move |tx| {
            Ok::<_, ApiError>(truncate_step(tx, &space, now)?)
        })
        .await?;
        total += n;
        if !more {
            break;
        }
    }
    let now = state.now_ms();
    let released = run_write(state.meta.clone(), move |tx| {
        Ok::<_, ApiError>(release_checkpoints(tx, &space, now)?)
    })
    .await?;
    if released > 0 {
        state.kicks.kick(crate::workers::Worker::ManifestDrops);
    }
    Ok(total + released)
}

/// Truncation worker (S-12.1): every active space; disabled by `truncation.enabled =
/// false` (S-9.7.2).
pub async fn run(state: &AppState) -> Result<u64, ApiError> {
    if !state.cfg.truncation.enabled {
        return Ok(0);
    }
    let mut total = 0u64;
    let mut spaces = ActiveSpaces::default();
    while let Some(s) = spaces.next(state).await? {
        total += truncate_space(state, s).await?;
    }
    Ok(total)
}
