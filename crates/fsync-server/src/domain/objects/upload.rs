//! One bounded group of already verified ciphertext. Group commit amortizes
//! the two durable writes (intent, publication). Never hold a transaction open
//! across a PUT. Concurrent requests may choose different object generations.
use super::*;
use crate::auth::session::lookup_session_tx;
use crate::domain::quota::finish_upload_reservation;
use crate::http::storage::ObjectPhase;
use bytes::Bytes;
use futures_util::{StreamExt, stream};

#[derive(Clone)]
pub(crate) struct Upload {
    pub id: [u8; 32],
    pub size: u64,
    /// None for a duplicate, possibly of a chunk in the same group.
    pub data: Option<Bytes>,
}

#[derive(Clone, Copy)]
pub(crate) struct Plan {
    id: [u8; 32],
    size: u64,
    intent: Option<Intent>,
}

/// The body or a remote PUT may have taken minutes, during which the
/// account, writer role, session or device could have been revoked.
pub(crate) fn authorize_upload(
    st: &AppState,
    tx: &mut dyn WriteTx,
    principal: &Principal,
    ctx: &StageCtx,
    now: Ms,
) -> ApiResult<()> {
    let Principal::Session { session, .. } = principal else {
        return Err(ApiError::unauthorized());
    };
    lookup_session_tx(&st.chains, tx, &session.token_hash, now)?;
    if st.pools.target(tx, ctx.space_id)? != ctx.placement {
        // A storage cutover raced the PUT. Never publish into the old pool.
        return Err(ApiError::unavailable());
    }
    authorize_space(&st.chains, tx, principal, ctx.space_id, Need::Write, now)?;
    Ok(())
}

async fn prepare(
    st: &AppState,
    ctx: &StageCtx,
    principal: &Principal,
    items: &[Upload],
) -> ApiResult<Vec<Plan>> {
    let (state, sc, caller) = (st.clone(), ctx.clone(), principal.clone());
    let candidates = candidates(items, st.now_ms(), ctx.placement)?;
    run_write(st.meta.clone(), move |tx| {
        authorize_upload(&state, tx, &caller, &sc, state.now_ms())?;
        let mut plan = candidates.clone();
        prepare_tx(tx, &sc, &mut plan)?;
        Ok(plan)
    })
    .await
}

pub(crate) fn candidates(
    items: &[Upload],
    now: Ms,
    placement: Option<crate::pools::Target>,
) -> ApiResult<Vec<Plan>> {
    items
        .iter()
        .map(|item| {
            let intent = if item.data.is_some() {
                Some(Intent::new(now, placement)?)
            } else {
                None
            };
            Ok::<_, ApiError>(Plan {
                id: item.id,
                size: item.size,
                intent,
            })
        })
        .collect()
}

pub(crate) fn prepare_tx(tx: &mut dyn WriteTx, ctx: &StageCtx, plan: &mut [Plan]) -> ApiResult<()> {
    tx.prefetch(
        &mut plan
            .iter()
            .map(|item| (crate::Table::Blob, tables::blob::key(&item.id))),
    )?;
    prefetch_intents(tx, plan)?;
    for item in plan {
        if let Some(intent) = item.intent {
            if existing(tx, &item.id, ctx)? {
                item.intent = None;
            } else {
                intent.save(tx)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn prefetch_intents(tx: &mut dyn WriteTx, plan: &[Plan]) -> Result<(), StoreError> {
    tx.prefetch_for_update(&mut plan.iter().filter_map(|item| {
        item.intent.map(|intent| {
            (
                crate::Table::ObjectReap,
                object_reap::key(intent.deadline, &intent.object),
            )
        })
    }))
}

impl Plan {
    pub(crate) fn key(&self) -> Option<BlobKey> {
        self.intent.map(|intent| BlobKey(intent.object))
    }

    pub(crate) fn stage(&self, tx: &mut dyn WriteTx, ctx: &StageCtx, now: Ms) -> ApiResult<()> {
        if let Some(intent) = self.intent {
            return intent.publish(tx, ctx, &self.id, self.size, now);
        }
        // First occurrence must be visible in this transaction. A previous
        // generation could have disappeared since prepare; never invent a
        // blob row with no backing object.
        if !existing(tx, &self.id, ctx)? {
            return Err(ApiError::unavailable());
        }
        stage_stored(tx, ctx, &self.id, self.size, now, None)?;
        Ok(())
    }
}

struct Failure {
    index: usize,
    error: ApiError,
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        // This includes uncertain commits. Never replay them.
        Self {
            index: 0,
            error: error.into(),
        }
    }
}

async fn publish(
    st: &AppState,
    ctx: &StageCtx,
    principal: &Principal,
    plan: &[Plan],
    finish: bool,
) -> Result<(), Failure> {
    let (state, sc, caller) = (st.clone(), ctx.clone(), principal.clone());
    let plan = plan.to_vec();
    run_write(st.meta.clone(), move |tx| {
        let now = state.now_ms();
        authorize_upload(&state, tx, &caller, &sc, now)
            .map_err(|error| Failure { index: 0, error })?;
        prefetch_intents(tx, &plan)?;
        crate::domain::manifests::prefetch_stage(
            tx,
            &sc,
            plan.iter().map(|item| &item.id),
            now,
            [],
        )?;
        for (index, item) in plan.iter().enumerate() {
            item.stage(tx, &sc, now)
                .map_err(|error| Failure { index, error })?;
        }
        if finish {
            finish_upload_reservation(tx, &sc.reservation_id, &sc.space_id, &sc.writer)?;
        }
        Ok(())
    })
    .await
}

/// Returns the first failed position. All earlier entries are staged,
/// regardless of PUT completion order. The caller releases the reservation
/// after a failure or an empty request.
pub(crate) async fn upload(
    st: &AppState,
    ctx: &StageCtx,
    principal: &Principal,
    items: Vec<Upload>,
    last: bool,
) -> ApiResult<Option<(usize, ApiError)>> {
    let store = match ctx.placement {
        Some(target) => st.pools.resolve(target)?,
        None => st.blobs.clone(),
    };
    if ctx.placement.is_some() {
        store.check().await?;
    }
    let plan = st
        .uploads
        .measure(ObjectPhase::Prepare, prepare(st, ctx, principal, &items))
        .await?;
    // A group can span a whole small file. Limit active PUTs independently
    // so a pair of uploads does not crowd out reads. Refill each slot as
    // it completes, even when an earlier object is slow.
    let puts = stream::iter(plan.iter().copied().zip(items).enumerate())
        .map(|(index, (item, upload))| {
            let store = &store;
            async move {
                let intent = item.intent?;
                let Some(bytes) = upload.data else {
                    return Some((index, ApiError::unavailable()));
                };
                store
                    .put(BlobKey(intent.object), bytes)
                    .await
                    .err()
                    .map(|error| (index, error.into()))
            }
        })
        .buffer_unordered(8)
        .collect::<Vec<_>>();
    let mut failure = st
        .uploads
        .measure(ObjectPhase::Put, puts)
        .await
        .into_iter()
        .flatten()
        .min_by_key(|(index, _)| *index);
    loop {
        let count = failure.as_ref().map_or(plan.len(), |f| f.0);
        if count == 0 {
            break;
        }
        match st
            .uploads
            .measure(
                ObjectPhase::Publish,
                publish(
                    st,
                    ctx,
                    principal,
                    &plan[..count],
                    last && failure.is_none(),
                ),
            )
            .await
        {
            Ok(()) => break,
            // Only a callback that aborted before COMMIT can return a
            // non-zero index. Retry a strictly shorter prefix in that case.
            Err(e) => failure = Some((e.index, e.error)),
        }
    }
    if let Some((index, _)) = &failure {
        // Even a failed PUT may have arrived after the reaper's DELETE.
        // Keep pending intents and published generations intact on ambiguity.
        let rest = plan[*index..].to_vec();
        let now = st.now_ms();
        let cleanup = run_write(st.meta.clone(), move |tx| {
            for item in &rest {
                if let Some(intent) = item.intent {
                    intent.abandon(tx, &item.id, now)?;
                }
            }
            Ok::<_, StoreError>(())
        })
        .await;
        // The caller must still learn which prefix was staged. The pending
        // intents remain queued for the reaper.
        if let Err(error) = cleanup {
            tracing::warn!("upload cleanup deferred: {error}");
        }
    }
    Ok(failure)
}
