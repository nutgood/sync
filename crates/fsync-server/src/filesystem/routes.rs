use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Router};
use fsync_proto::ErrorCode;
use fsync_proto::filesystem::{Access, Action, PART, Read};
use tokio::sync::Semaphore;

use super::uploads::Principal;
use crate::auth::{Authed, BodyLimit, SessionCtx};
use crate::error::{ApiError, ApiResult};
use crate::http::json;
use crate::state::AppState;
use fsync_proto::filesystem::UploadAttempt;

struct Limits {
    all: Semaphore,
    waiting: Semaphore,
    by_mount: BTreeMap<String, Semaphore>,
}
pub(crate) fn routes(state: &AppState) -> Router<AppState> {
    let limits = Arc::new(Limits {
        all: Semaphore::new(32),
        waiting: Semaphore::new(16),
        by_mount: state
            .filesystem
            .spaces
            .keys()
            .map(|id| (id.clone(), Semaphore::new(8)))
            .collect(),
    });
    Router::new()
        .route(
            "/v1/filesystem/{id}/uploads/{upload}/{offset}",
            put(part).layer(Extension(BodyLimit::new(PART as usize))),
        )
        .route(
            "/v1/filesystem/{id}/uploads/{upload}/{start}/{attempt}/{offset}",
            put(pipelined).layer((
                Extension(BodyLimit::new(PART as usize)),
                Extension(limits.clone()),
            )),
        )
        .route("/v1/filesystem", get(discover))
        .route("/v1/filesystem/{id}", post(action))
        .route("/v1/filesystem/{id}/read", post(read))
        .route_layer(middleware::from_fn_with_state(limits, bounded))
}

async fn bounded(
    State(limit): State<Arc<Limits>>,
    req: Request,
    next: Next,
) -> ApiResult<Response> {
    let busy = |_| ApiError::unavailable().retry_after(1);
    let _permits = if let Some(id) = req.uri().path().split('/').nth(3) {
        let mount = limit.by_mount.get(id).ok_or_else(ApiError::not_found)?;
        Some((
            mount.try_acquire().map_err(busy)?,
            limit.all.try_acquire().map_err(busy)?,
        ))
    } else {
        None
    };
    let mut res = next.run(req).await;
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(res)
}

fn principal(session: &SessionCtx) -> Principal {
    let mut user = [0; 48];
    user[..32].copy_from_slice(&session.account_id);
    user[32..].copy_from_slice(&session.device_id);
    user
}
async fn discover(State(state): State<AppState>, auth: Authed) -> ApiResult<Response> {
    let session = auth.session()?;
    auth.no_body()?;
    Ok(json(&state.filesystem.list(&session.account_id)))
}
async fn action(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    auth: Authed,
) -> ApiResult<Response> {
    let session = auth.session()?;
    let (mount, role) = state.filesystem.get(&id, session)?;
    let request: Action = auth.json()?;
    super::authorize(role, &request)?;
    let user = principal(session);
    if let Action::UploadChecksums {
        upload,
        offset,
        through,
    } = request
    {
        let gate = mount.finishes.acquire(&upload).await;
        crate::auth::session::lookup_session(&state, session.token_hash).await?;
        let prefix = mount
            .run(&state, session, move |db| {
                db.prefix(&user, &upload, offset, through)
            })
            .await?;
        let reply = tokio::task::spawn_blocking(move || {
            let _gate = gate;
            prefix.checksums()
        })
        .await
        .map_err(ApiError::internal)??;
        return Ok(json(&reply));
    }
    let ticket = if let Some(value) = headers
        .get(crate::idempotency::HEADER)
        .filter(|_| request.mutates())
    {
        if !crate::idempotency::valid_key(value.as_bytes()) {
            return Err(ApiError::invalid(
                "Idempotency-Key must be 1 to 255 visible ASCII characters",
            ));
        }
        let key = String::from_utf8_lossy(value.as_bytes()).into_owned();
        let digest =
            crate::idempotency::req_hash("POST", &format!("/v1/filesystem/{id}"), &auth.body);
        Some(super::receipts::Ticket::new(&user, key, digest))
    } else {
        None
    };
    let reply = mount
        .dispatch(&state, session, user, request, ticket)
        .await?;
    Ok(json(&reply))
}
async fn read(
    State(state): State<AppState>,
    Path(id): Path<String>,
    auth: Authed,
) -> ApiResult<Response> {
    let session = auth.session()?;
    let (mount, _) = state.filesystem.get(&id, session)?;
    let request: Read = auth.json()?;
    let range = mount
        .run(&state, session, move |db| db.open_range(request))
        .await?;
    let data = tokio::task::spawn_blocking(move || range.read())
        .await
        .map_err(ApiError::internal)??;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment"),
        ],
        data,
    )
        .into_response())
}
async fn part(
    State(state): State<AppState>,
    Path((id, key, offset)): Path<(String, String, u64)>,
    auth: Authed,
) -> ApiResult<Response> {
    write_part(state, id, key, offset, auth, None).await
}

async fn pipelined(
    State(state): State<AppState>,
    Path((id, key, start, attempt, offset)): Path<(String, String, u64, String, u64)>,
    Extension(limits): Extension<Arc<Limits>>,
    auth: Authed,
) -> ApiResult<Response> {
    write_part(
        state,
        id,
        key,
        offset,
        auth,
        Some((UploadAttempt { start, id: attempt }, limits)),
    )
    .await
}

async fn write_part(
    state: AppState,
    id: String,
    key: String,
    offset: u64,
    auth: Authed,
    pipeline: Option<(UploadAttempt, Arc<Limits>)>,
) -> ApiResult<Response> {
    let session = auth.session()?;
    let (mount, role) = state.filesystem.get(&id, session)?;
    if role == Access::Reader {
        return Err(ApiError::new(ErrorCode::NotWriter));
    }
    if !auth
        .content_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("application/octet-stream"))
    {
        return Err(ApiError::invalid("Expected application/octet-stream."));
    }
    let user = principal(session);
    let progress = mount.progress.get(&key).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut permits = None;
    loop {
        // Register before checking the offset. Notify from the blocking
        // job itself, even when the connection closes during fsync.
        let advanced = progress.notified();
        tokio::pin!(advanced);
        advanced.as_mut().enable();
        let wake = progress.clone();
        let data = auth.body.clone();
        let handle = key.clone();
        let stream = pipeline.as_ref().map(|(s, _)| s.clone());
        let reply = mount
            .run(&state, session, move |db| {
                let reply = db.part_if_ready(&user, handle, offset, &data, stream.as_ref())?;
                if reply.is_some() {
                    wake.notify_waiters();
                }
                Ok(reply)
            })
            .await?;
        if let Some(reply) = reply {
            return Ok(json(&reply));
        }
        // Always leave capacity for the missing prefix, metadata and
        // unrelated clients. No catalog lock or blocking thread while idle.
        let busy = |_| ApiError::unavailable().retry_after(1);
        if permits.is_none() {
            let (_, limits) = pipeline.as_ref().ok_or(super::error::Fault::Conflict)?;
            permits = Some((
                mount.waiting.try_acquire().map_err(busy)?,
                limits.waiting.try_acquire().map_err(busy)?,
            ));
        }
        if tokio::time::Instant::now() >= deadline
            || tokio::time::timeout_at(deadline, advanced).await.is_err()
        {
            return Err(ApiError::unavailable().retry_after(1));
        }
        crate::auth::session::lookup_session(&state, session.token_hash).await?;
    }
}
