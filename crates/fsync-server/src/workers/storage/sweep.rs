//! Sweep expired staging records and retired chunks. Recheck both the
//! timestamp and the live references in the writer, even for a page read
//! immediately before the transaction. Another server may have revived it.
use super::{BATCH, GC_GRACE_MS, STAGED_TTL_MS, Worker, upto};
use crate::domain::manifests::delete_owner_rows;
use crate::store::{Dir, Table, run_read, run_write, tables};
use crate::{ApiError, AppState, Ms, StoreError, WriteTx};
use futures_util::{StreamExt, stream};
use std::collections::HashMap;
use std::ops::Bound;

// The lanes share the normal pool. Keep at least two thirds of it for
// interactive operations on a default configuration. SQLite has one writer.
const LANES: usize = 4;
const FILE_GROUP: usize = 32;
// Shared stores need no in-process file stripes. Amortize the PostgreSQL
// commit over more chunks, bounded by the reverse lookup (32 per chunk).
const OBJECT_GROUP: usize = 80;
const WINDOW: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChunkIndex {
    Staged,
    Deleted,
}

#[derive(Clone)]
struct Candidate {
    at: Ms,
    owner: [u8; 32],
    chunk: [u8; 32],
    index: Vec<u8>,
}

impl ChunkIndex {
    fn table(self) -> Table {
        match self {
            Self::Staged => Table::OwnerChunkStaged,
            Self::Deleted => Table::OwnerChunkDel,
        }
    }
    fn decode(self, index: Vec<u8>) -> Result<Candidate, StoreError> {
        let (at, owner, chunk) = match self {
            Self::Staged => {
                let k = tables::owner_chunk_staged::decode_key(&index)?;
                (k.staged_ms, k.owner, k.chunk_id)
            }
            Self::Deleted => {
                let k = tables::owner_chunk_del::decode_key(&index)?;
                (k.del_ms, k.owner, k.chunk_id)
            }
        };
        Ok(Candidate {
            at,
            owner,
            chunk,
            index,
        })
    }
}

fn collect(
    tx: &mut dyn WriteTx,
    which: ChunkIndex,
    now: Ms,
    rows: &[Candidate],
) -> Result<(u64, bool), StoreError> {
    tx.prefetch_for_update(&mut rows.iter().flat_map(|c| {
        [
            (
                Table::OwnerChunk,
                tables::owner_chunk::key(&c.owner, &c.chunk),
            ),
            (Table::Blob, tables::blob::key(&c.chunk)),
        ]
    }))?;
    tx.prefetch(&mut rows.iter().flat_map(|c| {
        [
            (Table::ChunkRef, tables::chunk_ref::key(&c.owner, &c.chunk)),
            (Table::Mstate, tables::mstate::key(&c.owner, &c.chunk)),
        ]
    }))?;
    let mut selected = Vec::new();
    let mut stale = Vec::new();
    for c in rows {
        let owner = &c.owner;
        let chunk = &c.chunk;
        let row = tables::owner_chunk::T.get(tx, &tables::owner_chunk::key(owner, chunk))?;
        let indexed = row.as_ref().is_some_and(|r| match which {
            ChunkIndex::Staged => r.del_ms.is_none() && r.staged_ms == c.at,
            ChunkIndex::Deleted => r.del_ms == Some(c.at),
        });
        if indexed
            && tables::chunk_ref::T.get(tx, &tables::chunk_ref::key(owner, chunk))? == 0
            && !tables::mstate::T.exists(tx, &tables::mstate::key(owner, chunk))?
        {
            selected.push((*owner, *chunk));
        } else {
            stale.push((which.table(), c.index.clone()));
        }
    }
    let queued = delete_owner_rows(tx, &selected, now)?;
    tx.prepare_writes(&mut stale.iter().cloned())?;
    for (table, key) in stale {
        tx.delete(table, &key)?;
    }
    Ok((selected.len() as u64, queued))
}

#[derive(Default)]
struct Progress {
    deleted: u64,
    skipped: u64,
    first: Option<StoreError>,
}

impl Progress {
    fn skip(&mut self, error: StoreError, n: usize) {
        self.skipped += n as u64;
        self.first.get_or_insert(error);
    }
}

async fn lane(
    state: &AppState,
    which: ChunkIndex,
    now: Ms,
    rows: Vec<Candidate>,
) -> Result<Progress, StoreError> {
    let mut progress = Progress::default();
    let group_size = if state.blobs.shared() {
        OBJECT_GROUP
    } else {
        FILE_GROUP
    };
    for page in rows.chunks(group_size) {
        let mut pending = vec![page];
        while let Some(group) = pending.pop() {
            // File deletes and uploads need the same local stripes. Shared
            // immutable generations are fenced entirely in PostgreSQL.
            let guards = if state.blobs.shared() {
                Vec::new()
            } else {
                let ids: Vec<_> = group.iter().map(|c| c.chunk).collect();
                state.chunk_locks.lock_many(&ids).await
            };
            let work = group.to_vec();
            let result =
                run_write(state.meta.clone(), move |tx| collect(tx, which, now, &work)).await;
            drop(guards);
            match result {
                Ok((n, queued)) => {
                    progress.deleted += n;
                    if queued {
                        state.kicks.kick(Worker::BlobDeletes);
                    }
                }
                Err(StoreError::TooLarge | StoreError::Corrupt { .. }) if group.len() > 1 => {
                    // One undecodable row should not strand its neighbors.
                    let (a, b) = group.split_at(group.len() / 2);
                    pending.extend([b, a]);
                }
                // Leave the original keys due. Do not hammer a busy owner
                // by restarting the pass or splitting every lock conflict.
                Err(
                    error @ (StoreError::Corrupt { .. }
                    | StoreError::TooLarge
                    | StoreError::Conflict),
                ) => progress.skip(error, group.len()),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(progress)
}

/// Use the stable end of a pass and advance past retries. The next pass
/// starts at the beginning, including delayed or concurrent inserts.
pub(super) async fn sweep_chunks(state: &AppState, which: ChunkIndex) -> Result<u64, ApiError> {
    let ttl = match which {
        ChunkIndex::Staged => STAGED_TTL_MS,
        ChunkIndex::Deleted => GC_GRACE_MS,
    };
    let now = state.now_ms();
    let lanes = state
        .meta
        .cluster_store()
        .map_or(1, |db| db.scan_lanes().clamp(1, LANES));
    // Deadlines with the same timestamp are ordered by owner. A large
    // deletion can otherwise fill an entire page with a single owner.
    let window = if lanes > 1 { WINDOW } else { BATCH };
    let mut progress = Progress::default();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let start = after.take();
        let keys = run_read(state.meta.clone(), move |tx| {
            let end =
                tables::owner_chunk_staged::prefix1(now.saturating_sub(ttl).saturating_add(1));
            let mut range = upto(&end);
            if let Some(key) = &start {
                range = range.with_start(Bound::Excluded(key));
            }
            match which {
                ChunkIndex::Staged => {
                    tables::owner_chunk_staged::T.scan_keys(tx, range, window, Dir::Asc)
                }
                ChunkIndex::Deleted => {
                    tables::owner_chunk_del::T.scan_keys(tx, range, window, Dir::Asc)
                }
            }
        })
        .await?;
        let complete = keys.len() < window;
        after = keys.last().cloned();
        let mut work = vec![vec![]; lanes];
        let mut assignments = HashMap::new();
        for key in keys {
            match which.decode(key) {
                // Keep an owner's counters in one lane. Give each new
                // owner to the lane with the least work so far.
                Ok(c) => {
                    let lane = *assignments
                        .entry(c.owner)
                        .or_insert_with(|| (0..lanes).min_by_key(|&i| work[i].len()).unwrap());
                    work[lane].push(c);
                }
                Err(e) => progress.skip(e, 1),
            }
        }
        let mut tasks = stream::iter(work)
            .map(|rows| lane(state, which, now, rows))
            .buffer_unordered(lanes);
        while let Some(result) = tasks.next().await {
            let part = result?;
            progress.deleted += part.deleted;
            progress.skipped += part.skipped;
            if progress.first.is_none() {
                progress.first = part.first;
            }
        }
        if complete {
            break;
        }
    }
    if let Some(error) = progress.first {
        tracing::warn!(
            ?which,
            deleted = progress.deleted,
            deferred = progress.skipped,
            "chunk cleanup left work for the next pass"
        );
        return Err(error.into());
    }
    Ok(progress.deleted)
}
