//! Invitations (API Invitations; server.md S-10.7):
//! `POST /v1/spaces/{space_id}/invites/{invite_id}/send`, `GET /v1/invites/{invite_id}`,
//! `POST /v1/invites/{invite_id}/accept`, `GET /v1/spaces/{space_id}/invites`,
//! `GET /v1/me/invites`, and the HTML page `GET /invite/{invite_id}`.
//!
//! Public handlers that do not take [`crate::auth::Authed`] take
//! [`crate::auth::PublicIp`] so they are charged to the per-IP bucket (S-7.12).

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use fsync_proto::api::InviteSendRequest;

use crate::auth::{Authed, PublicIp};
use crate::domain::invites;
use crate::error::ApiResult;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/spaces/{space_id}/invites/{invite_id}/send", post(send))
        .route("/v1/invites/{invite_id}", get(get_public))
        .route("/v1/invites/{invite_id}/accept", post(accept))
        .route("/v1/spaces/{space_id}/invites", get(list_space))
        .route("/v1/me/invites", get(list_mine))
        .route("/invite/{invite_id}", get(page))
}

/// `POST .../invites/{invite_id}/send` (Session, admin): `{locale?}` or no body; 202.
async fn send(
    State(st): State<AppState>,
    Path((space, invite)): Path<(String, String)>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    if !a.body.is_empty() {
        let _req: InviteSendRequest = a.json()?;
    }
    let space = super::parse_hex::<16>(&space, "space_id")?;
    let invite = super::parse_hex::<16>(&invite, "invite_id")?;
    invites::send(&st, &a.principal, space, invite).await?;
    Ok(super::empty(StatusCode::ACCEPTED))
}

/// `GET /v1/invites/{invite_id}` (Public).
async fn get_public(
    State(st): State<AppState>,
    _ip: PublicIp,
    Path(invite): Path<String>,
) -> ApiResult<Response> {
    let invite = super::parse_hex::<16>(&invite, "invite_id")?;
    Ok(super::json(&invites::get(&st, invite).await?))
}

/// `POST /v1/invites/{invite_id}/accept` (Session): one `Acceptance`; 202.
async fn accept(
    State(st): State<AppState>,
    Path(invite): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let s = a.session()?;
    let invite = super::parse_hex::<16>(&invite, "invite_id")?;
    let body = a.cbor()?.to_vec();
    invites::accept(&st, s, invite, body).await?;
    Ok(super::empty(StatusCode::ACCEPTED))
}

/// `GET /v1/spaces/{space_id}/invites` (Session, admin).
async fn list_space(
    State(st): State<AppState>,
    Path(space): Path<String>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    let q = super::query_map(&uri)?;
    let page = super::Pagination::from_query(&q)?;
    Ok(super::json(
        &invites::list_space(&st, &a.principal, space, page).await?,
    ))
}

/// `GET /v1/me/invites` (Session).
async fn list_mine(
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    let s = a.session()?;
    let q = super::query_map(&uri)?;
    let page = super::Pagination::from_query(&q)?;
    Ok(super::json(&invites::list_mine(&st, s, page).await?))
}

/// `GET /invite/{invite_id}` (Public): a minimal HTML page (not part of the protocol).
async fn page(State(st): State<AppState>, _ip: PublicIp, Path(invite): Path<String>) -> Response {
    let found = match super::parse_hex::<16>(&invite, "invite_id") {
        Ok(id) => invites::get(&st, id).await,
        Err(e) => Err(e),
    };
    let (status, page) = match found {
        Ok(v) => (StatusCode::OK, invites::page_html(Some(&v))),
        Err(e) if e.status().is_server_error() => {
            (StatusCode::SERVICE_UNAVAILABLE, invites::unavailable_html())
        }
        Err(_) => (StatusCode::NOT_FOUND, invites::page_html(None)),
    };
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        page,
    )
        .into_response()
}
