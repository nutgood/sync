//! HTTP handlers of the API page `Storage` (server.md S-10.6): reservations,
//! `chunks/have`, `PUT .../chunks` (streaming), edges, `chunks/read` (streaming).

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
    file: tokio::fs::File,
    len: u64,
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
        Ok(Spool { path, file, len: 0 })
    }

    async fn append(&mut self, b: &[u8]) -> ApiResult<()> {
        self.file
            .write_all(b)
            .await
            .map_err(|e| ApiError::internal(format!("writing upload spool: {e}")))?;
        self.len += b.len() as u64;
        Ok(())
    }

    async fn read(&mut self, offset: u64, len: u64) -> ApiResult<Bytes> {
        let io = |e: std::io::Error| ApiError::internal(format!("reading upload spool: {e}"));
        self.file.flush().await.map_err(io)?;
        self.file.seek(SeekFrom::Start(offset)).await.map_err(io)?;
        let n = usize::try_from(len).map_err(|_| ApiError::internal("spool range"))?;
        let mut buf = vec![0u8; n];
        self.file.read_exact(&mut buf).await.map_err(io)?;
        self.file.seek(SeekFrom::End(0)).await.map_err(io)?;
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
struct Verified {
    chunk_id: [u8; 32],
    len: u64,
    at: Option<u64>,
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

    // 5. Store and stage each verified chunk in order, under its stripe lock, then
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

/// Step 5 of S-10.6.3: `BlobStore::put` then the staging transaction S-9.4.3 for each
/// verified chunk, under its stripe lock, stopping at the first failure; then the unused
/// rest of the reservation is released (API Storage "released when the upload
/// completes"; note server-storage-2). A blob written for a chunk whose staging failed
/// and that no owner holds is deleted again before the lock is released, so no file
/// outlives its metadata. Returns the staged ids and the stopping failure.
async fn store_and_stage(
    st: AppState,
    mut spool: Spool,
    verified: Vec<Verified>,
    sctx: StageCtx,
    principal: Principal,
) -> ApiResult<(Vec<ChunkId>, Option<([u8; 32], ApiError)>)> {
    let mut failure = None;
    let mut staged: Vec<ChunkId> = Vec::new();
    for v in &verified {
        if st.blobs.shared() {
            let bytes = match v.at {
                Some(at) => Some(spool.read(at, v.len).await?),
                None => None,
            };
            match crate::domain::objects::upload(&st, &sctx, &principal, v.chunk_id, v.len, bytes)
                .await
            {
                Ok(()) => staged.push(ChunkId(v.chunk_id)),
                Err(error) => {
                    failure = Some((v.chunk_id, error));
                    break;
                }
            }
            continue;
        }
        let _g = st.chunk_locks.lock(&v.chunk_id).await;
        let mut wrote = false;
        if let Some(at) = v.at {
            let bytes = spool.read(at, v.len).await?;
            if let Err(e) = st.blobs.put(BlobKey(v.chunk_id), bytes).await {
                failure = Some((v.chunk_id, ApiError::from(e)));
                break;
            }
            wrote = true;
        }
        let (c, len, sc) = (v.chunk_id, v.len, sctx.clone());
        let st2 = st.clone();
        let p2 = principal.clone();
        let r = run_write(st.meta.clone(), move |tx| {
            let now = st2.now_ms();
            // The writer must still reach the space as a writer when each chunk is staged
            // (spec 11.2, 14.2; TOCTOU-1): a removal or key change during a long upload
            // stops it.
            authorize_space(&st2.chains, tx, &p2, sc.space_id, Need::Write, now)?;
            stage_chunk(tx, &sc, &c, len, now)
        })
        .await;
        match r {
            Ok(_) => staged.push(ChunkId(v.chunk_id)),
            Err(e) => {
                if wrote {
                    let c = v.chunk_id;
                    let held = run_read(st.meta.clone(), move |tx| {
                        Ok::<_, ApiError>(tables::blob::T.exists(tx, &tables::blob::key(&c))?)
                    })
                    .await?;
                    if !held {
                        st.blobs.delete(BlobKey(c)).await?;
                    }
                }
                failure = Some((v.chunk_id, e));
                break;
            }
        }
    }
    drop(spool);
    let (rid, space, writer) = (sctx.reservation_id, sctx.space_id, sctx.writer);
    run_write(st.meta.clone(), move |tx| {
        Ok::<_, ApiError>(finish_upload_reservation(tx, &rid, &space, &writer)?)
    })
    .await?;
    Ok((staged, failure))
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
        ranges.push((*c, chunk.object, r));
    }
    let blobs = st.blobs.clone();
    let stream = futures_util::stream::unfold(0usize, move |i| {
        let blobs = blobs.clone();
        let item = ranges.get(i / 2).cloned();
        async move {
            let (c, object, r) = item?;
            let len = r.end - r.start;
            let out: Result<Bytes, std::io::Error> = if i % 2 == 0 {
                Ok(Bytes::from(chunk_read_prefix(&ChunkId(c), len)))
            } else {
                blobs
                    .get_range(object, r.start, len)
                    .await
                    .map_err(std::io::Error::other)
            };
            Some((out, i + 1))
        }
    });
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, CBOR_SEQ)],
        Body::from_stream(stream),
    )
        .into_response())
}
