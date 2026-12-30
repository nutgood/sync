//! Chunks, manifests, edges, refcounts, drops and read authorization (server.md S-9.4,
//! S-9.8; spec 10.1, 10.3, 10.4, 8.5).
//!
//! All storage state is per owner account `O` (the owner of the space a request names,
//! SI-11); chunk bytes are stored once per `chunk_id` (`blob`). Every function taking a
//! transaction runs inside the caller's single `run_write`/`run_read` (S-1.2).
//!
//! Entry points for other components:
//! - [`check_manifest_ref`] and [`ref_manifest`]: the batch commit path (S-9.2 step 12)
//!   checks every manifest reference, then marks the manifest live (spec 10.4 step 3);
//!   checkpoint keyring entries call [`ref_manifest`] too (S-9.4.6);
//! - [`unref_manifest`]: retention (S-9.6.3) and checkpoint release (S-9.7.3);
//! - [`register_edges`], [`stage_chunk`], [`authorize_read`]: the storage calls (S-10.6).

use std::collections::{HashMap, HashSet, VecDeque};

use fsync_proto::ErrorCode;
use fsync_proto::api::{
    EDGE_BATCH, EDGE_BATCH_REFERENCES, EdgeBatch, EdgeBatchResult, EdgesRequest, EdgesResponse,
    EdgesState, WholeChunk,
};
use fsync_proto::ids::ChunkId;

use crate::auth::Principal;
use crate::clock::Ms;
use crate::domain::state::{Need, authorize_space};
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, Effect};
use crate::store::tables::{
    self, BlobDeleteRow, BlobRow, CounterTable, Empty, MStateRow, ManifestDropRow, OwnerChunkRow,
};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, Table, WriteTx};
use crate::workers::Worker;

/// Most chunk IDs in one edge slice (spec 10.4 step 1, API `limits.edge_slice`).
pub const EDGE_SLICE: usize = 5_000;
/// Most edges of one manifest (S-9.4.2 step 5).
pub const MAX_EDGES: u64 = 16_777_216;
/// `max_manifest_bytes` (API discovery limits; S-9.4.2 step 6, SI-51).
pub const MAX_MANIFEST_BYTES: u64 = 4_194_304;
/// Most `via` entries of a read (S-9.4.7).
pub const MAX_VIA: usize = 64;
/// Upward search bounds (S-9.4.7).
pub const SEARCH_MAX_MANIFESTS: usize = 4_096;
pub const SEARCH_MAX_DEPTH: usize = 64;
/// Edges removed per drop transaction (S-9.4.5).
pub const DROP_BATCH: usize = 5_000;
/// Rows read per scan page when walking an edge list.
const PAGE: usize = 5_000;

// ---------------------------------------------------------------------------------------
// Counters
// ---------------------------------------------------------------------------------------

/// A counter value as `u64` (negative values, which never occur, read as 0).
pub fn counter_u64(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

fn to_i64(n: u64) -> Result<i64, StoreError> {
    i64::try_from(n).map_err(|_| StoreError::Backend(format!("counter delta {n} overflows")))
}

/// `t[key] += n`.
pub fn add_u64(
    tx: &mut (impl WriteTx + ?Sized),
    t: CounterTable,
    key: &[u8],
    n: u64,
) -> Result<(), StoreError> {
    if n == 0 {
        return Ok(());
    }
    t.add(tx, key, to_i64(n)?)
}

/// `t[key] -= min(t[key], n)`: releases never drive a counter negative, even when the
/// row was already removed (e.g. `writer_used` of a purged space, S-9.13).
pub fn sub_clamped(
    tx: &mut (impl WriteTx + ?Sized),
    t: CounterTable,
    key: &[u8],
    n: u64,
) -> Result<(), StoreError> {
    if n == 0 {
        return Ok(());
    }
    let cur = counter_u64(t.get(tx, key)?);
    let d = cur.min(n);
    if d == 0 {
        return Ok(());
    }
    t.add(tx, key, -to_i64(d)?)
}

// ---------------------------------------------------------------------------------------
// Owner-chunk states (S-9.4.1)
// ---------------------------------------------------------------------------------------

/// `charge(O, row)` (S-9.4.1): `ns_used[O, ns] += size`, `writer_used[S, W] += size`.
pub fn charge(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    row: &OwnerChunkRow,
) -> Result<(), StoreError> {
    add_u64(
        tx,
        tables::ns_used::T,
        &tables::ns_used::key(owner, &row.namespace),
        row.size,
    )?;
    add_u64(
        tx,
        tables::writer_used::T,
        &tables::writer_used::key(&row.space_id, &row.writer),
        row.size,
    )
}

/// The inverse of [`charge`] (clamped at 0).
pub fn uncharge(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    row: &OwnerChunkRow,
) -> Result<(), StoreError> {
    sub_clamped(
        tx,
        tables::ns_used::T,
        &tables::ns_used::key(owner, &row.namespace),
        row.size,
    )?;
    sub_clamped(
        tx,
        tables::writer_used::T,
        &tables::writer_used::key(&row.space_id, &row.writer),
        row.size,
    )
}

/// Marks `O`'s chunk `C` for deletion (S-9.4.1 "mark"): `del_ms = now`, the GC index row,
/// uncharge ("its bytes stop counting against quota at once", spec 8.5). An already
/// marked row is re-marked at `now` (no second uncharge). No-op if the row is absent.
pub fn mark_chunk(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    chunk: &[u8; 32],
    now: Ms,
) -> Result<(), StoreError> {
    let k = tables::owner_chunk::key(owner, chunk);
    let Some(mut row) = tables::owner_chunk::T.get(tx, &k)? else {
        return Ok(());
    };
    match row.del_ms {
        Some(old) => {
            tables::owner_chunk_del::T
                .delete(tx, &tables::owner_chunk_del::key(old, owner, chunk))?;
        }
        None => {
            uncharge(tx, owner, &row)?;
            tables::owner_chunk_staged::T.delete(
                tx,
                &tables::owner_chunk_staged::key(row.staged_ms, owner, chunk),
            )?;
        }
    }
    row.del_ms = Some(now);
    tables::owner_chunk::T.put(tx, &k, &row)?;
    tables::owner_chunk_del::T.put(
        tx,
        &tables::owner_chunk_del::key(now, owner, chunk),
        &Empty {},
    )
}

/// Clears the deletion mark of a marked row and charges it (S-9.4.1 revive). `row` is
/// the stored row; the caller may have updated its attribution fields first.
fn unmark_and_charge(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    chunk: &[u8; 32],
    mut row: OwnerChunkRow,
    old_del_ms: Ms,
) -> Result<OwnerChunkRow, StoreError> {
    tables::owner_chunk_del::T
        .delete(tx, &tables::owner_chunk_del::key(old_del_ms, owner, chunk))?;
    row.del_ms = None;
    charge(tx, owner, &row)?;
    tables::owner_chunk::T.put(tx, &tables::owner_chunk::key(owner, chunk), &row)?;
    Ok(row)
}

/// `chunk_ref[O, C] += delta` (atomic ADD, spec 10.4) with the transitions of S-9.4.1:
/// - 0 → n: a marked row is revived ("clear any deletion mark", spec 10.4 step 1) and
///   charged; a staged row leaves the staged-expiry index (it is referenced now);
/// - n → 0: if `mstate[O, C]` exists (the chunk is itself a manifest with state) the row
///   is left alone, and when nothing else holds that manifest (`mroot = 0`) it is queued
///   for dropping (the S-9.4.5 cascade); otherwise the chunk is marked.
pub fn chunk_ref_add(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    chunk: &[u8; 32],
    delta: i64,
    now: Ms,
) -> Result<(), StoreError> {
    if delta == 0 {
        return Ok(());
    }
    let key = tables::chunk_ref::key(owner, chunk);
    let before = tables::chunk_ref::T.get(tx, &key)?;
    let after = before
        .checked_add(delta)
        .ok_or_else(|| StoreError::Backend("chunk_ref overflow".into()))?;
    if after < 0 {
        return Err(StoreError::corrupt(
            Table::ChunkRef,
            format!("refcount of {} would become {after}", hex::encode(chunk)),
        ));
    }
    tables::chunk_ref::T.add(tx, &key, delta)?;
    if before == 0 && after > 0 {
        let ok = tables::owner_chunk::key(owner, chunk);
        if let Some(row) = tables::owner_chunk::T.get(tx, &ok)? {
            match row.del_ms {
                Some(d) => {
                    unmark_and_charge(tx, owner, chunk, row, d)?;
                }
                None => tables::owner_chunk_staged::T.delete(
                    tx,
                    &tables::owner_chunk_staged::key(row.staged_ms, owner, chunk),
                )?,
            }
        }
    } else if before > 0 && after == 0 {
        if tables::mstate::T.exists(tx, &tables::mstate::key(owner, chunk))? {
            if tables::mroot::T.get(tx, &tables::mroot::key(owner, chunk))? == 0 {
                enqueue_drop(tx, owner, chunk, now)?;
            }
        } else {
            mark_chunk(tx, owner, chunk, now)?;
        }
    }
    Ok(())
}

/// Inserts `manifest_drop[O, M]` unless one is queued already.
pub fn enqueue_drop(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    manifest: &[u8; 32],
    now: Ms,
) -> Result<bool, StoreError> {
    let k = tables::manifest_drop::key(owner, manifest);
    if tables::manifest_drop::T.exists(tx, &k)? {
        return Ok(false);
    }
    tables::manifest_drop::T.put(
        tx,
        &k,
        &ManifestDropRow {
            enqueued_ms: now,
            next_index: 0,
        },
    )?;
    Ok(true)
}

/// Whether `M` is being dismantled: a drop is queued and either it has started removing
/// edges or the registration it rolls back is incomplete. Such a manifest cannot be
/// revived; new references wait until the drop finished (server.md implementation note
/// server-storage-1).
pub fn dismantling(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    manifest: &[u8; 32],
) -> Result<bool, StoreError> {
    let Some(d) = tables::manifest_drop::T.get(tx, &tables::manifest_drop::key(owner, manifest))?
    else {
        return Ok(false);
    };
    if d.next_index > 0 {
        return Ok(true);
    }
    Ok(!tables::mstate::T
        .get(tx, &tables::mstate::key(owner, manifest))?
        .is_some_and(|s| s.complete))
}

fn drop_in_progress() -> ApiError {
    ApiError::unavailable().detail("the manifest is being removed; retry shortly")
}

// ---------------------------------------------------------------------------------------
// Staging (S-9.4.3)
// ---------------------------------------------------------------------------------------

/// A cleanup record is also the crash journal for a file being installed.
/// The caller holds the chunk stripes until publication or cleanup finishes.
pub(crate) fn queue_file_cleanup(
    tx: &mut (impl WriteTx + ?Sized),
    ids: &[[u8; 32]],
) -> Result<(), StoreError> {
    queue_files(tx, ids.iter().map(|id| (id, BlobDeleteRow::default())))
}

/// Queue the local copies of pooled chunks whose recovery window has passed.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn queue_expired_files(
    tx: &mut (impl WriteTx + ?Sized),
    ids: &[[u8; 32]],
) -> Result<(), StoreError> {
    let row = BlobDeleteRow { expired: true };
    queue_files(tx, ids.iter().map(|id| (id, row)))
}

fn queue_files<'a>(
    tx: &mut (impl WriteTx + ?Sized),
    files: impl Iterator<Item = (&'a [u8; 32], BlobDeleteRow)> + Clone,
) -> Result<(), StoreError> {
    let files = files.map(|(id, row)| (tables::blob_delete::key(id), row));
    tx.prepare_writes(&mut files.clone().map(|(key, _)| (Table::BlobDelete, key)))?;
    for (key, row) in files {
        tables::blob_delete::T.put(tx, &key, &row)?;
    }
    Ok(())
}

/// Settle the cleanup record in the transaction that staged this file.
/// The chunk may already live in a pool, whose mapping `stage_stored` keeps.
/// Nothing refers to the local file then. It may still be the source of a
/// recent move, so it goes through the same recovery window.
pub(crate) fn finish_file_install(
    tx: &mut (impl WriteTx + ?Sized),
    chunk: &[u8; 32],
    now: Ms,
) -> Result<(), StoreError> {
    let owned = tables::blob::T
        .get(tx, &tables::blob::key(chunk))?
        .is_some_and(|row| row.object.is_none());
    if !owned {
        #[cfg(not(target_arch = "wasm32"))]
        crate::pools::moves::retire_file(tx, chunk, now)?;
        // Pools never move files here. Leave the record to the worker.
        #[cfg(target_arch = "wasm32")]
        {
            let _ = now;
            return Ok(());
        }
    }
    tables::blob_delete::T.delete(tx, &tables::blob_delete::key(chunk))
}

/// Check file ownership before unlinking. Hold all affected chunk stripes
/// through this check and the unlink. A timed-out PostgreSQL COMMIT can
/// still be waiting for a standby after the client returned its stripe.
/// An ordinary MVCC snapshot can miss that publish. Take the protocol
/// locks, including for absent rows, and leave the files alone on conflict.
///
/// PostgreSQL guard rows are unlogged. Even a successful locking read
/// can see a deletion that survived a primary restart but never reached
/// the standby. Upsert the durable deletion intent in the same transaction.
/// The resulting WAL write must finish under the database's synchronous
/// commit policy before we can unlink. This includes an existing intent.
///
/// A file whose chunk lives in a pool may be the source of a recent move.
/// An unfinished upload must not cut its recovery window short. Move such
/// a file to that queue, and report it as retained. Only a record made at
/// the end of the window allows deleting it.
pub(crate) async fn fence_file_deletion(
    state: &AppState,
    ids: &[[u8; 32]],
) -> ApiResult<Vec<bool>> {
    debug_assert!(!state.blobs.shared());
    let ids = ids.to_vec();
    #[cfg(not(target_arch = "wasm32"))]
    let now = state.now_ms();
    crate::store::run_write(state.meta.clone(), move |tx| {
        let reads = ids.iter().map(|id| (Table::Blob, tables::blob::key(id)));
        #[cfg(not(target_arch = "wasm32"))]
        let reads = reads.chain(
            ids.iter()
                .map(|id| (Table::Host, crate::pools::moves::recovery_key(id))),
        );
        let mut reads = reads.chain(
            ids.iter()
                .map(|id| (Table::BlobDelete, tables::blob_delete::key(id))),
        );
        tx.prefetch(&mut reads)?;
        let mut retained = Vec::with_capacity(ids.len());
        let mut intents = Vec::new();
        for id in &ids {
            let mut row = BlobDeleteRow::default();
            let key = tables::blob_delete::key(id);
            let keep = match tables::blob::T.get(tx, &tables::blob::key(id))? {
                // An older deadline, a failed upload or a purge can all
                // arrive during a later move's recovery window.
                #[cfg(not(target_arch = "wasm32"))]
                _ if tx
                    .get(Table::Host, &crate::pools::moves::recovery_key(id))?
                    .is_some() =>
                {
                    true
                }
                None => false,
                Some(blob) if blob.object.is_none() => true,
                Some(_) => {
                    row = tables::blob_delete::T.get(tx, &key)?.unwrap_or_default();
                    // Pools never move files in an embedded worker.
                    #[cfg(not(target_arch = "wasm32"))]
                    if !row.expired {
                        crate::pools::moves::retire_file(tx, id, now)?;
                    }
                    cfg!(not(target_arch = "wasm32")) && !row.expired
                }
            };
            retained.push(keep);
            if keep {
                // A later expiration can schedule a new deletion. Clear
                // only this request, while we still hold the same locks.
                tables::blob_delete::T.delete(tx, &key)?;
            } else {
                intents.push((*id, row));
            }
        }
        queue_files(tx, intents.iter().map(|(id, row)| (id, *row)))?;
        Ok(retained)
    })
    .await
}

/// Who stages a chunk (from the reservation, S-10.6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageCtx {
    pub placement: Option<crate::pools::Target>,
    pub reservation_id: String,
    pub space_id: [u8; 16],
    pub writer: [u8; 32],
}

/// The staging transaction of one verified, stored chunk (S-9.4.3; spec 10.1, 11.2
/// steps 4-5). The caller holds the chunk's stripe lock and has `BlobStore::put` the
/// bytes. Returns whether the chunk was new for the owner (charged).
pub fn stage_chunk(
    tx: &mut (impl WriteTx + ?Sized),
    ctx: &StageCtx,
    chunk: &[u8; 32],
    size: u64,
    now: Ms,
) -> Result<bool, ApiError> {
    prefetch_stage(tx, ctx, std::iter::once(chunk), now, [])?;
    stage_stored(tx, ctx, chunk, size, now, None)
}

/// Prepare the ownership and quota rows of a bounded upload group together.
/// Keep the existing per-chunk checks and accounting, including repeats.
pub(crate) fn prefetch_stage<'a>(
    tx: &mut (impl WriteTx + ?Sized),
    ctx: &StageCtx,
    chunks: impl Iterator<Item = &'a [u8; 32]>,
    now: Ms,
    extra_writes: impl IntoIterator<Item = (Table, Vec<u8>)>,
) -> Result<(), StoreError> {
    let rk = tables::reservation::key(&ctx.reservation_id);
    let Some(r) = tables::reservation::T.get(tx, &rk)? else {
        return Ok(());
    };
    let o = &r.owner;
    let s = &ctx.space_id;
    let w = &ctx.writer;
    let counters = std::iter::once_with(|| {
        [
            (Table::Reservation, rk),
            (Table::AcctReserved, tables::acct_reserved::key(o)),
            (Table::NsReserved, tables::ns_reserved::key(o, &r.namespace)),
            (Table::WriterReserved, tables::writer_reserved::key(s, w)),
            (Table::NsUsed, tables::ns_used::key(o, &r.namespace)),
            (Table::WriterUsed, tables::writer_used::key(s, w)),
        ]
    })
    .flatten();
    let rows = chunks.flat_map(|c| {
        [
            (Table::Blob, tables::blob::key(c)),
            (Table::OwnerChunk, tables::owner_chunk::key(o, c)),
            (Table::ChunkOwner, tables::chunk_owner::key(c, o)),
            (Table::SpaceChunk, tables::space_chunk::key(s, c)),
            (Table::ChunkSpace, tables::chunk_space::key(c, s)),
            (
                Table::OwnerChunkStaged,
                tables::owner_chunk_staged::key(now, o, c),
            ),
        ]
    });
    tx.prefetch_for_update(&mut counters.chain(rows).chain(extra_writes))
}

/// An object key is provided only when publishing a new remote allocation.
/// If a concurrent writer already owns the chunk, keep that writer's mapping.
pub(crate) fn stage_stored(
    tx: &mut (impl WriteTx + ?Sized),
    ctx: &StageCtx,
    chunk: &[u8; 32],
    size: u64,
    now: Ms,
    object: Option<[u8; 32]>,
) -> Result<bool, ApiError> {
    // 1. Reservation still valid and large enough (spec 11.2 step 4).
    let rk = tables::reservation::key(&ctx.reservation_id);
    let mut r = tables::reservation::T
        .get(tx, &rk)?
        .filter(|r| r.space_id == ctx.space_id && r.writer == ctx.writer)
        .ok_or_else(|| {
            ApiError::with_detail(ErrorCode::ReservationExceeded, "reservation expired")
        })?;
    if r.expires_ms <= now {
        return Err(ApiError::with_detail(
            ErrorCode::ReservationExceeded,
            "reservation expired",
        ));
    }
    if r.consumed.saturating_add(size) > r.bytes {
        return Err(ApiError::new(ErrorCode::ReservationExceeded));
    }
    let owner = r.owner;
    // 2. The physical object.
    let bk = tables::blob::key(chunk);
    let mut blob = match tables::blob::T.get(tx, &bk)? {
        Some(b) if b.size != size => {
            return Err(ApiError::internal(format!(
                "blob {} recorded with size {} but uploaded with {size}",
                hex::encode(chunk),
                b.size
            )));
        }
        Some(b) => b,
        None => BlobRow {
            placement: ctx.placement,
            size,
            owners: 0,
            object,
        },
    };
    // 3. The owner's row.
    let ok = tables::owner_chunk::key(&owner, chunk);
    let fresh_row = OwnerChunkRow {
        size,
        space_id: ctx.space_id,
        namespace: r.namespace.clone(),
        writer: ctx.writer,
        staged_ms: now,
        del_ms: None,
    };
    let new = match tables::owner_chunk::T.get(tx, &ok)? {
        None => {
            tables::owner_chunk::T.put(tx, &ok, &fresh_row)?;
            tables::chunk_owner::T.put(tx, &tables::chunk_owner::key(chunk, &owner), &Empty {})?;
            tables::owner_chunk_staged::T.put(
                tx,
                &tables::owner_chunk_staged::key(now, &owner, chunk),
                &Empty {},
            )?;
            blob.owners = blob.owners.saturating_add(1);
            charge(tx, &owner, &fresh_row)?;
            true
        }
        Some(old) => match old.del_ms {
            Some(d) => {
                // Marked: revive, attributed to this stager (whose reservation becomes
                // the usage), staged again from now.
                unmark_and_charge(tx, &owner, chunk, fresh_row, d)?;
                tables::owner_chunk_staged::T.put(
                    tx,
                    &tables::owner_chunk_staged::key(now, &owner, chunk),
                    &Empty {},
                )?;
                true
            }
            None => {
                // Staged or referenced: released for the rest (spec 11.2 step 5). A
                // staged (unreferenced) chunk sent again restarts its 7-day window.
                if tables::chunk_ref::T.get(tx, &tables::chunk_ref::key(&owner, chunk))? == 0
                    && old.staged_ms != now
                {
                    tables::owner_chunk_staged::T.delete(
                        tx,
                        &tables::owner_chunk_staged::key(old.staged_ms, &owner, chunk),
                    )?;
                    tables::owner_chunk_staged::T.put(
                        tx,
                        &tables::owner_chunk_staged::key(now, &owner, chunk),
                        &Empty {},
                    )?;
                    let mut row = old;
                    row.staged_ms = now;
                    tables::owner_chunk::T.put(tx, &ok, &row)?;
                }
                false
            }
        },
    };
    tables::blob::T.put(tx, &bk, &blob)?;
    // 4. The reservation becomes usage (new chunks) or is released (the rest).
    r.consumed += size;
    tables::reservation::T.put(tx, &rk, &r)?;
    sub_clamped(
        tx,
        tables::acct_reserved::T,
        &tables::acct_reserved::key(&owner),
        size,
    )?;
    sub_clamped(
        tx,
        tables::ns_reserved::T,
        &tables::ns_reserved::key(&owner, &r.namespace),
        size,
    )?;
    sub_clamped(
        tx,
        tables::writer_reserved::T,
        &tables::writer_reserved::key(&ctx.space_id, &ctx.writer),
        size,
    )?;
    // 5. Reachable from the space (have-query scope).
    put_space_chunk(tx, &ctx.space_id, chunk)?;
    Ok(new)
}

fn put_space_chunk(
    tx: &mut (impl WriteTx + ?Sized),
    space: &[u8; 16],
    chunk: &[u8; 32],
) -> Result<(), StoreError> {
    tables::space_chunk::T.put(tx, &tables::space_chunk::key(space, chunk), &Empty {})?;
    tables::chunk_space::T.put(tx, &tables::chunk_space::key(chunk, space), &Empty {})
}

/// `POST …/chunks/have` (S-10.6.2): request order, deduplicated, IDs with
/// `space_chunk[S, C]` present and an unmarked `owner_chunk[O, C]` ("the answer MUST
/// cover only chunks reachable from that space", spec 10.1, 11.3).
pub fn have_tx(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    ids: &[[u8; 32]],
) -> Result<Vec<[u8; 32]>, StoreError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for c in ids {
        if !seen.insert(*c) {
            continue;
        }
        if !tables::space_chunk::T.exists(tx, &tables::space_chunk::key(space, c))? {
            continue;
        }
        if tables::owner_chunk::T
            .get(tx, &tables::owner_chunk::key(owner, c))?
            .is_some_and(|r| r.del_ms.is_none())
        {
            out.push(*c);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------
// Edge registration (S-9.4.2)
// ---------------------------------------------------------------------------------------

/// The ordered edge list `medge[O, M, 0..n]`.
pub fn edge_list(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    manifest: &[u8; 32],
) -> Result<Vec<[u8; 32]>, StoreError> {
    let mut out = Vec::new();
    let prefix = tables::medge::key(owner, manifest, 0);
    let prefix = &prefix[..64];
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::medge::T.scan(tx, r, PAGE, Dir::Asc)?;
        for (_, c) in &rows {
            out.push(*c);
        }
        if rows.len() < PAGE {
            return Ok(out);
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
}

/// Validates the shape of an `EdgesRequest` (S-9.4.2 preamble); returns the offset.
pub fn validate_edges_request(req: &EdgesRequest) -> ApiResult<u32> {
    if req.chunk_ids.len() > EDGE_SLICE {
        return Err(ApiError::invalid(format!(
            "at most {EDGE_SLICE} chunk IDs per slice"
        )));
    }
    if req.chunk_ids.is_empty() && !(req.r#final && req.offset == 0) {
        return Err(ApiError::invalid(
            "an empty slice is allowed only as the single final slice of an edge-less manifest",
        ));
    }
    if req.offset.saturating_add(req.chunk_ids.len() as u64) > MAX_EDGES {
        return Err(ApiError::invalid(format!(
            "a manifest has at most {MAX_EDGES} edges"
        )));
    }
    u32::try_from(req.offset).map_err(|_| ApiError::invalid("offset out of range"))
}

/// Total upward-search visits one edge slice may spend proving that its chunks are
/// reachable from the space (implementation note server-storage-2).
pub const SLICE_SEARCH_BUDGET: usize = 4 * SEARCH_MAX_MANIFESTS;

/// Chunks not directly linked to this space. Keep the first possible
/// parent (if any) as a hint for the ordinary bounded reachability check.
#[derive(Default)]
struct MissingLinks(HashMap<[u8; 32], Option<[u8; 32]>>);

impl MissingLinks {
    fn load(
        tx: &mut (impl ReadTx + ?Sized),
        owner: &[u8; 32],
        space: &[u8; 16],
        ids: &[[u8; 32]],
    ) -> Result<Self, StoreError> {
        let mut missing = Self::default();
        for id in ids {
            if !tables::space_chunk::T.exists(tx, &tables::space_chunk::key(space, id))? {
                missing.0.insert(*id, None);
            }
        }
        if missing.0.is_empty() {
            return Ok(missing);
        }
        // Reusing a retained manifest from another space can introduce
        // thousands of sibling edges. Fetch one reverse entry per leaf.
        // More complicated paths fall back to the normal ordered search.
        let prefixes: Vec<_> = missing.0.keys().map(|c| [*owner, *c].concat()).collect();
        let heads = tx.prefix_keys(Table::MedgeRev, &prefixes, 1)?;
        let keys = heads.into_iter().flatten().collect::<Vec<_>>();
        tx.prefetch(&mut keys.iter().map(|k| (Table::MedgeRev, k.clone())))?;
        for k in keys {
            if tables::medge_rev::T.get(tx, &k)? > 0 {
                let edge = tables::medge_rev::decode_key(&k)?;
                if let Some(parent) = missing.0.get_mut(&edge.chunk_id) {
                    *parent = Some(edge.manifest_id);
                }
            }
        }
        tx.prefetch(&mut missing.0.iter().flat_map(|(c, p)| {
            let direct = (Table::SpaceManifest, tables::space_manifest::key(space, c));
            std::iter::once(direct).chain(p.iter().flat_map(|m| {
                [
                    (Table::Mstate, tables::mstate::key(owner, m)),
                    (Table::SpaceManifest, tables::space_manifest::key(space, m)),
                ]
            }))
        }))?;
        Ok(missing)
    }

    fn prepare(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        space: &[u8; 16],
    ) -> Result<(), StoreError> {
        tx.prepare_writes(&mut self.0.keys().flat_map(|c| {
            [
                (Table::SpaceChunk, tables::space_chunk::key(space, c)),
                (Table::ChunkSpace, tables::chunk_space::key(c, space)),
            ]
        }))
    }
}

/// One edge slice in one transaction (S-9.4.2). `account` is the caller (the writer).
/// Returns `Ok(Err(e))` when the transaction must commit and still fail (the
/// `edges_hash`/size rollback of step 6).
pub fn register_edges_tx(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    manifest: &[u8; 32],
    req: &EdgesRequest,
    account: &[u8; 32],
    now: Ms,
) -> Result<Result<EdgesResponse, ApiError>, ApiError> {
    let offset = validate_edges_request(req)?;
    let ids: Vec<[u8; 32]> = req.chunk_ids.iter().map(|c| c.0).collect();
    let len = ids.len() as u32;
    let mk = tables::mstate::key(owner, manifest);
    if dismantling(tx, owner, manifest)? {
        return Err(drop_in_progress());
    }
    let state_of = |st: &MStateRow| EdgesResponse {
        state: if st.complete {
            EdgesState::Ready
        } else {
            EdgesState::Pending
        },
        received: u64::from(st.received),
    };
    // 2. The manifest's registration state.
    let prior = tables::mstate::T.get(tx, &mk)?;
    let fresh = prior.is_none();
    let mut st = match prior {
        Some(st) => {
            if let Some(h) = &req.edges_hash
                && h.0 != st.edges_hash
            {
                return Err(ApiError::invalid(
                    "edges_hash differs from the registered one",
                ));
            }
            // A manifest registered or referenced through another space: only a writer
            // who may reference it from here (spec 10.4 "member of both spaces") learns
            // its state, and nothing is recorded (no reachability is added; note
            // server-storage-2).
            if !tables::manifest_space::T
                .exists(tx, &tables::manifest_space::key(owner, manifest, space))?
            {
                if st.complete
                    && check_manifest_ref(tx, owner, space, manifest, None, account, now).is_ok()
                {
                    return Ok(Ok(state_of(&st)));
                }
                return Err(ApiError::with_detail(
                    ErrorCode::MissingChunk,
                    format!(
                        "manifest {} is registered through another space",
                        hex::encode(manifest)
                    ),
                ));
            }
            st
        }
        None if offset == 0 => {
            let h = req
                .edges_hash
                .as_ref()
                .ok_or_else(|| ApiError::invalid("edges_hash is required when offset is 0"))?;
            let st = MStateRow {
                edges_hash: h.0,
                received: 0,
                complete: false,
                live: false,
                space_id: *space,
                created_ms: now,
            };
            tables::mstate::T.put(tx, &mk, &st)?;
            tables::mstate_pending::T.put(
                tx,
                &tables::mstate_pending::key(now, owner, manifest),
                &Empty {},
            )?;
            tables::manifest_space::T.put(
                tx,
                &tables::manifest_space::key(owner, manifest, space),
                &Empty {},
            )?;
            st
        }
        None => {
            return Err(ApiError::invalid(
                "slice out of order: offset 0 comes first",
            ));
        }
    };
    if offset == 0 && req.edges_hash.is_none() {
        return Err(ApiError::invalid("edges_hash is required when offset is 0"));
    }
    // 3. Idempotent resend of slices already received.
    let end = u64::from(offset) + u64::from(len);
    if end <= u64::from(st.received) && (len > 0 || st.complete) {
        tx.prefetch(&mut (0..len).map(|i| {
            (
                Table::Medge,
                tables::medge::key(owner, manifest, offset + i),
            )
        }))?;
        for (i, c) in ids.iter().enumerate() {
            let at = tables::medge::T
                .get(tx, &tables::medge::key(owner, manifest, offset + i as u32))?;
            if at.as_ref() != Some(c) {
                return Err(ApiError::invalid(
                    "resent slice differs from the registered edges",
                ));
            }
        }
        return Ok(Ok(state_of(&st)));
    }
    if offset != st.received {
        return Err(ApiError::invalid(format!(
            "slice out of order: expected offset {}",
            st.received
        )));
    }
    if st.complete {
        return Err(ApiError::invalid("the edge list is already complete"));
    }
    // Point reads for the entire slice share a bounded set of database
    // round trips. Keep all validation and state transitions below identical
    // for a local store, repeated chunk IDs, and previously unseen counters.
    tx.prefetch(&mut ids.iter().flat_map(|c| {
        [
            (Table::OwnerChunk, tables::owner_chunk::key(owner, c)),
            (Table::SpaceChunk, tables::space_chunk::key(space, c)),
            (Table::ManifestDrop, tables::manifest_drop::key(owner, c)),
            (Table::Mstate, tables::mstate::key(owner, c)),
            (Table::ChunkRef, tables::chunk_ref::key(owner, c)),
            (Table::MedgeSet, tables::medge_set::key(owner, manifest, c)),
            (Table::MedgeRev, tables::medge_rev::key(owner, c, manifest)),
        ]
    }))?;
    // 4a. Every chunk exists for the owner (staged, referenced or marked) and is
    // reachable from this space (spec 10.1, 11.3; note server-storage-2).
    let mut links = MissingLinks::load(tx, owner, space, &ids)?;
    let mut budget = SLICE_SEARCH_BUDGET;
    let mut known: HashSet<[u8; 32]> = HashSet::new();
    for c in &ids {
        if c == manifest {
            return Err(ApiError::invalid(
                "a manifest cannot have an edge to itself",
            ));
        }
        if !tables::owner_chunk::T.exists(tx, &tables::owner_chunk::key(owner, c))?
            || match links.0.get(c) {
                None => false,
                Some(parent) => {
                    !reachable_via(tx, owner, space, c, &mut known, &mut budget, *parent)?
                }
            }
        {
            return Err(ApiError::with_detail(
                ErrorCode::MissingChunk,
                format!("chunk {} is not stored", hex::encode(c)),
            ));
        }
        if dismantling(tx, owner, c)? {
            return Err(drop_in_progress());
        }
    }
    // 4b. The edge graph stays acyclic (note server-storage-2): no edge may name a
    // manifest that already reaches M (an ancestor of M), or the cycle would hold itself
    // forever (refcounts never reach 0, pending expiry never applies).
    let mut targets: HashSet<[u8; 32]> = HashSet::new();
    for c in &ids {
        if tables::mstate::T.exists(tx, &tables::mstate::key(owner, c))? {
            targets.insert(*c);
        }
    }
    if !targets.is_empty() {
        let mut b = SEARCH_MAX_MANIFESTS;
        match search_up(tx, owner, manifest, &mut b, |_, p| Ok(targets.contains(p)))? {
            Search::NotFound => {}
            Search::Found(_) => {
                return Err(ApiError::invalid(
                    "an edge names a manifest that already refers to this manifest (cycle)",
                ));
            }
            Search::Exceeded => {
                return Err(ApiError::invalid(
                    "the manifest has too many ancestors to check the edges for cycles",
                ));
            }
        }
    }
    // 6a. The final slice: own chunk, size, and the whole list against edges_hash,
    // checked before this slice is applied.
    if req.r#final {
        let missing_own = || {
            ApiError::with_detail(
                ErrorCode::MissingChunk,
                format!("manifest chunk {} is not stored", hex::encode(manifest)),
            )
        };
        let own = tables::owner_chunk::T
            .get(tx, &tables::owner_chunk::key(owner, manifest))?
            .ok_or_else(missing_own)?;
        if !chunk_reachable(tx, owner, space, manifest, &mut known, &mut budget)? {
            return Err(missing_own());
        }
        // Each slice writes its edges and registration state atomically.
        // A new registration has no previous slices. Avoid a prefix scan
        // (and flushing all pending writes) for each complete small file.
        let mut list = if fresh {
            Vec::new()
        } else {
            edge_list(tx, owner, manifest)?
        };
        if list.len() != st.received as usize {
            return Err(ApiError::internal(format!(
                "manifest {}: {} edges stored, {} recorded",
                hex::encode(manifest),
                list.len(),
                st.received
            )));
        }
        list.extend_from_slice(&ids);
        let failure = if own.size > MAX_MANIFEST_BYTES {
            Some(ApiError::invalid(format!(
                "manifest larger than max_manifest_bytes ({MAX_MANIFEST_BYTES})"
            )))
        } else {
            let as_ids: Vec<ChunkId> = list.iter().copied().map(ChunkId).collect();
            (fsync_proto::ids::edges_hash(&as_ids).0 != st.edges_hash)
                .then(|| ApiError::invalid("the edge list does not match edges_hash"))
        };
        if let Some(e) = failure {
            // Roll the earlier slices back through the drop worker; commit that.
            enqueue_drop(tx, owner, manifest, now)?;
            return Ok(Err(e));
        }
    }
    // 4c. Apply the slice. Lock both directions of every new link
    // before the loop, even when this is a whole page of reused chunks.
    links.prepare(tx, space)?;
    for (i, c) in ids.iter().enumerate() {
        let idx = offset + i as u32;
        tables::medge::T.put(tx, &tables::medge::key(owner, manifest, idx), c)?;
        tables::medge_set::T.add(tx, &tables::medge_set::key(owner, manifest, c), 1)?;
        tables::medge_rev::T.add(tx, &tables::medge_rev::key(owner, c, manifest), 1)?;
        chunk_ref_add(tx, owner, c, 1, now)?;
        // Staging wrote both reachability indexes atomically. Avoid
        // rewriting the reverse index for every chunk in a large file.
        if links.0.remove(c).is_some() {
            put_space_chunk(tx, space, c)?;
        }
    }
    // 5. Progress.
    st.received += len;
    // 6b. Complete: the manifest's own chunk counts again if it had been marked.
    if req.r#final {
        st.complete = true;
        let ok = tables::owner_chunk::key(owner, manifest);
        if let Some(row) = tables::owner_chunk::T.get(tx, &ok)?
            && let Some(d) = row.del_ms
        {
            unmark_and_charge(tx, owner, manifest, row, d)?;
        }
        put_space_chunk(tx, space, manifest)?;
    }
    tables::mstate::T.put(tx, &mk, &st)?;
    Ok(Ok(state_of(&st)))
}

/// Perform the same authorization, reachability and accounting checks as
/// individual registrations. Only complete requests are allowed here. A
/// rejected group rolls back as one unit, including any pending drop intents.
pub(crate) fn register_batch_tx(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    request: &EdgeBatch,
    account: &[u8; 32],
    now: Ms,
) -> ApiResult<EdgeBatchResult> {
    if request.items.is_empty()
        || request.items.len() > usize::from(EDGE_BATCH)
        || request
            .items
            .iter()
            .map(|r| r.chunk_ids.len())
            .sum::<usize>()
            > EDGE_BATCH_REFERENCES
    {
        return Err(ApiError::invalid(
            "invalid number of manifests or references in group",
        ));
    }
    let mut ids = std::collections::BTreeSet::new();
    if request.items.iter().any(|r| !ids.insert(r.manifest_id.0)) {
        return Err(ApiError::invalid("a group must contain distinct manifests"));
    }
    tx.prefetch(&mut request.items.iter().flat_map(|r| {
        [
            (Table::Mstate, tables::mstate::key(owner, &r.manifest_id.0)),
            (
                Table::ManifestDrop,
                tables::manifest_drop::key(owner, &r.manifest_id.0),
            ),
            (
                Table::ManifestSpace,
                tables::manifest_space::key(owner, &r.manifest_id.0, space),
            ),
        ]
    }))?;
    let mut items = Vec::with_capacity(request.items.len());
    for item in &request.items {
        let req = EdgesRequest {
            offset: 0,
            chunk_ids: item.chunk_ids.clone(),
            r#final: true,
            edges_hash: Some(item.edges_hash),
        };
        let ack = register_edges_tx(tx, owner, space, &item.manifest_id.0, &req, account, now)??;
        if ack.state != EdgesState::Ready || ack.received != item.chunk_ids.len() as u64 {
            return Err(ApiError::invalid("group requires complete registrations"));
        }
        items.push(ack);
    }
    Ok(EdgeBatchResult { items })
}

/// Grouped metadata for a selection of small files in one space.
pub async fn register_batch(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
    request: EdgeBatch,
) -> ApiResult<EdgeBatchResult> {
    let st = state.clone();
    let p = p.clone();
    crate::run_write(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let auth = authorize_space(&st.chains, tx, &p, space, Need::Write, now)?;
        let Principal::Session { session, .. } = &p else {
            return Err(ApiError::unauthorized());
        };
        register_batch_tx(
            tx,
            &auth.space.owner,
            &space,
            &request,
            &session.account_id,
            now,
        )
    })
    .await
}

/// `POST …/manifests/{manifest_id}/edges` (S-10.6.4).
pub async fn register_edges(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
    manifest: [u8; 32],
    req: EdgesRequest,
) -> ApiResult<EdgesResponse> {
    validate_edges_request(&req)?;
    let st = state.clone();
    let p = p.clone();
    state
        .write_effects(move |tx| {
            let now = st.now_ms();
            let auth = authorize_space(&st.chains, tx, &p, space, Need::Write, now)?;
            let account = match &p {
                Principal::Session { session, .. } => session.account_id,
                _ => return Err(ApiError::unauthorized()),
            };
            let result = register_edges_tx(
                tx,
                &auth.space.owner,
                &space,
                &manifest,
                &req,
                &account,
                now,
            )?;
            let effects = if result.is_err() {
                vec![Effect::Kick(Worker::ManifestDrops)]
            } else {
                vec![]
            };
            Ok::<_, ApiError>((result, effects))
        })
        .await?
}

// ---------------------------------------------------------------------------------------
// Manifest references (S-9.4.4, S-9.2 step 12)
// ---------------------------------------------------------------------------------------

/// Whether `account` is a current person/machine member of the active space `t`.
fn current_member(
    tx: &mut (impl ReadTx + ?Sized),
    t: &[u8; 16],
    account: &[u8; 32],
    now: Ms,
) -> Result<bool, StoreError> {
    if !tables::space::T
        .get(tx, &tables::space::key(t))?
        .is_some_and(|s| s.status == "active")
    {
        return Ok(false);
    }
    Ok(tables::member::T
        .get(tx, &tables::member::key(t, account))?
        .is_some_and(|m| {
            matches!(m.kind.as_str(), "person" | "machine")
                && !(m.kind == "machine" && m.expiry_ms.is_some_and(|e| e <= now))
        }))
}

/// S-9.2 step 12 "manifest references": `mstate[O, M]` exists and is complete (else
/// `missing_chunk`, "an op references a manifest whose edges are not ready"); the op's
/// `edges_hash`, if any, equals the registered one (spec 5.3, else `invalid_request`);
/// and either M was registered or referenced in `space`, or in a space `T` of the same
/// owner of which `account` is a current member (spec 10.4 "member of both spaces"),
/// else `missing_chunk`.
pub fn check_manifest_ref(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    manifest: &[u8; 32],
    edges_hash: Option<&[u8; 32]>,
    account: &[u8; 32],
    now: Ms,
) -> Result<(), ApiError> {
    let missing = || {
        ApiError::with_detail(
            ErrorCode::MissingChunk,
            format!("manifest {} is not ready", hex::encode(manifest)),
        )
    };
    if dismantling(tx, owner, manifest)? {
        return Err(missing());
    }
    let st = tables::mstate::T
        .get(tx, &tables::mstate::key(owner, manifest))?
        .filter(|s| s.complete)
        .ok_or_else(missing)?;
    if let Some(h) = edges_hash
        && *h != st.edges_hash
    {
        return Err(ApiError::invalid(format!(
            "edges_hash of manifest {} differs from its registered edge list",
            hex::encode(manifest)
        )));
    }
    if tables::manifest_space::T.exists(tx, &tables::manifest_space::key(owner, manifest, space))? {
        return Ok(());
    }
    let prefix = {
        let mut k = tables::manifest_space::key(owner, manifest, &[0; 16]);
        k.truncate(64);
        k
    };
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let keys = tables::manifest_space::T.scan_keys(tx, r, 1000, Dir::Asc)?;
        for k in &keys {
            let t = tables::manifest_space::decode_key(k)?.space_id;
            if current_member(tx, &t, account, now)? {
                return Ok(());
            }
        }
        if keys.len() < 1000 {
            return Err(missing());
        }
        after = keys.last().cloned();
    }
}

/// `ref_manifest(S, M)` (S-9.4.4): `space_manifest[S, M] += 1`; on 0 → 1 `mroot[O, M]
/// += 1` and `manifest_space[O, M, S]`; the manifest is live (spec 10.4 step 3 "marks the
/// manifest live and increments its reference count"), leaves the pending index, and a
/// queued drop that has not started is cancelled. Call after [`check_manifest_ref`].
pub fn ref_manifest(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    manifest: &[u8; 32],
) -> Result<(), StoreError> {
    let sk = tables::space_manifest::key(space, manifest);
    let before = tables::space_manifest::T.get(tx, &sk)?;
    tables::space_manifest::T.add(tx, &sk, 1)?;
    if before == 0 {
        tables::mroot::T.add(tx, &tables::mroot::key(owner, manifest), 1)?;
        tables::manifest_space::T.put(
            tx,
            &tables::manifest_space::key(owner, manifest, space),
            &Empty {},
        )?;
    }
    let mk = tables::mstate::key(owner, manifest);
    if let Some(mut st) = tables::mstate::T.get(tx, &mk)?
        && !st.live
    {
        st.live = true;
        tables::mstate::T.put(tx, &mk, &st)?;
        tables::mstate_pending::T.delete(
            tx,
            &tables::mstate_pending::key(st.created_ms, owner, manifest),
        )?;
    }
    let dk = tables::manifest_drop::key(owner, manifest);
    if tables::manifest_drop::T
        .get(tx, &dk)?
        .is_some_and(|d| d.next_index == 0)
    {
        tables::manifest_drop::T.delete(tx, &dk)?;
    }
    Ok(())
}

/// Removes `n` references of `M` in `S` (all of them when `n >= count`); see
/// [`unref_manifest`]. Returns whether a drop was queued.
pub fn unref_manifest_n(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    manifest: &[u8; 32],
    n: u64,
    now: Ms,
) -> Result<bool, StoreError> {
    let sk = tables::space_manifest::key(space, manifest);
    let before = counter_u64(tables::space_manifest::T.get(tx, &sk)?);
    if before == 0 || n == 0 {
        return Ok(false);
    }
    let d = before.min(n);
    tables::space_manifest::T.add(tx, &sk, -to_i64(d)?)?;
    if d < before {
        return Ok(false);
    }
    // 1 → 0 in this space.
    sub_clamped(
        tx,
        tables::mroot::T,
        &tables::mroot::key(owner, manifest),
        1,
    )?;
    let registered_here = tables::mstate::T
        .get(tx, &tables::mstate::key(owner, manifest))?
        .is_some_and(|s| s.space_id == *space);
    if !registered_here {
        tables::manifest_space::T
            .delete(tx, &tables::manifest_space::key(owner, manifest, space))?;
    }
    if tables::mroot::T.get(tx, &tables::mroot::key(owner, manifest))? == 0
        && tables::chunk_ref::T.get(tx, &tables::chunk_ref::key(owner, manifest))? == 0
    {
        // Spec 8.5: "if no other version in any space references its manifest, removes
        // the manifest's edges".
        return enqueue_drop(tx, owner, manifest, now);
    }
    Ok(false)
}

/// `unref_manifest(S, M)` (S-9.4.4): `space_manifest[S, M] -= 1`; on 1 → 0 `mroot[O, M]
/// -= 1` and `manifest_space[O, M, S]` is removed unless M was registered through S; if
/// nothing references M any more (`mroot = 0`, `chunk_ref[O, M] = 0`) its drop is queued.
pub fn unref_manifest(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    manifest: &[u8; 32],
    now: Ms,
) -> Result<bool, StoreError> {
    unref_manifest_n(tx, owner, space, manifest, 1, now)
}

// ---------------------------------------------------------------------------------------
// Dropping a manifest (S-9.4.5)
// ---------------------------------------------------------------------------------------

/// Progress of one drop transaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DropStep {
    /// Nothing queued.
    Absent,
    /// A new reference revived the manifest; the queue row was removed.
    Revived,
    /// Some edges removed; more remain.
    Progress(u32),
    /// The manifest's state is gone.
    Done,
}

/// One drop transaction of ≤ [`DROP_BATCH`] edges (S-9.4.5): re-check that nothing
/// references the manifest (unless the drop has started or rolls back an incomplete
/// registration), remove edges with their refcounts (cascading through nested
/// manifests), and after the last edge delete the manifest state and mark its own chunk
/// when unreferenced.
pub fn drop_manifest_step(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    manifest: &[u8; 32],
    now: Ms,
) -> Result<DropStep, StoreError> {
    let dk = tables::manifest_drop::key(owner, manifest);
    let Some(mut d) = tables::manifest_drop::T.get(tx, &dk)? else {
        return Ok(DropStep::Absent);
    };
    let mk = tables::mstate::key(owner, manifest);
    let st = tables::mstate::T.get(tx, &mk)?;
    let forced = d.next_index > 0 || st.is_none_or(|s| !s.complete);
    if !forced
        && (tables::mroot::T.get(tx, &tables::mroot::key(owner, manifest))? > 0
            || tables::chunk_ref::T.get(tx, &tables::chunk_ref::key(owner, manifest))? > 0)
    {
        tables::manifest_drop::T.delete(tx, &dk)?;
        return Ok(DropStep::Revived);
    }
    let prefix = {
        let mut k = tables::medge::key(owner, manifest, 0);
        k.truncate(64);
        k
    };
    let mut buf = Vec::new();
    let batch = tx.maintenance_page(DROP_BATCH);
    let rows = tables::medge::T.scan(tx, KeyRange::prefix(&prefix, &mut buf), batch, Dir::Asc)?;
    tx.prefetch(&mut rows.iter().flat_map(|(_, c)| {
        [
            (Table::OwnerChunk, tables::owner_chunk::key(owner, c)),
            (Table::Mstate, tables::mstate::key(owner, c)),
            (Table::ChunkRef, tables::chunk_ref::key(owner, c)),
            (Table::MedgeSet, tables::medge_set::key(owner, manifest, c)),
            (Table::MedgeRev, tables::medge_rev::key(owner, c, manifest)),
        ]
    }))?;
    let mut removed = 0u32;
    for (k, c) in &rows {
        let idx = tables::medge::decode_key(k)?.index;
        tx.delete(Table::Medge, k)?;
        tables::medge_set::T.add(tx, &tables::medge_set::key(owner, manifest, c), -1)?;
        tables::medge_rev::T.add(tx, &tables::medge_rev::key(owner, c, manifest), -1)?;
        chunk_ref_add(tx, owner, c, -1, now)?;
        d.next_index = idx.saturating_add(1);
        removed += 1;
    }
    if rows.len() == batch {
        tables::manifest_drop::T.put(tx, &dk, &d)?;
        return Ok(DropStep::Progress(removed));
    }
    // After the last edge.
    if let Some(st) = st {
        tables::mstate::T.delete(tx, &mk)?;
        tables::mstate_pending::T.delete(
            tx,
            &tables::mstate_pending::key(st.created_ms, owner, manifest),
        )?;
    }
    let mut buf = Vec::new();
    let mprefix = {
        let mut k = tables::manifest_space::key(owner, manifest, &[0; 16]);
        k.truncate(64);
        k
    };
    tables::manifest_space::T.delete_range(tx, KeyRange::prefix(&mprefix, &mut buf))?;
    tables::manifest_drop::T.delete(tx, &dk)?;
    if tables::chunk_ref::T.get(tx, &tables::chunk_ref::key(owner, manifest))? == 0 {
        mark_chunk(tx, owner, manifest, now)?;
    }
    Ok(DropStep::Done)
}

// ---------------------------------------------------------------------------------------
// Owner row deletion (S-12.2)
// ---------------------------------------------------------------------------------------

/// Deletes `owner_chunk[O, C]` and its indexes, the reachability rows of O's spaces,
/// uncharges it if it was counted, and releases the physical object when no owner remains
/// (queueing the file delete). The caller holds the chunk's stripe lock. Returns whether
/// a `blob_delete` was queued.
pub fn delete_owner_row(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    chunk: &[u8; 32],
    now: Ms,
) -> Result<bool, StoreError> {
    delete_owner_rows(tx, &[(*owner, *chunk)], now)
}

/// Consume a bounded set of rows while the caller holds the file stripes
/// or the shared store's owner and blob locks. Read the first page of
/// reverse edges for all chunks before removing any of them. A popular
/// chunk with many more references falls back to ordinary paging.
pub(crate) fn delete_owner_rows(
    tx: &mut (impl WriteTx + ?Sized),
    selected: &[([u8; 32], [u8; 32])],
    now: Ms,
) -> Result<bool, StoreError> {
    const FIRST: usize = 32;
    if selected.is_empty() {
        return Ok(false);
    }
    let prefixes: Vec<_> = selected
        .iter()
        .map(|(_, c)| tables::chunk_space::prefix1(c))
        .collect();
    let pages = tx.prefix_keys(Table::ChunkSpace, &prefixes, FIRST)?;
    let mut locks = Vec::new();
    let mut counters = Vec::new();
    let mut spaces = HashSet::new();
    for ((owner, chunk), keys) in selected.iter().zip(&pages) {
        let Some(row) = tables::owner_chunk::T.get(tx, &tables::owner_chunk::key(owner, chunk))?
        else {
            continue;
        };
        locks.push((Table::ChunkOwner, tables::chunk_owner::key(chunk, owner)));
        locks.push((
            Table::OwnerChunkStaged,
            tables::owner_chunk_staged::key(row.staged_ms, owner, chunk),
        ));
        if let Some(at) = row.del_ms {
            locks.push((
                Table::OwnerChunkDel,
                tables::owner_chunk_del::key(at, owner, chunk),
            ));
        } else {
            counters.push((Table::NsUsed, tables::ns_used::key(owner, &row.namespace)));
            counters.push((
                Table::WriterUsed,
                tables::writer_used::key(&row.space_id, &row.writer),
            ));
        }
        // Two different owners can release the same chunk in one page.
        // Reserve the physical retirement key even before the first decrement.
        if let Some(blob) = tables::blob::T.get(tx, &tables::blob::key(chunk))? {
            match blob.object {
                Some(object) => locks.push((
                    Table::ObjectReap,
                    tables::object_reap::key(
                        now.saturating_add(super::objects::RECOVERY_WINDOW),
                        &object,
                    ),
                )),
                None => locks.push((Table::BlobDelete, tables::blob_delete::key(chunk))),
            }
        }
        for k in keys {
            let space = tables::chunk_space::decode_key(k)?.space_id;
            spaces.insert(space);
            locks.push((Table::ChunkSpace, k.clone()));
            locks.push((Table::SpaceChunk, tables::space_chunk::key(&space, chunk)));
        }
    }
    tx.prefetch(&mut spaces.iter().map(|s| (Table::Space, tables::space::key(s))))?;
    tx.prefetch_for_update(&mut counters.into_iter())?;
    tx.prepare_writes(&mut locks.into_iter())?;
    let mut queued = false;
    for ((owner, chunk), keys) in selected.iter().zip(pages) {
        queued |= delete_one(tx, owner, chunk, now, keys, FIRST)?;
    }
    Ok(queued)
}

fn delete_one(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    chunk: &[u8; 32],
    now: Ms,
    mut keys: Vec<Vec<u8>>,
    mut page_size: usize,
) -> Result<bool, StoreError> {
    let ok = tables::owner_chunk::key(owner, chunk);
    let Some(row) = tables::owner_chunk::T.get(tx, &ok)? else {
        return Ok(false);
    };
    tables::owner_chunk::T.delete(tx, &ok)?;
    tables::chunk_owner::T.delete(tx, &tables::chunk_owner::key(chunk, owner))?;
    tables::owner_chunk_staged::T.delete(
        tx,
        &tables::owner_chunk_staged::key(row.staged_ms, owner, chunk),
    )?;
    match row.del_ms {
        Some(d) => {
            tables::owner_chunk_del::T.delete(tx, &tables::owner_chunk_del::key(d, owner, chunk))?
        }
        None => uncharge(tx, owner, &row)?,
    }
    // Reachability rows of spaces owned by O (or already gone).
    let prefix = tables::chunk_space::prefix1(chunk);
    loop {
        for k in &keys {
            let s = tables::chunk_space::decode_key(k)?.space_id;
            let mine = tables::space::T
                .get(tx, &tables::space::key(&s))?
                .is_none_or(|sp| sp.owner == *owner);
            if mine {
                tx.delete(Table::ChunkSpace, k)?;
                tables::space_chunk::T.delete(tx, &tables::space_chunk::key(&s, chunk))?;
            }
        }
        if keys.len() < page_size {
            break;
        }
        let mut buf = Vec::new();
        let r = KeyRange::prefix(&prefix, &mut buf)
            .with_start(std::ops::Bound::Excluded(keys.last().unwrap().as_slice()));
        page_size = 1000;
        keys = tables::chunk_space::T.scan_keys(tx, r, page_size, Dir::Asc)?;
    }
    let bk = tables::blob::key(chunk);
    let Some(mut blob) = tables::blob::T.get(tx, &bk)? else {
        return Ok(false);
    };
    blob.owners = blob.owners.saturating_sub(1);
    if blob.owners == 0 {
        tables::blob::T.delete(tx, &bk)?;
        if let Some(object) = blob.object {
            super::objects::retire_at(tx, &object, now, blob.placement)?;
        } else {
            let row = BlobDeleteRow::default();
            tables::blob_delete::T.put(tx, &tables::blob_delete::key(chunk), &row)?;
        }
        return Ok(true);
    }
    tables::blob::T.put(tx, &bk, &blob)?;
    Ok(false)
}

// ---------------------------------------------------------------------------------------
// Read authorization (S-9.4.7)
// ---------------------------------------------------------------------------------------

fn space_refs(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    m: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(tables::space_manifest::T.get(tx, &tables::space_manifest::key(space, m))? > 0)
}

/// Outcome of a bounded upward search ([`search_up`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Search {
    /// Some visited ancestor satisfied the predicate: the path from `start`'s parent up
    /// to (and including) that ancestor.
    Found(Vec<[u8; 32]>),
    /// Every ancestor within the bounds was visited; none satisfied it.
    NotFound,
    /// The manifest or depth bound cut the search short.
    Exceeded,
}

/// Breadth-first search upward from `start` through `medge_rev[O, X, *]` (parents P with
/// an edge to X, each required to have `mstate[O, P]`), depth at most
/// [`SEARCH_MAX_DEPTH`], visiting at most `*budget` manifests (decremented per visit).
/// `start` itself is not tested.
pub fn search_up<T: ReadTx + ?Sized>(
    tx: &mut T,
    owner: &[u8; 32],
    start: &[u8; 32],
    budget: &mut usize,
    mut hit: impl FnMut(&mut T, &[u8; 32]) -> Result<bool, StoreError>,
) -> Result<Search, StoreError> {
    let mut visited: HashSet<[u8; 32]> = HashSet::new();
    visited.insert(*start);
    // `from[p] = x`: p was discovered as a parent of x.
    let mut from: std::collections::HashMap<[u8; 32], [u8; 32]> = std::collections::HashMap::new();
    let mut queue: VecDeque<([u8; 32], usize)> = VecDeque::new();
    queue.push_back((*start, 0));
    let mut cut = false;
    while let Some((x, depth)) = queue.pop_front() {
        let prefix = {
            let mut k = tables::medge_rev::key(owner, &x, &[0; 32]);
            k.truncate(64);
            k
        };
        let mut after: Option<Vec<u8>> = None;
        loop {
            let mut buf = Vec::new();
            let mut r = KeyRange::prefix(&prefix, &mut buf);
            if let Some(a) = &after {
                r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
            }
            let rows = tables::medge_rev::T.scan(tx, r, 1000, Dir::Asc)?;
            for (k, n) in &rows {
                if *n <= 0 {
                    continue;
                }
                if depth >= SEARCH_MAX_DEPTH {
                    cut = true;
                    break;
                }
                let p = tables::medge_rev::decode_key(k)?.manifest_id;
                if visited.contains(&p) {
                    continue;
                }
                if *budget == 0 {
                    return Ok(Search::Exceeded);
                }
                *budget -= 1;
                visited.insert(p);
                if !tables::mstate::T.exists(tx, &tables::mstate::key(owner, &p))? {
                    continue;
                }
                from.insert(p, x);
                if hit(tx, &p)? {
                    let mut path = vec![p];
                    let mut cur = x;
                    while cur != *start {
                        path.push(cur);
                        cur = from[&cur];
                    }
                    path.reverse();
                    return Ok(Search::Found(path));
                }
                queue.push_back((p, depth + 1));
            }
            if rows.len() < 1000 || depth >= SEARCH_MAX_DEPTH {
                break;
            }
            after = rows.last().map(|(k, _)| k.clone());
        }
    }
    Ok(if cut {
        Search::Exceeded
    } else {
        Search::NotFound
    })
}

/// `readable(S, M)` (S-9.4.7; spec 10.3 step 2, SI-12): S holds a retained reference to
/// M directly, through the client-supplied `via` path, or through a chain of manifests
/// found by a bounded upward search (exceeding the bound is "no").
pub fn readable(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    manifest: &[u8; 32],
    via: &[[u8; 32]],
) -> Result<bool, StoreError> {
    if space_refs(tx, space, manifest)? {
        return Ok(true);
    }
    if let Some(first) = via.first()
        && via.len() <= MAX_VIA
        && space_refs(tx, space, first)?
    {
        let mut ok = true;
        for w in via.windows(2) {
            if tables::medge_set::T.get(tx, &tables::medge_set::key(owner, &w[0], &w[1]))? <= 0 {
                ok = false;
                break;
            }
        }
        if ok
            && let Some(last) = via.last()
            && tables::medge_set::T.get(tx, &tables::medge_set::key(owner, last, manifest))? > 0
        {
            return Ok(true);
        }
    }
    let mut budget = SEARCH_MAX_MANIFESTS;
    Ok(matches!(
        search_up(tx, owner, manifest, &mut budget, |tx, p| space_refs(
            tx, space, p
        ))?,
        Search::Found(_)
    ))
}

/// Whether O's chunk `C` is reachable from space S (spec 10.1 "chunks reachable from that
/// space", 11.3; implementation note server-storage-2): staged in or registered as an
/// edge through S (`space_chunk[S, C]`), or readable through a manifest S retains
/// ([`readable`]'s upward search, each bounded by [`SEARCH_MAX_MANIFESTS`] and all
/// together by the caller's `budget`). `known` memoizes manifests proven reachable by
/// earlier calls (siblings share their ancestors).
pub fn chunk_reachable(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    chunk: &[u8; 32],
    known: &mut HashSet<[u8; 32]>,
    budget: &mut usize,
) -> Result<bool, StoreError> {
    if tables::space_chunk::T.exists(tx, &tables::space_chunk::key(space, chunk))? {
        return Ok(true);
    }
    reachable_via(tx, owner, space, chunk, known, budget, None)
}

fn reachable_via(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    chunk: &[u8; 32],
    known: &mut HashSet<[u8; 32]>,
    budget: &mut usize,
    first_parent: Option<[u8; 32]>,
) -> Result<bool, StoreError> {
    if known.contains(chunk) || space_refs(tx, space, chunk)? {
        return Ok(true);
    }
    // Same first step, state check and visit cost as search_up. Never
    // skip over a missing manifest or an earlier, unproven branch.
    if let Some(parent) = first_parent
        && parent != *chunk
        && *budget > 0
        && tables::mstate::T.exists(tx, &tables::mstate::key(owner, &parent))?
        && (known.contains(&parent) || space_refs(tx, space, &parent)?)
    {
        *budget -= 1;
        known.insert(parent);
        return Ok(true);
    }
    let mut b = (*budget).min(SEARCH_MAX_MANIFESTS);
    let before = b;
    let found = search_up(tx, owner, chunk, &mut b, |tx, p| {
        Ok(known.contains(p) || space_refs(tx, space, p)?)
    })?;
    *budget -= before - b;
    match found {
        Search::Found(path) => {
            known.extend(path);
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// What a read names (S-9.4.7 `ReadRequest` without the segment bounds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadTarget {
    pub manifest: [u8; 32],
    pub via: Vec<[u8; 32]>,
    pub chunks: Vec<[u8; 32]>,
}

/// What a read may serve: each requested chunk with its stored size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadPlan {
    pub chunks: Vec<ReadChunk>,
}

/// The logical id goes on the wire. The physical key belongs to the
/// same authorized metadata snapshot and is never disclosed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadChunk {
    pub placement: Option<crate::pools::Target>,
    pub id: [u8; 32],
    pub object: crate::BlobKey,
    pub size: u64,
}

/// Authorization of `POST …/chunks/read` (S-9.4.7 steps 1-3; spec 10.3 step 2, 7.9):
/// the principal may read the space; S references M (directly or through manifests);
/// each chunk is M itself or an edge of M. Any failure of steps 2-3 is `not_found`.
pub fn authorize_read(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    p: &Principal,
    space: [u8; 16],
    target: &ReadTarget,
    now: Ms,
) -> Result<ReadPlan, ApiError> {
    let owner = authorize_space(&state.chains, tx, p, space, Need::Read, now)?
        .space
        .owner;
    if !readable(tx, &owner, &space, &target.manifest, &target.via)? {
        return Err(ApiError::with_detail(
            ErrorCode::NotFound,
            "the space does not reference this manifest",
        ));
    }
    plan_chunks(
        state,
        tx,
        owner,
        target.chunks.iter().map(|c| (&target.manifest, c)),
    )
}

/// Authorize one space once, and every manifest and edge separately in
/// that exact snapshot. No blob is opened until this entire plan succeeds.
pub(crate) fn authorize_reads(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    p: &Principal,
    space: [u8; 16],
    targets: &[WholeChunk],
    now: Ms,
) -> Result<ReadPlan, ApiError> {
    let owner = authorize_space(&state.chains, tx, p, space, Need::Read, now)?
        .space
        .owner;
    // A group is limited to direct roots. The ordinary route can follow
    // an indirect path, but multiplying that search by 24 here would
    // defeat the transaction bound. Prefetch only authorized stages.
    tx.prefetch(&mut targets.iter().map(|target| {
        (
            Table::SpaceManifest,
            tables::space_manifest::key(&space, &target.manifest_id.0),
        )
    }))?;
    for target in targets {
        if !space_refs(tx, &space, &target.manifest_id.0)? {
            return Err(ApiError::not_found());
        }
    }
    let pairs = targets.iter().map(|t| (&t.manifest_id.0, &t.chunk_id.0));
    plan_chunks(state, tx, owner, pairs)
}

/// Called after authorization to every manifest, either from a live space
/// or from one current object revision. Preserve order and duplicates.
pub(super) fn plan_chunks<'a>(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    owner: [u8; 32],
    pairs: impl Iterator<Item = (&'a [u8; 32], &'a [u8; 32])> + Clone,
) -> Result<ReadPlan, ApiError> {
    let count = pairs.clone().count();
    if count > 1 {
        tx.prefetch(
            &mut pairs
                .clone()
                .filter(|(m, c)| m != c)
                .map(|(m, c)| (Table::MedgeSet, tables::medge_set::key(&owner, m, c))),
        )?;
    }
    for (manifest, c) in pairs.clone() {
        if c != manifest
            && tables::medge_set::T.get(tx, &tables::medge_set::key(&owner, manifest, c))? <= 0
        {
            return Err(ApiError::with_detail(
                ErrorCode::NotFound,
                format!("the manifest has no edge to chunk {}", hex::encode(c)),
            ));
        }
    }
    if count > 1 {
        tx.prefetch(
            &mut pairs
                .clone()
                .map(|(_, c)| (Table::Blob, tables::blob::key(c))),
        )?;
    }
    let mut out = Vec::with_capacity(count);
    for (_, c) in pairs {
        let blob = tables::blob::T
            .get(tx, &tables::blob::key(c))?
            .ok_or_else(|| {
                ApiError::with_detail(
                    ErrorCode::NotFound,
                    format!("chunk {} is not stored", hex::encode(c)),
                )
            })?;
        if (state.blobs.shared() || blob.placement.is_some()) != blob.object.is_some() {
            return Err(ApiError::internal("ciphertext backend mismatch"));
        }
        out.push(ReadChunk {
            placement: blob.placement,
            id: *c,
            object: crate::BlobKey(blob.object.unwrap_or(*c)),
            size: blob.size,
        });
    }
    Ok(ReadPlan { chunks: out })
}

#[cfg(test)]
mod tests;
