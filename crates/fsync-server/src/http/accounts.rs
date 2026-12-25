//! Accounts and recovery (API Accounts; server.md S-10.3.1-S-10.3.4, S-10.3.9-S-10.3.12).

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post, put};
use fsync_proto::api::{
    AccountCreateRequest, AccountCreateResponse, IdTokenRequest, MasterBlobPut,
};
use fsync_proto::ids::AccountId;

use crate::auth::{Authed, verify_id_token};
use crate::domain::accounts;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/accounts", post(create))
        .route("/v1/me", get(me))
        .route("/v1/me/plaintext", post(plaintext))
        .route("/v1/me/sign-in/{namespace}", get(sign_in_options))
        .route(
            "/v1/accounts/{account_id}/chain",
            get(chain_get).post(chain_append),
        )
        .route("/v1/recovery/master-blob", post(recovery_blob))
        .route("/v1/me/master-blob", put(put_blob))
        .route("/v1/me/reset", post(reset_start).delete(reset_cancel))
}

/// `POST /v1/accounts`: person form with an ID token, machine form with a session of
/// the owner (SI-9).
async fn create(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let account = match a.json::<AccountCreateRequest>()? {
        AccountCreateRequest::Person {
            id_token,
            entry,
            master_blob,
        } => {
            let id = verify_id_token(&st, &id_token).await?;
            accounts::create_person(&st, id, entry.0, master_blob.0).await?
        }
        AccountCreateRequest::Machine { entry, .. } => {
            let ctx = a.session()?;
            accounts::create_machine(&st, ctx, entry.0).await?
        }
    };
    Ok(super::json(&AccountCreateResponse {
        account_id: AccountId(account),
    }))
}

/// `GET /v1/me` (Session).
async fn me(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let ctx = a.session()?;
    Ok(super::json(&accounts::me(&st, ctx).await?))
}

/// Report the existing home profile to the verified identity before
/// registering any device. The caller cannot select an account.
async fn sign_in_options(
    State(st): State<AppState>,
    Path(ns): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.no_body()?;
    Ok(super::json(
        &crate::domain::home::sign_in_options(&st, a.id_token()?, ns).await?,
    ))
}

/// No user-controlled account, device or key IDs in this operation.
async fn plaintext(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    a.no_body()?;
    let access = crate::domain::plaintext::enroll(&st, a.session()?).await?;
    Ok(super::json(&access))
}

/// `GET /v1/accounts/{id}/chain` (Session; ID token header for the own account; Link).
async fn chain_get(
    State(st): State<AppState>,
    Path(account): Path<String>,
    OriginalUri(uri): OriginalUri,
    a: Authed,
) -> ApiResult<Response> {
    let account = super::parse_hex::<32>(&account, "account_id")?;
    let q = super::query_map(&uri)?;
    let after = super::query_u32(&q, "after")?;
    Ok(super::cbor_seq(
        accounts::chain_get(&st, &a.principal, account, after).await?,
    ))
}

/// `POST /v1/accounts/{id}/chain` (Session, or ID token header for the S-9.10.1 cases).
async fn chain_append(
    State(st): State<AppState>,
    Path(account): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    let account = super::parse_hex::<32>(&account, "account_id")?;
    let body = a.cbor()?.to_vec();
    Ok(super::json(
        &accounts::chain_append(&st, &a.principal, account, body).await?,
    ))
}

/// `POST /v1/recovery/master-blob` (ID token in the body).
async fn recovery_blob(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let req: IdTokenRequest = a.json()?;
    let id = verify_id_token(&st, &req.id_token).await?;
    Ok(super::json(&accounts::recovery_blob(&st, &id).await?))
}

/// `PUT /v1/me/master-blob` (Session, primary-key holder).
async fn put_blob(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let ctx = a.session()?;
    let req: MasterBlobPut = a.json()?;
    accounts::put_blob(&st, ctx, req.blob.0).await?;
    Ok(super::empty(StatusCode::NO_CONTENT))
}

/// `POST /v1/me/reset` (ID token in the body).
async fn reset_start(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let req: IdTokenRequest = a.json()?;
    let id = verify_id_token(&st, &req.id_token).await?;
    Ok(super::json(&accounts::reset_start(&st, &id).await?))
}

/// `DELETE /v1/me/reset` (Session, primary-key holder).
async fn reset_cancel(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let ctx = a.session().map_err(|_| ApiError::unauthorized())?;
    a.no_body()?;
    accounts::reset_cancel(&st, ctx).await?;
    Ok(super::empty(StatusCode::NO_CONTENT))
}
