//! Cross-replica lifecycle for shared objects. The network PUT never holds
//! a database transaction. The only way to publish a generation is to consume
//! its pending intent atomically with the verified chunk's metadata.
use super::manifests::{StageCtx, stage_stored};
use super::state::{Need, authorize_space};
use crate::store::tables::{self, ObjectReapRow, object_reap};
use crate::{
    ApiError, ApiResult, AppState, BlobKey, DAY, Ms, Principal, StoreError, WriteTx, run_write,
};
mod upload;
pub(crate) use upload::{Upload, authorize_upload, upload};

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
    const GROUP: usize = 24;
    let mut total = 0;
    loop {
        let keys = crate::store::run_read(db.clone(), move |tx| {
            let end = object_reap::prefix1(now.saturating_add(1));
            let range = KeyRange::new(Bound::Unbounded, Bound::Excluded(&end));
            object_reap::T.scan_keys(tx, range, PAGE, Dir::Asc)
        })
        .await?;
        let last = keys.len() < PAGE;
        let mut batch = Vec::with_capacity(keys.len());
        for part in keys.chunks(GROUP) {
            let part = part.to_vec();
            batch.extend(
                run_write(db.clone(), move |tx| {
                    tx.prefetch_for_update(
                        &mut part.iter().map(|k| (object_reap::TABLE, k.clone())),
                    )?;
                    let mut fenced = Vec::with_capacity(part.len());
                    for key in &part {
                        if fence(tx, key)? {
                            let object = object_reap::decode_key(key)?.object;
                            fenced.push((key.clone(), BlobKey(object)));
                        }
                    }
                    Ok::<_, StoreError>(fenced)
                })
                .await?,
            );
        }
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
        for group in done.chunks(GROUP) {
            let group = group.to_vec();
            run_write(db.clone(), move |tx| {
                tx.prefetch_for_update(&mut group.iter().map(|k| (object_reap::TABLE, k.clone())))?;
                for key in &group {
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
