//! File-backed uploads. Overlap durable writes for a bounded group of
//! already authenticated chunks, then publish their ownership together.
//! The existing stripe locks fence the entire write, commit and cleanup.
use super::*;
use crate::domain::manifests;
use crate::store::{Table, tables::blob_delete};
use fsync_proto::ErrorCode;
use futures_util::FutureExt;

async fn publish(
    st: &AppState,
    principal: &Principal,
    ctx: &StageCtx,
    items: &[Verified],
    finish: bool,
) -> ApiResult<()> {
    let state = st.clone();
    let caller = principal.clone();
    let ctx = ctx.clone();
    let items = items.to_vec();
    run_write(st.meta.clone(), move |tx| {
        let now = state.now_ms();
        // Check authorization again after the file I/O, in the same snapshot
        // as the reservation and every charge (TOCTOU-1).
        objects::authorize_upload(&state, tx, &caller, &ctx, now)?;
        let intents = items
            .iter()
            .filter(|v| v.at.is_some())
            .map(|v| (Table::BlobDelete, blob_delete::key(&v.chunk_id)));
        manifests::prefetch_stage(
            tx,
            &ctx,
            items.iter().map(|item| &item.chunk_id),
            now,
            intents,
        )?;
        for item in &items {
            manifests::stage_stored(tx, &ctx, &item.chunk_id, item.len, now, None)?;
            if item.at.is_some() {
                manifests::finish_file_install(tx, &item.chunk_id, now)?;
            }
        }
        if finish {
            finish_upload_reservation(tx, &ctx.reservation_id, &ctx.space_id, &ctx.writer)?;
        }
        Ok(())
    })
    .await
}

async fn clean_unpublished(st: &AppState, rest: &[Verified]) -> ApiResult<()> {
    // A duplicate may have been published earlier or by a different owner.
    // After an ambiguous database failure keep objects until metadata is known.
    let ids = rest
        .iter()
        .filter(|v| v.at.is_some())
        .map(|v| v.chunk_id)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(());
    }
    let referenced = manifests::fence_file_deletion(st, &ids).await?;
    for (id, keep) in ids.into_iter().zip(referenced) {
        if !keep {
            st.blobs.delete(BlobKey(id)).await?;
        }
    }
    Ok(())
}

pub(super) async fn store(
    st: &AppState,
    spool: &mut Spool,
    mut rest: &[Verified],
    ctx: &StageCtx,
    caller: &Principal,
    staged: &mut Vec<ChunkId>,
) -> ApiResult<Option<([u8; 32], ApiError)>> {
    while !rest.is_empty() {
        let items = page(rest, 12);
        let permit = st
            .file_batches
            .acquire()
            .await
            .map_err(|_| ApiError::unavailable())?;
        let ids = items.iter().map(|v| v.chunk_id).collect::<Vec<_>>();
        let _guards = st.chunk_locks.lock_many(&ids).await;
        // A crash after rename can leave a file with no ownership record.
        // Commit one batch of cleanup records before the first rename. The
        // worker waits for the same stripes and rechecks ownership. A
        // successful publication clears these records atomically.
        let installs = items
            .iter()
            .filter(|v| v.at.is_some())
            .map(|v| v.chunk_id)
            .collect::<Vec<_>>();
        let record = async move {
            if !installs.is_empty() {
                run_write(st.meta.clone(), move |tx| {
                    manifests::queue_file_cleanup(tx, &installs)
                })
                .await?;
            }
            Ok::<_, crate::StoreError>(())
        }
        .shared();
        let mut writes = Vec::with_capacity(items.len());
        for v in items {
            // Read the whole bounded group before starting any file writes.
            // Repeated IDs have no second copy in the spool.
            let data = match v.at {
                Some(at) => Some(spool.read(at, v.len).await?),
                None => None,
            };
            let committed = record.clone();
            writes.push(async move {
                if let Some(bytes) = data {
                    let ready = Box::pin(async move {
                        committed
                            .await
                            .map_err(|_| crate::BlobError::Unavailable("file cleanup record"))
                    });
                    st.blobs
                        .put_after(BlobKey(v.chunk_id), bytes, ready)
                        .await?;
                }
                Ok::<_, ApiError>(())
            });
        }
        // Always join the outstanding writes before dropping locks or removing
        // failed objects. Completion order does not affect the response.
        let (recorded, results) = tokio::join!(record, futures_util::future::join_all(writes));
        drop(permit);
        recorded?;
        let written = results.iter().map(Result::is_ok).collect::<Vec<_>>();
        let mut failure = results
            .into_iter()
            .enumerate()
            .find_map(|(i, r)| r.err().map(|e| (i, e)));
        let count = failure.as_ref().map_or(items.len(), |f| f.0);
        if count != 0 {
            let ready = &items[..count];
            let finish = count == rest.len();
            match publish(st, caller, ctx, ready, finish).await {
                Ok(()) => staged.extend(ready.iter().map(|v| ChunkId(v.chunk_id))),
                // Recover the successful prefix only when the failed batch was
                // rolled back with a deterministic reservation error. Never
                // retry an uncertain commit.
                Err(e) if count > 1 && e.code() == &ErrorCode::ReservationExceeded => {
                    for (i, v) in ready.iter().enumerate() {
                        let last = finish && i + 1 == ready.len();
                        if let Err(e) =
                            publish(st, caller, ctx, std::slice::from_ref(v), last).await
                        {
                            failure = Some((i, e));
                            break;
                        }
                        staged.push(ChunkId(v.chunk_id));
                    }
                }
                Err(e) => failure = Some((0, e)),
            }
        }
        if let Some((i, e)) = failure {
            let unpublished = items
                .iter()
                .zip(written)
                .skip(i)
                .filter_map(|(v, written)| written.then_some(*v))
                .collect::<Vec<_>>();
            // The cleanup records are still queued if this fails. Never let
            // that hide the original failure or the chunks already staged.
            if let Err(error) = clean_unpublished(st, &unpublished).await {
                tracing::warn!("upload cleanup deferred: {error}");
            }
            return Ok(Some((items[i].chunk_id, e)));
        }
        rest = &rest[items.len()..];
    }
    Ok(None)
}
