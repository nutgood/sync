//! Online, resumable movement of immutable objects. One small page is leased
//! at a time. A worker may crash at any instruction. While a page is in flight
//! no database lock is held and the current generation stays readable.
use super::*;
use crate::{
    AppState, BlobKey, Ms, Worker,
    domain::{
        manifests,
        objects::{self, Intent},
    },
    store::tables::{self as t, BlobRow},
};
use futures_util::{StreamExt, TryStreamExt, stream};

pub(super) const JOB: &[u8] = b"storage/job/1/";
const DUE: &[u8] = b"storage/work/1/";
const OLD_FILE: &[u8] = b"storage/old-file/1/";
const REVIEW: usize = 192;
const BATCH: usize = 12;
const LEASE: Ms = 5 * 60_000;
type Chunk = [u8; 32];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Reviewing,
    Ready,
    Copying,
    Failed,
    Paused,
    Complete,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Progress {
    pub revision: String,
    pub stage: Stage,
    pub source: Option<Assignment>,
    pub destination: Option<Assignment>,
    /// A return to installation storage has no named destination. The
    /// original inventory is no longer an estimate for this direction.
    #[serde(default)]
    pub returning: bool,
    pub reviewed_bytes: u64,
    pub reviewed_objects: u64,
    pub inherited_bytes: u64,
    pub planned_bytes: u64,
    pub copied_objects: u64,
    pub copied_bytes: u64,
    pub updated_ms: Ms,
    pub problem: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Job {
    pub progress: Progress,
    #[serde(with = "serde_bytes")]
    pub(super) owner: Account,
    #[serde(with = "serde_bytes")]
    after: Option<Chunk>,
    due: Option<Ms>,
    #[serde(with = "serde_bytes")]
    lease: Option<[u8; 16]>,
}

/// A local filename can leave the pool and come back several times before
/// its first deadline. Only the latest move may release that copy.
pub(crate) fn recovery_key(id: &Chunk) -> Vec<u8> {
    [b"storage/recover-file/1/".as_slice(), id].concat()
}

pub(super) fn queue_key(prefix: &[u8], time: Ms, id: &[u8]) -> Vec<u8> {
    [prefix, &time.to_be_bytes(), id].concat()
}

pub(super) fn due_keys(
    tx: &mut dyn ReadTx,
    prefix: &[u8],
    now: Ms,
    max: usize,
) -> Result<Vec<Vec<u8>>, StoreError> {
    let until = queue_key(prefix, now.saturating_add(1), &[]);
    Ok(tx
        .scan(
            Table::Host,
            KeyRange::between(prefix, &until),
            max,
            Dir::Asc,
        )?
        .into_iter()
        .map(|(key, _)| key)
        .collect())
}

impl Job {
    pub fn new(
        owner: Account,
        source: Option<Assignment>,
        destination: Option<Assignment>,
        now: Ms,
    ) -> Self {
        Self {
            progress: Progress {
                revision: String::new(),
                stage: Stage::Reviewing,
                source,
                destination,
                returning: false,
                reviewed_bytes: 0,
                reviewed_objects: 0,
                inherited_bytes: 0,
                planned_bytes: 0,
                copied_objects: 0,
                copied_bytes: 0,
                updated_ms: now,
                problem: None,
            },
            owner,
            after: None,
            due: None,
            lease: None,
        }
    }

    pub fn begin(&mut self) {
        self.progress.stage = Stage::Copying;
        self.after = None;
    }

    pub fn reverse(&mut self) {
        let from = self.progress.destination.take();
        let back = self.progress.source.take().map(|mut assignment| {
            assignment.layout = Layout::Managed;
            assignment
        });
        // Forget the old cursor and lease. A delayed copy must never
        // publish on the other side of this change in direction.
        *self = Self::new(self.owner, from, back, self.progress.updated_ms);
        self.progress.returning = true;
        self.begin();
    }

    pub fn runnable(&self) -> bool {
        matches!(self.progress.stage, Stage::Copying | Stage::Reviewing)
    }

    fn dequeue(&self, tx: &mut dyn WriteTx, space: Space) -> Result<(), StoreError> {
        if let Some(at) = self.due {
            tx.delete(Table::Host, &queue_key(DUE, at, &space))?;
        }
        Ok(())
    }

    pub fn save(
        &mut self,
        tx: &mut dyn WriteTx,
        space: Space,
        at: Option<Ms>,
    ) -> Result<(), StoreError> {
        self.dequeue(tx, space)?;
        if let Some(at) = at {
            tx.put(Table::Host, &queue_key(DUE, at, &space), &[1])?;
        } else {
            self.lease = None;
        }
        self.due = at;
        put(tx, JOB, &space, self)
    }

    pub fn remove(&self, tx: &mut dyn WriteTx, space: Space) -> Result<(), StoreError> {
        self.dequeue(tx, space)?;
        tx.delete(Table::Host, &[JOB, &space].concat())
    }

    fn active(&self, tx: &mut dyn ReadTx, space: &Space) -> Result<bool, StoreError> {
        let expected = if self.progress.stage == Stage::Copying {
            &self.progress.destination
        } else {
            &self.progress.source
        };
        Ok(t::space::T
            .get(tx, &t::space::key(space))?
            .is_some_and(|s| s.owner == self.owner && s.status == "active")
            && get::<Assignment>(tx, BINDING, space)?.as_ref() == expected.as_ref())
    }

    fn page(
        &self,
        tx: &mut dyn ReadTx,
        space: &Space,
        limit: usize,
    ) -> Result<Vec<Chunk>, StoreError> {
        let prefix = t::space_chunk::prefix1(space);
        let mut end = Vec::new();
        let mut range = KeyRange::prefix(&prefix, &mut end);
        let after = self.after.map(|id| t::space_chunk::key(space, &id));
        if let Some(after) = &after {
            range = range.with_start(std::ops::Bound::Excluded(after));
        }
        let ids = t::space_chunk::T
            .scan_keys(tx, range, limit, Dir::Asc)?
            .iter()
            .map(|k| t::space_chunk::decode_key(k).map(|item| item.chunk_id))
            .collect::<Result<Vec<_>, _>>()?;
        tx.prefetch(&mut ids.iter().flat_map(|id| {
            [
                (Table::Blob, t::blob::key(id)),
                (Table::OwnerChunk, t::owner_chunk::key(&self.owner, id)),
            ]
        }))?;
        Ok(ids)
    }

    // A promoted folder may still refer to an immutable generation owned
    // by its parent. Never relocate another space's storage in this move.
    fn owns(
        &self,
        tx: &mut dyn ReadTx,
        space: Space,
        id: &Chunk,
        row: &BlobRow,
    ) -> Result<bool, StoreError> {
        if row.owners != 1 {
            return Ok(false);
        }
        Ok(match row.placement {
            Some(target) => target.space == space,
            None => t::owner_chunk::T
                .get(tx, &t::owner_chunk::key(&self.owner, id))?
                .is_some_and(|o| o.space_id == space),
        })
    }

    fn review(&mut self, tx: &mut dyn WriteTx, space: Space, now: Ms) -> ApiResult<()> {
        let page = self.page(tx, &space, REVIEW)?;
        for id in &page {
            let blob = t::blob::T
                .get(tx, &t::blob::key(id))?
                .ok_or_else(ApiError::unavailable)?;
            self.progress.reviewed_bytes += blob.size;
            self.progress.reviewed_objects += 1;
            if !self.owns(tx, space, id, &blob)? {
                self.progress.inherited_bytes += blob.size;
            } else if let Some(dest) = &self.progress.destination
                && Some(dest.target(space)) != blob.placement
            {
                self.progress.planned_bytes += blob.size;
            }
        }
        self.after = page.last().copied();
        self.progress.updated_ms = now;
        if page.len() < REVIEW {
            self.progress.stage = if self.progress.destination.is_some() {
                Stage::Ready
            } else {
                Stage::Complete
            };
        }
        self.save(tx, space, self.runnable().then_some(now))?;
        Ok(())
    }
}

#[derive(Clone)]
struct CopyObject {
    chunk: Chunk,
    source: BlobRow,
    // Installation files use the chunk ID and the striped deletion
    // fence. Every other backend gets a fresh, independently reaped key.
    intent: Option<Intent>,
}

struct Claim {
    space: Space,
    lease: [u8; 16],
    items: Vec<CopyObject>,
    last: Option<Chunk>,
    done: bool,
}

enum Step {
    Idle,
    Scanned,
    Transfer(Claim),
}

fn prepare(tx: &mut dyn WriteTx, now: Ms, shared: bool) -> ApiResult<Step> {
    let Some(key) = due_keys(tx, DUE, now, 1)?.pop() else {
        return Ok(Step::Idle);
    };
    let space: Space = key
        .get(DUE.len() + 8..)
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| invalid("invalid storage work key"))?;
    let Some(mut job) = get::<Job>(tx, JOB, &space)?.filter(|j| {
        j.runnable()
            && j.due
                .is_some_and(|time| queue_key(DUE, time, &space) == key)
    }) else {
        tx.delete(Table::Host, &key)?;
        return Ok(Step::Scanned);
    };
    if !job.active(tx, &space)? {
        job.remove(tx, space)?;
        return Ok(Step::Scanned);
    }
    if job.progress.stage == Stage::Reviewing {
        job.review(tx, space, now)?;
        return Ok(Step::Scanned);
    }
    let target = job.progress.destination.as_ref().map(|a| a.target(space));
    if target.is_none() && !job.progress.returning {
        return Err(ApiError::unavailable());
    }
    let page = job.page(tx, &space, BATCH)?;
    let mut items = Vec::with_capacity(page.len());
    for id in &page {
        let source = t::blob::T
            .get(tx, &t::blob::key(id))?
            .ok_or_else(ApiError::unavailable)?;
        if source.placement == target || !job.owns(tx, space, id, &source)? {
            continue;
        }
        let intent = if target.is_some() || shared {
            let intent = Intent::new(now, target)?;
            intent.save(tx)?;
            Some(intent)
        } else {
            // Journal before I/O, even for a crashed or superseded return.
            // The same path may still belong to an earlier recovery point.
            retire_file(tx, id, now)?;
            None
        };
        items.push(CopyObject {
            chunk: *id,
            source,
            intent,
        });
    }
    let lease = crate::ids::random_bytes()?;
    job.lease = Some(lease);
    job.save(tx, space, Some(now.saturating_add(LEASE)))?;
    Ok(Step::Transfer(Claim {
        space,
        lease,
        items,
        last: page.last().copied(),
        done: page.len() < BATCH,
    }))
}

fn store(st: &AppState, placement: Option<Target>) -> Result<Arc<dyn BlobStore>, BlobError> {
    placement.map_or_else(|| Ok(st.blobs.clone()), |target| st.pools.resolve(target))
}

async fn transfer(st: &AppState, claim: &Claim) -> Result<(), &'static str> {
    let Some(first) = claim.items.first() else {
        return Ok(());
    };
    let destination = store(st, first.intent.and_then(|i| i.placement))
        .map_err(|_| "Destination pool unavailable.")?;
    destination
        .check()
        .await
        .map_err(|_| "Destination pool unavailable.")?;
    let state = st.clone();
    stream::iter(claim.items.clone())
        .map(|item| {
            let st = state.clone();
            let destination = destination.clone();
            async move {
                let source =
                    store(&st, item.source.placement).map_err(|_| "Source pool unavailable.")?;
                let from = BlobKey(item.source.object.unwrap_or(item.chunk));
                let to = BlobKey(item.intent.map_or(item.chunk, |i| i.object));
                let size = item.source.size;
                let bytes = source
                    .get_range(from, 0, size)
                    .await
                    .map_err(|_| "Source read failed.")?;
                if bytes.len() as u64 != size || fsync_crypto::chunk::chunk_id(&bytes) != item.chunk
                {
                    return Err("Source integrity check failed.");
                }
                destination
                    .put(to, bytes)
                    .await
                    .map_err(|_| "Destination write failed.")?;
                let check = destination
                    .get_range(to, 0, size)
                    .await
                    .map_err(|_| "Destination read failed.")?;
                if check.len() as u64 != size
                    || fsync_crypto::chunk::chunk_id(&check) != item.chunk
                    || destination.len(to).await.ok() != Some(Some(size))
                {
                    return Err("Destination integrity check failed.");
                }
                Ok(())
            }
        })
        .buffer_unordered(4)
        .try_collect::<Vec<()>>()
        .await?;
    destination
        .check()
        .await
        .map_err(|_| "Destination pool detached before publication.")
}

fn finish(tx: &mut dyn WriteTx, claim: &Claim, now: Ms, failure: Option<&str>) -> ApiResult<u64> {
    let space = claim.space;
    let Some(mut job) = get::<Job>(tx, JOB, &space)?.filter(|job| {
        job.progress.stage == Stage::Copying
            && job.lease == Some(claim.lease)
            && job.due.is_some_and(|time| time > now)
    }) else {
        // A restart, takeover or pause fenced us. The pending intents will
        // remove our unreferenced generations without touching live bytes.
        return Ok(0);
    };
    if !job.active(tx, &space)? {
        job.remove(tx, space)?;
        return Ok(0);
    }
    job.lease = None;
    job.progress.updated_ms = now;
    if let Some(error) = failure {
        job.progress.stage = Stage::Failed;
        job.progress.problem = Some(error.into());
        job.save(tx, space, None)?;
        return Ok(0);
    }
    let mut copied = 0;
    for item in &claim.items {
        let key = t::blob::key(&item.chunk);
        let Some(mut live) = t::blob::T.get(tx, &key)? else {
            continue;
        };
        if live != item.source || !job.owns(tx, space, &item.chunk, &live)? {
            // A newer generation is always staged through the new binding.
            continue;
        }
        if let Some(intent) = item.intent {
            let pending = t::object_reap::key(intent.deadline, &intent.object);
            if now >= intent.deadline
                || !t::object_reap::T
                    .get(tx, &pending)?
                    .is_some_and(|row| row.pending && row.placement == intent.placement)
            {
                return Err(ApiError::unavailable());
            }
            t::object_reap::T.delete(tx, &pending)?;
        }
        if let Some(old) = live.object {
            objects::retire_at(tx, &old, now, live.placement)?;
        } else {
            // Legacy file keys may be reused. Send them back through the
            // stripe-locked file cleanup path only after the recovery window.
            let due = now.saturating_add(objects::RECOVERY_WINDOW);
            tx.put(Table::Host, &queue_key(OLD_FILE, due, &item.chunk), &[1])?;
            tx.put(Table::Host, &recovery_key(&item.chunk), &due.to_be_bytes())?;
        }
        live.placement = item.intent.and_then(|i| i.placement);
        live.object = item.intent.map(|i| i.object);
        t::blob::T.put(tx, &key, &live)?;
        job.progress.copied_bytes += live.size;
        job.progress.copied_objects += 1;
        copied += 1;
    }
    job.after = claim.last;
    if claim.done {
        job.progress.stage = Stage::Complete;
    }
    job.save(tx, space, job.runnable().then_some(now))?;
    Ok(copied)
}

/// Queue an unowned local copy of a pooled chunk for removal. Whole days
/// keep repeated uploads from adding a record each.
pub(crate) fn retire_file(
    tx: &mut (impl WriteTx + ?Sized),
    chunk: &Chunk,
    now: Ms,
) -> Result<(), StoreError> {
    let due = now.saturating_add(objects::RECOVERY_WINDOW);
    let due = due.saturating_add((-due).rem_euclid(crate::DAY));
    tx.put(Table::Host, &queue_key(OLD_FILE, due, chunk), &[1])
}

pub(crate) async fn release_files(st: &AppState) -> ApiResult<()> {
    let now = st.now_ms();
    loop {
        let more = run_write(st.meta.clone(), move |tx| {
            let keys = due_keys(tx, OLD_FILE, now, 128)?;
            let mut ids: Vec<Chunk> = Vec::with_capacity(keys.len());
            for key in &keys {
                ids.push(
                    key.get(OLD_FILE.len() + 8..)
                        .and_then(|v| v.try_into().ok())
                        .ok_or_else(|| invalid("invalid retired file key"))?,
                );
            }
            tx.prefetch_for_update(&mut ids.iter().map(|id| (Table::Host, recovery_key(id))))?;
            for (key, id) in keys.iter().zip(&ids) {
                let hold = recovery_key(id);
                let due = &key[OLD_FILE.len()..OLD_FILE.len() + 8];
                if tx.get(Table::Host, &hold)?.as_deref() == Some(due) {
                    tx.delete(Table::Host, &hold)?;
                }
                tx.delete(Table::Host, key)?;
            }
            manifests::queue_expired_files(tx, &ids)?;
            Ok::<_, StoreError>(keys.len() == 128)
        })
        .await?;
        if !more {
            return Ok(());
        }
    }
}

pub(crate) async fn run(st: &AppState) -> ApiResult<u64> {
    let mut total = 0;
    for _ in 0..32 {
        let now = st.now_ms();
        let shared = st.blobs.shared();
        match run_write(st.meta.clone(), move |tx| prepare(tx, now, shared)).await? {
            Step::Idle => return Ok(total),
            Step::Scanned => {}
            Step::Transfer(claim) => {
                // Returning to local files can reuse a path that is due for
                // cleanup. Hold the same stripes as uploads and the reaper
                // until the new mapping commits. Random keys need no stripes.
                let files: Vec<_> = claim
                    .items
                    .iter()
                    .filter(|i| i.intent.is_none())
                    .map(|i| i.chunk)
                    .collect();
                let _guards = st.chunk_locks.lock_many(&files).await;
                let failure =
                    tokio::time::timeout(std::time::Duration::from_secs(180), transfer(st, &claim))
                        .await
                        .unwrap_or(Err("Transfer timed out."))
                        .err();
                let state = st.clone();
                total += run_write(st.meta.clone(), move |tx| {
                    finish(tx, &claim, state.now_ms(), failure)
                })
                .await?;
            }
        }
        tokio::task::yield_now().await;
    }
    // Limit one pass so a large job cannot starve other maintenance.
    st.kicks.kick(Worker::StorageMoves);
    Ok(total)
}
#[cfg(all(test, target_os = "linux"))]
mod tests;
