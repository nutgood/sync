use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, header};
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

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/filesystem/{id}/uploads/{upload}/{offset}",
            put(part).layer(Extension(BodyLimit::new(PART as usize))),
        )
        .route("/v1/filesystem", get(discover))
        .route("/v1/filesystem/{id}", post(action))
        .route("/v1/filesystem/{id}/read", post(read))
        .route_layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(32)),
            bounded,
        ))
}

async fn bounded(
    State(limit): State<Arc<Semaphore>>,
    req: Request,
    next: Next,
) -> ApiResult<Response> {
    let _permit = limit
        .try_acquire()
        .map_err(|_| ApiError::unavailable().retry_after(1))?;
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
    auth: Authed,
) -> ApiResult<Response> {
    let session = auth.session()?;
    let (mount, role) = state.filesystem.get(&id, session)?;
    let request: Action = auth.json()?;
    super::authorize(role, &request)?;
    let user = principal(session);
    let reply = mount
        .run(&state, session, move |db| db.action(&user, request))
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
    let data = auth.body.clone();
    let user = principal(session);
    let reply = mount
        .run(&state, session, move |db| {
            db.part(&user, key, offset, &data)
        })
        .await?;
    Ok(json(&reply))
}
