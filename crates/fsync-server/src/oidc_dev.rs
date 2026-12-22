//! The bundled dev OIDC issuer (spec 14.2 "The single-node profile bundles a minimal
//! issuer"; server.md S-13.1).
//!
//! Issuer URL `I = public_url + "/oidc"`. Authorization code flow with PKCE (S256 only),
//! an email-only sign-in form (dev only: no password), discovery, JWKS, ES256 ID tokens
//! with a verified `email`, and (when `oidc.dev_test_endpoints = true`) a direct token
//! endpoint for tests. Times come from the server [`Clock`] so tests can expire tokens.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::clock::Clock;
use crate::ids;
use crate::state::AppState;

/// Authorization codes live 60 s (S-13.1).
pub const CODE_TTL_MS: i64 = 60_000;
/// ID token lifetime (S-13.1).
pub const ID_TOKEN_TTL_SECS: u64 = 3600;
/// `client_id` of [`DevIssuer::mint`] in tests (S-13.1, S-16).
pub const TEST_CLIENT_ID: &str = "fsync-test";
/// Largest request body accepted by the dev issuer's form and JSON endpoints.
pub const OIDC_MAX_BODY: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum DevIssuerError {
    #[error("dev issuer key file {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("dev issuer key: {0}")]
    Key(String),
    #[error("signing: {0}")]
    Sign(String),
}

struct CodeEntry {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    nonce: Option<String>,
    email: String,
    sub: String,
    expires_ms: i64,
}

/// The issuer: its ES256 key and the in-memory authorization codes.
pub struct DevIssuer {
    issuer: String,
    kid: String,
    x: String,
    y: String,
    encoding: EncodingKey,
    decoding: DecodingKey,
    clock: Arc<dyn Clock>,
    codes: Mutex<HashMap<String, CodeEntry>>,
}

/// `sub = "u_" + hex(BLAKE3(email_lc))[0..24]` (S-13.1).
pub fn subject_for(email: &str) -> String {
    let h = blake3::hash(email.to_ascii_lowercase().as_bytes());
    format!("u_{}", &hex::encode(h.as_bytes())[..24])
}

/// `kid = hex(BLAKE3(SEC1 uncompressed public key))[0..16]` (S-13.1).
pub fn kid_for(sec1_uncompressed: &[u8]) -> String {
    hex::encode(blake3::hash(sec1_uncompressed).as_bytes())[..16].to_string()
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    sub: &'a str,
    aud: &'a str,
    exp: u64,
    iat: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    nonce: Option<&'a str>,
    email: &'a str,
    email_verified: bool,
}

fn write_key_file(path: &Path, der: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("der.tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(der)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

impl DevIssuer {
    /// Loads the P-256 key from `key_path` (PKCS#8 DER), generating and persisting it on
    /// first start (S-13.1).
    pub fn load_or_create(
        key_path: &Path,
        issuer: String,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DevIssuerError> {
        let io = |source| DevIssuerError::Io {
            path: key_path.to_path_buf(),
            source,
        };
        let sk = match std::fs::read(key_path) {
            Ok(der) => p256::SecretKey::from_pkcs8_der(&der)
                .map_err(|e| DevIssuerError::Key(e.to_string()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let sk = loop {
                    let b = ids::random_bytes::<32>()
                        .map_err(|e| DevIssuerError::Key(e.to_string()))?;
                    if let Ok(k) = p256::SecretKey::from_slice(&b) {
                        break k;
                    }
                };
                let der = sk
                    .to_pkcs8_der()
                    .map_err(|e| DevIssuerError::Key(e.to_string()))?;
                write_key_file(key_path, der.as_bytes()).map_err(io)?;
                sk
            }
            Err(e) => return Err(io(e)),
        };
        Self::from_secret(sk, issuer, clock)
    }

    fn from_secret(
        sk: p256::SecretKey,
        issuer: String,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DevIssuerError> {
        let der = sk
            .to_pkcs8_der()
            .map_err(|e| DevIssuerError::Key(e.to_string()))?;
        let sec1 = sk.public_key().to_sec1_bytes();
        if sec1.len() != 65 || sec1[0] != 0x04 {
            return Err(DevIssuerError::Key(
                "expected an uncompressed P-256 point".into(),
            ));
        }
        let x = ids::b64_encode(&sec1[1..33]);
        let y = ids::b64_encode(&sec1[33..65]);
        let decoding = DecodingKey::from_ec_components(&x, &y)
            .map_err(|e| DevIssuerError::Key(e.to_string()))?;
        Ok(DevIssuer {
            issuer,
            kid: kid_for(&sec1),
            x,
            y,
            encoding: EncodingKey::from_ec_der(der.as_bytes()),
            decoding,
            clock,
            codes: Mutex::new(HashMap::new()),
        })
    }

    /// `I = public_url + "/oidc"`.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// The verification key (in-process, S-13.3 step 2).
    pub fn decoding_key(&self) -> &DecodingKey {
        &self.decoding
    }

    /// Signs an ID token for `email` (S-13.1 claims), `exp = now + ttl_secs`.
    pub fn mint(
        &self,
        email: &str,
        client_id: &str,
        email_verified: bool,
        ttl_secs: u64,
        nonce: Option<&str>,
    ) -> Result<String, DevIssuerError> {
        let now = u64::try_from(self.clock.now_ms().div_euclid(1000)).unwrap_or(0);
        let sub = subject_for(email);
        let claims = Claims {
            iss: &self.issuer,
            sub: &sub,
            aud: client_id,
            exp: now.saturating_add(ttl_secs),
            iat: now,
            nonce,
            email,
            email_verified,
        };
        let mut h = Header::new(Algorithm::ES256);
        h.kid = Some(self.kid.clone());
        jsonwebtoken::encode(&h, &claims, &self.encoding)
            .map_err(|e| DevIssuerError::Sign(e.to_string()))
    }

    /// Mints a verified-email token for `client_id` `fsync-test`.
    pub fn mint_test(&self, email: &str) -> Result<String, DevIssuerError> {
        self.mint(email, TEST_CLIENT_ID, true, ID_TOKEN_TTL_SECS, None)
    }

    /// The issuer's JWK set (`/oidc/jwks`).
    pub fn jwks_json(&self) -> serde_json::Value {
        serde_json::json!({
            "keys": [{
                "kty": "EC", "crv": "P-256", "x": self.x, "y": self.y,
                "kid": self.kid, "alg": "ES256", "use": "sig"
            }]
        })
    }

    fn lock_codes(&self) -> std::sync::MutexGuard<'_, HashMap<String, CodeEntry>> {
        match self.codes.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// The `/oidc` routes (mounted by the main router when the issuer is enabled).
    pub fn routes(test_endpoints: bool) -> Router<AppState> {
        let r = Router::new()
            .route("/oidc/.well-known/openid-configuration", get(discovery))
            .route("/oidc/jwks", get(jwks))
            .route(
                "/oidc/authorize",
                get(authorize_form).post(authorize_submit),
            )
            .route("/oidc/token", post(token));
        let r = if test_endpoints {
            r.route("/oidc/test/token", post(test_token))
        } else {
            r
        };
        // The main router disables axum's default limit (routes enforce their own S-7.2
        // limits); the dev issuer's `Form`/`Json` extractors need an explicit one.
        r.layer(axum::extract::DefaultBodyLimit::max(OIDC_MAX_BODY))
    }
}

fn issuer_of(st: &AppState) -> Option<&Arc<DevIssuer>> {
    st.dev_issuer.as_ref()
}

fn not_enabled() -> Response {
    (StatusCode::NOT_FOUND, "dev issuer disabled").into_response()
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

async fn discovery(State(st): State<AppState>, _ip: crate::auth::PublicIp) -> Response {
    let Some(d) = issuer_of(&st) else {
        return not_enabled();
    };
    let i = d.issuer();
    Json(serde_json::json!({
        "issuer": i,
        "authorization_endpoint": format!("{i}/authorize"),
        "token_endpoint": format!("{i}/token"),
        "jwks_uri": format!("{i}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["ES256"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": ["openid", "email", "profile"],
        "grant_types_supported": ["authorization_code"],
        "token_endpoint_auth_methods_supported": ["none"],
        "claims_supported": ["iss", "sub", "aud", "exp", "iat", "nonce", "email", "email_verified"],
    }))
    .into_response()
}

async fn jwks(State(st): State<AppState>, _ip: crate::auth::PublicIp) -> Response {
    let Some(d) = issuer_of(&st) else {
        return not_enabled();
    };
    Json(d.jwks_json()).into_response()
}

/// Parameters of `/oidc/authorize`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct AuthorizeParams {
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    email: Option<String>,
}

/// RFC 7636 `code_verifier` / S256 `code_challenge` alphabet and length.
fn pkce_token_ok(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn line_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 2048 && !s.chars().any(|c| c.is_control() || c == ' ')
}

impl AuthorizeParams {
    fn validate(&self) -> Result<(), &'static str> {
        if self.response_type != "code" {
            return Err("response_type must be code");
        }
        if !line_ok(&self.client_id) {
            return Err("client_id required");
        }
        if !line_ok(&self.redirect_uri) || !self.redirect_uri.contains(':') {
            return Err("redirect_uri must be an absolute URI");
        }
        if self.redirect_uri.contains('#') {
            return Err("redirect_uri must not have a fragment");
        }
        if !self.scope.split(' ').any(|s| s == "openid") {
            return Err("scope must contain openid");
        }
        if self.state.is_empty() || self.state.len() > 2048 {
            return Err("state required");
        }
        if self.code_challenge_method != "S256" {
            return Err("code_challenge_method must be S256");
        }
        if !pkce_token_ok(&self.code_challenge, 43, 43) {
            return Err("code_challenge must be B64(SHA-256(verifier))");
        }
        if self.nonce.as_ref().is_some_and(|n| n.len() > 2048) {
            return Err("nonce too long");
        }
        Ok(())
    }
}

fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

/// Percent-encodes everything outside RFC 3986 unreserved.
pub fn percent_encode(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn bad_request(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("invalid authorization request: {msg}\n"),
    )
        .into_response()
}

async fn authorize_form(
    State(st): State<AppState>,
    _ip: crate::auth::PublicIp,
    q: Result<Query<AuthorizeParams>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if issuer_of(&st).is_none() {
        return not_enabled();
    }
    let Ok(Query(p)) = q else {
        return bad_request("malformed query");
    };
    if let Err(m) = p.validate() {
        return bad_request(m);
    }
    let hidden = |name: &str, v: &str| {
        format!(
            "<input type=\"hidden\" name=\"{name}\" value=\"{}\">\n",
            html_escape(v)
        )
    };
    let mut fields = String::new();
    fields.push_str(&hidden("response_type", &p.response_type));
    fields.push_str(&hidden("client_id", &p.client_id));
    fields.push_str(&hidden("redirect_uri", &p.redirect_uri));
    fields.push_str(&hidden("scope", &p.scope));
    fields.push_str(&hidden("state", &p.state));
    if let Some(n) = &p.nonce {
        fields.push_str(&hidden("nonce", n));
    }
    fields.push_str(&hidden("code_challenge", &p.code_challenge));
    fields.push_str(&hidden("code_challenge_method", &p.code_challenge_method));
    let page = format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>Sync dev sign-in</title></head>\n\
         <body><h1>Sync development sign-in</h1>\n\
         <p>This issuer is for development only: anyone can sign in as any email.</p>\n\
         <form method=\"post\" action=\"{}/authorize\">\n{fields}\
         <label>Email <input type=\"email\" name=\"email\" required autofocus></label>\n\
         <button type=\"submit\">Sign in</button>\n</form></body></html>\n",
        html_escape(issuer_of(&st).map(|d| d.issuer()).unwrap_or(""))
    );
    no_store(Html(page).into_response())
}

async fn authorize_submit(
    State(st): State<AppState>,
    _ip: crate::auth::PublicIp,
    f: Result<Form<AuthorizeParams>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Some(d) = issuer_of(&st) else {
        return not_enabled();
    };
    let Ok(Form(p)) = f else {
        return bad_request("malformed form");
    };
    if let Err(m) = p.validate() {
        return bad_request(m);
    }
    let email = p.email.as_deref().map(str::trim).unwrap_or("");
    if email.is_empty() || !email.contains('@') || email.len() > 254 || !line_ok(email) {
        return bad_request("email required");
    }
    let Ok(raw) = ids::random_bytes::<32>() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "randomness").into_response();
    };
    let code = ids::b64_encode(&raw);
    let now = d.clock.now_ms();
    {
        let mut codes = d.lock_codes();
        codes.retain(|_, c| c.expires_ms > now);
        codes.insert(
            code.clone(),
            CodeEntry {
                client_id: p.client_id.clone(),
                redirect_uri: p.redirect_uri.clone(),
                code_challenge: p.code_challenge.clone(),
                nonce: p.nonce.clone(),
                email: email.to_ascii_lowercase(),
                sub: subject_for(email),
                expires_ms: now + CODE_TTL_MS,
            },
        );
    }
    let sep = if p.redirect_uri.contains('?') {
        '&'
    } else {
        '?'
    };
    let location = format!(
        "{}{sep}code={}&state={}",
        p.redirect_uri,
        percent_encode(&code),
        percent_encode(&p.state)
    );
    let Ok(loc) = HeaderValue::from_str(&location) else {
        return bad_request("redirect_uri");
    };
    let mut r = StatusCode::FOUND.into_response();
    r.headers_mut().insert(header::LOCATION, loc);
    no_store(r)
}

#[derive(Debug, Default, Deserialize)]
struct TokenParams {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    code_verifier: String,
}

fn oauth_error(code: &str) -> Response {
    no_store(
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": code })),
        )
            .into_response(),
    )
}

/// `B64(SHA-256(code_verifier))` (RFC 7636 S256).
pub fn pkce_challenge(verifier: &str) -> String {
    ids::b64_encode(&sha2::Sha256::digest(verifier.as_bytes()))
}

async fn token(
    State(st): State<AppState>,
    _ip: crate::auth::PublicIp,
    f: Result<Form<TokenParams>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Some(d) = issuer_of(&st) else {
        return not_enabled();
    };
    let Ok(Form(p)) = f else {
        return oauth_error("invalid_request");
    };
    if p.grant_type != "authorization_code" {
        return oauth_error("unsupported_grant_type");
    }
    // Single use: removed whatever the outcome.
    let entry = d.lock_codes().remove(&p.code);
    let now = d.clock.now_ms();
    let Some(c) = entry else {
        return oauth_error("invalid_grant");
    };
    let challenge_ok = pkce_token_ok(&p.code_verifier, 43, 128)
        && fsync_crypto::hash::ct_eq(
            pkce_challenge(&p.code_verifier).as_bytes(),
            c.code_challenge.as_bytes(),
        );
    if c.expires_ms <= now
        || c.client_id != p.client_id
        || c.redirect_uri != p.redirect_uri
        || !challenge_ok
    {
        return oauth_error("invalid_grant");
    }
    debug_assert_eq!(c.sub, subject_for(&c.email));
    let Ok(id_token) = d.mint(
        &c.email,
        &c.client_id,
        true,
        ID_TOKEN_TTL_SECS,
        c.nonce.as_deref(),
    ) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "signing failed").into_response();
    };
    let Ok(access) = ids::random_bytes::<32>() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "randomness").into_response();
    };
    no_store(
        Json(serde_json::json!({
            "access_token": ids::b64_encode(&access),
            "token_type": "Bearer",
            "expires_in": ID_TOKEN_TTL_SECS,
            "id_token": id_token,
            "scope": "openid email",
        }))
        .into_response(),
    )
}

#[derive(Debug, Deserialize)]
struct TestTokenRequest {
    email: String,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

async fn test_token(
    State(st): State<AppState>,
    _ip: crate::auth::PublicIp,
    j: Result<Json<TestTokenRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Some(d) = issuer_of(&st) else {
        return not_enabled();
    };
    let Ok(Json(r)) = j else {
        return oauth_error("invalid_request");
    };
    if r.email.is_empty() {
        return oauth_error("invalid_request");
    }
    match d.mint(
        &r.email,
        r.client_id.as_deref().unwrap_or(TEST_CLIENT_ID),
        r.email_verified.unwrap_or(true),
        r.ttl_secs.unwrap_or(ID_TOKEN_TTL_SECS),
        None,
    ) {
        Ok(t) => Json(serde_json::json!({ "id_token": t })).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "signing failed").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    /// server.md S-13.1: the key is generated once, persisted as PKCS#8 DER and reloaded
    /// with the same kid; sub and kid derivations.
    #[test]
    fn key_persists_and_derivations() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("oidc-es256.der");
        let clock = ManualClock::new(1_700_000_000_000);
        let a = DevIssuer::load_or_create(&p, "http://x/oidc".into(), clock.clone()).unwrap();
        let b = DevIssuer::load_or_create(&p, "http://x/oidc".into(), clock.clone()).unwrap();
        assert_eq!(a.kid(), b.kid());
        assert_eq!(a.kid().len(), 16);
        assert_eq!(
            subject_for("Alice@Example.org"),
            subject_for("alice@example.org")
        );
        assert_eq!(subject_for("a@b").len(), 2 + 24);
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        std::fs::write(&p, b"garbage").unwrap();
        assert!(DevIssuer::load_or_create(&p, "http://x/oidc".into(), clock).is_err());
    }

    #[test]
    fn authorize_validation() {
        let ok = AuthorizeParams {
            response_type: "code".into(),
            client_id: "c".into(),
            redirect_uri: "http://127.0.0.1/cb".into(),
            scope: "openid email".into(),
            state: "s".into(),
            nonce: None,
            code_challenge: pkce_challenge(&"v".repeat(43)),
            code_challenge_method: "S256".into(),
            email: None,
        };
        assert!(ok.validate().is_ok());
        let mut p = ok.clone();
        p.code_challenge_method = "plain".into();
        assert!(p.validate().is_err());
        let mut p = ok.clone();
        p.scope = "email".into();
        assert!(p.validate().is_err());
        let mut p = ok.clone();
        p.redirect_uri = "nocolon".into();
        assert!(p.validate().is_err());
        let mut p = ok;
        p.code_challenge = "short".into();
        assert!(p.validate().is_err());
        assert_eq!(percent_encode("a b&c"), "a%20b%26c");
        assert_eq!(html_escape("<\"&'>"), "&lt;&quot;&amp;&#39;&gt;");
    }
}
