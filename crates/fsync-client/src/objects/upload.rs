//! Uploads before signing (client.md C-10.2): `chunks/have`, reservations, `PUT chunks`,
//! edge registration. The same machinery uploads checkpoint pages (C-12.2 step 4) and, for
//! promotion, through the parent's paths (C-14.2 step 3).

use std::collections::HashSet;

use fsync_proto::ErrorCode;
use fsync_proto::api::{ChunkUpload, EdgesRequest, EdgesState, HaveRequest};
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{ChunkId, EdgesHash, Hash32, ManifestId, SpaceId};

use crate::config::{HAVE_SLICE_MAX, UPLOAD_REQUEST_MAX};
use crate::error::Error;
use crate::host::{BlobKind, WriteBatch};
use crate::inner::{Inner, SpaceCell};
use crate::store::{Intent, UploadJob, pending_obj_key, put_rec, table};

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
/// exactly one `PUT` (SI-20). Chunks not staged (`failed`) are retried in a new group;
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
    while !rest.is_empty() {
        let bytes: u64 = rest.iter().map(|x| x.2.len() as u64).sum();
        let idem = crate::retry::idempotency_key()?;
        let res = match inner
            .api
            .reserve(&t.space, bytes, idem, t.base.clone())
            .await
        {
            Ok(r) => r,
            Err(Error::Server {
                code: ErrorCode::QuotaExceeded,
                problem,
            }) => {
                return Err(Error::Server {
                    code: ErrorCode::QuotaExceeded,
                    problem,
                });
            }
            Err(e) => return Err(e),
        };
        let mut body = Vec::with_capacity(bytes as usize + rest.len() * 80);
        for (id, loc, ct) in &rest {
            body.extend(
                ChunkUpload {
                    chunk_id: *id,
                    locality: Hash32(*loc),
                    ciphertext: Bytes(ct.to_vec()),
                }
                .to_cbor(),
            );
        }
        let resp = match inner
            .api
            .chunks_put(&t.space, &res.reservation_id, body, t.base.clone())
            .await
        {
            Ok(r) => r,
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
async fn local_chunk(inner: &Inner, id: &ChunkId) -> Result<Vec<u8>, Error> {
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

/// Persists a job's progress. A job whose row is gone was cancelled with its intent
/// (C-16.5): nothing is written back and the upload stops (`NotFound`).
async fn save_job(inner: &Inner, s: &SpaceId, job: &UploadJob) -> Result<(), Error> {
    let k = pending_obj_key(s, &job.manifest_id);
    if inner.db.get(table::PENDING_OBJ, &k).await?.is_none() {
        return Err(Error::NotFound);
    }
    let mut b = WriteBatch::default();
    put_rec(
        &mut b,
        table::PENDING_OBJ,
        pending_obj_key(s, &job.manifest_id),
        job,
    );
    inner.db.commit(b).await?;
    Ok(())
}

/// C-10.2 for one job, resuming at `uploaded`; `uploaded` is persisted after each group and
/// `edges_done` at the end. `missing_chunk` from the edges call resets `uploaded` and redoes
/// have/upload (at most 3 times, C-17.4).
pub(crate) async fn upload_job(
    inner: &Inner,
    owner: &SpaceId,
    t: &Target,
    job: &mut UploadJob,
) -> Result<(), Error> {
    if job.edges_done {
        return Ok(());
    }
    let n = job.chunks.len();
    let mut retries = 0;
    loop {
        let start = (job.uploaded as usize).min(n);
        let ids: Vec<ChunkId> = job.chunks[start..].iter().map(|c| c.0).collect();
        let held = have(inner, t, &ids).await?;
        let mut i = start;
        while i < n {
            // A group of not-held chunks, in order, at most UPLOAD_REQUEST_MAX bytes (at
            // least one chunk).
            let mut group = Vec::new();
            let mut bytes = 0u64;
            let mut j = i;
            while j < n {
                let c = job.chunks[j];
                if held.contains(&c.0) {
                    j += 1;
                    continue;
                }
                if !group.is_empty() && bytes + c.1 > UPLOAD_REQUEST_MAX {
                    break;
                }
                group.push(c.0);
                bytes += c.1;
                j += 1;
            }
            if !group.is_empty() {
                let mut owned = Vec::with_capacity(group.len());
                for id in group {
                    owned.push((id, local_chunk(inner, &id).await?));
                }
                let items: Vec<(ChunkId, [u8; 32], &[u8])> = owned
                    .iter()
                    .map(|(id, b)| (*id, job.locality, b.as_slice()))
                    .collect();
                put_group(inner, t, &items).await?;
            }
            i = j;
            job.uploaded = i as u64;
            save_job(inner, owner, job).await?;
        }
        match register_edges(inner, t, &job.manifest_id, &job.edges, &job.edges_hash).await {
            Ok(()) => break,
            Err(Error::Server {
                code: ErrorCode::MissingChunk,
                ..
            }) if retries < MISSING_CHUNK_RETRIES => {
                retries += 1;
                job.uploaded = 0;
                save_job(inner, owner, job).await?;
            }
            Err(e) => return Err(e),
        }
    }
    job.edges_done = true;
    save_job(inner, owner, job).await
}

/// Runs every upload job of `intent` (C-10.2), resuming at `uploaded`.
pub(crate) async fn run_uploads(
    inner: &Inner,
    cell: &SpaceCell,
    intent: &Intent,
) -> Result<(), Error> {
    let t = Target::of(cell);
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
        upload_job(inner, &cell.id, &t, &mut job).await?;
    }
    Ok(())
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

/// C-10.2 step 4: cache acknowledged chunks if space permits. Release the pending
/// copy only when no outstanding upload job still needs it.
pub(crate) async fn pending_to_cache(inner: &Inner, chunks: &[ChunkId]) -> Result<(), Error> {
    if chunks.is_empty() {
        return Ok(());
    }
    let referenced = pending_referenced_set(inner).await?;
    for c in chunks {
        let Some(b) = inner.db.blob_get(BlobKind::Pending, &c.0).await? else {
            continue;
        };
        crate::objects::cache::put_optional(inner, &c.0, &b).await?;
        if !referenced.contains(c) {
            inner.db.blob_delete(BlobKind::Pending, &c.0).await?;
        }
    }
    Ok(())
}
