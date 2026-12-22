//! Keyrings (API "Spaces, keyrings and logs"; server.md S-10.5.4, S-10.5.5):
//! `GET /v1/spaces/{space_id}/keyring`, `POST /v1/keyring`.

use axum::extract::{OriginalUri, Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};

use crate::auth::{Authed, BodyLimit};
use crate::domain::keyring::{MAX_KEYRING_APPEND_BYTES, append_keyring};
use crate::domain::spaces;
use crate::error::ApiResult;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/keyring", post(append))
        .route_layer(Extension(BodyLimit::new(MAX_KEYRING_APPEND_BYTES)))
        .route("/v1/spaces/{space_id}/keyring", get(read))
}

/// `GET /v1/spaces/{space_id}/keyring?after=n` (Session or Link): CBOR sequence.
async fn read(
    State(st): State<AppState>,
    Path(space): Path<String>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    let p = a.session_or_link()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    let q = super::query_map(&uri)?;
    let after = super::query_u32(&q, "after")?;
    Ok(super::cbor_seq(
        spaces::keyring_get(&st, p, space, after).await?,
    ))
}

/// `POST /v1/keyring` (Session): one `KeyringAppend`.
async fn append(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let c = super::spaces::caller(&a)?;
    let body = a.cbor()?;
    Ok(super::json(&append_keyring(&st, c, body).await?))
}
