//! Namespaces and usage (API Namespaces and usage; server.md S-10.4).

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};

use crate::auth::Authed;
use crate::config::is_valid_namespace;
use crate::domain::state::wire_time;
use crate::domain::usage;
use crate::error::{ApiError, ApiResult};
use crate::nsmanifest::{
    self, GET_REFRESH_BUDGET, REFRESH_AFTER_MS, effective_retention, ns_policy,
};
use crate::state::AppState;
use crate::store::run_read;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/namespaces/{namespace}", get(namespace))
        .route("/v1/me/usage", get(me_usage))
        .route("/v1/spaces/{space_id}/usage", get(space_usage))
}

/// The `NamespaceInfo` of `ns` at the instance level (no plan, S-9.12.4).
pub async fn namespace_info(st: &AppState, ns: &str) -> ApiResult<Value> {
    if !is_valid_namespace(ns) {
        return Err(ApiError::invalid("not a valid namespace name"));
    }
    // Refresh if stale: synchronous, 5 s budget, falling back to the cached state.
    match crate::runtime::time::timeout(
        GET_REFRESH_BUDGET,
        nsmanifest::refresh(st, ns, REFRESH_AFTER_MS),
    )
    .await
    {
        Ok(Err(e)) => tracing::warn!(namespace = %ns, "manifest refresh failed: {e}"),
        Err(_) => tracing::info!(namespace = %ns, "manifest refresh exceeded its budget"),
        Ok(Ok(_)) => {}
    }
    let now = st.now_ms();
    let keys = st.metering.clone();
    let ns2 = ns.to_string();
    let p = run_read(st.meta.clone(), move |tx| {
        Ok::<_, ApiError>(ns_policy(&keys, tx, &ns2, now)?)
    })
    .await?;
    let retention = effective_retention(&st.cfg, None, &p);
    Ok(json!({
        "manifest": p.manifest.as_ref().map(|m| m.json.clone()),
        "verified": p.verified,
        "trusted": p.trusted,
        "metering": p.metering,
        "retention": retention,
        "fetched_at": p.fetched_ms.map(wire_time),
    }))
}

/// `GET /v1/namespaces/{namespace}` (Public).
async fn namespace(
    State(st): State<AppState>,
    _ip: crate::auth::PublicIp,
    Path(ns): Path<String>,
) -> ApiResult<Response> {
    Ok(super::json(&namespace_info(&st, &ns).await?))
}

/// `GET /v1/me/usage` (Session).
async fn me_usage(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let ctx = a.session()?;
    Ok(super::json(&usage::me_usage(&st, ctx).await?))
}

/// `GET /v1/spaces/{space_id}/usage` (Session, admin).
async fn space_usage(
    State(st): State<AppState>,
    Path(space): Path<String>,
    a: Authed,
) -> ApiResult<Response> {
    a.session()?;
    let space = super::parse_hex::<16>(&space, "space_id")?;
    Ok(super::json(
        &usage::space_usage(&st, &a.principal, space).await?,
    ))
}
