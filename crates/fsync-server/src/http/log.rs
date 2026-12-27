//! Logs (API "Spaces, keyrings and logs"; server.md S-10.5.6-S-10.5.9):
//! `GET`/`POST /v1/spaces/{space_id}/log`, `POST .../lease`, `GET .../checkpoints`.

use std::time::Duration;

use axum::extract::{OriginalUri, Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};

use crate::auth::{Authed, BodyLimit};
use crate::domain::commit;
use crate::domain::spaces::{self, LOG_DEFAULT_LIMIT, LOG_MAX_LIMIT, LogQuery, MAX_WAIT_SECS};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/spaces/{space_id}/log", get(read).post(append))
        .route("/v1/spaces/{space_id}/trash/log", post(discard))
        .route(
            "/v1/spaces/{space_id}/derived/{tag}/{version}/{slot}/log",
            post(attach),
        )
        .route_layer(Extension(BodyLimit::batch()))
        .route("/v1/spaces/{space_id}/commit", post(compact))
        .route("/v1/spaces/{space_id}/lease", post(lease))
        .route("/v1/spaces/{space_id}/checkpoints", get(checkpoints))
}

/// `GET /v1/spaces/{space_id}/log?after&limit&wait` (Session or Link).
async fn read(
    State(st): State<AppState>,
    Path(space): Path<String>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    let p = a.session_or_link()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    let q = super::query_map(&uri)?;
    let after = super::query_u64(&q, "after")?.unwrap_or(0);
    let limit = match super::query_u64(&q, "limit")? {
        None => LOG_DEFAULT_LIMIT,
        Some(l) if (1..=LOG_MAX_LIMIT as u64).contains(&l) => l as usize,
        Some(_) => return Err(ApiError::invalid("limit must be 1..=10000")),
    };
    let wait = match super::query_u64(&q, "wait")? {
        None => 0,
        Some(w) if w <= MAX_WAIT_SECS => w,
        Some(_) => return Err(ApiError::invalid("wait must be 0..=30")),
    };
    let body = spaces::log_get(
        &st,
        p,
        space,
        LogQuery {
            after,
            limit,
            wait: Duration::from_secs(wait),
        },
    )
    .await?;
    Ok(super::cbor_seq(body))
}

/// `POST /v1/spaces/{space_id}/log` (Session, writer): one `Batch`.
async fn append(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let c = super::spaces::caller(&a)?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    let body = a.cbor()?.clone();
    Ok(super::json(&commit::append(&st, c, space, body).await?))
}

/// A conditional signed append with optional complete small files.
async fn compact(
    State(st): State<AppState>,
    Path(space): Path<String>,
    req: axum::extract::Request,
) -> ApiResult<Response> {
    let (proof, (space, input)) = crate::auth::commit::CommitAuth::read(&st, req, |body| {
        let space = super::parse_hex::<16>(&space, "space_id")?;
        let input =
            fsync_proto::from_slice(body).map_err(|e| ApiError::invalid(format!("commit: {e}")))?;
        Ok((space, commit::compact::Input::new(space, input)?))
    })
    .await?;
    let result = commit::compact::submit(st, proof, space, input).await?;
    let mut response = super::json(&result);
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

/// An owner-confirmed, conditional deletion. Use a distinct endpoint so an
/// older server cannot silently treat this as an unconditional append.
async fn discard(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let c = super::spaces::caller(&a)?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    let body = a.cbor()?.clone();
    Ok(super::json(&commit::discard(&st, c, space, body).await?))
}

/// Bind a signed out-of-line application event to a live file version.
async fn attach(
    State(st): State<AppState>,
    Path((space, tag, version, slot)): Path<(String, String, String, String)>,
    a: Authed,
) -> ApiResult<Response> {
    let caller = super::spaces::caller(&a)?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    let target = commit::Attachment {
        tag: super::parse_hex::<32>(&tag, "node_tag")?,
        source: super::parse_hex::<32>(&version, "version_id")?,
        slot: match slot.as_str() {
            "0" => 0,
            "1" => 1,
            _ => return Err(ApiError::invalid("expected attachment slot 0 or 1")),
        },
    };
    Ok(super::json(
        &commit::attach(&st, caller, space, a.cbor()?.clone(), target).await?,
    ))
}

/// `POST /v1/spaces/{space_id}/lease` (Session, admin): no body.
async fn lease(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(&spaces::lease(&st, &a.principal, space).await?))
}

/// `GET /v1/spaces/{space_id}/checkpoints` (Session or Link).
async fn checkpoints(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let p = a.session_or_link()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(&spaces::checkpoints(&st, p, space).await?))
}
