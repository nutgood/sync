//! File-backed uploads. Overlap durable writes for a bounded group of
//! already authenticated chunks, then publish their ownership together.
//! The existing stripe locks fence the entire write, commit and cleanup.
use super::*;
use fsync_proto::ErrorCode;

const FILES: usize = 12;
const BUFFER: u64 = 16 * 1024 * 1024;

fn page(items: &[Verified]) -> &[Verified] {
    let mut size = 0;
    let count = items
        .iter()
        .take(FILES)
        .take_while(|v| {
            size += v.len;
            size <= BUFFER
        })
        .count();
    &items[..count]
}

async fn publish(
    st: &AppState,
    principal: &Principal,
    ctx: &StageCtx,
    items: &[Verified],
) -> ApiResult<()> {
    let state = st.clone();
    let caller = principal.clone();
    let ctx = ctx.clone();
    let items = items.to_vec();
    run_write(st.meta.clone(), move |tx| {
        let now = state.now_ms();
        // Check authorization again after the file I/O, in the same snapshot
        // as the reservation and every charge (TOCTOU-1).
        authorize_space(&state.chains, tx, &caller, ctx.space_id, Need::Write, now)?;
        for item in &items {
            stage_chunk(tx, &ctx, &item.chunk_id, item.len, now)?;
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
    let unused = run_read(st.meta.clone(), move |tx| {
        let mut unused = Vec::new();
        for id in &ids {
            if !tables::blob::T.exists(tx, &tables::blob::key(id))? {
                unused.push(*id);
            }
        }
        Ok::<_, ApiError>(unused)
    })
    .await?;
    for id in unused {
        st.blobs.delete(BlobKey(id)).await?;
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
        let items = page(rest);
        let permit = st
            .file_batches
            .acquire()
            .await
            .map_err(|_| ApiError::unavailable())?;
        let ids = items.iter().map(|v| v.chunk_id).collect::<Vec<_>>();
        let _guards = st.chunk_locks.lock_many(&ids).await;
        let mut writes = Vec::with_capacity(items.len());
        for v in items {
            // Read the whole bounded group before starting any file writes.
            // Repeated IDs have no second copy in the spool.
            let data = match v.at {
                Some(at) => Some(spool.read(at, v.len).await?),
                None => None,
            };
            writes.push(async move {
                if let Some(bytes) = data {
                    st.blobs.put(BlobKey(v.chunk_id), bytes).await?;
                }
                Ok::<_, ApiError>(())
            });
        }
        // Always join the outstanding writes before dropping locks or removing
        // failed objects. Completion order does not affect the response.
        let results = futures_util::future::join_all(writes).await;
        drop(permit);
        let written = results.iter().map(Result::is_ok).collect::<Vec<_>>();
        let mut failure = results
            .into_iter()
            .enumerate()
            .find_map(|(i, r)| r.err().map(|e| (i, e)));
        let count = failure.as_ref().map_or(items.len(), |f| f.0);
        if count != 0 {
            let ready = &items[..count];
            match publish(st, caller, ctx, ready).await {
                Ok(()) => staged.extend(ready.iter().map(|v| ChunkId(v.chunk_id))),
                // Recover the successful prefix only when the failed batch was
                // rolled back with a deterministic reservation error. Never
                // retry an uncertain commit.
                Err(e) if count > 1 && e.code() == &ErrorCode::ReservationExceeded => {
                    for (i, v) in ready.iter().enumerate() {
                        if let Err(e) = publish(st, caller, ctx, std::slice::from_ref(v)).await {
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
            clean_unpublished(st, &unpublished).await?;
            return Ok(Some((items[i].chunk_id, e)));
        }
        rest = &rest[items.len()..];
    }
    Ok(None)
}
