//! Enrollments (API Accounts; server.md S-10.3.5-S-10.3.8).

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use fsync_proto::api::EnrollmentCreateRequest;

use crate::auth::{Authed, verify_id_token};
use crate::domain::accounts;
use crate::error::ApiResult;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/enrollments", post(create).get(list))
        .route("/v1/enrollments/{enrollment_id}", get(poll).delete(decline))
}

/// `POST /v1/enrollments` (ID token in the body).
async fn create(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let req: EnrollmentCreateRequest = a.json()?;
    let id = verify_id_token(&st, &req.id_token).await?;
    Ok(super::json(
        &accounts::enrollment_create(&st, id, req).await?,
    ))
}

/// `GET /v1/enrollments` (Session).
async fn list(
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    let ctx = a.session()?;
    let page = super::Pagination::from_query(&super::query_map(&uri)?)?;
    Ok(super::json(
        &accounts::enrollment_list(&st, ctx, page).await?,
    ))
}

/// `GET /v1/enrollments/{id}` (ID token in `FSync-Id-Token`).
async fn poll(
    State(st): State<AppState>,
    Path(eid): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let id = a.id_token()?;
    Ok(super::json(&accounts::enrollment_get(&st, id, eid).await?))
}

/// `DELETE /v1/enrollments/{id}` (Session, primary-key holder).
async fn decline(
    State(st): State<AppState>,
    Path(eid): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let ctx = a.session()?;
    a.no_body()?;
    accounts::enrollment_decline(&st, ctx, eid).await?;
    Ok(super::empty(StatusCode::NO_CONTENT))
}
