//! Cross-replica lifecycle for shared objects. The network PUT never holds
//! a database transaction. The only way to publish a generation is to consume
//! its pending intent atomically with the verified chunk's metadata.
use super::manifests::{StageCtx, stage_stored};
use super::state::{Need, authorize_space};
use crate::store::tables::{self, ObjectReapRow, object_reap};
use crate::{
    ApiError, ApiResult, AppState, BlobKey, DAY, Ms, Principal, StoreError, WriteTx, run_write,
};
use bytes::Bytes;

const UPLOAD_WINDOW: Ms = DAY;
/// Extra time after the last logical reference was collected for in-flight
/// readers and recent database restores. Protect older backups separately.
pub const RECOVERY_WINDOW: Ms = 7 * DAY;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Intent {
    pub object: [u8; 32],
    pub deadline: Ms,
}

impl Intent {
    fn new(now: Ms) -> ApiResult<Self> {
        Ok(Self {
            object: crate::ids::random_bytes()?,
            deadline: now.saturating_add(UPLOAD_WINDOW),
        })
    }

    fn save(self, tx: &mut dyn WriteTx) -> Result<(), StoreError> {
        object_reap::T.put(
            tx,
            &object_reap::key(self.deadline, &self.object),
            &ObjectReapRow { pending: true },
        )
    }

    fn abandon(self, tx: &mut dyn WriteTx, id: &[u8; 32], now: Ms) -> Result<(), StoreError> {
        let key = object_reap::key(self.deadline, &self.object);
        if !object_reap::T.exists(tx, &key)?
            && !tables::blob::T
                .get(tx, &tables::blob::key(id))?
                .is_some_and(|row| row.object == Some(self.object))
        {
            retire(tx, &self.object, now)?;
        }
        Ok(())
    }

    /// Never make an object visible after cleanup has claimed it. Comparing
    /// only the local clock would let a slow replica race with the reaper.
    fn publish(
        self,
        tx: &mut dyn WriteTx,
        ctx: &StageCtx,
        id: &[u8; 32],
        size: u64,
        now: Ms,
    ) -> ApiResult<()> {
        let key = object_reap::key(self.deadline, &self.object);
        if now >= self.deadline || !object_reap::T.get(tx, &key)?.is_some_and(|r| r.pending) {
            return Err(ApiError::unavailable());
        }
        if !existing(tx, id)? {
            object_reap::T.delete(tx, &key)?;
        }
        // A losing PUT leaves its intent queued. The object's fresh random
        // key has never been published and cannot be used by a later upload.
        stage_stored(tx, ctx, id, size, now, Some(self.object))?;
        Ok(())
    }
}

fn existing(tx: &mut dyn WriteTx, id: &[u8; 32]) -> ApiResult<bool> {
    match tables::blob::T.get(tx, &tables::blob::key(id))? {
        Some(row) if row.object.is_none() => {
            Err(ApiError::internal("missing shared object mapping"))
        }
        row => Ok(row.is_some()),
    }
}

pub async fn upload(
    st: &AppState,
    ctx: &StageCtx,
    principal: &Principal,
    id: [u8; 32],
    size: u64,
    bytes: Option<Bytes>,
) -> ApiResult<()> {
    let intent = Intent::new(st.now_ms())?;
    let (state, sc, p) = (st.clone(), ctx.clone(), principal.clone());
    let need_put = run_write(st.meta.clone(), move |tx| {
        let now = state.now_ms();
        authorize_space(&state.chains, tx, &p, sc.space_id, Need::Write, now)?;
        if existing(tx, &id)? {
            stage_stored(tx, &sc, &id, size, now, None)?;
            return Ok::<_, ApiError>(false);
        }
        intent.save(tx)?;
        Ok(true)
    })
    .await?;
    if !need_put {
        return Ok(());
    }
    let data = bytes.ok_or_else(ApiError::unavailable)?;
    let result = async {
        st.blobs.put(BlobKey(intent.object), data).await?;
        let (state, sc, p) = (st.clone(), ctx.clone(), principal.clone());
        run_write(st.meta.clone(), move |tx| {
            let now = state.now_ms();
            authorize_space(&state.chains, tx, &p, sc.space_id, Need::Write, now)?;
            intent.publish(tx, &sc, &id, size, now)
        })
        .await
    }
    .await;
    if result.is_err() {
        // A process could have been suspended after saving an intent but
        // before sending the PUT, even past the reaper's DELETE. Re-enqueue
        // a late write, but never a generation published by an ambiguous commit.
        let now = st.now_ms();
        run_write(st.meta.clone(), move |tx| intent.abandon(tx, &id, now)).await?;
    }
    result
}

pub fn retire(
    tx: &mut (impl WriteTx + ?Sized),
    object: &[u8; 32],
    now: Ms,
) -> Result<(), StoreError> {
    let key = object_reap::key(now.saturating_add(RECOVERY_WINDOW), object);
    object_reap::T.put(tx, &key, &ObjectReapRow { pending: false })
}

/// Once committed, even a delayed concurrent staging transaction can no
/// longer publish this upload. Keep the record until DELETE has succeeded.
pub fn fence(tx: &mut dyn WriteTx, key: &[u8]) -> Result<bool, StoreError> {
    let Some(mut row) = object_reap::T.get(tx, key)? else {
        return Ok(false);
    };
    if row.pending {
        row.pending = false;
        object_reap::T.put(tx, key, &row)?;
    }
    Ok(true)
}

/// Fence one bounded page in PostgreSQL, delete outside the transaction,
/// then acknowledge successes together. A crash between those steps only
/// causes another idempotent DELETE of the same immutable generation.
pub async fn reap(
    db: std::sync::Arc<dyn crate::MetaStore>,
    blobs: std::sync::Arc<dyn crate::BlobStore>,
    now: Ms,
) -> ApiResult<u64> {
    use crate::{Dir, KeyRange};
    use futures_util::{StreamExt, stream};
    use std::ops::Bound;
    const PAGE: usize = 128;
    let mut total = 0;
    loop {
        let batch = run_write(db.clone(), move |tx| {
            let end = object_reap::prefix1(now.saturating_add(1));
            let range = KeyRange::new(Bound::Unbounded, Bound::Excluded(&end));
            let keys = object_reap::T.scan_keys(tx, range, PAGE, Dir::Asc)?;
            let mut batch = Vec::with_capacity(keys.len());
            for key in keys {
                if fence(tx, &key)? {
                    let object = object_reap::decode_key(&key)?.object;
                    batch.push((key, BlobKey(object)));
                }
            }
            Ok::<_, StoreError>(batch)
        })
        .await?;
        if batch.is_empty() {
            return Ok(total);
        }
        let last = batch.len() < PAGE;
        let mut results = stream::iter(batch)
            .map(|(key, object)| {
                let blobs = blobs.clone();
                async move { blobs.delete(object).await.map(|()| key) }
            })
            .buffer_unordered(16);
        let mut done = Vec::new();
        let mut failure = None;
        while let Some(result) = results.next().await {
            match result {
                Ok(key) => done.push(key),
                Err(err) => failure = Some(err),
            }
        }
        total += done.len() as u64;
        if !done.is_empty() {
            run_write(db.clone(), move |tx| {
                for key in &done {
                    object_reap::T.delete(tx, key)?;
                }
                Ok::<_, StoreError>(())
            })
            .await?;
        }
        if let Some(e) = failure {
            return Err(e.into());
        }
        if last {
            return Ok(total);
        }
    }
}

#[cfg(test)]
mod tests;
