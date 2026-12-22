//! ID tokens from the single-node server's bundled dev issuer (server.md S-13.1), used by
//! the `fsync` CLI's `--dev-email` (client.md C-19.6).
//!
//! Runs the authorization-code flow with PKCE (spec 14.2) without a browser: the dev
//! issuer's `POST /oidc/authorize` takes the email directly and redirects with the code,
//! which `POST /oidc/token` exchanges for the ID token.

use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use fsync_client::{HostError, IdTokenSource};
use futures_util::future::LocalBoxFuture;
use sha2::{Digest, Sha256};

use crate::error::NativeError;
use crate::handle::IdTokenSourceSend;

/// Redirect URI presented to the dev issuer (any URI is accepted, S-13.1; it is never
/// fetched).
pub const DEV_REDIRECT_URI: &str = "http://127.0.0.1/fsync-cli/callback";
/// A cached token is reused until this long before its `exp`.
const EXPIRY_MARGIN_S: u64 = 60;

/// ID token source backed by a dev issuer (`{instance}/oidc`).
pub struct DevIssuerTokens {
    issuer: String,
    email: String,
    client_id: String,
    http: reqwest::Client,
    cached: Mutex<Option<(String, u64)>>,
}

impl core::fmt::Debug for DevIssuerTokens {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DevIssuerTokens")
            .field("issuer", &self.issuer)
            .field("email", &self.email)
            .finish_non_exhaustive()
    }
}

/// `application/x-www-form-urlencoded` (WHATWG): unreserved bytes kept, space as `+`.
pub(crate) fn form_encode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str, out: &mut String) {
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                    out.push(b as char)
                }
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
    }
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        enc(k, &mut out);
        out.push('=');
        enc(v, &mut out);
    }
    out
}

/// Percent-decodes one query component (`+` = space).
pub(crate) fn form_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let h = b.get(i + 1..i + 3)?;
                let h = std::str::from_utf8(h).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// The value of query parameter `name` in `url`.
pub(crate) fn query_param(url: &str, name: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    let q = q.split('#').next().unwrap_or(q);
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (form_decode(k)? == name).then(|| form_decode(v)).flatten()
    })
}

/// `exp` of a JWT, without verifying it (the server verifies; this only drives caching).
pub(crate) fn jwt_exp(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let bytes = B64.decode(payload.trim_end_matches('=')).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("exp")?.as_u64()
}

/// The S256 PKCE challenge of `verifier` (RFC 7636).
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    B64.encode(Sha256::digest(verifier.as_bytes()))
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl DevIssuerTokens {
    /// A source for `email` at issuer `issuer` (e.g. `http://127.0.0.1:8080/oidc`).
    pub fn new(issuer: &str, email: &str, client_id: &str) -> Result<Self, NativeError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .tls_backend_rustls()
            .build()
            .map_err(|e| NativeError::Http(e.to_string()))?;
        Ok(DevIssuerTokens {
            issuer: issuer.trim_end_matches('/').to_string(),
            email: email.to_string(),
            client_id: client_id.to_string(),
            http,
            cached: Mutex::new(None),
        })
    }

    /// A token, from the cache unless `fresh` or it expires within a minute.
    pub async fn token(&self, fresh: bool) -> Result<String, NativeError> {
        if !fresh
            && let Ok(g) = self.cached.lock()
            && let Some((t, exp)) = g.as_ref()
            && now_s() + EXPIRY_MARGIN_S < *exp
        {
            return Ok(t.clone());
        }
        let t = self.sign_in().await?;
        if let (Some(exp), Ok(mut g)) = (jwt_exp(&t), self.cached.lock()) {
            *g = Some((t.clone(), exp));
        }
        Ok(t)
    }

    /// One authorization-code + PKCE round trip.
    pub async fn sign_in(&self) -> Result<String, NativeError> {
        let rnd = |n: usize| -> Result<String, NativeError> {
            let mut b = vec![0u8; n];
            fsync_crypto::rng::fill(&mut b).map_err(|e| NativeError::SignIn(e.to_string()))?;
            Ok(B64.encode(b))
        };
        let verifier = rnd(32)?;
        let state = rnd(16)?;
        let nonce = rnd(16)?;
        let challenge = pkce_challenge(&verifier);
        let body = form_encode(&[
            ("response_type", "code"),
            ("client_id", &self.client_id),
            ("redirect_uri", DEV_REDIRECT_URI),
            ("scope", "openid email"),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("email", &self.email),
        ]);
        let resp = self
            .http
            .post(format!("{}/authorize", self.issuer))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| NativeError::SignIn(format!("authorize: {e}")))?;
        if !resp.status().is_redirection() {
            return Err(NativeError::SignIn(format!(
                "authorize answered {}",
                resp.status()
            )));
        }
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| NativeError::SignIn("authorize redirect without location".into()))?
            .to_string();
        if !location.starts_with(DEV_REDIRECT_URI) {
            return Err(NativeError::SignIn("authorize redirected elsewhere".into()));
        }
        if query_param(&location, "state").as_deref() != Some(state.as_str()) {
            return Err(NativeError::SignIn(
                "authorize returned another state".into(),
            ));
        }
        let code = query_param(&location, "code")
            .ok_or_else(|| NativeError::SignIn("authorize redirect without code".into()))?;
        let body = form_encode(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", DEV_REDIRECT_URI),
            ("client_id", &self.client_id),
            ("code_verifier", &verifier),
        ]);
        let resp = self
            .http
            .post(format!("{}/token", self.issuer))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| NativeError::SignIn(format!("token: {e}")))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| NativeError::SignIn(format!("token: {e}")))?;
        if !status.is_success() {
            return Err(NativeError::SignIn(format!(
                "token answered {status}: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        let v: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| NativeError::SignIn(format!("token response: {e}")))?;
        v.get("id_token")
            .and_then(|t| t.as_str())
            .map(str::to_owned)
            .ok_or_else(|| NativeError::SignIn("token response without id_token".into()))
    }
}

impl IdTokenSource for DevIssuerTokens {
    async fn id_token(&self, fresh: bool) -> Result<String, HostError> {
        self.token(fresh)
            .await
            .map_err(|e| HostError::Other(e.to_string()))
    }
}

impl IdTokenSourceSend for DevIssuerTokens {
    fn id_token(&self, fresh: bool) -> LocalBoxFuture<'_, Result<String, HostError>> {
        Box::pin(IdTokenSource::id_token(self, fresh))
    }
}
