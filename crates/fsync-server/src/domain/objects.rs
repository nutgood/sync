//! Cross-replica lifecycle for shared objects. The network PUT never holds
//! a database transaction. The only way to publish a generation is to consume
//! its pending intent atomically with the verified chunk's metadata.
use super::manifests::{StageCtx, stage_stored};
use super::state::{Need, authorize_space};
use crate::runtime::time::Instant;
use crate::store::tables::{self, ObjectReapRow, object_reap};
use crate::{
    ApiError, ApiResult, AppState, BlobKey, DAY, Ms, Principal, StoreError, WriteTx, run_write,
};
use std::time::Duration;
pub(crate) mod upload;
pub(crate) use upload::{Upload, authorize_upload, upload};

const UPLOAD_WINDOW: Ms = DAY;
/// Extra time after the last logical reference was collected for in-flight
/// readers and recent database restores. Protect older backups separately.
pub const RECOVERY_WINDOW: Ms = 7 * DAY;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Intent {
    pub object: [u8; 32],
    pub deadline: Ms,
    pub placement: Option<crate::pools::Target>,
}

impl Intent {
    pub(crate) fn new(now: Ms, placement: Option<crate::pools::Target>) -> ApiResult<Self> {
        Ok(Self {
            object: crate::ids::random_bytes()?,
            placement,
            deadline: now.saturating_add(UPLOAD_WINDOW),
        })
    }

    pub(crate) fn save(self, tx: &mut dyn WriteTx) -> Result<(), StoreError> {
        object_reap::T.put(
            tx,
            &object_reap::key(self.deadline, &self.object),
            &ObjectReapRow {
                placement: self.placement,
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
            retire_at(tx, &self.object, now, self.placement)?;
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
        if now >= self.deadline
            || self.placement != ctx.placement
            || !object_reap::T
                .get(tx, &key)?
                .is_some_and(|r| r.pending && r.placement == self.placement)
        {
            return Err(ApiError::unavailable());
        }
        if !existing(tx, id, ctx)? {
            object_reap::T.delete(tx, &key)?;
        }
        // A losing PUT leaves its intent queued. The object's fresh random
        // key has never been published and cannot be used by a later upload.
        stage_stored(tx, ctx, id, size, now, Some(self.object))?;
        Ok(())
    }
}

fn existing(tx: &mut dyn WriteTx, id: &[u8; 32], ctx: &StageCtx) -> ApiResult<bool> {
    match tables::blob::T.get(tx, &tables::blob::key(id))? {
        // While a legacy disk space moves, existing chunks may still be
        // content-addressed files. Duplicates keep that original mapping.
        Some(row) if row.object.is_none() && ctx.placement.is_none() => {
            Err(ApiError::internal("missing shared object mapping"))
        }
        row => Ok(row.is_some()),
    }
}

pub(crate) fn retire_at(
    tx: &mut (impl WriteTx + ?Sized),
    object: &[u8; 32],
    now: Ms,
    placement: Option<crate::pools::Target>,
) -> Result<(), StoreError> {
    let key = object_reap::key(now.saturating_add(RECOVERY_WINDOW), object);
    object_reap::T.put(
        tx,
        &key,
        &ObjectReapRow {
            pending: false,
            attempts: 0,
            placement,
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
const BULK_REQUEST: usize = 64;
const BULK_PAGE: usize = 8 * BULK_REQUEST;
const GROUP: usize = 256;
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

/// Settle a group with bounded round trips even if every DELETE failed.
/// Only read rows that need backoff. Never restore a key another reaper
/// has completed or moved, and never reopen a fenced generation.
fn settle(tx: &mut dyn WriteTx, group: &[(Vec<u8>, bool)], now: Ms) -> Result<(), StoreError> {
    let failed = || group.iter().filter(|(_, deleted)| !deleted);
    tx.prefetch_for_update(&mut failed().map(|(key, _)| (object_reap::TABLE, key.clone())))?;
    let mut retries = Vec::new();
    for (key, _) in failed() {
        if let Some(row) = object_reap::T.get(tx, key)? {
            let attempts = row.attempts.saturating_add(1);
            let at = now.saturating_add(backoff(attempts));
            let next = object_reap::key(at, &object_reap::decode_key(key)?.object);
            retries.push((
                next,
                ObjectReapRow {
                    pending: false,
                    attempts,
                    placement: row.placement,
                },
            ));
        }
    }
    tx.prepare_writes(
        &mut group
            .iter()
            .map(|(k, _)| k)
            .chain(retries.iter().map(|(k, _)| k))
            .map(|k| (object_reap::TABLE, k.clone())),
    )?;
    for (key, _) in group {
        object_reap::T.delete(tx, key)?;
    }
    for (key, row) in retries {
        object_reap::T.put(tx, &key, &row)?;
    }
    Ok(())
}

/// Retired records are already permanently fenced. Only a pending upload
/// needs a write before DELETE. If its intent disappeared since the scan,
/// publication may have won and we must leave the object alone.
type Retired = (BlobKey, Option<crate::pools::Target>);
async fn fence_page(
    db: &std::sync::Arc<dyn crate::MetaStore>,
    page: &[(Vec<u8>, Vec<u8>)],
) -> Result<(Vec<(Vec<u8>, Retired)>, u64), StoreError> {
    let mut ready = Vec::with_capacity(page.len());
    let mut pending = Vec::new();
    let mut damaged = 0;
    for (key, bytes) in page {
        let decoded = object_reap::decode_key(key);
        let row = tables::decode_row::<ObjectReapRow>(object_reap::TABLE, bytes);
        let (Ok(slot), Ok(row)) = (decoded, row) else {
            // Never delete on the basis of a damaged record. Keep it for
            // repair while the rest of this page makes progress.
            damaged += 1;
            continue;
        };
        let entry = (key.clone(), (BlobKey(slot.object), row.placement));
        if row.pending {
            pending.push(entry);
        } else {
            ready.push(entry);
        }
    }
    for group in pending.chunks(GROUP) {
        let group = group.to_vec();
        ready.extend(
            run_write(db.clone(), move |tx| {
                tx.prefetch_for_update(
                    &mut group.iter().map(|(k, _)| (object_reap::TABLE, k.clone())),
                )?;
                let mut fenced = Vec::with_capacity(group.len());
                for (key, object) in &group {
                    if fence(tx, key)? {
                        fenced.push((key.clone(), *object));
                    }
                }
                Ok::<_, StoreError>(fenced)
            })
            .await?,
        );
    }
    Ok((ready, damaged))
}

async fn delete_page(
    blobs: &dyn crate::BlobStore,
    batch: Vec<(Vec<u8>, BlobKey)>,
    timeout: Duration,
) -> Vec<(Vec<u8>, bool)> {
    use futures_util::{StreamExt, stream};
    if batch.is_empty() {
        return Vec::new();
    }
    if let Some(bulk) = blobs.bulk_delete() {
        // A small number of independent requests keeps slow keys from
        // serializing an entire page. Each consumes one S3 request permit.
        let mut deleted = std::collections::HashSet::new();
        let requests = batch
            .chunks(BULK_REQUEST)
            .map(|part| {
                let request = bulk.delete_many(part.iter().map(|(_, k)| *k).collect());
                crate::runtime::time::timeout(timeout, request)
            })
            .collect::<Vec<_>>();
        for keys in futures_util::future::join_all(requests)
            .await
            .into_iter()
            .flatten()
        {
            deleted.extend(keys);
        }
        return batch
            .into_iter()
            .map(|(key, k)| (key, deleted.contains(&k)))
            .collect();
    }
    stream::iter(batch)
        .map(|(key, object)| async move {
            let result = crate::runtime::time::timeout(timeout, blobs.delete(object)).await;
            (key, matches!(result, Ok(Ok(()))))
        })
        .buffer_unordered(DELETES)
        .collect()
        .await
}

/// Fence one bounded page in PostgreSQL, delete outside the transaction,
/// then acknowledge successes and defer failures. A crash between those steps
/// only causes another idempotent DELETE of the same immutable generation.
///
/// Each run tries a due record at most once. Failures do not stop healthy
/// work behind them, except when nothing succeeds for several pages. The run
/// still reports an error if any DELETE failed.
#[cfg(test)]
async fn reap(
    db: std::sync::Arc<dyn crate::MetaStore>,
    blobs: std::sync::Arc<dyn crate::BlobStore>,
    now: Ms,
) -> ApiResult<u64> {
    reap_within(db, blobs, now, LIMITS, &crate::pools::Pools::default()).await
}

pub(crate) async fn reap_pools(st: &AppState) -> ApiResult<u64> {
    reap_within(
        st.meta.clone(),
        st.blobs.clone(),
        st.now_ms(),
        LIMITS,
        &st.pools,
    )
    .await
}

async fn reap_within(
    db: std::sync::Arc<dyn crate::MetaStore>,
    blobs: std::sync::Arc<dyn crate::BlobStore>,
    now: Ms,
    limits: Limits,
    pools: &crate::pools::Pools,
) -> ApiResult<u64> {
    use crate::{Dir, KeyRange};
    use std::ops::Bound;
    let page_size = if blobs.bulk_delete().is_some() {
        BULK_PAGE
    } else {
        PAGE
    };
    let mut unreadable = 0u64;
    let started = Instant::now();
    let mut progress = started;
    let mut failed_pages = 0;
    let mut after: Option<Vec<u8>> = None;
    let (mut total, mut deferred) = (0u64, 0u64);
    let mut stopped = false;
    loop {
        let start = after.take();
        let page = crate::store::run_read(db.clone(), move |tx| {
            let end = object_reap::prefix1(now.saturating_add(1));
            let start = start.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            let range = KeyRange::new(start, Bound::Excluded(&end));
            tx.scan(object_reap::TABLE, range, page_size, Dir::Asc)
        })
        .await?;
        let last = page.len() < page_size;
        after = page.last().map(|(k, _)| k.clone());
        let (batch, damaged) = fence_page(&db, &page).await?;
        unreadable += damaged;
        let results = if pools.enabled() || batch.iter().any(|(_, (_, place))| place.is_some()) {
            // Route by the retired generation, never the current space binding.
            // Each group may use the driver's own bulk-delete implementation.
            use futures_util::{StreamExt, stream};
            let mut groups = std::collections::BTreeMap::new();
            for (key, (object, place)) in batch {
                groups
                    .entry(place)
                    .or_insert_with(Vec::new)
                    .push((key, object));
            }
            let base = &blobs;
            stream::iter(groups)
                .map(|(place, items)| async move {
                    let store = match place {
                        Some(target) => match pools.resolve(target) {
                            Ok(store) => store,
                            Err(_) => {
                                return items.into_iter().map(|(key, _)| (key, false)).collect();
                            }
                        },
                        None => base.clone(),
                    };
                    if place.is_some()
                        && !matches!(
                            crate::runtime::time::timeout(limits.delete, store.check()).await,
                            Ok(Ok(()))
                        )
                    {
                        return items.into_iter().map(|(key, _)| (key, false)).collect();
                    }
                    delete_page(store.as_ref(), items, limits.delete).await
                })
                .buffer_unordered(4)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten()
                .collect()
        } else {
            delete_page(
                blobs.as_ref(),
                batch
                    .into_iter()
                    .map(|(key, (obj, _))| (key, obj))
                    .collect(),
                limits.delete,
            )
            .await
        };
        // The run may have taken a while. Count the backoff from here.
        let elapsed = Ms::try_from(started.elapsed().as_millis()).unwrap_or(Ms::MAX);
        let settled = now.saturating_add(elapsed);
        for group in results.chunks(GROUP) {
            let group = group.to_vec();
            run_write(db.clone(), move |tx| settle(tx, &group, settled)).await?;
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
    }
    if deferred == 0 && unreadable == 0 {
        return Ok(total);
    }
    tracing::warn!(
        deleted = total,
        deferred,
        stopped,
        unreadable,
        "incomplete object cleanup, failed deletes will retry and unreadable records need repair"
    );
    Err(ApiError::unavailable())
}

#[cfg(test)]
mod tests;
