//! Cross-replica lifecycle for shared objects. The network PUT never holds
//! a database transaction. The only way to publish a generation is to consume
//! its pending intent atomically with the verified chunk's metadata.
use super::manifests::{StageCtx, stage_stored};
use super::state::{Need, authorize_space};
use crate::store::tables::{self, ObjectReapRow, object_reap};
use crate::{
    ApiError, ApiResult, AppState, BlobKey, DAY, Ms, Principal, StoreError, WriteTx, run_write,
};
use std::time::Duration;
use tokio::time::Instant;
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
            &ObjectReapRow {
                pending: true,
                attempts: 0,
            },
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
    object_reap::T.put(
        tx,
        &key,
        &ObjectReapRow {
            pending: false,
            attempts: 0,
        },
    )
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

const PAGE: usize = 128;
const GROUP: usize = 24;
const DELETES: usize = 16;
/// Longer runs of failures look like an outage, not a few bad objects.
const FAILED_PAGES: u32 = 8;
const RETRY_MIN: Ms = 60_000;
const RETRY_MAX: Ms = DAY / 4;

#[derive(Clone, Copy)]
struct Limits {
    /// Give up on a hanging DELETE before the client's whole retry budget.
    delete: Duration,
    /// End a run after this long without any success.
    failing: Duration,
}

const LIMITS: Limits = Limits {
    delete: Duration::from_secs(30),
    failing: Duration::from_secs(300),
};

/// Delay after the given number of failed attempts.
fn backoff(attempts: u32) -> Ms {
    let doublings = attempts.saturating_sub(1).min(16);
    (RETRY_MIN << doublings).min(RETRY_MAX)
}

/// Move a failed DELETE to a later deadline in one transaction. A missing
/// record was completed or moved by another reaper, so never recreate it.
fn defer(tx: &mut dyn WriteTx, key: &[u8], now: Ms) -> Result<(), StoreError> {
    let Some(row) = object_reap::T.get(tx, key)? else {
        return Ok(());
    };
    let attempts = row.attempts.saturating_add(1);
    let object = object_reap::decode_key(key)?.object;
    object_reap::T.delete(tx, key)?;
    object_reap::T.put(
        tx,
        &object_reap::key(now.saturating_add(backoff(attempts)), &object),
        &ObjectReapRow {
            // Only fenced records reach DELETE. Never reopen one.
            pending: false,
            attempts,
        },
    )
}

/// Fence one bounded page in PostgreSQL, delete outside the transaction,
/// then acknowledge successes and defer failures. A crash between those steps
/// only causes another idempotent DELETE of the same immutable generation.
///
/// Each run tries a due record at most once. Failures do not stop healthy
/// work behind them, except when nothing succeeds for several pages. The run
/// still reports an error if any DELETE failed.
pub async fn reap(
    db: std::sync::Arc<dyn crate::MetaStore>,
    blobs: std::sync::Arc<dyn crate::BlobStore>,
    now: Ms,
) -> ApiResult<u64> {
    reap_within(db, blobs, now, LIMITS).await
}

async fn reap_within(
    db: std::sync::Arc<dyn crate::MetaStore>,
    blobs: std::sync::Arc<dyn crate::BlobStore>,
    now: Ms,
    limits: Limits,
) -> ApiResult<u64> {
    use crate::{Dir, KeyRange};
    use futures_util::{StreamExt, stream};
    use std::ops::Bound;
    let started = Instant::now();
    let mut progress = started;
    let mut failed_pages = 0;
    let mut after: Option<Vec<u8>> = None;
    let (mut total, mut deferred) = (0u64, 0u64);
    let mut stopped = false;
    loop {
        let start = after.take();
        let keys = crate::store::run_read(db.clone(), move |tx| {
            let end = object_reap::prefix1(now.saturating_add(1));
            let start = start.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            let range = KeyRange::new(start, Bound::Excluded(&end));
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
        let results: Vec<(Vec<u8>, bool)> = stream::iter(batch)
            .map(|(key, object)| {
                let blobs = blobs.clone();
                async move {
                    let result = tokio::time::timeout(limits.delete, blobs.delete(object)).await;
                    (key, matches!(result, Ok(Ok(()))))
                }
            })
            .buffer_unordered(DELETES)
            .collect()
            .await;
        // The run may have taken a while. Count the backoff from here.
        let elapsed = Ms::try_from(started.elapsed().as_millis()).unwrap_or(Ms::MAX);
        let settled = now.saturating_add(elapsed);
        for group in results.chunks(GROUP) {
            let group = group.to_vec();
            run_write(db.clone(), move |tx| {
                tx.prefetch_for_update(
                    &mut group.iter().map(|(k, _)| (object_reap::TABLE, k.clone())),
                )?;
                for (key, deleted) in &group {
                    if *deleted {
                        object_reap::T.delete(tx, key)?;
                    } else {
                        defer(tx, key, settled)?;
                    }
                }
                Ok::<_, StoreError>(())
            })
            .await?;
        }
        let deleted = results.iter().filter(|(_, deleted)| *deleted).count();
        let failed = results.len() - deleted;
        total += deleted as u64;
        deferred += failed as u64;
        if deleted > 0 {
            failed_pages = 0;
            progress = Instant::now();
        } else if failed > 0 {
            failed_pages += 1;
        }
        if last {
            break;
        }
        if failed_pages >= FAILED_PAGES
            || (failed_pages > 0 && progress.elapsed() >= limits.failing)
        {
            stopped = true;
            break;
        }
        after = keys.last().cloned();
    }
    if deferred == 0 {
        return Ok(total);
    }
    tracing::warn!(
        deleted = total,
        deferred,
        stopped,
        "object deletions failed and will be retried"
    );
    Err(ApiError::unavailable())
}

#[cfg(test)]
mod tests;
