//! Server-side authorization code client. Discovery and the JWKS use the
//! same bounded, redirect-free transport as the token exchange.
use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use fsync_server::{Config, Ms, VerifiedIdentity};
use openidconnect::{
    AccessTokenHash, AuthType, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    EndpointMaybeSet, EndpointNotSet, EndpointSet, HttpRequest, HttpResponse, IssuerUrl, Nonce,
    OAuth2TokenResponse, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
    core::{
        CoreAuthenticationFlow, CoreClient, CoreClientAuthMethod, CoreIdToken, CoreIdTokenClaims,
        CoreJwsSigningAlgorithm as Alg, CoreProviderMetadata,
    },
};
use serde::Deserialize;
use std::collections::BTreeMap;
use tokio::sync::Mutex;
use url::Url;

use super::{Denied, INVALID, UNAVAILABLE};
use crate::Failure;

type Client = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const CACHE: Duration = Duration::from_secs(300);

pub(super) struct Provider {
    pub name: String,
    pub issuer: IssuerUrl,
    pub open: bool,
    id: ClientId,
    secret: Option<ClientSecret>,
    callback: RedirectUrl,
    allow_http: bool,
    http: reqwest::Client,
    pub native_ids: Vec<String>,
    cache: Mutex<Option<(Instant, Arc<Clients>)>>,
}

struct Clients {
    browser: Arc<Client>,
    native: BTreeMap<String, Client>,
}

pub(super) struct Challenge {
    client: Arc<Client>,
    nonce: Nonce,
    verifier: PkceCodeVerifier,
}

// Select a configured verifier from the untrusted audience. Only use
// claims after the OpenID library has checked the signature and audience.
#[derive(Deserialize)]
struct Extra {
    aud: serde_json::Value,
    nbf: Option<i64>,
}

impl Extra {
    fn parse(token: &str) -> Result<Self, Denied> {
        let payload = token.split('.').nth(1).ok_or(INVALID)?;
        let bytes = fsync_server::ids::b64_decode(payload).map_err(|_| INVALID)?;
        serde_json::from_slice(&bytes).map_err(|_| INVALID)
    }
    fn audience(&self) -> Result<&str, Denied> {
        match &self.aud {
            serde_json::Value::String(id) => Ok(id),
            serde_json::Value::Array(ids) if ids.len() == 1 => ids[0].as_str().ok_or(INVALID),
            _ => Err(INVALID),
        }
    }
}

fn allowed_endpoint(url: &Url, allow_http: bool) -> bool {
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return false,
    };
    (url.scheme() == "https" || (allow_http && url.scheme() == "http" && loopback))
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

impl Provider {
    pub fn load(cfg: &Config, issuer: String) -> Result<Self, Failure> {
        use std::env::var;
        let issuer = IssuerUrl::new(issuer).map_err(|_| "Invalid FSYNC_OIDC_ISSUER")?;
        if !allowed_endpoint(issuer.url(), cfg.public_url_is_loopback())
            || issuer.url().query().is_some()
        {
            return Err("FSYNC_OIDC_ISSUER must be an HTTPS issuer URL without credentials, a query or a fragment. HTTP is limited to loopback development.".into());
        }
        let name = var("FSYNC_OIDC_NAME").unwrap_or_else(|_| "Single sign-on".into());
        if name.trim().is_empty() || name.len() > 80 || name.chars().any(char::is_control) {
            return Err("Set FSYNC_OIDC_NAME to a short display name".into());
        }
        let id = var("FSYNC_OIDC_CLIENT_ID").map_err(|_| "Missing FSYNC_OIDC_CLIENT_ID")?;
        if id.is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
            return Err("Invalid FSYNC_OIDC_CLIENT_ID".into());
        }
        let secret = std::env::var_os("FSYNC_OIDC_CLIENT_SECRET_FILE")
            .map(|path| {
                let text = zeroize::Zeroizing::new(
                    std::fs::read_to_string(path)
                        .map_err(|_| "Cannot read FSYNC_OIDC_CLIENT_SECRET_FILE")?,
                );
                let key = text.trim_end_matches(['\n', '\r']);
                if key.is_empty() || key.chars().any(char::is_control) {
                    return Err("Invalid OIDC client secret");
                }
                Ok(ClientSecret::new(key.to_owned()))
            })
            .transpose()?;
        let open = match var("FSYNC_OIDC_REGISTRATION").as_deref() {
            Ok("open") => true,
            Ok("invite") | Err(std::env::VarError::NotPresent) => false,
            _ => return Err("FSYNC_OIDC_REGISTRATION must be invite or open".into()),
        };
        let mut native_ids = Vec::new();
        if let Some(value) = std::env::var_os("FSYNC_OIDC_SYNC_CLIENT_IDS") {
            let value = value
                .into_string()
                .map_err(|_| "Invalid FSYNC_OIDC_SYNC_CLIENT_IDS")?;
            for app in value.split(',').map(str::trim) {
                if app.is_empty()
                    || app.len() > 256
                    || app.chars().any(char::is_control)
                    || app == id
                    || app == "drive-web"
                    || native_ids.iter().any(|s| s == app)
                    || native_ids.len() >= 32
                {
                    return Err("Use up to 32 distinct Sync client IDs, separate from the Drive browser client".into());
                }
                native_ids.push(app.to_owned());
            }
        }
        let mut http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(12))
            .user_agent("Sync OIDC");
        if let Some(path) = std::env::var_os("FSYNC_OIDC_CA_FILE") {
            let pem = std::fs::read(path).map_err(|_| "Cannot read FSYNC_OIDC_CA_FILE")?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| "Invalid OIDC CA bundle")?;
            if certs.is_empty() {
                return Err("Empty OIDC CA bundle".into());
            }
            http = http.tls_certs_merge(certs);
        }
        let allow_http = issuer.url().scheme() == "http";
        Ok(Self {
            name,
            native_ids,
            issuer,
            open,
            id: ClientId::new(id),
            secret,
            callback: RedirectUrl::new(format!("{}/drive/oidc/callback", cfg.public_url))?,
            allow_http,
            http: http
                .build()
                .map_err(|_| "Cannot create OIDC HTTPS client")?,
            cache: Mutex::new(None),
        })
    }

    async fn send(
        http: reqwest::Client,
        allow_http: bool,
        request: HttpRequest,
    ) -> Result<HttpResponse, io::Error> {
        let reject = || io::Error::other("Invalid identity provider response");
        let (parts, body) = request.into_parts();
        let url = Url::parse(&parts.uri.to_string()).map_err(|_| reject())?;
        if !allowed_endpoint(&url, allow_http) {
            return Err(reject());
        }
        let mut response = http
            .request(parts.method, url)
            .headers(parts.headers)
            .body(body)
            .send()
            .await
            .map_err(|_| reject())?;
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            return Err(reject());
        }
        let mut result = axum::http::Response::builder().status(response.status());
        *result.headers_mut().ok_or_else(reject)? = response.headers().clone();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| reject())? {
            if body.len() + chunk.len() > MAX_RESPONSE {
                return Err(reject());
            }
            body.extend_from_slice(&chunk);
        }
        result.body(body).map_err(|_| reject())
    }

    async fn clients(&self) -> Result<Arc<Clients>, Denied> {
        let mut cache = self.cache.lock().await;
        if let Some((when, client)) = cache.as_ref()
            && when.elapsed() < CACHE
        {
            return Ok(client.clone());
        }
        let metadata = CoreProviderMetadata::discover_async(self.issuer.clone(), &|r| {
            Self::send(self.http.clone(), self.allow_http, r)
        })
        .await
        .map_err(|_| UNAVAILABLE)?;
        if metadata.issuer().as_str() != self.issuer.as_str()
            || !allowed_endpoint(metadata.authorization_endpoint().url(), self.allow_http)
            || !metadata
                .token_endpoint()
                .is_some_and(|e| allowed_endpoint(e.url(), self.allow_http))
        {
            return Err(UNAVAILABLE);
        }
        let algs: Vec<_> = metadata
            .id_token_signing_alg_values_supported()
            .iter()
            .filter(|a| {
                matches!(
                    a,
                    Alg::RsaSsaPkcs1V15Sha256
                        | Alg::RsaSsaPkcs1V15Sha384
                        | Alg::RsaSsaPkcs1V15Sha512
                        | Alg::RsaSsaPssSha256
                        | Alg::RsaSsaPssSha384
                        | Alg::RsaSsaPssSha512
                        | Alg::EcdsaP256Sha256
                        | Alg::EcdsaP384Sha384
                        | Alg::EdDsa
                )
            })
            .cloned()
            .collect();
        if algs.is_empty() {
            return Err(UNAVAILABLE);
        }
        let post = self.secret.is_none()
            || metadata
                .token_endpoint_auth_methods_supported()
                .is_some_and(|m| {
                    !m.contains(&CoreClientAuthMethod::ClientSecretBasic)
                        && m.contains(&CoreClientAuthMethod::ClientSecretPost)
                });
        let metadata = metadata.set_id_token_signing_alg_values_supported(algs);
        let native = self
            .native_ids
            .iter()
            .map(|app| {
                (
                    app.clone(),
                    CoreClient::from_provider_metadata(
                        metadata.clone(),
                        ClientId::new(app.clone()),
                        None,
                    ),
                )
            })
            .collect();
        let client =
            CoreClient::from_provider_metadata(metadata, self.id.clone(), self.secret.clone())
                .set_auth_type(if post {
                    AuthType::RequestBody
                } else {
                    AuthType::BasicAuth
                })
                .set_redirect_uri(self.callback.clone());
        let clients = Arc::new(Clients {
            browser: Arc::new(client),
            native,
        });
        *cache = Some((Instant::now(), clients.clone()));
        Ok(clients)
    }

    pub async fn native(&self, raw: &str, now: Ms) -> Result<VerifiedIdentity, Denied> {
        if self.native_ids.is_empty() || raw.len() > 16 * 1024 {
            return Err(INVALID);
        }
        let extra = Extra::parse(raw)?;
        let audience = extra.audience()?;
        if !self.native_ids.iter().any(|id| id == audience) {
            return Err(INVALID);
        }
        let clients = self.clients().await?;
        let client = clients.native.get(audience).ok_or(INVALID)?;
        let id = raw.parse::<CoreIdToken>().map_err(|_| INVALID)?;
        // As the resource server we didn't originate this native OAuth flow.
        // The native client verifies its own authorization response and nonce.
        let claims = id
            .claims(&client.id_token_verifier(), |_: Option<&Nonce>| Ok(()))
            .map_err(|_| INVALID)?;
        Self::identity(claims, &extra, client.client_id(), now)
    }

    pub async fn begin(&self) -> Result<(Url, String, Challenge), Denied> {
        let client = self.clients().await?.browser.clone();
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, state, nonce) = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .set_pkce_challenge(challenge)
            .add_scope(Scope::new("email".into()))
            .url();
        Ok((
            url,
            state.secret().to_owned(),
            Challenge {
                client,
                nonce,
                verifier,
            },
        ))
    }

    pub async fn exchange(
        &self,
        challenge: Challenge,
        code: String,
        created: Ms,
        now: Ms,
    ) -> Result<VerifiedIdentity, Denied> {
        let tokens = challenge
            .client
            .exchange_code(AuthorizationCode::new(code))
            .map_err(|_| UNAVAILABLE)?
            .set_pkce_verifier(challenge.verifier)
            .request_async(&|r| Self::send(self.http.clone(), self.allow_http, r))
            .await
            .map_err(|_| INVALID)?;
        let id = tokens.id_token().ok_or(INVALID)?;
        let verifier = challenge.client.id_token_verifier();
        let claims = id
            .claims(&verifier, &challenge.nonce)
            .map_err(|_| INVALID)?;
        if claims.issue_time().timestamp_millis() < created - 60_000 {
            return Err(INVALID);
        }
        if let Some(expected) = claims.access_token_hash() {
            let actual = AccessTokenHash::from_token(
                tokens.access_token(),
                id.signing_alg().map_err(|_| INVALID)?,
                id.signing_key(&verifier).map_err(|_| INVALID)?,
            )
            .map_err(|_| INVALID)?;
            if &actual != expected {
                return Err(INVALID);
            }
        }
        Self::identity(claims, &Extra::parse(&id.to_string())?, &self.id, now)
    }

    fn identity(
        claims: &CoreIdTokenClaims,
        extra: &Extra,
        client: &ClientId,
        now: Ms,
    ) -> Result<VerifiedIdentity, Denied> {
        let issued = claims.issue_time().timestamp_millis();
        let expires = claims.expiration().timestamp_millis();
        if claims
            .authorized_party()
            .is_some_and(|party| party != client)
            || extra.audience()? != client.as_str()
            || extra
                .nbf
                .is_some_and(|n| n.saturating_mul(1000) > now + 60_000)
            || claims.audiences().len() != 1
            || issued > now + 60_000
            || issued >= expires
            || expires <= now
        {
            return Err(INVALID);
        }
        let subject = claims.subject().as_str().to_owned();
        if subject.is_empty() || subject.len() > 255 || subject.chars().any(char::is_control) {
            return Err(INVALID);
        }
        // Do not let a provider assert the reserved local account suffix.
        let email = claims
            .email()
            .filter(|_| claims.email_verified() == Some(true))
            .map(|v| v.as_str().to_owned())
            .filter(|v| {
                v.len() <= 254
                    && v.contains('@')
                    && !v.chars().any(|c| c.is_control() || c.is_whitespace())
                    && !v.to_ascii_lowercase().ends_with("@drive.invalid")
            });
        Ok(VerifiedIdentity {
            issuer: claims.issuer().as_str().to_owned(),
            subject,
            email,
            issued_ms: issued,
            exp_ms: expires,
            audiences: vec![client.as_str().to_owned()],
            azp: claims.authorized_party().map(|v| v.as_str().to_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_tls_except_for_explicit_local_development() {
        for rejected in [
            "http://id.example",
            "http://127.0.0.1.example",
            "https://user@example.com",
            "https://id.example/#bad",
            "file:///tmp",
        ] {
            assert!(!allowed_endpoint(&Url::parse(rejected).unwrap(), true));
        }
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            let local = Url::parse(&format!("http://{host}/issuer")).unwrap();
            assert!(allowed_endpoint(&local, true));
            assert!(!allowed_endpoint(&local, false));
        }
        assert!(allowed_endpoint(
            &Url::parse("https://auth.example/realms/main").unwrap(),
            false
        ));
    }
}
