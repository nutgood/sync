//! Principals and the authentication extractor (server.md S-7.1 to S-7.4).
//!
//! [`Authed`] authenticates a request at whatever level its headers claim and buffers its
//! body (within the route's [`BodyLimit`]):
//!
//! - `Authorization: FSync <token>` → Session: S-7.3 steps 1-5. The MAC covers the
//!   body hash, so it is verified after buffering the body and **before** the handler runs
//!   (before any side effect);
//! - `Authorization: FSync-Link <bearer>` → Link (S-7.4);
//! - `FSync-Id-Token: <jwt>` → ID token (S-13.3);
//! - nothing → Public.
//!
//! Handlers then require the level they accept ([`Authed::session`], ...). ID tokens sent
//! as the `id_token` JSON member are verified by the handler with [`verify_id_token`].
//! Streaming uploads use [`authenticate_session_headers`] + [`PendingSession::finish`]
//! instead (S-10.6.3).

pub(crate) mod commit;
#[cfg_attr(target_arch = "wasm32", path = "identity.rs")]
pub mod idtoken;
pub mod request_mac;
pub mod session;

#[cfg(not(target_arch = "wasm32"))]
use std::net::SocketAddr;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use axum::body::Body;
#[cfg(not(target_arch = "wasm32"))]
use axum::extract::ConnectInfo;
use axum::extract::{FromRequest, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, header};
use bytes::Bytes;
use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::body_hash;
use fsync_proto::ErrorCode;
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;

#[cfg(not(target_arch = "wasm32"))]
pub use idtoken::JwksVerifier;
pub use idtoken::{IdTokenError, IdTokenVerifier, VerifiedIdentity};

use crate::clock::Ms;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store::run_read;
use crate::store::tables::{self, AccountKind};
use request_mac::{AuthScheme, H_ID_TOKEN, SessionHeaders, auth_scheme};

/// An authenticated session (S-7.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCtx {
    pub session_id: String,
    pub token_hash: [u8; 32],
    pub account_id: [u8; 32],
    pub device_id: [u8; 16],
    pub kind: AccountKind,
    /// Verified email of the ID token the session was opened with (S-9.9).
    pub email: Option<String>,
    pub expires_ms: Ms,
}

/// Who is calling (S-7.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Principal {
    Public {
        ip: IpAddr,
    },
    IdToken {
        ip: IpAddr,
        identity: VerifiedIdentity,
    },
    Session {
        ip: IpAddr,
        session: SessionCtx,
    },
    Link {
        ip: IpAddr,
        space_id: [u8; 16],
        link_id: [u8; 32],
        token_hash: [u8; 32],
    },
}

impl Principal {
    pub fn ip(&self) -> IpAddr {
        match self {
            Principal::Public { ip }
            | Principal::IdToken { ip, .. }
            | Principal::Session { ip, .. }
            | Principal::Link { ip, .. } => *ip,
        }
    }

    /// Idempotency scope string (S-7.10).
    pub fn idem_scope(&self) -> String {
        match self {
            Principal::Public { ip } => format!("p:{ip}"),
            Principal::IdToken { identity, .. } => {
                format!("i:{}|{}", identity.issuer, identity.subject)
            }
            Principal::Session { session, .. } => format!("a:{}", hex::encode(session.account_id)),
            Principal::Link { token_hash, .. } => format!("l:{}", hex::encode(token_hash)),
        }
    }
}

/// Maximum request body of a route and the code for exceeding it (S-7.2). Routes set it
/// with `.route_layer(axum::Extension(BodyLimit::new(..)))`; the default is 1 MiB
/// `invalid_request` (all JSON bodies).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyLimit {
    pub max: usize,
    pub code_is_batch_too_large: bool,
}

/// 1 MiB: JSON bodies, chain entries, acceptances (S-7.2).
pub const MIB: usize = 1 << 20;

impl BodyLimit {
    pub const fn new(max: usize) -> Self {
        BodyLimit {
            max,
            code_is_batch_too_large: false,
        }
    }

    /// `POST /v1/spaces/{id}/log`: 1 MiB, `batch_too_large`.
    pub const fn batch() -> Self {
        BodyLimit {
            max: MIB,
            code_is_batch_too_large: true,
        }
    }

    fn error(&self) -> ApiError {
        if self.code_is_batch_too_large {
            ApiError::new(ErrorCode::BatchTooLarge)
        } else {
            ApiError::invalid(format!("request body larger than {} bytes", self.max))
        }
    }
}

impl Default for BodyLimit {
    fn default() -> Self {
        BodyLimit::new(MIB)
    }
}

/// Client IP: the socket peer, or the first `X-Forwarded-For` entry when
/// `rate_limit.trust_forwarded_for` (S-7.12).
pub fn client_ip(state: &AppState, headers: &HeaderMap, ext: &axum::http::Extensions) -> IpAddr {
    if state.cfg.rate_limit.trust_forwarded_for
        && let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
    {
        return ip;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = ext;
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }
    #[cfg(not(target_arch = "wasm32"))]
    ext.get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Marks a request whose S-7.12 bucket is already charged: the idempotency middleware
/// authenticates and charges before it buffers a body, then the handler authenticates again.
#[derive(Clone, Copy)]
pub(crate) struct Charged;

/// Charges the IP bucket, unless the request was charged before.
async fn charge_ip(state: &AppState, parts: &Parts) -> ApiResult<()> {
    if parts.extensions.get::<Charged>().is_some() {
        return Ok(());
    }
    let ip = client_ip(state, &parts.headers, &parts.extensions);
    state
        .limits()
        .request(&format!("p:{ip}"), state.rate.ip_rate())
        .await
}

/// The slowest client, in bytes per second, whose buffered body is still accepted.
const MIN_BODY_RATE: u64 = 16 << 10;

/// Reads a whole body within `limit`, checking `Content-Length` first (S-7.2). A stalled
/// or endlessly slow body fails after the idle period plus the time its size justifies.
pub async fn read_body(
    state: &AppState,
    headers: &HeaderMap,
    body: Body,
    limit: BodyLimit,
) -> ApiResult<Bytes> {
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let most = declared.unwrap_or(limit.max as u64);
    if most > limit.max as u64 {
        return Err(limit.error());
    }
    let within =
        Duration::from_secs(state.cfg.uploads.idle_timeout_secs + most.div_ceil(MIN_BODY_RATE));
    let limited = http_body_util::Limited::new(body, limit.max);
    let read = crate::runtime::time::timeout(within, limited.collect())
        .await
        .map_err(|_| ApiError::unavailable().detail("the request body stalled"))?;
    match read {
        Ok(c) => Ok(c.to_bytes()),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => Err(limit.error()),
        Err(e) => Err(ApiError::invalid(format!("reading body: {e}"))),
    }
}

/// Verifies an ID token (S-13.3). A failure is `unauthorized`, or `unavailable` when the
/// issuer's keys could not be obtained: the token may be fine.
pub async fn verify_id_token(state: &AppState, token: &str) -> ApiResult<VerifiedIdentity> {
    state
        .id_tokens
        .verify(token, state.now_ms())
        .await
        .map_err(|e| match e {
            IdTokenError::Fetch(e) => {
                tracing::warn!("ID token issuer keys: {e}");
                ApiError::unavailable().detail("the identity provider is unavailable")
            }
            e => ApiError::unauthorized().detail(format!("ID token: {e}")),
        })
}

/// A session authenticated by headers only (S-7.3 steps 1-3 and 5); the MAC is checked
/// by [`PendingSession::finish`] once the streamed body hash is known.
pub struct PendingSession {
    pub ctx: SessionCtx,
    headers: SessionHeaders,
    key: SessionKey,
    method: String,
    target: String,
}

impl PendingSession {
    /// S-7.3 step 4 with a streamed body hash.
    pub fn finish(self, body_hash: &[u8; 32]) -> ApiResult<SessionCtx> {
        self.headers
            .verify(&self.key, &self.method, &self.target, body_hash)?;
        Ok(self.ctx)
    }
}

/// Request target exactly as received: path plus `?query` (S-7.3).
pub fn request_target(parts: &Parts) -> String {
    parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string())
}

/// S-7.3 steps 1-3 and 5 from the headers (no body read, no rate-limit charge).
pub async fn session_from_headers(state: &AppState, parts: &Parts) -> ApiResult<PendingSession> {
    let h = SessionHeaders::parse(&parts.headers)?;
    h.check_skew(state.now_ms())?;
    let th = crate::ids::token_hash(&h.token);
    let found = session::lookup_session(state, th).await?;
    Ok(PendingSession {
        ctx: found.ctx,
        headers: h,
        key: found.key,
        method: parts.method.as_str().to_string(),
        target: request_target(parts),
    })
}

/// S-7.3 steps 1-3 and 5 from the headers (no body read). Charges the account's rate
/// bucket on success, the IP bucket on failure (S-7.12), once per request.
pub async fn authenticate_session_headers(
    state: &AppState,
    parts: &Parts,
) -> ApiResult<PendingSession> {
    let result = state
        .stages
        .session
        .measure(session_from_headers(state, parts))
        .await;
    if parts.extensions.get::<Charged>().is_some() {
        return result;
    }
    let (key, rate) = match &result {
        Ok(p) => (
            format!("a:{}", hex::encode(p.ctx.account_id)),
            state.rate.account_rate(),
        ),
        Err(_) => {
            let ip = client_ip(state, &parts.headers, &parts.extensions);
            (format!("p:{ip}"), state.rate.ip_rate())
        }
    };
    state
        .stages
        .request_budget
        .measure(state.limits().request(&key, rate))
        .await?;
    result
}

/// The link bearer's `(space_id, link_id, token_hash)` if the link is valid (S-7.4).
pub async fn lookup_link(
    state: &AppState,
    bearer: &str,
) -> ApiResult<Option<([u8; 16], [u8; 32], [u8; 32])>> {
    let Some(b) = crate::ids::b64_decode(bearer)
        .ok()
        .and_then(|v| <[u8; 32]>::try_from(v).ok())
    else {
        return Ok(None);
    };
    let th = fsync_crypto::link::bearer_hash(&b);
    run_read(state.meta.clone(), move |tx| {
        let Some(l) = tables::link_token::T.get(tx, &tables::link_token::key(&th))? else {
            return Ok(None);
        };
        let active = tables::space::T
            .get(tx, &tables::space::key(&l.space_id))?
            .is_some_and(|s| s.status == "active");
        let member = tables::member::T
            .get(tx, &tables::member::key(&l.space_id, &l.link_id))?
            .is_some_and(|m| m.kind == "link");
        Ok::<_, ApiError>((active && member).then_some((l.space_id, l.link_id, th)))
    })
    .await
}

/// S-7.4: `bearer` = B64 of 32 bytes; `token_hash = bearer_hash(bearer)`; the link's
/// space must be active and the link member must still exist. Charges the link's bucket
/// (per-IP rates, keyed by token hash) or, on failure, the IP bucket, once per request.
pub async fn authenticate_link(
    state: &AppState,
    parts: &Parts,
    bearer: &str,
) -> ApiResult<Principal> {
    let ip = client_ip(state, &parts.headers, &parts.extensions);
    match lookup_link(state, bearer).await? {
        Some((space_id, link_id, token_hash)) => {
            if parts.extensions.get::<Charged>().is_none() {
                state
                    .limits()
                    .request(
                        &format!("l:{}", hex::encode(token_hash)),
                        state.rate.ip_rate(),
                    )
                    .await?;
            }
            Ok(Principal::Link {
                ip,
                space_id,
                link_id,
                token_hash,
            })
        }
        None => {
            charge_ip(state, parts).await?;
            Err(ApiError::unauthorized())
        }
    }
}

/// An authenticated request with its buffered body.
pub struct Authed {
    pub principal: Principal,
    pub body: Bytes,
    pub content_type: Option<String>,
    pub method: Method,
}

impl Authed {
    /// Requires Session level.
    pub fn session(&self) -> ApiResult<&SessionCtx> {
        match &self.principal {
            Principal::Session { session, .. } => Ok(session),
            _ => Err(ApiError::unauthorized()),
        }
    }

    /// Requires an ID token sent in `FSync-Id-Token`.
    pub fn id_token(&self) -> ApiResult<&VerifiedIdentity> {
        match &self.principal {
            Principal::IdToken { identity, .. } => Ok(identity),
            _ => Err(ApiError::unauthorized()),
        }
    }

    /// Session or Link (the read calls a link may make, S-7.4).
    pub fn session_or_link(&self) -> ApiResult<&Principal> {
        match &self.principal {
            Principal::Session { .. } | Principal::Link { .. } => Ok(&self.principal),
            _ => Err(ApiError::unauthorized()),
        }
    }

    fn media_type(&self) -> Option<String> {
        self.content_type.as_deref().map(|c| {
            c.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
    }

    /// Requires `Content-Type: application/json` and parses the body; unknown members
    /// are ignored (S-7.2).
    pub fn json<T: DeserializeOwned>(&self) -> ApiResult<T> {
        if self.media_type().as_deref() != Some("application/json") {
            return Err(ApiError::invalid("Content-Type must be application/json"));
        }
        parse_json(&self.body)
    }

    /// Requires `Content-Type: application/cbor` and returns the raw body.
    pub fn cbor(&self) -> ApiResult<&Bytes> {
        if self.media_type().as_deref() != Some("application/cbor") {
            return Err(ApiError::invalid("Content-Type must be application/cbor"));
        }
        Ok(&self.body)
    }

    /// Requires an empty body (no content type needed).
    pub fn no_body(&self) -> ApiResult<()> {
        if self.body.is_empty() {
            Ok(())
        } else {
            Err(ApiError::invalid("this call takes no body"))
        }
    }
}

/// Parses JSON; any error is `invalid_request` with the parser's message.
pub fn parse_json<T: DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| ApiError::invalid(format!("JSON body: {e}")))
}

impl FromRequest<AppState> for Authed {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, ApiError> {
        let (parts, body) = req.into_parts();
        let limit = parts
            .extensions
            .get::<BodyLimit>()
            .copied()
            .unwrap_or_default();
        let ip = client_ip(state, &parts.headers, &parts.extensions);
        let content_type = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let principal = match auth_scheme(&parts.headers) {
            AuthScheme::Session(_) => {
                let pending = authenticate_session_headers(state, &parts).await?;
                let body = read_body(state, &parts.headers, body, limit).await?;
                let ctx = pending.finish(&body_hash(&body))?;
                return Ok(Authed {
                    principal: Principal::Session { ip, session: ctx },
                    body,
                    content_type,
                    method: parts.method,
                });
            }
            AuthScheme::Link(bearer) => {
                let p = authenticate_link(state, &parts, &bearer).await?;
                // Links only read (S-7.4): no route above 1 MiB takes one (DOS-4).
                if limit.max > MIB {
                    return Err(ApiError::unauthorized());
                }
                p
            }
            // The IP bucket was charged by the rate-limit middleware.
            AuthScheme::Other => return Err(ApiError::unauthorized()),
            // DOS-4: routes above 1 MiB (`POST /v1/keyring`, `POST /v1/spaces`) are
            // Session-only; anything else is refused before its body is buffered.
            AuthScheme::None if limit.max > MIB => return Err(ApiError::unauthorized()),
            AuthScheme::None => match parts.headers.get(H_ID_TOKEN) {
                Some(v) => {
                    let t = v.to_str().map_err(|_| ApiError::unauthorized())?;
                    Principal::IdToken {
                        ip,
                        identity: verify_id_token(state, t).await?,
                    }
                }
                None => Principal::Public { ip },
            },
        };
        let body = read_body(state, &parts.headers, body, limit).await?;
        Ok(Authed {
            principal,
            body,
            content_type,
            method: parts.method,
        })
    }
}

/// The client IP of a Public route that does not take [`Authed`] (discovery, namespace
/// lookup, `/oidc/*`, unknown routes; peers: invite lookup, invite page, realtime upgrade).
///
/// Every request must be charged to exactly one S-7.12 bucket. The rate-limit middleware
/// charges `p:<ip>` up front for requests without a `FSync`/`FSync-Link`
/// credential; requests that claim one are charged by [`Authed`] (account, link, or the
/// IP on failure). A handler that never authenticates therefore MUST take this extractor,
/// which charges the IP bucket when the middleware did not, so a bogus credential header
/// cannot bypass the per-IP limit.
#[derive(Clone, Copy, Debug)]
pub struct PublicIp(pub IpAddr);

impl axum::extract::FromRequestParts<AppState> for PublicIp {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let ip = client_ip(state, &parts.headers, &parts.extensions);
        if matches!(
            auth_scheme(&parts.headers),
            AuthScheme::Session(_) | AuthScheme::Link(_)
        ) {
            charge_ip(state, parts).await?;
        }
        Ok(PublicIp(ip))
    }
}

/// The S-7.2 body limit of `method path`, for code that runs before routing has attached
/// the route's [`BodyLimit`] extension (the idempotency middleware).
pub fn route_body_limit(method: &Method, path: &str) -> BodyLimit {
    if *method == Method::POST {
        if path == "/v1/keyring" {
            return BodyLimit::new(33_554_432);
        }
        if path == "/v1/spaces" {
            return BodyLimit::new(8_388_608);
        }
        if path.starts_with("/v1/spaces/") && path.ends_with("/log") {
            return BodyLimit::batch();
        }
    }
    BodyLimit::default()
}

#[cfg(test)]
mod body_limit_tests {
    use super::*;

    /// server.md S-7.2: the per-route limits the idempotency middleware applies.
    #[test]
    fn route_limits_match_s_7_2() {
        assert_eq!(
            route_body_limit(&Method::POST, "/v1/keyring").max,
            33_554_432
        );
        assert_eq!(route_body_limit(&Method::POST, "/v1/spaces").max, 8_388_608);
        assert_eq!(
            route_body_limit(&Method::POST, "/v1/spaces/00/log"),
            BodyLimit::batch()
        );
        for (m, p) in [
            (Method::POST, "/v1/accounts"),
            (Method::POST, "/v1/accounts/00/chain"),
            (Method::POST, "/v1/invites/x/accept"),
            (Method::DELETE, "/v1/me/reset"),
            (Method::POST, "/v1/spaces/00/members"),
        ] {
            assert_eq!(route_body_limit(&m, p), BodyLimit::new(MIB), "{p}");
        }
    }
}
