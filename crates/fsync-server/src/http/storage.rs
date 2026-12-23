//! HTTP handlers of the API page `Storage` (server.md S-10.6): reservations,
//! `chunks/have`, `PUT .../chunks` (streaming), edges, `chunks/read` (streaming).

mod files;
mod upload;

pub use upload::{MAX_CHUNK_BYTES, MAX_ITEMS, Step, UploadParser, body_cap};

use std::io::SeekFrom;
use std::path::PathBuf;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use bytes::Bytes;
use fsync_proto::api::{
    EdgesRequest, HaveRequest, HaveResponse, MAX_HAVE, ReadRequest, ReservationRequest,
    UploadFailure, UploadResponse, chunk_read_prefix,
};
use fsync_proto::ids::ChunkId;
use fsync_proto::storage::segment_byte_range;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::auth::{Authed, Principal, authenticate_session_headers, client_ip};
use crate::blob::BlobKey;
use crate::domain::manifests::{
    ReadTarget, StageCtx, authorize_read, have_tx, register_edges, stage_chunk,
};
use crate::domain::objects;
use crate::domain::quota::{finish_upload_reservation, reserve, upload_reservation};
use crate::domain::state::{Need, authorize_space};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store::{run_read, run_write, tables};

use super::{CBOR_SEQ, parse_hex, query_map};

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
        .route("/v1/spaces/{space_id}/chunks/read", post(read))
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

// ---------------------------------------------------------------------------------------
// Upload (S-10.6.3)
// ---------------------------------------------------------------------------------------

/// The request's spool file; removed when dropped (also when the client disconnects and
/// the handler future is dropped).
struct Spool {
    path: PathBuf,
    file: tokio::io::BufWriter<tokio::fs::File>,
    position: Option<u64>,
}

impl Spool {
    async fn create(dir: PathBuf) -> ApiResult<Spool> {
        let r = crate::ids::random_bytes::<16>()?;
        let path = dir.join(format!("upload-{}", hex::encode(r)));
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|e| ApiError::internal(format!("creating upload spool: {e}")))?;
        Ok(Spool {
            path,
            file: tokio::io::BufWriter::with_capacity(128 * 1024, file),
            position: None,
        })
    }

    async fn append(&mut self, b: &[u8]) -> ApiResult<()> {
        self.file
            .write_all(b)
            .await
            .map_err(|e| ApiError::internal(format!("writing upload spool: {e}")))?;
        self.position = None;
        Ok(())
    }

    async fn read(&mut self, offset: u64, len: u64) -> ApiResult<Bytes> {
        let io = |e: std::io::Error| ApiError::internal(format!("reading upload spool: {e}"));
        // All appends precede the request MAC check. Verified ranges are
        // contiguous, even across duplicate chunks and staging batches.
        if self.position != Some(offset) {
            self.file.seek(SeekFrom::Start(offset)).await.map_err(io)?;
        }
        let n = usize::try_from(len).map_err(|_| ApiError::internal("spool range"))?;
        let mut buf = vec![0u8; n];
        self.file.read_exact(&mut buf).await.map_err(io)?;
        self.position = Some(offset + len);
        Ok(Bytes::from(buf))
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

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
    {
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
            Ok::<_, ApiError>(())
        })
        .await?;
    }
    let budget = upload_reservation(&st, &rid, space, ctx.account_id).await?;

    // 2-3. Stream: parse, verify and spool; after a failure only drain.
    let mut spool = Spool::create(st.cfg.tmp_dir()).await?;
    let mut parser = UploadParser::new(budget);
    let mut out = Collected::default();
    let mut stream = body.into_data_stream();
    while let Some(frame) = stream.next().await {
        let frame = frame.map_err(|e| ApiError::invalid(format!("reading body: {e}")))?;
        let steps = parser.feed(frame).map_err(|a| a.0)?;
        for w in out.apply(steps) {
            spool.append(&w).await?;
        }
    }
    let (steps, body_hash) = parser.finish();
    let _ = out.apply(steps);

    // 4. The request MAC over the streamed body (nothing is stored before it verifies).
    let ctx = pending.finish(&body_hash)?;

    // 5. Store and stage each verified chunk in order, then
    // release what is left of the reservation. Detached, so that a client disconnect
    // cannot interrupt it between a blob write and its staging transaction.
    let sctx = StageCtx {
        reservation_id: rid,
        space_id: space,
        writer: ctx.account_id,
    };
    let task = tokio::spawn(store_and_stage(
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
        if !st.blobs.shared() {
            return files::store(&st, &mut spool, &verified, &sctx, &principal, &mut staged).await;
        }

        let mut rest = verified.as_slice();
        while !rest.is_empty() {
            let group = page(rest, 8);
            let _permit = st
                .file_batches
                .acquire()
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
    drop(spool);
    if finished {
        return Ok((staged, failure?));
    }
    let (rid, space, writer) = (sctx.reservation_id, sctx.space_id, sctx.writer);
    run_write(st.meta.clone(), move |tx| {
        Ok::<_, ApiError>(finish_upload_reservation(tx, &rid, &space, &writer)?)
    })
    .await?;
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
    let plan = run_read(st.meta.clone(), move |tx| {
        let now = st2.now_ms();
        authorize_read(&st2, tx, &p, space, &target, now)
    })
    .await?;
    // Segment ranges (SI-26): only when bounds are given; the whole chunk otherwise.
    let mut ranges = Vec::with_capacity(plan.chunks.len());
    let mut content_len = 0u64;
    for (chunk, rc) in plan.chunks.iter().zip(&req.chunks) {
        let (c, size) = (&chunk.id, &chunk.size);
        let r = if rc.first_segment.is_none() && rc.last_segment.is_none() {
            0..*size
        } else {
            segment_byte_range(*size, rc.first_segment, rc.last_segment).ok_or_else(|| {
                ApiError::invalid(format!(
                    "segment range out of bounds for chunk {}",
                    hex::encode(c)
                ))
            })?
        };
        let len = r.end - r.start;
        let header = Bytes::from(chunk_read_prefix(&ChunkId(*c), len));
        content_len += header.len() as u64 + len;
        ranges.push((header, chunk.object, r.start, len));
    }
    let blobs = st.blobs.clone();
    // Overlap a few immutable range reads, preserving the wire order.
    // Slow clients can occupy a read-ahead permit but cannot stall peers.
    let extra = st.read_ahead.clone().try_acquire_owned().ok();
    let depth = if extra.is_some() { 4 } else { 1 };
    let stream = futures_util::stream::iter(ranges)
        .map(move |(prefix, object, start, len)| {
            let _permit = &extra;
            let blobs = blobs.clone();
            async move {
                let content = blobs
                    .get_range(object, start, len)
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
