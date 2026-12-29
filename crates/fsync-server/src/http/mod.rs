//! Router (server.md S-10.0), CORS (S-7.8), the `Date` header (S-7.3.1), per-IP rate
//! limiting (S-7.12), idempotency (S-7.10), panics → `internal`, unknown routes and wrong
//! methods → `not_found` (S-7.9), plus shared request/response helpers.
//!
//! Each API page has one module exposing `routes() -> Router<AppState>`; [`router`]
//! merges them all.

#[cfg(target_arch = "wasm32")]
tokio::task_local! {
    /// Optional trace correlation supplied by an in-process dispatcher. It
    /// is never sent over the wire or used for authentication.
    pub static REQUEST_ID: u32;
}

pub mod accounts;
pub mod discovery;
pub mod enrollments;
pub mod invites;
pub mod keyring;
pub mod log;
pub mod namespaces;
pub mod realtime;
pub mod references;
pub mod sessions;
pub mod spaces;
pub mod storage;

use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use fsync_proto::api::Page;
use serde::Serialize;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::{Any, CorsLayer};

use crate::auth::client_ip;
use crate::auth::request_mac::{AuthScheme, auth_scheme};
use crate::clock::Ms;
use crate::error::{ApiError, ApiResult};
#[cfg(not(target_arch = "wasm32"))]
use crate::oidc_dev::DevIssuer;
use crate::state::AppState;

/// `application/cbor-seq`.
pub const CBOR_SEQ: &str = "application/cbor-seq";

/// The complete application (S-10.0), including `/oidc` when the dev issuer is enabled.
pub fn router(state: AppState) -> Router {
    let r = Router::new()
        .merge(discovery::routes())
        .merge(sessions::routes())
        .merge(accounts::routes())
        .merge(enrollments::routes())
        .merge(namespaces::routes())
        .merge(spaces::routes())
        .merge(keyring::routes())
        .merge(log::routes())
        .merge(invites::routes())
        .merge(storage::routes())
        .merge(references::routes());
    #[cfg(not(target_arch = "wasm32"))]
    let mut r = r.merge(realtime::routes());
    #[cfg(target_os = "linux")]
    {
        r = r.merge(crate::filesystem::routes(&state));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if state.cfg.oidc.dev_issuer && state.dev_issuer.is_some() {
        r = r.merge(DevIssuer::routes(state.cfg.oidc.dev_test_endpoints));
    }
    with_middleware(r, state)
}

/// Adds the fallbacks and the cross-cutting layers of [`router`] to `routes`: (inner to
/// outer) idempotency, per-IP rate limit, panics → `internal`, CORS, `Date`. Panic
/// responses are produced inside the CORS layer so browsers can read them (S-7.8).
pub fn with_middleware(routes: Router<AppState>, state: AppState) -> Router {
    routes
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::idempotency::middleware,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), ip_rate_limit))
        .layer(DefaultBodyLimit::disable())
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(cors())
        .layer(middleware::from_fn_with_state(state.clone(), date_header))
        .with_state(state)
}

async fn not_found(_ip: crate::auth::PublicIp) -> ApiError {
    ApiError::not_found()
}

fn panic_response(_: Box<dyn std::any::Any + Send + 'static>) -> Response {
    ApiError::internal("handler panicked").into_response()
}

/// S-7.8.
pub fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("fsync-timestamp"),
            HeaderName::from_static("fsync-mac"),
            HeaderName::from_static("fsync-id-token"),
            HeaderName::from_static("idempotency-key"),
        ])
        .expose_headers([header::RETRY_AFTER, header::DATE])
        .max_age(Duration::from_secs(600))
}

/// S-7.3.1: every response carries `Date` computed from the server `Clock`.
async fn date_header(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    dated(&state, resp)
}

pub(crate) fn dated(state: &AppState, mut resp: Response) -> Response {
    if let Ok(v) = HeaderValue::from_str(&imf_fixdate(state.now_ms())) {
        resp.headers_mut().insert(header::DATE, v);
    }
    resp
}

/// S-7.12: the per-IP bucket for requests without a session or link credential. Requests
/// that claim one are charged by the authentication extractor ([`crate::auth::Authed`]:
/// account, link, or IP on failure) or, on routes that never authenticate, by
/// [`crate::auth::PublicIp`].
async fn ip_rate_limit(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if matches!(
        auth_scheme(req.headers()),
        AuthScheme::None | AuthScheme::Other
    ) {
        let ip = client_ip(&state, req.headers(), req.extensions());
        if let Err(e) = state
            .limits()
            .request(&format!("p:{ip}"), state.rate.ip_rate())
            .await
        {
            return e.into_response();
        }
    }
    next.run(req).await
}

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Days since 1970-01-01 → (year, month 1-12, day 1-31) (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// IMF-fixdate (RFC 9110 5.6.7), e.g. `Sun, 06 Nov 1994 08:49:37 GMT`.
pub fn imf_fixdate(ms: Ms) -> String {
    let secs = ms.div_euclid(1000).max(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[days.rem_euclid(7) as usize],
        d,
        MONTHS[(m - 1) as usize],
        y,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

// ---------------------------------------------------------------------------------------
// Request helpers
// ---------------------------------------------------------------------------------------

/// The query string as a map; a malformed query is `invalid_request`.
pub fn query_map(uri: &Uri) -> ApiResult<HashMap<String, String>> {
    axum::extract::Query::<HashMap<String, String>>::try_from_uri(uri)
        .map(|q| q.0)
        .map_err(|e| ApiError::invalid(format!("query: {e}")))
}

/// A strict lowercase hex path or body parameter of exactly `N` bytes (S-2.2).
pub fn parse_hex<const N: usize>(s: &str, what: &str) -> ApiResult<[u8; N]> {
    crate::ids::parse_hex::<N>(s)
        .map_err(|_| ApiError::invalid(format!("{what} must be {} lowercase hex digits", 2 * N)))
}

/// An optional `u32` query parameter (`after` of chain and keyring reads).
pub fn query_u32(q: &HashMap<String, String>, name: &str) -> ApiResult<Option<u32>> {
    q.get(name)
        .map(|v| {
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ApiError::invalid(format!(
                    "{name} must be a non-negative integer"
                )));
            }
            v.parse::<u32>()
                .map_err(|_| ApiError::invalid(format!("{name} out of range")))
        })
        .transpose()
}

/// An optional `u64` query parameter.
pub fn query_u64(q: &HashMap<String, String>, name: &str) -> ApiResult<Option<u64>> {
    q.get(name)
        .map(|v| {
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ApiError::invalid(format!(
                    "{name} must be a non-negative integer"
                )));
            }
            v.parse::<u64>()
                .map_err(|_| ApiError::invalid(format!("{name} out of range")))
        })
        .transpose()
}

/// `after` / `limit` of list calls (S-7.6): limit 1..=1000, default 100.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pagination {
    pub after: Option<String>,
    pub limit: usize,
}

pub const DEFAULT_PAGE: usize = 100;
pub const MAX_PAGE: usize = 1000;

impl Pagination {
    pub fn from_query(q: &HashMap<String, String>) -> ApiResult<Self> {
        let limit = match query_u64(q, "limit")? {
            None => DEFAULT_PAGE,
            Some(l) if (1..=MAX_PAGE as u64).contains(&l) => l as usize,
            Some(_) => return Err(ApiError::invalid(format!("limit must be 1..={MAX_PAGE}"))),
        };
        let after = q.get("after").cloned();
        if after.as_deref() == Some("") {
            return Err(ApiError::invalid("after must not be empty"));
        }
        Ok(Pagination { after, limit })
    }

    /// Builds the page from up to `limit + 1` `(cursor, item)` pairs (S-7.6): `next` is
    /// the cursor of the last returned item when more remain.
    pub fn page<T>(&self, mut rows: Vec<(String, T)>) -> Page<T> {
        let more = rows.len() > self.limit;
        rows.truncate(self.limit);
        let next = if more {
            rows.last().map(|(c, _)| c.clone())
        } else {
            None
        };
        Page {
            items: rows.into_iter().map(|(_, t)| t).collect(),
            next,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------------------

/// `200 application/json`.
pub fn json<T: Serialize>(v: &T) -> Response {
    match serde_json::to_vec(v) {
        Ok(b) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            b,
        )
            .into_response(),
        Err(e) => ApiError::internal(format!("serializing response: {e}")).into_response(),
    }
}

/// `200 application/cbor-seq` of already-encoded items.
pub fn cbor_seq(body: Vec<u8>) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, CBOR_SEQ)], body).into_response()
}

/// An empty response with `status` (204, 202).
pub fn empty(status: StatusCode) -> Response {
    status.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// server.md S-7.9: a panicking handler becomes an `internal` problem (500).
    #[tokio::test]
    async fn panics_are_internal() {
        let r = panic_response(Box::new("boom"));
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["code"], "internal");
    }

    /// server.md S-7.3.1: `Date` is IMF-fixdate.
    #[test]
    fn imf_fixdate_format() {
        assert_eq!(
            imf_fixdate(784_111_777_000),
            "Sun, 06 Nov 1994 08:49:37 GMT"
        );
        assert_eq!(imf_fixdate(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(
            imf_fixdate(951_782_400_999),
            "Tue, 29 Feb 2000 00:00:00 GMT"
        );
        assert_eq!(imf_fixdate(-5), "Thu, 01 Jan 1970 00:00:00 GMT");
    }

    /// server.md S-7.6: limit 1..=1000, default 100; `next` only when more remain.
    #[test]
    fn pagination() {
        let mut q = HashMap::new();
        assert_eq!(Pagination::from_query(&q).unwrap().limit, 100);
        for bad in ["0", "1001", "-1", "x", ""] {
            q.insert("limit".to_string(), bad.to_string());
            assert!(Pagination::from_query(&q).is_err(), "{bad}");
        }
        q.insert("limit".into(), "2".into());
        let p = Pagination::from_query(&q).unwrap();
        let page = p.page(vec![("a".into(), 1), ("b".into(), 2), ("c".into(), 3)]);
        assert_eq!(page.items, vec![1, 2]);
        assert_eq!(page.next.as_deref(), Some("b"));
        let page = p.page(vec![("a".into(), 1), ("b".into(), 2)]);
        assert_eq!(page.next, None);
    }

    #[test]
    fn hex_and_ints() {
        assert!(parse_hex::<16>(&"ab".repeat(16), "id").is_ok());
        assert!(parse_hex::<16>(&"AB".repeat(16), "id").is_err());
        assert!(parse_hex::<16>(&"ab".repeat(15), "id").is_err());
        let mut q = HashMap::new();
        q.insert("after".to_string(), "+1".to_string());
        assert!(query_u32(&q, "after").is_err());
        q.insert("after".to_string(), "4294967296".to_string());
        assert!(query_u32(&q, "after").is_err());
        q.insert("after".to_string(), "7".to_string());
        assert_eq!(query_u32(&q, "after").unwrap(), Some(7));
    }
}
