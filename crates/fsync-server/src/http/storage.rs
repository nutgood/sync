//! HTTP handlers of the API page `Storage` (server.md S-10.6): reservations,
//! `chunks/have`, `PUT .../chunks` (streaming), edges, `chunks/read` (streaming).

mod files;
mod spool;
mod upload;

pub(crate) use spool::ObjectPhase;
pub use spool::{UploadActivity, Uploads};
pub use upload::{MAX_CHUNK_BYTES, MAX_ITEMS, Step, UploadParser, body_cap};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use bytes::Bytes;
use fsync_crypto::session::BodyHasher;
use fsync_proto::api::{
    EdgesRequest, HaveRequest, HaveResponse, MAX_HAVE, READ_BATCH, READ_BATCH_BYTES, ReadBatch,
    ReadRequest, ReservationRequest, UploadFailure, UploadResponse, chunk_read_prefix,
};
use fsync_proto::ids::ChunkId;
use fsync_proto::storage::segment_byte_range;
use futures_util::StreamExt;

use crate::auth::{Authed, PendingSession, Principal, authenticate_session_headers, client_ip};
use crate::blob::BlobKey;
use crate::domain::manifests::{
    ReadPlan, ReadTarget, StageCtx, authorize_read, authorize_reads, have_tx, register_edges,
};
use crate::domain::objects;
use crate::domain::quota::{finish_upload_reservation, reserve, upload_reservation};
use crate::domain::state::{Need, authorize_space};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store::{run_read, run_write};

use super::{CBOR_SEQ, parse_hex, query_map};
use spool::Spool;
pub(crate) use spool::{Permit, Upload};

/// Most chunks in one read (API `ReadRequest.chunks`, S-10.6.5).
pub const MAX_READ_CHUNKS: usize = 1_000;

/// The routes of this page.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/spaces/{space_id}/reservations", post(reservations))
        .route("/v1/spaces/{space_id}/chunks/have", post(have))
        .route("/v1/spaces/{space_id}/chunks", put(upload))
        .route(
            "/v1/spaces/{space_id}/manifests/{manifest_id}/edges",
            post(edges),
        )
        .route("/v1/spaces/{space_id}/manifests/edges", post(edge_batch))
        .route("/v1/spaces/{space_id}/chunks/read", post(read))
        .route("/v1/spaces/{space_id}/chunks/read-batch", post(read_batch))
}

/// `POST /v1/spaces/{space_id}/reservations` (S-10.6.1). Session, writer.
async fn reservations(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let space = parse_hex::<16>(&space, "space_id")?;
    let req: ReservationRequest = a.json()?;
    Ok(super::json(
        &reserve(&st, &a.principal, space, req.bytes).await?,
    ))
}

/// `POST /v1/spaces/{space_id}/chunks/have` (S-10.6.2). Session, writer.
async fn have(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let space = parse_hex::<16>(&space, "space_id")?;
    let req: HaveRequest = a.json()?;
    if req.chunk_ids.len() > MAX_HAVE {
        return Err(ApiError::invalid(format!(
            "at most {MAX_HAVE} chunk IDs per request"
        )));
    }
    let ids: Vec<[u8; 32]> = req.chunk_ids.iter().map(|c| c.0).collect();
    let p = a.principal.clone();
    let st2 = st.clone();
    let have = run_read(st.meta.clone(), move |tx| {
        let auth = authorize_space(&st2.chains, tx, &p, space, Need::Write, st2.now_ms())?;
        Ok::<_, ApiError>(have_tx(tx, &auth.space.owner, &space, &ids)?)
    })
    .await?;
    Ok(super::json(&HaveResponse {
        have: have.into_iter().map(ChunkId).collect(),
    }))
}

/// `POST /v1/spaces/{space_id}/manifests/{manifest_id}/edges` (S-10.6.4). Session, writer.
async fn edges(
    State(st): State<AppState>,
    Path((space, manifest)): Path<(String, String)>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let space = parse_hex::<16>(&space, "space_id")?;
    let manifest = parse_hex::<32>(&manifest, "manifest_id")?;
    let req: EdgesRequest = a.json()?;
    Ok(super::json(
        &register_edges(&st, &a.principal, space, manifest, req).await?,
    ))
}

async fn edge_batch(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let space = parse_hex::<16>(&space, "space_id")?;
    let request = a.json()?;
    let result =
        crate::domain::manifests::register_batch(&st, &a.principal, space, request).await?;
    Ok(super::json(&result))
}

// ---------------------------------------------------------------------------------------
// Upload (S-10.6.3)
// ---------------------------------------------------------------------------------------

/// A verified item: its id, size and where its bytes are in the spool (`None` for a
/// repeat of an earlier item of the same request).
#[derive(Clone, Copy)]
struct Verified {
    chunk_id: [u8; 32],
    len: u64,
    at: Option<u64>,
}

/// At most 16 MiB per outstanding group, even for maximum-sized chunks.
fn page(items: &[Verified], limit: usize) -> &[Verified] {
    const BUFFER: u64 = 16 * 1024 * 1024;
    const {
        assert!(MAX_CHUNK_BYTES <= BUFFER);
    }
    let mut size = 0;
    let count = items
        .iter()
        .take(limit)
        .take_while(|v| {
            size += v.len;
            size <= BUFFER
        })
        .count();
    &items[..count]
}

/// What the parser reported so far.
#[derive(Default)]
struct Collected {
    verified: Vec<Verified>,
    failure: Option<([u8; 32], ApiError)>,
    spooled: u64,
}

impl Collected {
    /// Records the parser's steps; returns the bytes to append to the spool, in order.
    fn apply(&mut self, steps: Vec<Step>) -> Vec<Bytes> {
        let mut writes = Vec::new();
        for s in steps {
            match s {
                Step::Spool(b) => {
                    self.spooled += b.len() as u64;
                    writes.push(b);
                }
                Step::Verified {
                    chunk_id,
                    len,
                    spooled,
                } => {
                    let at = spooled.then(|| self.spooled - len);
                    self.verified.push(Verified { chunk_id, len, at });
                }
                Step::Failed { chunk_id, error } => self.failure = Some((chunk_id, error)),
            }
        }
        writes
    }
}

/// `PUT /v1/spaces/{space_id}/chunks?reservation=…` (S-10.6.3). Session, writer.
async fn upload(
    State(st): State<AppState>,
    Path(space): Path<String>,
    req: Request,
) -> ApiResult<Response> {
    let (parts, body) = req.into_parts();
    // 1. Headers (S-7.3 steps 1-3, 5) before any body byte; space; reservation.
    let pending = authenticate_session_headers(&st, &parts).await?;
    let space = parse_hex::<16>(&space, "space_id")?;
    let media = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|c| {
            c.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    if media.as_deref() != Some(CBOR_SEQ) {
        return Err(ApiError::invalid(
            "Content-Type must be application/cbor-seq",
        ));
    }
    let q = query_map(&parts.uri)?;
    let rid = q
        .get("reservation")
        .filter(|r| !r.is_empty())
        .cloned()
        .ok_or_else(|| ApiError::invalid("the reservation query parameter is required"))?;
    let ctx = pending.ctx.clone();
    let principal = Principal::Session {
        ip: client_ip(&st, &parts.headers, &parts.extensions),
        session: ctx.clone(),
    };
    let placement = {
        let st2 = st.clone();
        let principal = principal.clone();
        run_read(st.meta.clone(), move |tx| {
            authorize_space(
                &st2.chains,
                tx,
                &principal,
                space,
                Need::Write,
                st2.now_ms(),
            )?;
            st2.pools.target(tx, space)
        })
        .await?
    };
    let budget = upload_reservation(&st, &rid, space, ctx.account_id).await?;

    let sctx = StageCtx {
        placement,
        reservation_id: rid,
        space_id: space,
        writer: ctx.account_id,
    };

    // Reserve the most this body can spool before reading any of it. The parser
    // stops at the budget and the HTTP layer at the declared length.
    let mut body = Upload::new(body, &st.cfg.uploads);
    let most = body.length().map_or(budget, |len| len.min(budget));
    let permit = match st.uploads.admit(ctx.account_id, most).await {
        Ok(permit) => permit,
        Err(e) => return Err(decline(&st, body, pending, &sctx, e).await),
    };

    // 2-3. Stream: parse, verify and spool; after a failure only drain.
    let mut spool = Spool::create(st.cfg.tmp_dir(), permit).await?;
    let received = async {
        let (out, body_hash) = receive(&mut body, &mut spool, budget).await?;
        // 4. The request MAC over the streamed body (nothing is stored before it verifies).
        pending.finish(&body_hash)?;
        Ok(out)
    }
    .await;
    let out = match received {
        Ok(out) => out,
        Err(e) => {
            spool.close().await;
            return Err(e);
        }
    };

    // 5. Store and stage each verified chunk in order, then
    // release what is left of the reservation. Detached, so that a client disconnect
    // cannot interrupt it between a blob write and its staging transaction.
    let task = crate::runtime::spawn(store_and_stage(
        st.clone(),
        spool,
        out.verified,
        sctx,
        principal,
    ));
    let (staged, stage_failure) = task
        .await
        .map_err(|e| ApiError::internal(format!("upload staging task: {e}")))??;
    let failure = stage_failure.or(out.failure);

    // 6. Response.
    match failure {
        Some((_, e)) if staged.is_empty() => Err(e),
        f => Ok(super::json(&UploadResponse {
            staged,
            failed: f.map(|(c, e)| UploadFailure {
                chunk_id: ChunkId(c),
                code: e.code().clone(),
            }),
        })),
    }
}

/// Spools the verified items and hashes the whole body for the request MAC.
async fn receive(
    body: &mut Upload,
    spool: &mut Spool,
    budget: u64,
) -> ApiResult<(Collected, [u8; 32])> {
    let mut parser = UploadParser::new(budget);
    let mut out = Collected::default();
    while let Some(frame) = body.next().await? {
        let steps = parser.feed(frame).map_err(|a| a.0)?;
        for w in out.apply(steps) {
            spool.append(&w).await?;
        }
    }
    let (steps, body_hash) = parser.finish();
    let _ = out.apply(steps);
    Ok((out, body_hash))
}

/// Answers an upload that was not admitted, without touching the disk. Clients
/// reserve again when they retry, so abandoned reservations would soon reach the
/// writer's limit. Discard a body of ordinary size to authenticate the request
/// and release its reservation. Reading to the end also lets HTTP/1.1 clients
/// receive the answer instead of a connection reset.
async fn decline(
    st: &AppState,
    mut body: Upload,
    pending: PendingSession,
    sctx: &StageCtx,
    error: ApiError,
) -> ApiError {
    const MAX_DISCARD: u64 = 64 << 20;
    let Some(_slot) = st.uploads.decline(sctx.writer) else {
        return error;
    };
    if body.length().is_none_or(|len| len > MAX_DISCARD) {
        return error;
    }
    // Give a rejected upload a short total deadline, independent of the
    // (resetting) idle timer. Without the full signed body the reservation
    // must be left alone until it expires.
    let discard = async {
        let mut hash = BodyHasher::new();
        while let Some(frame) = body.next().await? {
            hash.update(&frame);
        }
        Ok::<_, ApiError>(hash.finalize())
    };
    let hash = match crate::runtime::time::timeout(std::time::Duration::from_secs(5), discard).await
    {
        Ok(Ok(hash)) => hash,
        Ok(Err(e)) => return e,
        Err(_) => return error,
    };
    if let Err(e) = pending.finish(&hash) {
        return e;
    }
    match release(st, sctx).await {
        Ok(()) => error,
        Err(e) => e,
    }
}

/// Returns the unused rest of the reservation.
async fn release(st: &AppState, sctx: &StageCtx) -> ApiResult<()> {
    let (rid, space, writer) = (sctx.reservation_id.clone(), sctx.space_id, sctx.writer);
    run_write(st.meta.clone(), move |tx| {
        Ok::<_, ApiError>(finish_upload_reservation(tx, &rid, &space, &writer)?)
    })
    .await
}

/// Preserve the staged prefix and the first failure in request order. The
/// remaining reservation is released even when writing a later chunk fails.
async fn store_and_stage(
    st: AppState,
    mut spool: Spool,
    verified: Vec<Verified>,
    sctx: StageCtx,
    principal: Principal,
) -> ApiResult<(Vec<ChunkId>, Option<([u8; 32], ApiError)>)> {
    let mut staged: Vec<ChunkId> = Vec::new();
    // Finish (or shrink) the reservation on every staging path, including
    // read errors in the spool and metadata errors during cleanup.
    let mut finished = false;
    let failure = async {
        if !st.blobs.shared() && sctx.placement.is_none() {
            let failed =
                files::store(&st, &mut spool, &verified, &sctx, &principal, &mut staged).await?;
            // As for shared storage, only a successful last page finished
            // the reservation atomically. Empty uploads still need release.
            finished = !verified.is_empty() && failed.is_none();
            return Ok::<_, ApiError>(failed);
        }

        let mut rest = verified.as_slice();
        while !rest.is_empty() {
            // Share reservation and publication commits across a complete
            // small-chunk group. The same 16 MiB page, eight-group memory
            // bound and per-store request semaphore still apply.
            let group = page(rest, 64);
            let _permit = st
                .uploads
                .measure(ObjectPhase::Wait, st.file_batches.acquire())
                .await
                .map_err(|_| ApiError::unavailable())?;
            let mut items = Vec::with_capacity(group.len());
            for v in group {
                let data = match v.at {
                    Some(at) => Some(spool.read(at, v.len).await?),
                    None => None,
                };
                items.push(objects::Upload {
                    id: v.chunk_id,
                    size: v.len,
                    data,
                });
            }
            rest = &rest[group.len()..];
            let failed = match objects::upload(&st, &sctx, &principal, items, rest.is_empty()).await
            {
                Ok(failed) => failed,
                Err(error) => Some((0, error)),
            };
            let count = failed.as_ref().map_or(group.len(), |f| f.0);
            staged.extend(group[..count].iter().map(|v| ChunkId(v.chunk_id)));
            if let Some((index, error)) = failed {
                return Ok(Some((group[index].chunk_id, error)));
            }
            finished = rest.is_empty();
        }
        Ok(None)
    }
    .await;
    spool.close().await;
    // Staged chunks are always a prefix. A later page can also fail before
    // it reaches a particular chunk. Report the first one left out.
    let failure = failure.or_else(|error| match verified.get(staged.len()) {
        Some(next) if !staged.is_empty() => Ok(Some((next.chunk_id, error))),
        _ => Err(error),
    });
    if !finished && let Err(error) = release(&st, &sctx).await {
        if matches!(failure, Ok(None)) {
            return Err(error);
        }
        // Keep the known result. The reservation expires on its own.
        tracing::warn!("upload reservation release deferred: {error}");
    }
    Ok((staged, failure?))
}

// ---------------------------------------------------------------------------------------
// Read (S-10.6.5)
// ---------------------------------------------------------------------------------------

/// `POST /v1/spaces/{space_id}/chunks/read` (S-10.6.5). Session or Link, Read.
async fn read(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let p = a.session_or_link()?.clone();
    let space = parse_hex::<16>(&space, "space_id")?;
    let req: ReadRequest = a.json()?;
    if req.chunks.is_empty() || req.chunks.len() > MAX_READ_CHUNKS {
        return Err(ApiError::invalid(format!(
            "chunks must list 1..={MAX_READ_CHUNKS} entries"
        )));
    }
    if !req.via_ok() {
        return Err(ApiError::invalid("via has at most 64 entries"));
    }
    let target = ReadTarget {
        manifest: req.manifest_id.0,
        via: req.via.iter().flatten().map(|m| m.0).collect(),
        chunks: req.chunks.iter().map(|c| c.chunk_id.0).collect(),
    };
    let st2 = st.clone();
    let plan = st
        .stages
        .authorize
        .measure(run_read(st.meta.clone(), move |tx| {
            let now = st2.now_ms();
            authorize_read(&st2, tx, &p, space, &target, now)
        }))
        .await?;
    serve_read(&st, plan, Some(&req.chunks))
}

/// Bounded, direct whole reads within one space. Each pair is authorized
/// independently. The response uses the normal ordered chunk stream.
async fn read_batch(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let p = a.session_or_link()?.clone();
    let space = parse_hex::<16>(&space, "space_id")?;
    let batch: ReadBatch = a.json()?;
    if batch.reads.is_empty() || batch.reads.len() > usize::from(READ_BATCH) {
        return Err(ApiError::invalid(format!(
            "reads must list 1..={READ_BATCH} entries"
        )));
    }
    let st2 = st.clone();
    let plan = st
        .stages
        .authorize
        .measure(run_read(st.meta.clone(), move |tx| {
            authorize_reads(&st2, tx, &p, space, &batch.reads, st2.now_ms())
        }))
        .await?;
    let mut remaining = READ_BATCH_BYTES;
    for chunk in &plan.chunks {
        remaining = remaining
            .checked_sub(chunk.size)
            .ok_or_else(|| ApiError::new(fsync_proto::ErrorCode::BatchTooLarge))?;
    }
    serve_read(&st, plan, None)
}

fn serve_read(
    st: &AppState,
    plan: ReadPlan,
    chunks: Option<&[fsync_proto::api::ReadChunk]>,
) -> ApiResult<Response> {
    // A batch has only whole chunks. A single-manifest read can also
    // specify segments (SI-26).
    if chunks.is_some_and(|requests| requests.len() != plan.chunks.len()) {
        return Err(ApiError::internal("invalid read plan length"));
    }
    let mut ranges = Vec::with_capacity(plan.chunks.len());
    let mut content_len = 0u64;
    for (i, chunk) in plan.chunks.iter().enumerate() {
        let (c, size) = (&chunk.id, &chunk.size);
        let r = if let Some(rc) = chunks.map(|requests| &requests[i])
            && (rc.first_segment.is_some() || rc.last_segment.is_some())
        {
            segment_byte_range(*size, rc.first_segment, rc.last_segment).ok_or_else(|| {
                ApiError::invalid(format!(
                    "segment range out of bounds for chunk {}",
                    hex::encode(c)
                ))
            })?
        } else {
            0..*size
        };
        let len = r.end - r.start;
        let header = Bytes::from(chunk_read_prefix(&ChunkId(*c), len));
        content_len += header.len() as u64 + len;
        let blobs = match chunk.placement {
            Some(target) => st.pools.resolve(target)?,
            None => st.blobs.clone(),
        };
        ranges.push((header, chunk.object, r.start, len, blobs));
    }
    // Overlap a few immutable range reads, preserving the wire order.
    let stages = st.stages.clone();
    // Slow clients can occupy a read-ahead permit but cannot stall peers.
    let extra = st.read_ahead.clone().try_acquire_owned().ok();
    let depth = if extra.is_some() { 4 } else { 1 };
    let stream = futures_util::stream::iter(ranges)
        .map(move |(prefix, object, start, len, blobs)| {
            let _permit = &extra;
            let stages = stages.clone();
            async move {
                let content = stages
                    .object
                    .measure(blobs.get_range(object, start, len))
                    .await
                    .map_err(std::io::Error::other);
                futures_util::stream::iter([Ok::<Bytes, std::io::Error>(prefix), content])
            }
        })
        .buffered(depth)
        .flatten();
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, CBOR_SEQ),
            (header::CONTENT_LENGTH, &content_len.to_string()),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}
