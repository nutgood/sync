//! Sessions (API Sessions; server.md S-10.2): create, prove, delete.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, post};
use fsync_proto::api::{SessionCreateRequest, SessionProveRequest};

use crate::auth::{Authed, session};
use crate::error::ApiResult;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/sessions", post(create))
        .route("/v1/sessions/{session_id}/prove", post(prove))
        .route("/v1/sessions/current", delete(delete_current))
}

/// `POST /v1/sessions` (Public; ID token in the body for persons).
async fn create(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let req: SessionCreateRequest = a.json()?;
    Ok(super::json(&session::create(&st, req).await?))
}

/// `POST /v1/sessions/{id}/prove` (Public, within 60 s).
async fn prove(
    State(st): State<AppState>,
    Path(session_id): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let req: SessionProveRequest = a.json()?;
    Ok(super::json(&session::prove(&st, session_id, req).await?))
}

/// `DELETE /v1/sessions/current` (Session).
async fn delete_current(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let ctx = a.session()?;
    a.no_body()?;
    session::delete_current(&st, ctx).await?;
    Ok(super::empty(StatusCode::NO_CONTENT))
}
