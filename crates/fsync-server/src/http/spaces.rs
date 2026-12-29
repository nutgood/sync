//! Spaces (API "Spaces, keyrings and logs"; server.md S-10.5.1-S-10.5.3, S-10.5.10):
//! `POST /v1/spaces`, `GET /v1/spaces`, `GET /v1/spaces/{space_id}`,
//! `DELETE /v1/spaces/{space_id}`.

use axum::extract::{OriginalUri, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};
use fsync_proto::api::SpaceCreateResponse;
use fsync_proto::ids::SpaceId;

use crate::auth::{Authed, BodyLimit};
use crate::domain::commit::Caller;
use crate::domain::{keyring, spaces};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

/// `POST /v1/spaces` body limit (S-7.2).
pub const SPACE_CREATE_MAX: usize = 8_388_608;

pub fn routes() -> Router<AppState> {
    let routes = Router::new()
        .route("/v1/spaces", post(create).get(list))
        .route("/v1/me/homes", post(create_home))
        .route("/v1/me/homes/{namespace}", get(home).put(adopt));
    #[cfg(not(target_arch = "wasm32"))]
    let routes = routes
        .route(
            "/v1/spaces/{space_id}/storage",
            get(storage).post(prepare).put(activate),
        )
        .route(
            "/v1/spaces/{space_id}/storage/import",
            get(review).post(prepare_import),
        )
        .route(
            "/v1/spaces/{space_id}/storage/import/review",
            get(review_progress).post(review_command),
        )
        .route(
            "/v1/spaces/{space_id}/storage/server-recipient",
            get(server_recipient).post(prepare_server_recipient),
        )
        .route(
            "/v1/spaces/{space_id}/storage/server-grant",
            get(server_grant),
        );
    let routes = routes.route_layer(Extension(BodyLimit::new(SPACE_CREATE_MAX)));
    #[cfg(not(target_arch = "wasm32"))]
    let routes = routes.route(
        "/v1/spaces/{space_id}/storage/inventory",
        axum::routing::put(inventory).layer(Extension(BodyLimit::new(96 * 1024))),
    );
    routes.route("/v1/spaces/{space_id}", get(get_one).delete(delete))
}

/// The caller of a Session call.
pub fn caller(a: &Authed) -> ApiResult<Caller> {
    let s = a.session()?;
    Ok(Caller::session(a.principal.ip(), s.clone()))
}

/// `POST /v1/spaces` (Session): `[genesis, epoch0]`.
async fn create(
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    let c = caller(&a)?;
    let q = super::query_map(&uri)?;
    if let Some(r) = q.get("region")
        && r != "default"
    {
        return Err(ApiError::invalid("unknown region"));
    }
    let body = a.cbor()?;
    let space = keyring::create_space(&st, c, body).await?;
    Ok(super::json(&SpaceCreateResponse {
        space_id: SpaceId(space),
    }))
}

async fn home(
    State(st): State<AppState>,
    Path(ns): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.no_body()?;
    Ok(super::json(
        &crate::domain::home::settings(&st, a.session()?, ns).await?,
    ))
}

async fn create_home(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let space_id = SpaceId(keyring::create_home(&st, caller(&a)?, a.cbor()?).await?);
    Ok(super::json(&SpaceCreateResponse { space_id }))
}

async fn adopt(
    State(st): State<AppState>,
    Path(ns): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    Ok(super::json(
        &crate::domain::home::adopt(&st, caller(&a)?, ns, a.json()?).await?,
    ))
}

/// `GET /v1/spaces` (Session).
async fn list(
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    let s = a.session()?;
    let q = super::query_map(&uri)?;
    let page = super::Pagination::from_query(&q)?;
    let ns = q.get("namespace").cloned();
    let partial = match q.get("partial").map(String::as_str) {
        Some("true") => true,
        None | Some("false") => false,
        _ => return Err(ApiError::invalid("partial must be true or false")),
    };
    let recoverable = match q.get("recoverable").map(String::as_str) {
        Some("true") => true,
        None | Some("false") => false,
        _ => return Err(ApiError::invalid("recoverable must be true or false")),
    };
    Ok(super::json(
        &spaces::list_space_page(&st, s, ns, page, partial, recoverable).await?,
    ))
}

/// `GET /v1/spaces/{space_id}` (Session or Link).
async fn get_one(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let p = a.session_or_link()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(&spaces::get_space(&st, p, space).await?))
}

/// `DELETE /v1/spaces/{space_id}` (Session, owner): 202.
async fn delete(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    spaces::delete_space(&st, &a.principal, space).await?;
    Ok(super::empty(StatusCode::ACCEPTED))
}

#[cfg(not(target_arch = "wasm32"))]
async fn storage(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::status(&st, a.principal, id).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn review(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::review::review(&st, a.principal, id).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn review_progress(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::review::progress(&st, a.principal, id).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn review_command(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    let command = a.json::<fsync_proto::native::ReviewCommand>()?;
    Ok(super::json(
        &crate::pools::native::review::command(&st, a.principal, id, command).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn prepare_import(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::prepare(&st, a.principal, id, true).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn prepare(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::prepare(&st, a.principal, id, false).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn activate(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    let body = a.json::<fsync_proto::native::Activate>()?;
    Ok(super::json(
        &crate::pools::native::activate(&st, a.principal, id, body).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn inventory(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    let body = a.json::<fsync_proto::native::Inventory>()?;
    Ok(super::json(
        &crate::pools::native::protected::accept(&st, a.principal, id, body).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn server_recipient(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::sharing::recipient(&st, a.principal, id).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn prepare_server_recipient(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::sharing::prepare(&st, a.principal, id).await?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
async fn server_grant(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    a.no_body()?;
    let id = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &crate::pools::native::sharing::grant(&st, a.principal, id).await?,
    ))
}
