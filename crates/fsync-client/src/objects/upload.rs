//! Uploads before signing (client.md C-10.2): `chunks/have`, reservations, `PUT chunks`,
//! edge registration. The same machinery uploads checkpoint pages (C-12.2 step 4) and, for
//! promotion, through the parent's paths (C-14.2 step 3).

use std::collections::{HashMap, HashSet};

use fsync_proto::ErrorCode;
use fsync_proto::api::{
    ChunkUpload, CompleteEdges, EDGE_BATCH, EDGE_BATCH_REFERENCES, EdgeBatch, EdgesRequest,
    EdgesState, HaveRequest,
};
use fsync_proto::codec::Encoder;
use fsync_proto::ids::{ChunkId, EdgesHash, Hash32, ManifestId, SpaceId};
use futures::stream::{FuturesUnordered, StreamExt};

use crate::config::{HAVE_SLICE_MAX, UPLOAD_REQUEST_MAX};
use crate::error::Error;
use crate::host::{BlobKind, BlobWrite, WriteBatch};
use crate::inner::{Inner, SpaceCell};
use crate::objects::reservations::Open;
use crate::store::{
    Intent, IntentState, JobChunk, UploadJob, outbox_key, pending_obj_key, put_rec, table,
};

/// `missing_chunk` on edges: redo have/upload at most this often (C-17.4).
const MISSING_CHUNK_RETRIES: u32 = 3;
/// Partial uploads (`failed`) retried at most this often per group.
const UPLOAD_RETRIES: u32 = 3;

/// Where uploads go: the space whose paths are used and its API base.
#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub space: SpaceId,
    pub base: Option<String>,
}

impl Target {
    pub(crate) fn of(cell: &SpaceCell) -> Target {
        Target {
            space: cell.id,
            base: cell.base(),
        }
    }
}

/// `HAVE_SLICE = min(5000, limits.edge_slice)` (C-0.3, C-22 SI-28).
fn have_slice(inner: &Inner) -> Result<usize, Error> {
    let es = inner.api.instance()?.limits.edge_slice;
    Ok(HAVE_SLICE_MAX
        .min(usize::try_from(es).unwrap_or(usize::MAX))
        .max(1))
}

/// Step 1: which of `ids` the server already has (`chunks/have` in slices).
pub(crate) async fn have(
    inner: &Inner,
    t: &Target,
    ids: &[ChunkId],
) -> Result<HashSet<ChunkId>, Error> {
    let mut out = HashSet::new();
    for slice in ids.chunks(have_slice(inner)?) {
        let r = inner
            .api
            .chunks_have(
                &t.space,
                &HaveRequest {
                    chunk_ids: slice.to_vec(),
                },
                t.base.clone(),
            )
            .await?;
        out.extend(r.have);
    }
    Ok(out)
}

/// Step 2 for one group: one reservation of exactly `Σ len(ciphertext)` (C-22 SI-19) used for
/// one completed `PUT` (SI-20). A temporary failure can leave the reservation open even
/// when the server answers. Try it first on retry. Retry unstaged chunks in a new group.
/// `reservation_exceeded` re-reserves the unstaged rest (C-17.4); a `bad_chunk_id` whose local
/// blob hashes right is retried, one that hashes wrong is a corrupt store (`Protocol`).
///
/// The items are borrowed: the only copy of a ciphertext is the one in the request body.
pub(crate) async fn put_group(
    inner: &Inner,
    t: &Target,
    items: &[(ChunkId, [u8; 32], &[u8])],
) -> Result<(), Error> {
    let mut rest: Vec<&(ChunkId, [u8; 32], &[u8])> = items.iter().collect();
    let mut attempts = 0;
    let mut resume = true;
    while let Some(first) = rest.first().map(|x| x.0) {
        let bytes: u64 = rest.iter().map(|x| x.2.len() as u64).sum();
        let open = std::mem::take(&mut resume)
            .then(|| Open::resume(inner, t.space, first, bytes))
            .flatten();
        let resumed = open.is_some();
        let lease = match open {
            Some(lease) => lease,
            None => {
                let idem = crate::retry::idempotency_key()?;
                let r = inner
                    .api
                    .reserve(&t.space, bytes, idem, t.base.clone())
                    .await?;
                Open::lease(inner, t.space, first, bytes, r.reservation_id)
            }
        };
        let mut body = Encoder::with_capacity(bytes as usize + rest.len() * 80);
        for (id, loc, ct) in &rest {
            ChunkUpload::encode_borrowed(&mut body, *id, Hash32(*loc), ct);
        }
        let result = inner
            .api
            .chunks_put(&t.space, lease.id(), body.into_vec(), t.base.clone())
            .await;
        if !result.as_ref().is_err_and(Error::is_temporary) {
            lease.close();
        }
        let resp = match result {
            Ok(r) => r,
            // Used up by the earlier request after all, or gone.
            Err(Error::Server {
                code: ErrorCode::ReservationExceeded | ErrorCode::InvalidRequest,
                ..
            }) if resumed => continue,
            Err(Error::Server {
                code: ErrorCode::ReservationExceeded,
                ..
            }) if attempts < UPLOAD_RETRIES => {
                attempts += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let staged: HashSet<ChunkId> = resp.staged.iter().copied().collect();
        rest.retain(|x| !staged.contains(&x.0));
        if let Some(f) = resp.failed {
            if f.code == ErrorCode::BadChunkId
                && let Some(x) = rest.iter().find(|x| x.0 == f.chunk_id)
                && fsync_chunk::chunk_id(x.2) != x.0
            {
                return Err(Error::Protocol(format!(
                    "local chunk {} is corrupt",
                    f.chunk_id.to_hex()
                )));
            }
            attempts += 1;
            if attempts > UPLOAD_RETRIES {
                return Err(Error::server(fsync_proto::Problem::new(
                    f.code,
                    "chunk upload failed",
                )));
            }
        } else if !rest.is_empty() {
            return Err(Error::Protocol(
                "chunk upload neither staged nor failed every chunk".into(),
            ));
        }
    }
    Ok(())
}

/// Step 3: `POST .../manifests/{id}/edges` in slices of `limits.edge_slice` (`edges_hash`
/// on offset 0 only); the last slice MUST answer `ready`. An empty list is one call.
pub(crate) async fn register_edges(
    inner: &Inner,
    t: &Target,
    manifest: &ManifestId,
    edges: &[ChunkId],
    edges_hash: &EdgesHash,
) -> Result<(), Error> {
    let slice = usize::try_from(inner.api.instance()?.limits.edge_slice)
        .unwrap_or(usize::MAX)
        .max(1);
    let parts: Vec<&[ChunkId]> = if edges.is_empty() {
        vec![&[]]
    } else {
        edges.chunks(slice).collect()
    };
    let last = parts.len() - 1;
    let mut offset = 0u64;
    for (i, p) in parts.into_iter().enumerate() {
        let r = inner
            .api
            .edges(
                &t.space,
                manifest,
                &EdgesRequest {
                    offset,
                    chunk_ids: p.to_vec(),
                    r#final: i == last,
                    edges_hash: (offset == 0).then_some(*edges_hash),
                },
                t.base.clone(),
            )
            .await?;
        offset += p.len() as u64;
        if i == last && r.state != EdgesState::Ready {
            return Err(Error::Protocol(
                "the last edge slice was not answered ready".into(),
            ));
        }
        if r.state == EdgesState::Ready && i < last {
            // Registered before (a resumed job): nothing more to send.
            return Ok(());
        }
    }
    Ok(())
}

/// The ciphertext of a chunk this client wrote: `Pending` blob, else `Cache` blob.
pub(crate) async fn local_chunk(inner: &Inner, id: &ChunkId) -> Result<Vec<u8>, Error> {
    if let Some(b) = inner.db.blob_get(BlobKind::Pending, &id.0).await? {
        return Ok(b);
    }
    if let Some(b) = inner.db.blob_get(BlobKind::Cache, &id.0).await? {
        return Ok(b);
    }
    if let Some(b) = inner.db.blob_get(BlobKind::Page, &id.0).await? {
        return Ok(b);
    }
    Err(Error::Protocol(format!(
        "chunk {} to upload is missing locally",
        id.to_hex()
    )))
}

/// Only the writer of this intent may advance or rewind its cursor.
#[derive(Clone, Copy)]
struct Owner<'a> {
    cell: &'a SpaceCell,
    intent: u64,
}

fn moved_bytes(chunks: &[JobChunk], from: usize, to: usize) -> u64 {
    chunks[from.min(to)..from.max(to)].iter().map(|c| c.1).sum()
}

/// Record the acknowledged prefix and the remaining byte count together.
/// Serialize just this local commit with cancellation. Never hold the space
/// mutex across a network request or recreate a discarded job (C-16.5).
async fn save_job(
    inner: &Inner,
    owner: Owner<'_>,
    job: &mut UploadJob,
    end: usize,
) -> Result<(), Error> {
    save_progress(inner, owner, [(job, end)]).await
}

async fn save_progress<'a>(
    inner: &Inner,
    owner: Owner<'_>,
    positions: impl IntoIterator<Item = (&'a mut UploadJob, usize)>,
) -> Result<(), Error> {
    let _state = owner.cell.state.lock().await;
    let key = outbox_key(&owner.cell.id, owner.intent);
    let Some(mut intent) = inner.db.get_rec::<Intent>(table::OUTBOX, &key).await? else {
        return Err(Error::NotFound);
    };
    if intent.state != IntentState::Uploading {
        return Err(Error::NotFound);
    }
    let before = intent.pending_bytes;
    let mut b = WriteBatch::default();
    for (job, end) in positions {
        if !intent.uploads.contains(&job.manifest_id) {
            return Err(Error::NotFound);
        }
        let start = (job.uploaded as usize).min(job.chunks.len());
        let moved = moved_bytes(&job.chunks, start, end);
        intent.pending_bytes = if end >= start {
            intent.pending_bytes.saturating_sub(moved)
        } else {
            intent.pending_bytes.saturating_add(moved)
        };
        job.uploaded = end as u64;
        put_rec(
            &mut b,
            table::PENDING_OBJ,
            pending_obj_key(&owner.cell.id, &job.manifest_id),
            job,
        );
    }
    if before != intent.pending_bytes {
        put_rec(&mut b, table::OUTBOX, key, &intent);
    }
    inner.db.commit(b).await?;
    if before != intent.pending_bytes {
        inner.transfers.update(
            owner.cell.id,
            owner.intent,
            crate::TransferPhase::Pending,
            Some(intent.pending_bytes),
        );
        inner.update_status(|s| {
            s.pending_bytes = s
                .pending_bytes
                .saturating_sub(before)
                .saturating_add(intent.pending_bytes);
        });
    }
    Ok(())
}

// By default, four groups together fit the single-request limit. A host
// with extra memory can opt into more groups after measuring its uplink.
// Each group has its own reservation and retry state.
const UPLOAD_WINDOW: usize = 4;
pub(super) const GROUP_BYTES: u64 = UPLOAD_REQUEST_MAX / UPLOAD_WINDOW as u64;

/// Pair each group with the prefix that becomes durable once this group and
/// all earlier groups are acknowledged. Do not reserve duplicate chunks twice,
/// even when a duplicate is in a different group.
struct Groups {
    next: usize,
    held: HashSet<ChunkId>,
}

impl Groups {
    fn take(&mut self, chunks: &[JobChunk], limit: u64) -> Option<(usize, u64, Vec<ChunkId>)> {
        if self.next >= chunks.len() {
            return None;
        }
        let mut group = Vec::new();
        let mut bytes = 0;
        while let Some(&JobChunk(id, size)) = chunks.get(self.next) {
            if !self.held.contains(&id) {
                if !group.is_empty() && bytes + size > limit {
                    break;
                }
                self.held.insert(id);
                group.push(id);
                bytes += size;
            }
            self.next += 1;
        }
        Some((self.next, bytes, group))
    }
}

// Target twelve seconds per acknowledgement on a slow uplink.
// Use this request's effective share of the link, including contention with
// the other requests. Preserve the minimum of one indivisible container.
fn next_limit(bytes: u64, ms: u64) -> u64 {
    (bytes.saturating_mul(12_000) / ms.max(1)).clamp(1 << 20, GROUP_BYTES)
}

/// Prepare an immutable manifest for a separate reference transaction. Keep
/// the caller's staging hold alive, and never create a visible space file.
pub(crate) async fn reference_media(
    inner: &Inner,
    cell: &SpaceCell,
    obj: &super::Chunked,
) -> Result<(), Error> {
    let target = Target::of(cell);
    let ids: Vec<_> = obj.order.iter().map(|c| c.0).collect();
    let mut groups = Groups {
        next: 0,
        held: have(inner, &target, &ids).await?,
    };
    while let Some((_, _, group)) = groups.take(&obj.order, GROUP_BYTES) {
        put_local_group(inner, &target, group.into_iter().map(|c| (c, [0; 32]))).await?;
    }
    register_edges(
        inner,
        &target,
        &obj.manifest_id,
        &obj.edges,
        &obj.edges_hash,
    )
    .await
}

async fn put_local_group(
    inner: &Inner,
    t: &Target,
    group: impl ExactSizeIterator<Item = (ChunkId, [u8; 32])>,
) -> Result<(), Error> {
    let mut owned = Vec::with_capacity(group.len());
    // Start independent IndexedDB reads together within this group's
    // existing ciphertext budget. Keep the wire order deterministic.
    let mut reads = futures::stream::iter(group)
        .map(|(id, locality)| async move { (id, locality, local_chunk(inner, &id).await) })
        .buffered(4);
    while let Some((id, locality, bytes)) = reads.next().await {
        owned.push((id, locality, bytes?));
    }
    let items: Vec<_> = owned
        .iter()
        .map(|(id, locality, b)| (*id, *locality, b.as_slice()))
        .collect();
    put_group(inner, t, &items).await
}

// Free a network slot as soon as its request finishes. The durable cursor
// must not cross a gap, even if several later groups arrive first.
#[derive(Default)]
struct Acknowledgements(HashMap<usize, usize>);

impl Acknowledgements {
    fn record(&mut self, cursor: usize, start: usize, end: usize) -> Option<usize> {
        self.0.insert(start, end);
        let mut next = cursor;
        while let Some(end) = self.0.remove(&next) {
            next = end;
        }
        (next > cursor).then_some(next)
    }
}

async fn send_groups(
    inner: &Inner,
    owner: Owner<'_>,
    t: &Target,
    job: &mut UploadJob,
    mut groups: Groups,
    pace: Option<super::streaming::Pace>,
) -> Result<(), Error> {
    let mut pending = FuturesUnordered::new();
    let mut completed = Acknowledgements::default();
    // A restart, small file or offline write can enter the outbox without
    // a sample. Keep the first request small enough for a 1 Mbps link.
    let (mut width, mut limit) = match pace {
        Some(pace) => (inner.host.stream_window.min(pace.width), pace.bytes),
        None => (1, 4 << 20),
    };
    let mut failure = None;
    let locality = job.locality;
    loop {
        // Bound both the wire bytes and the amount of work allowed to
        // run ahead of a stalled group. Completed requests retain no data.
        while failure.is_none() && pending.len() < width && completed.0.len() < width {
            let start = groups.next;
            let Some((end, bytes, group)) = groups.take(&job.chunks, limit) else {
                break;
            };
            pending.push(async move {
                let started = inner.now_ms();
                let result =
                    put_local_group(inner, t, group.into_iter().map(|id| (id, locality))).await;
                let elapsed = inner.now_ms().saturating_sub(started);
                (start, end, result, bytes, elapsed)
            });
        }
        let Some((start, end, result, bytes, elapsed)) = pending.next().await else {
            break;
        };
        // On error, finish the in-flight requests so their reservations can
        // close. A retry probes have() for anything beyond the durable prefix.
        if let Err(err) = result {
            failure.get_or_insert(err);
            continue;
        }
        limit = next_limit(bytes, elapsed);
        if bytes > 0 {
            let sample = super::streaming::Pace::measured(bytes, elapsed);
            width = width.max(sample.width).min(inner.host.stream_window);
        }
        if let Some(next) = completed.record(job.uploaded as usize, start, end)
            && let Err(err) = save_job(inner, owner, job, next).await
        {
            // A failed local commit invalidates our in-memory cursor. Finish
            // outstanding reservations but never use the cursor again.
            while pending.next().await.is_some() {}
            return Err(err);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Use the same missing set as the transfer. Repeated data chunks in
/// one or more files are charged just once. The default host skips this
/// extra pass entirely.
async fn preflight<'a>(
    inner: &Inner,
    t: &Target,
    held: &HashSet<ChunkId>,
    chunks: impl Iterator<Item = &'a JobChunk>,
) -> Result<(), Error> {
    if let Some(check) = &inner.host.upload_preflight {
        let mut seen = HashSet::new();
        let bytes = chunks
            .filter(|c| !held.contains(&c.0) && seen.insert(c.0))
            .fold(0u64, |n, c| n.saturating_add(c.1));
        if bytes != 0 {
            check(t.space, bytes).await.map_err(Error::server)?;
        }
    }
    Ok(())
}

/// C-10.2 for one job, resuming at `uploaded`; `uploaded` is persisted after each group and
/// `edges_done` at the end. `missing_chunk` from the edges call resets `uploaded` and redoes
/// have/upload (at most 3 times, C-17.4).
async fn upload_job(
    inner: &Inner,
    owner: Owner<'_>,
    t: &Target,
    job: &mut UploadJob,
) -> Result<(), Error> {
    if job.edges_done {
        return Ok(());
    }
    let pace = inner.streaming.settle(t.space, job.locality).await;
    let n = job.chunks.len();
    let mut retries = 0;
    loop {
        let start = (job.uploaded as usize).min(n);
        let ids: Vec<ChunkId> = job.chunks[start..].iter().map(|c| c.0).collect();
        let held = have(inner, t, &ids).await?;
        // A completed stream, retry or deduplicated file can have a large
        // acknowledged prefix. Reflect it before the next slow PUT finishes.
        let next = start
            + job.chunks[start..]
                .iter()
                .take_while(|c| held.contains(&c.0))
                .count();
        if next > start {
            save_job(inner, owner, job, next).await?;
        }
        preflight(inner, t, &held, job.chunks[next..].iter()).await?;
        let plan = Groups { next, held };
        send_groups(inner, owner, t, job, plan, pace).await?;
        match register_edges(inner, t, &job.manifest_id, &job.edges, &job.edges_hash).await {
            Ok(()) => break,
            Err(Error::Server {
                code: ErrorCode::MissingChunk,
                ..
            }) if retries < MISSING_CHUNK_RETRIES => {
                retries += 1;
                save_job(inner, owner, job, 0).await?;
            }
            Err(e) => return Err(e),
        }
    }
    job.edges_done = true;
    save_job(inner, owner, job, n).await
}

// Small files from a single transaction can share a have query, reservation
// and PUT. Keep per-file manifests and localities and the normal retry path.
const SMALL_FILE_BYTES: u64 = 2 << 20;
const SMALL_FILE_COUNT: usize = 24;

// A lost acknowledgement may repeat the idempotent edge registration.
// Save up to one window of them atomically with the intent's byte total.
async fn save_edges(
    inner: &Inner,
    owner: Owner<'_>,
    ready: &mut Vec<UploadJob>,
) -> Result<(), Error> {
    if !ready.is_empty() {
        let positions = ready.iter_mut().map(|job| {
            let end = job.chunks.len();
            (job, end)
        });
        save_progress(inner, owner, positions).await?;
        ready.clear();
    }
    Ok(())
}

/// A server may accept a group of complete edge lists in one transaction.
/// Fall back to ordinary sliced requests on older hosts, after a rolling
/// downgrade, or to identify and re-stage a missing chunk for a single job.
async fn register_complete(inner: &Inner, t: &Target, jobs: &[UploadJob]) -> Result<bool, Error> {
    let limits = inner.api.instance()?.limits;
    let Some(limit) = limits.edge_batch else {
        return Ok(false);
    };
    let mut seen = HashSet::new();
    if jobs.len() > usize::from(limit.min(EDGE_BATCH))
        || jobs
            .iter()
            .any(|job| job.edges.len() as u64 > limits.edge_slice || !seen.insert(job.manifest_id))
        || jobs.iter().map(|job| job.edges.len()).sum::<usize>() > EDGE_BATCH_REFERENCES
    {
        return Ok(false);
    }
    let request = EdgeBatch {
        items: jobs
            .iter()
            .map(|job| CompleteEdges {
                manifest_id: job.manifest_id,
                chunk_ids: job.edges.clone(),
                edges_hash: job.edges_hash,
            })
            .collect(),
    };
    let response = match inner
        .api
        .edge_batch(&t.space, &request, t.base.clone())
        .await
    {
        Err(Error::Server {
            code: ErrorCode::MissingChunk | ErrorCode::NotFound,
            ..
        }) => return Ok(false),
        result => result?,
    };
    if response.items.len() != jobs.len()
        || response.items.iter().zip(jobs).any(|(ack, job)| {
            ack.state != EdgesState::Ready || ack.received != job.edges.len() as u64
        })
    {
        return Err(Error::Protocol(
            "incomplete grouped edge acknowledgement".into(),
        ));
    }
    Ok(true)
}

async fn send_small_files(
    inner: &Inner,
    owner: Owner<'_>,
    t: &Target,
    jobs: &mut Vec<UploadJob>,
) -> Result<(), Error> {
    if jobs.len() <= 1 {
        return match jobs.pop() {
            None => Ok(()),
            Some(mut job) => upload_job(inner, owner, t, &mut job).await,
        };
    }
    let mut seen = HashSet::new();
    let mut group = Vec::new();
    for job in jobs.iter() {
        for &JobChunk(id, _) in &job.chunks {
            if seen.insert(id) {
                group.push((id, job.locality));
            }
        }
    }
    let ids: Vec<_> = group.iter().map(|item| item.0).collect();
    let held = have(inner, t, &ids).await?;
    preflight(inner, t, &held, jobs.iter().flat_map(|job| &job.chunks)).await?;
    group.retain(|item| !held.contains(&item.0));
    put_local_group(inner, t, group.into_iter()).await?;

    if register_complete(inner, t, jobs).await? {
        for job in jobs.iter_mut() {
            job.edges_done = true;
        }
        return save_edges(inner, owner, jobs).await;
    }

    // Each independent registration carries only metadata. Leave the
    // ciphertext budget to the grouped upload above.
    let width = inner.host.stream_window;
    let mut ready = Vec::with_capacity(width);
    let mut edges = futures::stream::iter(jobs.drain(..))
        .map(|job| async move {
            let result =
                register_edges(inner, t, &job.manifest_id, &job.edges, &job.edges_hash).await;
            (job, result)
        })
        .buffer_unordered(width);
    while let Some((mut job, result)) = edges.next().await {
        if let Err(error) = result {
            save_edges(inner, owner, &mut ready).await?;
            if matches!(
                error,
                Error::Server {
                    code: ErrorCode::MissingChunk,
                    ..
                }
            ) {
                upload_job(inner, owner, t, &mut job).await?;
                continue;
            }
            return Err(error);
        }
        job.edges_done = true;
        ready.push(job);
        if ready.len() == width {
            save_edges(inner, owner, &mut ready).await?;
        }
    }
    save_edges(inner, owner, &mut ready).await
}

/// Runs every upload job of `intent` (C-10.2), resuming at `uploaded`.
pub(crate) async fn run_uploads(
    inner: &Inner,
    cell: &SpaceCell,
    intent: &Intent,
) -> Result<(), Error> {
    let t = Target::of(cell);
    let owner = Owner {
        cell,
        intent: intent.id,
    };
    let mut small = Vec::new();
    let mut bytes = 0;
    for m in &intent.uploads {
        let Some(mut job) = inner
            .db
            .get_rec::<UploadJob>(table::PENDING_OBJ, &pending_obj_key(&cell.id, m))
            .await?
        else {
            return Err(Error::Protocol(format!(
                "upload job {} of intent {} is missing",
                m.to_hex(),
                intent.id
            )));
        };
        if job.edges_done {
            continue;
        }
        if intent.uploads.len() == 1 {
            return upload_job(inner, owner, &t, &mut job).await;
        }
        let size = job.chunks.iter().map(|c| c.1).sum::<u64>();
        if job.uploaded != 0 || bytes + size > SMALL_FILE_BYTES || small.len() == SMALL_FILE_COUNT {
            send_small_files(inner, owner, &t, &mut small).await?;
            bytes = 0;
        }
        if job.uploaded != 0 || size > SMALL_FILE_BYTES {
            upload_job(inner, owner, &t, &mut job).await?;
        } else {
            bytes += size;
            small.push(job);
        }
    }
    send_small_files(inner, owner, &t, &mut small).await
}

/// Every chunk some upload job still lists (shared chunks between pending versions), from
/// one scan of `pending_obj`.
pub(crate) async fn pending_referenced_set(inner: &Inner) -> Result<HashSet<ChunkId>, Error> {
    let mut out = HashSet::new();
    for (_, v) in inner
        .db
        .scan(table::PENDING_OBJ, &[], None, usize::MAX)
        .await?
    {
        let j: UploadJob = fsync_proto::from_slice(&v)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("job: {e}"))))?;
        out.extend(j.chunks.iter().map(|x| x.0));
    }
    Ok(out)
}

async fn cache_acknowledged(inner: &Inner, group: &[(ChunkId, Vec<u8>)]) -> Result<(), Error> {
    let entries: Vec<_> = group
        .iter()
        .map(|(id, body)| BlobWrite {
            id: &id.0,
            bytes: body,
        })
        .collect();
    super::cache::put_optional_group(inner, &entries).await
}

/// C-10.2 step 4: cache acknowledged chunks if space permits. Release the pending
/// copy only when no outstanding upload job still needs it.
pub(crate) async fn pending_to_cache(
    inner: &Inner,
    chunks: &[(ChunkId, bool)],
) -> Result<(), Error> {
    if chunks.is_empty() {
        return Ok(());
    }
    // The receipt is already durable. A cache failure must not strand the
    // old staging data. release_pending protects chunks used by another job.
    let cached = cache_pending(inner, chunks).await;
    super::release_pending(inner, chunks.iter().map(|&(id, _)| id).collect()).await?;
    cached
}

async fn cache_pending(inner: &Inner, chunks: &[(ChunkId, bool)]) -> Result<(), Error> {
    let mut group = Vec::new();
    let mut bytes = 0;
    for &(c, cache) in chunks {
        if cache && let Some(b) = inner.db.blob_get(BlobKind::Pending, &c.0).await? {
            bytes += b.len() as u64;
            group.push((c, b));
            if bytes >= GROUP_BYTES || group.len() >= SMALL_FILE_COUNT {
                cache_acknowledged(inner, &group).await?;
                group.clear();
                bytes = 0;
            }
        }
    }
    if !group.is_empty() {
        cache_acknowledged(inner, &group).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(
        chunks: &[JobChunk],
        next: usize,
        held: HashSet<ChunkId>,
    ) -> Vec<(usize, Vec<ChunkId>)> {
        let mut plan = Groups { next, held };
        std::iter::from_fn(|| plan.take(chunks, GROUP_BYTES))
            .map(|(end, _, ids)| (end, ids))
            .collect()
    }

    #[test]
    fn acknowledgements_advance_only_across_a_contiguous_prefix() {
        let mut ack = Acknowledgements::default();
        assert_eq!(ack.record(2, 7, 11), None);
        assert_eq!(ack.record(2, 11, 15), None);
        assert_eq!(ack.record(2, 2, 4), Some(4));
        assert_eq!(ack.record(4, 17, 18), None);
        assert_eq!(ack.record(4, 4, 7), Some(15));
        assert_eq!(ack.record(15, 15, 17), Some(18));
        assert!(ack.0.is_empty());
    }

    #[test]
    fn target_adapts_to_slow_links_and_always_makes_progress() {
        assert_eq!(next_limit(2 << 20, 100), GROUP_BYTES);
        assert_eq!(next_limit(2 << 20, 4_000), 6 << 20);
        assert_eq!(next_limit(2 << 20, 40_000), 1 << 20);
        let id = ChunkId([5; 32]);
        let mut plan = Groups {
            next: 0,
            held: HashSet::new(),
        };
        let chunk = JobChunk(id, 4 << 20);
        assert_eq!(
            plan.take(&[chunk, chunk], 1 << 20),
            Some((2, 4 << 20, vec![id]))
        );
    }

    #[test]
    fn plan_tracks_contiguous_prefix_including_held_and_repeated_chunks() {
        let id = |i| ChunkId([i; 32]);
        let chunks = [1, 2, 3, 4, 5, 2, 6, 1, 3].map(|i| JobChunk(id(i), GROUP_BYTES / 2));
        let held = HashSet::from([id(1), id(5)]);
        assert_eq!(
            groups(&chunks, 0, held.clone()),
            vec![(3, vec![id(2), id(3)]), (9, vec![id(4), id(6)])]
        );
        assert_eq!(
            groups(&chunks, 3, held),
            vec![(6, vec![id(4), id(2)]), (9, vec![id(6), id(3)])]
        );
        assert_eq!(
            groups(&chunks, 7, HashSet::from([id(1), id(3)])),
            vec![(9, vec![])]
        );
        assert!(groups(&chunks, 9, HashSet::new()).is_empty());
    }
}
