//! Session-only reference protocol. No invocation accepts a link bearer.
//! Every response is private and must be reauthorized, including retries.
use crate::{
    auth::{Authed, BodyLimit},
    domain::references,
    error::{ApiError, ApiResult},
    state::AppState,
    store::{run_read, run_write},
};
use axum::{
    Extension, Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use fsync_proto::{Decode, Encode, references::*};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/references/commit", post(commit))
        .route("/v1/references/history", post(history))
        .route_layer(Extension(BodyLimit::new(MAX_SIGNED_BYTES)))
}

fn body<B: Decode>(st: &AppState, a: &Authed) -> ApiResult<B> {
    a.session()?;
    if !st.cfg.shared_refs {
        return Err(ApiError::not_found());
    }
    fsync_proto::from_slice(a.cbor()?).map_err(|_| ApiError::invalid("invalid reference request"))
}

fn reply(value: impl Encode) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/cbor"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        value.to_cbor(),
    )
        .into_response()
}

async fn commit(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let op: Signed = body(&st, &a)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        references::commit(&st, tx, &a.principal, &op)
    })
    .await?;
    Ok(reply(receipt))
}

async fn history(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: History = body(&st, &a)?;
    let page = run_read(st.meta.clone(), move |tx| {
        references::history(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(page))
}
