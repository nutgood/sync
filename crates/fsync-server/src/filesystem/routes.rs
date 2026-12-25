use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use fsync_proto::filesystem::{Action, Read};
use tokio::sync::Semaphore;

use super::uploads::Principal;
use crate::auth::{Authed, SessionCtx};
use crate::error::{ApiError, ApiResult};
use crate::http::json;
use crate::state::AppState;

struct Limits {
    all: Semaphore,
    by_mount: BTreeMap<String, Semaphore>,
}
pub(crate) fn routes(state: &AppState) -> Router<AppState> {
    let limits = Arc::new(Limits {
        all: Semaphore::new(32),
        by_mount: state
            .filesystem
            .spaces
            .keys()
            .map(|id| (id.clone(), Semaphore::new(8)))
            .collect(),
    });
    Router::new()
        .merge(super::receive::routes())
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
    let _permits = if req.method() != axum::http::Method::PUT
        && let Some(id) = req.uri().path().split('/').nth(3)
    {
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

pub(super) fn principal(session: &SessionCtx) -> Principal {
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
    let capture = range.capture;
    let data = tokio::task::spawn_blocking(move || range.read())
        .await
        .map_err(ApiError::internal)??;
    if let Some(target) = capture
        && let Ok(permit) = mount.copies.clone().try_acquire_owned()
    {
        // Finish the reservation even if the reader disconnects. History
        // is best effort and must never make the file itself unreadable.
        let catalog = mount.catalog.clone();
        let result = tokio::spawn(async move {
            let _permit = permit;
            super::capture_version(catalog, target.node, Some(target.revision)).await
        })
        .await
        .unwrap_or(Err(super::error::Fault::Offline));
        super::capture::report(&id, target.node, result);
    }
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment"),
        ],
        data,
    )
        .into_response())
}
