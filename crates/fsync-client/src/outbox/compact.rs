//! Send complete small writes together. The signed position is a compare
//! and swap on the server. A stale write is revalidated against a verified
//! pull, with the same durable outbox and receipts as a staged append.
use super::*;
use crate::log::{Applied, apply_records};
use crate::objects::upload::local_chunk;
use crate::store::{UploadJob, pending_obj_key};
use fsync_proto::api::{COMMIT_BYTES, COMMIT_OBJECTS, CommitFile, CommitRequest, EDGE_BATCH};
use fsync_proto::codec::Encode;
use fsync_proto::ids::ChunkId;
use std::collections::HashSet;

pub(super) fn candidate(intent: &Intent) -> bool {
    intent.signed.is_none()
        // A published view is a tree of reusable pages. Its child lists
        // must be registered before the root, even if all its bytes fit.
        && !intent.ops.iter().any(|op| op.kind == "view")
        && intent.derivative.is_none()
        && intent.discard_base_head.is_none()
        && intent.attempts == 0
        && intent.uploads.len() <= usize::from(EDGE_BATCH)
        && (intent.state == IntentState::Queued
            || intent.state == IntentState::Ready && intent.uploads.is_empty())
}

/// Adjacent ordinary file writes can share a signature. A repeated node,
/// a second operation on a different node, and all non-file operations
/// are barriers. Explicit multi-file transactions keep their own boundary.
pub(super) fn prefix(list: &[Intent], limit: usize) -> usize {
    let mut nodes = HashSet::new();
    let mut bytes = 0u64;
    let mut count = 0;
    for row in list.iter().take(usize::from(EDGE_BATCH)) {
        if !candidate(row) || row.uploads.len() != 1 {
            break;
        }
        let Some(id) = row.ops.first().and_then(|op| op.node_id) else {
            break;
        };
        if !nodes.insert(id)
            || row.ops.iter().filter(|op| op.kind == "version").count() != 1
            || row.ops.iter().any(|op| {
                op.node_id != Some(id)
                    || match op.kind.as_str() {
                        "meta" | "version" => false,
                        "tree" => !matches!(
                            crate::tree::plain_input(op),
                            Some(fsync_tree::Input::Tree(fsync_tree::TreeOp::Create {
                                kind: fsync_tree::kind::FILE,
                                ..
                            }))
                        ),
                        _ => true,
                    }
            })
        {
            break;
        }
        bytes = bytes.saturating_add(row.pending_bytes);
        if bytes >= limit as u64 {
            break;
        }
        count += 1;
    }
    count.max(1)
}

/// Only the first intent owns the signature and device sequence. Every
/// other member is durably in flight until this exact batch is settled or
/// definitively rejected. Never extend a group from the current queue.
pub(crate) async fn members(
    inner: &Inner,
    space: &SpaceId,
    leader: u64,
    signed: &SignedBatch,
) -> Result<Vec<Intent>, Error> {
    let Some(ids) = &signed.commit_members else {
        return Ok(Vec::new());
    };
    let mut previous = leader;
    let mut rows = Vec::new();
    for &id in ids {
        let row = load_intent(inner, space, id)
            .await?
            .filter(|i| {
                id > previous
                    && i.id == id
                    && i.state == IntentState::Sent
                    && i.signed.is_none()
                    && i.uploads.len() == 1
                    && !i.ops.is_empty()
            })
            .ok_or_else(|| crate::StoreError::Corrupt("incomplete commit group".into()))?;
        rows.push(row);
        previous = id;
    }
    Ok(rows)
}

/// Only inspect lengths while deciding how to send a file. The full
/// contents need not be loaded for a large or partially staged upload.
pub(super) async fn fits(
    inner: &Inner,
    space: &SpaceId,
    intent: &Intent,
    built: &crate::log::build::Built,
    limit: usize,
) -> Result<bool, Error> {
    // CBOR array, batch byte string, files array; at most five bytes per
    // byte string header and at most three for a file and its part list.
    let mut size = built.bytes.len() + 8;
    if size > limit || intent.uploads.is_empty() {
        return Ok(size <= limit);
    }
    // The server only accepts complete files directly named by the
    // signature. Intermediate objects (for example pages of an index)
    // still need the staged dependency order.
    let mut references = HashSet::new();
    for op in &built.batch.ops {
        let Ok(info) = fsync_proto::plain::server_view(op) else {
            return Ok(false);
        };
        references.extend(info.manifest);
        references.extend(info.other_manifest_refs);
    }
    let mut objects = 0;
    let mut seen = HashSet::new();
    for m in &intent.uploads {
        let Some(job) = inner
            .db
            .get_rec::<UploadJob>(table::PENDING_OBJ, &pending_obj_key(space, m))
            .await?
        else {
            return Ok(false);
        };
        objects += 1 + job.edges.len();
        if objects > COMMIT_OBJECTS
            || job.uploaded != 0
            || job.edges_done
            || job.manifest_id != *m
            || !seen.insert(*m)
            || !references.contains(&(*m, job.edges_hash))
            || job.edges_hash != fsync_proto::ids::edges_hash(&job.edges)
        {
            return Ok(false);
        }
        // Jobs that refer to data outside the local upload still need
        // the normal existence check. Do not fetch those parts here.
        let lengths = job
            .chunks
            .iter()
            .map(|c| (c.0, c.1))
            .collect::<std::collections::HashMap<_, _>>();
        size += 3;
        for id in std::iter::once(&ChunkId(m.0)).chain(&job.edges) {
            let Some(&length) = lengths.get(id) else {
                return Ok(false);
            };
            if length > limit as u64 {
                return Ok(false);
            }
            size += length as usize + 5;
            if size > limit {
                return Ok(false);
            }
        }
    }
    Ok(size <= limit)
}

async fn body(
    inner: &Inner,
    space: &SpaceId,
    intent: &Intent,
    signed: &SignedBatch,
) -> Result<Vec<u8>, Error> {
    let mut bytes = signed.bytes.0.len();
    let mut count = 0;
    let tail = members(inner, space, intent.id, signed).await?;
    let uploads = intent
        .uploads
        .iter()
        .chain(tail.iter().flat_map(|i| i.uploads.iter()));
    let mut files = Vec::with_capacity(intent.uploads.len() + tail.len());
    for m in uploads {
        let job = inner
            .db
            .get_rec::<UploadJob>(table::PENDING_OBJ, &pending_obj_key(space, m))
            .await?
            .ok_or_else(|| Error::Protocol("missing commit file".into()))?;
        let mut parts = Vec::new();
        for id in job
            .edges
            .iter()
            .copied()
            .chain(std::iter::once(ChunkId(m.0)))
        {
            let data = local_chunk(inner, &id).await?;
            count += 1;
            bytes = bytes.saturating_add(data.len());
            if count > COMMIT_OBJECTS
                || bytes > COMMIT_BYTES as usize
                || fsync_crypto::chunk::chunk_id(&data) != id.0
            {
                return Err(Error::Protocol("invalid local commit object".into()));
            }
            parts.push(Bytes(data));
        }
        let manifest = parts
            .pop()
            .ok_or_else(|| Error::Protocol("missing commit manifest".into()))?;
        files.push(CommitFile { manifest, parts });
    }
    let bytes = CommitRequest {
        batch: signed.bytes.clone(),
        files,
    }
    .to_cbor();
    if bytes.len() > COMMIT_BYTES as usize {
        return Err(Error::Protocol("commit exceeds the request limit".into()));
    }
    Ok(bytes)
}

pub(super) async fn send(
    inner: &Inner,
    cell: &SpaceCell,
    intent: &Intent,
    signed: &SignedBatch,
) -> Result<bool, Error> {
    let data = match body(inner, &cell.id, intent, signed).await {
        Ok(data) => data,
        Err(e) => {
            // A realtime receipt may have removed the jobs during a retry.
            if load_intent(inner, &cell.id, intent.id).await?.is_none() {
                return Ok(true);
            }
            return Err(e);
        }
    };
    let Some(response) = inner.api.commit(&cell.id, data, cell.base()).await? else {
        return Ok(false);
    };
    let Some(record) = response.record else {
        return Ok(false);
    };
    if response.seq.checked_sub(1) != signed.commit_after || record.0 != signed.bytes.0 {
        return Ok(false);
    }
    let mut st = cell.state.lock().await;
    // The response is untrusted. Only the normal verifier can retire an
    // intent, check its signature and advance the durable device cursor.
    let before = cell.rec().seq;
    if response.seq > before {
        if before.checked_add(1) != Some(response.seq)
            || fsync_proto::log::log_head(&cell.rec().head, &record.0) != response.head
        {
            return Ok(false);
        }
        let records = vec![(response.seq, response.head, record.0)];
        if apply_records(inner, cell, &mut st, records).await? != Applied::Done {
            return Ok(false);
        }
        let result = async {
            // The write is verified. The status shows a stopped replay.
            crate::checkpoint::process_verified(inner, cell, &mut st).await?;
            crate::membership::run_duties_for(inner, cell, &mut st).await?;
            Ok(())
        }
        .await;
        crate::log::guard(inner, cell, result).await?;
    }
    drop(st);
    if cell.rec().seq == response.seq && cell.rec().head == response.head {
        inner.emit(Event::AccountUsageUpdated {
            space: cell.id,
            seq: response.seq,
            account: response.account,
        });
        if response.inventory_at == Some(response.seq) {
            // As on catch-up, a failed publication is retried independently
            // of the verified write. The server asks again on the next pull.
            let _ = crate::native::inventory(inner, cell, response.seq).await;
        }
    }
    Ok(true)
}
