//! `Idempotency-Key` (API Conventions; server.md S-7.10).
//!
//! Applies to any `POST` or `DELETE` under `/v1/` that carries the header, except the
//! calls idempotent by content (`.../log`, `.../chunks`, `.../edges`, `.../chunks/have`,
//! `.../chunks/read`, `.../chunks/read-batch`) and `/v1/sessions*`, where the header is ignored.
//!
//! The scope is the authenticated principal (`a:<account>`, `i:<issuer>|<subject>`,
//! `l:<token hash>`, `p:<ip>`). The middleware authenticates the request itself before
//! consulting the store: a stored response is never replayed to a caller that could not
//! have made the request. A session or link credential is checked and charged (S-7.12)
//! before the body is buffered, so a replay costs as much of the budget as any call. A
//! request without a usable ID token passes through to the handler, which rejects it. A
//! local mutex coalesces duplicate requests before they compete for a shared claim.
//! Responses with status 429 or ≥ 500 are not stored.
//!
//! A claimed request runs to its end even if the client disconnects. Otherwise its claim
//! would keep refusing the client's own retry until it expires.

mod receipt;
pub(crate) use receipt::receipt;
use receipt::{REQUEST, Start};

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body_util::BodyExt;

use crate::auth::request_mac::{AuthScheme, H_ID_TOKEN, auth_scheme};
use crate::auth::{
    Charged, PendingSession, Principal, authenticate_link, authenticate_session_headers, client_ip,
    read_body, request_target, route_body_limit, verify_id_token,
};
use crate::clock::{DAY, Ms};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store::run_write;
use crate::store::tables::{self, IdemRow};

pub const HEADER: &str = "idempotency-key";
/// Largest response stored for replay.
pub const MAX_STORED_RESPONSE: usize = 16 << 20;

type LockMap = HashMap<(String, String), Weak<tokio::sync::Mutex<()>>>;

/// Per-(scope, key) async mutexes.
#[derive(Default)]
pub struct IdemLocks(Mutex<LockMap>);

impl IdemLocks {
    pub fn new() -> Self {
        Self::default()
    }

    async fn lock(&self, scope: &str, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let m = {
            let mut g = match self.0.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.retain(|_, w| w.strong_count() > 0);
            let k = (scope.to_string(), key.to_string());
            match g.get(&k).and_then(Weak::upgrade) {
                Some(m) => m,
                None => {
                    let m = Arc::new(tokio::sync::Mutex::new(()));
                    g.insert(k, Arc::downgrade(&m));
                    m
                }
            }
        };
        m.lock_owned().await
    }
}

/// Whether the S-7.10 rule applies to `method path`.
pub fn applies(method: &Method, path: &str) -> bool {
    if method != Method::POST && method != Method::DELETE {
        return false;
    }
    // Filesystem writes have device-scoped receipts in each local index. Their
    // private responses must never be cached in the encrypted-space store.
    if !path.starts_with("/v1/")
        || path.starts_with("/v1/sessions")
        || path.starts_with("/v1/filesystem/")
        // Signed operations have their own receipts. Never replay a filtered
        // result or payload without checking the current graph and membership.
        || path.starts_with("/v1/references/")
    {
        return false;
    }
    !(path.ends_with("/log")
        || path.ends_with("/chunks")
        || path.ends_with("/edges")
        || path.ends_with("/chunks/have")
        || path.ends_with("/chunks/read")
        || path.ends_with("/chunks/read-batch"))
}

/// 1..=255 visible ASCII characters.
pub fn valid_key(k: &[u8]) -> bool {
    (1..=255).contains(&k.len()) && k.iter().all(|b| (0x21..=0x7e).contains(b))
}

/// `req_hash = BLAKE3(method || 0x00 || path_and_query || 0x00 || body)` (S-7.10).
pub fn req_hash(method: &str, path_and_query: &str, body: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(method.as_bytes());
    h.update(&[0]);
    h.update(path_and_query.as_bytes());
    h.update(&[0]);
    h.update(body);
    *h.finalize().as_bytes()
}

/// Who claims to be calling, as far as the headers tell.
enum Claimed {
    /// Valid headers. The MAC still has to match the body.
    Session(Box<PendingSession>),
    Link(Principal),
    /// An ID token, in a header or the body, or nobody in particular.
    Other,
}

/// The scope of a buffered request without a credential, or `None` if its ID token is not
/// valid (then the handler produces the error and nothing is stored).
async fn identity_scope(
    state: &AppState,
    parts: &axum::http::request::Parts,
    body: &Bytes,
) -> ApiResult<Option<String>> {
    let token = match parts.headers.get(H_ID_TOKEN) {
        Some(v) => match v.to_str() {
            Ok(t) => Some(t.to_string()),
            Err(_) => return Ok(None),
        },
        None if is_json(&parts.headers) => serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|v| {
                v.get("id_token")
                    .and_then(|t| t.as_str())
                    .map(str::to_string)
            }),
        None => None,
    };
    let Some(token) = token else {
        let ip = client_ip(state, &parts.headers, &parts.extensions);
        return Ok(Some(format!("p:{ip}")));
    };
    match verify_id_token(state, &token).await {
        Ok(id) => Ok(Some(format!("i:{}|{}", id.issuer, id.subject))),
        // The handler would only wait for the same identity provider again.
        Err(e) if e.status().is_server_error() => Err(e),
        Err(_) => Ok(None),
    }
}

/// Whether the request's media type is `application/json` (the only body an `id_token`
/// member is looked for in).
fn is_json(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
}

fn stored_response(row: &IdemRow) -> Response {
    let status = StatusCode::from_u16(row.status).unwrap_or(StatusCode::OK);
    let mut r = (status, Body::from(row.body.clone())).into_response();
    if !row.content_type.is_empty()
        && let Ok(v) = HeaderValue::from_str(&row.content_type)
    {
        r.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    r
}

/// The S-7.10 middleware.
pub async fn middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let Some(key_hdr) = req.headers().get(HEADER) else {
        return next.run(req).await;
    };
    if !applies(req.method(), req.uri().path()) {
        return next.run(req).await;
    }
    if !valid_key(key_hdr.as_bytes()) {
        return ApiError::invalid("Idempotency-Key must be 1 to 255 visible ASCII characters")
            .into_response();
    }
    let key = String::from_utf8_lossy(key_hdr.as_bytes()).into_owned();
    match keyed(state, key, req, next).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn keyed(state: AppState, key: String, req: Request, next: Next) -> ApiResult<Response> {
    let (mut parts, body) = req.into_parts();
    // The route's own S-7.2 limit (from Content-Length before reading, then while
    // reading), so the middleware never buffers more than the handler would accept.
    let limit = route_body_limit(&parts.method, parts.uri.path());
    let scheme = auth_scheme(&parts.headers);
    // DOS-4: the large routes are Session-only; without a session credential the handler
    // refuses the request before buffering, so the middleware must not buffer either.
    let refused = match scheme {
        AuthScheme::Session(_) => false,
        AuthScheme::Other => true,
        AuthScheme::Link(_) | AuthScheme::None => limit.max > crate::auth::MIB,
    };
    if refused {
        return Ok(next.run(Request::from_parts(parts, body)).await);
    }
    let claimed = match scheme {
        AuthScheme::Session(_) => Claimed::Session(Box::new(
            authenticate_session_headers(&state, &parts).await?,
        )),
        AuthScheme::Link(b) => Claimed::Link(authenticate_link(&state, &parts, &b).await?),
        // `ip_rate_limit` charged the IP bucket.
        AuthScheme::None | AuthScheme::Other => Claimed::Other,
    };
    if !matches!(claimed, Claimed::Other) {
        parts.extensions.insert(Charged);
    }
    let body = read_body(&state, &parts.headers, body, limit).await?;
    let scope = match claimed {
        Claimed::Session(p) => {
            let ctx = p.finish(&fsync_crypto::session::body_hash(&body))?;
            format!("a:{}", hex::encode(ctx.account_id))
        }
        Claimed::Link(p) => p.idem_scope(),
        Claimed::Other => match identity_scope(&state, &parts, &body).await? {
            Some(scope) => scope,
            None => {
                let req = Request::from_parts(parts, Body::from(body));
                return Ok(next.run(req).await);
            }
        },
    };
    let rh = req_hash(parts.method.as_str(), &request_target(&parts), &body);
    let guard = state.idem.lock(&scope, &key).await;
    #[cfg(not(target_arch = "wasm32"))]
    let tasks = state.clone();
    let run = async move {
        let _guard = guard;
        let claim = match receipt::start(&state, scope, key, rh).await? {
            Start::Run(claim) => claim,
            Start::Replay(row) => return Ok(stored_response(&row)),
        };
        let resp = REQUEST
            .scope(
                claim.clone(),
                next.run(Request::from_parts(parts, Body::from(body))),
            )
            .await;
        Ok(settle(&state, claim, resp).await)
    };
    // An embedded worker has no disconnects. Keep its request in one task.
    #[cfg(target_arch = "wasm32")]
    return run.await;
    #[cfg(not(target_arch = "wasm32"))]
    tasks
        .detach(run)
        .await
        .map_err(|e| ApiError::internal(format!("keyed request: {e}")))?
}

/// Replaces the claim by the response, or releases it after a transient failure.
async fn settle(state: &AppState, claim: Arc<receipt::Claim>, resp: Response) -> Response {
    let status = resp.status().as_u16();
    if status == 429 || status >= 500 {
        if let Ok(Some(saved)) = claim.finish(state, None).await {
            return stored_response(&saved);
        }
        return resp;
    }
    let (rparts, rbody) = resp.into_parts();
    let bytes = match http_body_util::Limited::new(rbody, MAX_STORED_RESPONSE)
        .collect()
        .await
    {
        Ok(c) => c.to_bytes(),
        Err(e) => {
            let _ = claim.finish(state, None).await;
            tracing::warn!("idempotent response not buffered: {e}");
            return ApiError::internal("response body").into_response();
        }
    };
    let content_type = rparts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let reply = claim.reply(status, content_type, bytes.to_vec());
    match claim.finish(state, Some(reply)).await {
        Ok(Some(saved)) => stored_response(&saved),
        Ok(None) => Response::from_parts(rparts, Body::from(bytes)),
        Err(_) => ApiError::unavailable().into_response(),
    }
}

/// Housekeeping (S-12.1): deletes `idem` rows older than 24 h. Returns how many.
pub(crate) async fn sweep(
    db: &Arc<dyn crate::store::MetaStore>,
    now: Ms,
) -> Result<u64, crate::store::StoreError> {
    use tables::{idem, idem_expiry};
    crate::store::deadlines::drain_index(
        db,
        idem_expiry::T,
        idem_expiry::prefix1(now.saturating_sub(DAY).saturating_add(1)),
        16,
        idem_expiry::decode_key,
        |d| [(idem::TABLE, idem::key(&d.scope, &d.idem_key))],
        remove_expired,
    )
    .await
}

fn remove_expired(
    tx: &mut dyn crate::store::WriteTx,
    d: &tables::idem_expiry::Key,
) -> Result<bool, crate::store::StoreError> {
    use tables::idem;
    let key = idem::key(&d.scope, &d.idem_key);
    if idem::T
        .get(tx, &key)?
        .is_some_and(|row| row.at_ms == d.at_ms)
    {
        idem::T.delete(tx, &key)?;
        return Ok(true);
    }
    Ok(false)
}

/// Single-transaction variant for callers already holding a transaction.
/// Returns the number of expiry entries drained. The background worker uses
/// the paged variant above to avoid locking this range during normal traffic.
pub fn sweep_tx(
    tx: &mut dyn crate::store::WriteTx,
    now: Ms,
    limit: usize,
) -> Result<usize, crate::store::StoreError> {
    use crate::store::{Dir, KeyRange, tables::idem_expiry};
    let end = idem_expiry::prefix1(now.saturating_sub(DAY).saturating_add(1));
    let range = KeyRange::all().with_end(std::ops::Bound::Excluded(&end));
    let keys = idem_expiry::T.scan_keys(tx, range, limit, Dir::Asc)?;
    for k in &keys {
        remove_expired(tx, &idem_expiry::decode_key(k)?)?;
        idem_expiry::T.delete(tx, k)?;
    }
    Ok(keys.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// server.md S-7.10: which calls the key applies to.
    #[test]
    fn applies_to_non_content_idempotent_calls() {
        assert!(applies(&Method::POST, "/v1/accounts"));
        assert!(applies(&Method::DELETE, "/v1/me/reset"));
        assert!(applies(&Method::POST, "/v1/keyring"));
        assert!(!applies(&Method::GET, "/v1/me"));
        assert!(!applies(&Method::PUT, "/v1/me/master-blob"));
        assert!(!applies(&Method::POST, "/v1/sessions"));
        assert!(!applies(&Method::POST, "/v1/sessions/s_x/prove"));
        assert!(!applies(&Method::DELETE, "/v1/sessions/current"));
        for p in [
            "/v1/spaces/00/log",
            "/v1/spaces/00/chunks",
            "/v1/spaces/00/manifests/11/edges",
            "/v1/spaces/00/chunks/have",
            "/v1/spaces/00/chunks/read",
            "/v1/spaces/00/chunks/read-batch",
        ] {
            assert!(!applies(&Method::POST, p), "{p}");
        }
        assert!(!applies(&Method::POST, "/oidc/token"));
    }

    #[test]
    fn key_syntax_and_hash() {
        assert!(valid_key(b"a"));
        assert!(valid_key(&[b'~'; 255]));
        assert!(!valid_key(b""));
        assert!(!valid_key(&[b'a'; 256]));
        assert!(!valid_key(b"a b"));
        assert!(!valid_key("é".as_bytes()));
        let h = req_hash("POST", "/v1/x", b"{}");
        assert_ne!(h, req_hash("POST", "/v1/x?", b"{}"));
        assert_ne!(h, req_hash("DELETE", "/v1/x", b"{}"));
        // Field separation: method/path boundary is unambiguous.
        assert_ne!(req_hash("POS", "T/v1/x", b"{}"), h);
    }
}
