//! Shared OIDC authorization-code client. The caller pins one issuer,
//! holds the state for one login and delivers its callback to this client.
//! Discovery, JWKS and the token exchange use bounded, redirect-free HTTP.
#![forbid(unsafe_code)]
use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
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

use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    Invalid,
}
use Error::{Invalid as INVALID, Unavailable as UNAVAILABLE};

/// Claims checked against the selected client ID, issuer, clock and key set.
pub struct Identity {
    pub issuer: String,
    pub subject: String,
    /// Only an address whose ownership was verified by the issuer.
    pub email: Option<String>,
    /// For labeled display only. Never an identity, recipient or grant.
    pub unverified_email: Option<String>,
    pub issued_ms: i64,
    pub exp_ms: i64,
    pub audience: String,
    pub azp: Option<String>,
}

/// Only native clients forward the signed token. Drive uses the identity and
/// drops the grant before returning its separate browser credential.
pub struct Grant {
    pub identity: Identity,
    pub id_token: Zeroizing<String>,
}

impl Grant {
    /// An optional array on the same signed ID token checked by `exchange`.
    /// A string, object or partially valid array cannot confer membership.
    pub fn string_list(&self, claim: &str) -> Result<Vec<String>, Error> {
        let payload = self.id_token.split('.').nth(1).ok_or(INVALID)?;
        let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| INVALID)?;
        let mut claims: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        match claims.remove(claim) {
            Some(value) => serde_json::from_value(value).map_err(|_| INVALID),
            None => Ok(Vec::new()),
        }
    }
}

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

/// One relying party. Additional audiences are only for a Sync host
/// accepting native applications that perform their own login.
pub struct Settings {
    pub issuer: String,
    pub allow_loopback_http: bool,
    pub client_id: String,
    pub client_secret: Option<Zeroizing<String>>,
    pub callback: String,
    pub ca_bundle: Option<Vec<u8>>,
    pub native_ids: Vec<String>,
}

pub struct Provider {
    issuer: IssuerUrl,
    id: ClientId,
    secret: Option<ClientSecret>,
    callback: RedirectUrl,
    allow_http: bool,
    http: reqwest::Client,
    native_ids: Vec<String>,
    cache: Mutex<Option<(Instant, Arc<Clients>)>>,
}

struct Clients {
    browser: Arc<Client>,
    native: BTreeMap<String, Client>,
}

pub struct Challenge {
    client: Arc<Client>,
    nonce: Nonce,
    verifier: PkceCodeVerifier,
}

impl Challenge {
    /// Export only the single-use nonce and PKCE verifier for a protected,
    /// short-lived handoff to another instance of the same relying party.
    /// The caller must encrypt the result before storing it.
    pub fn suspend(self) -> Result<Zeroizing<Vec<u8>>, Error> {
        serde_json::to_vec(&(self.nonce.secret(), self.verifier.secret()))
            .map(Zeroizing::new)
            .map_err(|_| INVALID)
    }
}

// Select a configured verifier from the untrusted audience. Only use
// claims after the OpenID library has checked the signature and audience.
#[derive(Deserialize)]
struct Extra {
    aud: serde_json::Value,
    nbf: Option<i64>,
}

impl Extra {
    fn parse(token: &str) -> Result<Self, Error> {
        let payload = token.split('.').nth(1).ok_or(INVALID)?;
        let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| INVALID)?;
        serde_json::from_slice(&bytes).map_err(|_| INVALID)
    }
    fn audience(&self) -> Result<&str, Error> {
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
    pub fn new(settings: Settings) -> Result<Self, &'static str> {
        let issuer = IssuerUrl::new(settings.issuer).map_err(|_| "Invalid OIDC issuer")?;
        if !allowed_endpoint(issuer.url(), settings.allow_loopback_http)
            || issuer.url().query().is_some()
        {
            return Err(
                "Use an HTTPS issuer without a query, fragment or credentials. HTTP is limited to loopback development.",
            );
        }
        let id = settings.client_id;
        if id.trim().is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
            return Err("Invalid OIDC client ID");
        }
        let callback =
            RedirectUrl::new(settings.callback).map_err(|_| "Invalid OIDC redirect URI")?;
        // Native applications receive the callback on loopback, even for
        // HTTPS issuers. Drive checks its public origin before configuration.
        if !allowed_endpoint(callback.url(), true) || callback.url().query().is_some() {
            return Err("Invalid OIDC redirect URI");
        }
        let secret = settings
            .client_secret
            .map(|s| ClientSecret::new(s.to_string()));
        let mut http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(12))
            .user_agent("Sync OIDC");
        if let Some(pem) = settings.ca_bundle {
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| "Invalid OIDC CA bundle")?;
            if certs.is_empty() {
                return Err("Empty OIDC CA bundle");
            }
            http = http.tls_certs_merge(certs);
        }
        let allow_http = issuer.url().scheme() == "http";
        Ok(Self {
            native_ids: settings.native_ids,
            issuer,
            id: ClientId::new(id),
            secret,
            callback,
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
        let mut result = http::Response::builder().status(response.status());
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

    async fn clients(&self) -> Result<Arc<Clients>, Error> {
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

    /// Verify an ID token from one of the explicitly configured native clients.
    pub async fn native(&self, raw: &str, now: i64) -> Result<Identity, Error> {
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

    /// Use a fresh authorization when the Sync server requires it.
    pub async fn begin(&self, fresh: bool) -> Result<(Url, String, Challenge), Error> {
        self.begin_with_scope(fresh, None).await
    }

    /// An operator login can additionally request the provider's group scope.
    pub async fn begin_with_scope(
        &self,
        fresh: bool,
        scope: Option<&str>,
    ) -> Result<(Url, String, Challenge), Error> {
        let client = self.clients().await?.browser.clone();
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let request = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .set_pkce_challenge(challenge)
            .add_scope(Scope::new("email".into()));
        let request = if let Some(scope) = scope {
            request.add_scope(Scope::new(scope.into()))
        } else {
            request
        };
        let request = if fresh {
            request.add_extra_param("prompt", "login")
        } else {
            request
        };
        let (url, state, nonce) = request.url();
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

    /// Resume a decrypted challenge. The caller binds the encrypted state to
    /// this issuer, client and callback, and consumes it before this call.
    /// Discovery, TLS and client credentials come from local configuration.
    pub async fn resume(&self, pending: &[u8]) -> Result<Challenge, Error> {
        let (nonce, verifier): (String, String) =
            serde_json::from_slice(pending).map_err(|_| INVALID)?;
        Ok(Challenge {
            client: self.clients().await?.browser.clone(),
            nonce: Nonce::new(nonce),
            verifier: PkceCodeVerifier::new(verifier),
        })
    }

    pub async fn exchange(
        &self,
        challenge: Challenge,
        code: String,
        created: i64,
        now: i64,
    ) -> Result<Grant, Error> {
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
        let id_token = Zeroizing::new(id.to_string());
        let identity = Self::identity(claims, &Extra::parse(&id_token)?, &self.id, now)?;
        Ok(Grant { identity, id_token })
    }

    fn identity(
        claims: &CoreIdTokenClaims,
        extra: &Extra,
        client: &ClientId,
        now: i64,
    ) -> Result<Identity, Error> {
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

        let email = claims.email().map(|v| v.as_str().to_owned()).filter(|v| {
            v.len() <= 254
                && v.contains('@')
                && !v.chars().any(|c| c.is_control() || c.is_whitespace())
        });
        let (email, unverified_email) = if claims.email_verified() == Some(true) {
            (email, None)
        } else {
            (None, email)
        };
        Ok(Identity {
            unverified_email,
            issuer: claims.issuer().as_str().to_owned(),
            subject,
            email,
            issued_ms: issued,
            exp_ms: expires,
            audience: client.as_str().to_owned(),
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
