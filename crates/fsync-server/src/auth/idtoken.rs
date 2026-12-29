//! ID token verification (server.md S-13.3).
//!
//! ID tokens are inputs to the ID-token-level calls only; the instance never accepts them
//! as session credentials (spec 14.2). [`JwksVerifier`] accepts the configured issuers
//! (keys from their discovery `jwks_uri`, cached 1 h, one refetch per 60 s on an unknown
//! `kid`) and the in-process dev issuer. While an issuer does not answer, its cached keys
//! stay in use for up to [`JWKS_STALE_MAX`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::Value;

use crate::blob::BoxFut;
use crate::clock::Ms;
use crate::config::{OidcConfig, OidcIssuer};
use crate::ids::b64_decode;
use crate::oidc_dev::DevIssuer;

/// JWKS cache lifetime (S-13.3).
pub const JWKS_TTL: Duration = Duration::from_secs(3600);
/// At most one refetch per issuer per this interval on an unknown `kid` (S-13.3).
pub const JWKS_REFETCH_MIN: Duration = Duration::from_secs(60);
/// Cached keys no longer count after this, even if the issuer cannot be reached. Bounds how
/// long a key that the issuer withdrew meanwhile is still accepted.
pub const JWKS_STALE_MAX: Duration = Duration::from_secs(6 * 3600);
/// After a failed fetch, requests fail or use older keys at once for this long.
pub const JWKS_RETRY: Duration = Duration::from_secs(10);
/// Allowed clock skew for `exp` / `iat` (S-13.3 step 3).
pub const SKEW_MS: Ms = 60_000;

#[path = "identity.rs"]
mod identity;
pub use identity::*;

/// Algorithms accepted (S-13.3 step 1).
pub const ACCEPTED_ALGS: &[Algorithm] = &[
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::RS256,
    Algorithm::PS256,
    Algorithm::EdDSA,
];

#[derive(Deserialize)]
struct Claims {
    sub: String,
    exp: u64,
    iat: u64,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<Value>,
    #[serde(default)]
    aud: Option<Value>,
    #[serde(default)]
    azp: Option<String>,
}

struct JwksEntry {
    keys: JwkSet,
    fetched: Instant,
    last_refetch: Option<Instant>,
}

/// What is known about one issuer.
#[derive(Default)]
struct IssuerKeys {
    jwks: Option<JwksEntry>,
    failed: Option<Instant>,
}

enum Cached {
    Key(DecodingKey),
    /// Too old to use without asking the issuer.
    Stale(DecodingKey),
    /// A fresh set without this key.
    Unknown,
    Missing,
}

/// Configured issuers plus the in-process dev issuer.
pub struct JwksVerifier {
    issuers: Vec<OidcIssuer>,
    dev: Option<Arc<DevIssuer>>,
    http: reqwest::Client,
    cache: std::sync::Mutex<HashMap<String, IssuerKeys>>,
    fetch_locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl JwksVerifier {
    pub fn new(cfg: &OidcConfig, dev: Option<Arc<DevIssuer>>) -> Result<Self, IdTokenError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("fsync-server")
            .build()
            .map_err(|e| IdTokenError::Fetch(e.to_string()))?;
        Ok(JwksVerifier {
            issuers: cfg.issuers.clone(),
            dev,
            http,
            cache: std::sync::Mutex::new(HashMap::new()),
            fetch_locks: std::sync::Mutex::new(HashMap::new()),
        })
    }

    async fn fetch_jwks(&self, issuer: &str) -> Result<JwkSet, IdTokenError> {
        let disc_url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let disc: Value = self
            .http
            .get(&disc_url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| IdTokenError::Fetch(e.to_string()))?
            .json()
            .await
            .map_err(|e| IdTokenError::Fetch(e.to_string()))?;
        if disc.get("issuer").and_then(Value::as_str) != Some(issuer) {
            return Err(IdTokenError::Fetch("discovery issuer mismatch".into()));
        }
        let jwks_uri = disc
            .get("jwks_uri")
            .and_then(Value::as_str)
            .ok_or_else(|| IdTokenError::Fetch("discovery has no jwks_uri".into()))?;
        self.http
            .get(jwks_uri)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| IdTokenError::Fetch(e.to_string()))?
            .json::<JwkSet>()
            .await
            .map_err(|e| IdTokenError::Fetch(e.to_string()))
    }

    /// The per-issuer fetch lock (single-flight: concurrent misses on one issuer wait for
    /// one fetch; other issuers are unaffected).
    fn fetch_lock(&self, issuer: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut g = match self.fetch_locks.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.entry(issuer.to_string()).or_default().clone()
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, IssuerKeys>> {
        match self.cache.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// The key for `(issuer, kid)`, fetching or refetching JWKS per S-13.3 step 2. No
    /// lock shared between issuers is held across a network fetch.
    async fn key_for(&self, issuer: &str, kid: Option<&str>) -> Result<DecodingKey, IdTokenError> {
        let pick = |set: &JwkSet| -> Option<DecodingKey> {
            let jwk = match kid {
                Some(k) => set.find(k)?,
                None if set.keys.len() == 1 => &set.keys[0],
                None => return None,
            };
            DecodingKey::from_jwk(jwk).ok()
        };
        let lookup = || {
            let cache = self.lock_cache();
            let Some(set) = cache.get(issuer).and_then(|e| e.jwks.as_ref()) else {
                return Cached::Missing;
            };
            let age = set.fetched.elapsed();
            match pick(&set.keys) {
                Some(k) if age < JWKS_TTL => Cached::Key(k),
                Some(k) if age < JWKS_STALE_MAX => Cached::Stale(k),
                None if age < JWKS_TTL => Cached::Unknown,
                _ => Cached::Missing,
            }
        };
        // Fast path: a fresh cached set holding the key.
        let cached = lookup();
        if let Cached::Key(k) = cached {
            return Ok(k);
        }
        let flock = self.fetch_lock(issuer);
        let _fetching = match (flock.try_lock(), cached) {
            (Ok(guard), _) => guard,
            // One request is asking the issuer. The others need not wait for the answer.
            (Err(_), Cached::Stale(k)) => return Ok(k),
            (Err(_), _) => flock.lock().await,
        };
        // Re-check: another caller may have fetched, or failed to, while we waited.
        let cached = lookup();
        if let Cached::Key(k) = cached {
            return Ok(k);
        }
        {
            let mut cache = self.lock_cache();
            let entry = cache.entry(issuer.to_string()).or_default();
            if entry.failed.is_some_and(|t| t.elapsed() < JWKS_RETRY) {
                return match cached {
                    Cached::Stale(k) => Ok(k),
                    _ => Err(IdTokenError::Fetch("the last attempt failed".into())),
                };
            }
            // Unknown kid in a fresh set: one refetch, at most once per 60 s per issuer.
            if let (Cached::Unknown, Some(set)) = (&cached, &mut entry.jwks) {
                if set
                    .last_refetch
                    .is_some_and(|t| t.elapsed() < JWKS_REFETCH_MIN)
                {
                    return Err(IdTokenError::UnknownKey);
                }
                set.last_refetch = Some(Instant::now());
            }
        }
        let fetched = self.fetch_jwks(issuer).await;
        let mut cache = self.lock_cache();
        let entry = cache.entry(issuer.to_string()).or_default();
        match fetched {
            Ok(keys) => {
                let key = pick(&keys);
                let last_refetch = entry.jwks.as_ref().and_then(|e| e.last_refetch);
                entry.failed = None;
                entry.jwks = Some(JwksEntry {
                    keys,
                    fetched: Instant::now(),
                    last_refetch,
                });
                key.ok_or(IdTokenError::UnknownKey)
            }
            Err(e) => {
                entry.failed = Some(Instant::now());
                if let Some(set) = &mut entry.jwks {
                    // Not an answer about the key: ask again after the pause.
                    set.last_refetch = None;
                }
                match cached {
                    Cached::Stale(k) => {
                        tracing::warn!(issuer, "using cached issuer keys: {e}");
                        Ok(k)
                    }
                    _ => Err(e),
                }
            }
        }
    }

    async fn verify_inner(&self, token: &str, now: Ms) -> Result<VerifiedIdentity, IdTokenError> {
        // Step 1: header, algorithm, unverified `iss` (only to select the issuer).
        let header = jsonwebtoken::decode_header(token).map_err(|_| IdTokenError::Malformed)?;
        if !ACCEPTED_ALGS.contains(&header.alg) {
            return Err(IdTokenError::Algorithm);
        }
        let mut parts = token.split('.');
        let (Some(_), Some(payload), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(IdTokenError::Malformed);
        };
        let payload = b64_decode(payload).map_err(|_| IdTokenError::Malformed)?;
        let unverified: Value =
            serde_json::from_slice(&payload).map_err(|_| IdTokenError::Malformed)?;
        let iss = unverified
            .get("iss")
            .and_then(Value::as_str)
            .ok_or(IdTokenError::Malformed)?
            .to_string();
        // Step 2: key.
        let dev = self.dev.as_ref().filter(|d| d.issuer() == iss);
        let configured = self.issuers.iter().find(|i| i.issuer == iss);
        let (key, audiences) = match (dev, configured) {
            (Some(d), _) => (d.decoding_key().clone(), None),
            (None, Some(c)) => (
                self.key_for(&iss, header.kid.as_deref()).await?,
                c.audiences.clone(),
            ),
            (None, None) => return Err(IdTokenError::UntrustedIssuer),
        };
        // Step 3: signature, iss exact, aud; time checked against the server Clock.
        let mut v = Validation::new(header.alg);
        v.validate_exp = false;
        v.validate_nbf = false;
        v.required_spec_claims.clear();
        v.set_issuer(&[iss.as_str()]);
        match &audiences {
            Some(a) => v.set_audience(a),
            None => v.validate_aud = false,
        }
        let data = jsonwebtoken::decode::<Claims>(token, &key, &v)
            .map_err(|e| IdTokenError::Invalid(e.to_string()))?;
        let c = data.claims;
        let exp_ms = i64::try_from(c.exp.saturating_mul(1000)).unwrap_or(i64::MAX);
        let iat_ms = i64::try_from(c.iat.saturating_mul(1000)).unwrap_or(i64::MAX);
        if exp_ms.saturating_add(SKEW_MS) <= now || iat_ms > now.saturating_add(SKEW_MS) {
            return Err(IdTokenError::Expired);
        }
        // Step 4: subject, verified email.
        if c.sub.is_empty() {
            return Err(IdTokenError::Invalid("empty sub".into()));
        }
        let verified = matches!(&c.email_verified, Some(Value::Bool(true)))
            || matches!(&c.email_verified, Some(Value::String(s)) if s == "true");
        let email = c.email.filter(|e| verified && !e.is_empty());
        let audiences = match c.aud {
            Some(Value::String(a)) => vec![a],
            Some(Value::Array(v)) => v
                .into_iter()
                .filter_map(|a| a.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        Ok(VerifiedIdentity {
            issuer: iss,
            subject: c.sub,
            email,
            unverified_email: None,
            issued_ms: iat_ms,
            exp_ms,
            audiences,
            azp: c.azp,
        })
    }
}

impl IdTokenVerifier for JwksVerifier {
    fn verify<'a>(
        &'a self,
        token: &'a str,
        now: Ms,
    ) -> BoxFut<'a, Result<VerifiedIdentity, IdTokenError>> {
        Box::pin(self.verify_inner(token, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Clock, ManualClock};

    fn setup() -> (
        tempfile::TempDir,
        Arc<ManualClock>,
        Arc<DevIssuer>,
        JwksVerifier,
    ) {
        let d = tempfile::tempdir().unwrap();
        let clock = ManualClock::new(1_700_000_000_000);
        let dev = Arc::new(
            DevIssuer::load_or_create(
                &d.path().join("k.der"),
                "http://127.0.0.1:1/oidc".into(),
                clock.clone(),
            )
            .unwrap(),
        );
        let v = JwksVerifier::new(&OidcConfig::default(), Some(dev.clone())).unwrap();
        (d, clock, dev, v)
    }

    /// server.md S-13.3: a dev-issuer token verifies; email only when verified; `exp`
    /// is checked against the server Clock with 60 s skew.
    #[tokio::test]
    async fn dev_tokens_verify_with_clock() {
        let (_d, clock, dev, v) = setup();
        let t = dev
            .mint("Alice@Example.org", "app", true, 3600, None)
            .unwrap();
        let now = clock.now_ms();
        let id = v.verify(&t, now).await.unwrap();
        assert_eq!(id.issuer, "http://127.0.0.1:1/oidc");
        assert_eq!(id.email.as_deref(), Some("Alice@Example.org"));
        assert!(id.subject.starts_with("u_"));
        // Unverified email is not used.
        let t2 = dev.mint("b@x.org", "app", false, 3600, None).unwrap();
        assert_eq!(v.verify(&t2, now).await.unwrap().email, None);
        // Expiry: valid until exp + 60 s.
        assert!(v.verify(&t, now + 3_600_000 + 59_999).await.is_ok());
        assert_eq!(
            v.verify(&t, now + 3_600_000 + 60_000).await.unwrap_err(),
            IdTokenError::Expired
        );
        // Issued in the future beyond the skew.
        assert_eq!(
            v.verify(&t, now - 60_001).await.unwrap_err(),
            IdTokenError::Expired
        );
    }

    /// server.md S-13.3: tampered, forged, foreign-issuer and malformed tokens fail.
    #[tokio::test]
    async fn adversarial_tokens_fail() {
        let (_d, clock, dev, v) = setup();
        let now = clock.now_ms();
        let t = dev.mint("a@b.c", "app", true, 3600, None).unwrap();
        // Tamper with the payload (email) keeping the signature.
        let parts: Vec<&str> = t.split('.').collect();
        let mut claims: Value = serde_json::from_slice(&b64_decode(parts[1]).unwrap()).unwrap();
        claims["email"] = Value::String("evil@b.c".into());
        let forged = format!(
            "{}.{}.{}",
            parts[0],
            crate::ids::b64_encode(&serde_json::to_vec(&claims).unwrap()),
            parts[2]
        );
        assert!(matches!(
            v.verify(&forged, now).await,
            Err(IdTokenError::Invalid(_))
        ));
        // A different key claiming the same issuer.
        let d2 = tempfile::tempdir().unwrap();
        let other =
            DevIssuer::load_or_create(&d2.path().join("k.der"), dev.issuer().into(), clock.clone())
                .unwrap();
        let t3 = other.mint("a@b.c", "app", true, 3600, None).unwrap();
        assert!(matches!(
            v.verify(&t3, now).await,
            Err(IdTokenError::Invalid(_))
        ));
        // Untrusted issuer.
        let foreign = DevIssuer::load_or_create(
            &d2.path().join("k2.der"),
            "https://evil/oidc".into(),
            clock.clone(),
        )
        .unwrap();
        let t4 = foreign.mint("a@b.c", "app", true, 3600, None).unwrap();
        assert_eq!(
            v.verify(&t4, now).await.unwrap_err(),
            IdTokenError::UntrustedIssuer
        );
        // alg none / HS256 / garbage.
        let none = format!(
            "{}.{}.",
            crate::ids::b64_encode(br#"{"alg":"none","typ":"JWT"}"#),
            parts[1]
        );
        assert!(v.verify(&none, now).await.is_err());
        let hs = format!(
            "{}.{}.{}",
            crate::ids::b64_encode(br#"{"alg":"HS256","typ":"JWT"}"#),
            parts[1],
            parts[2]
        );
        assert_eq!(
            v.verify(&hs, now).await.unwrap_err(),
            IdTokenError::Algorithm
        );
        for g in ["", "a.b", "a.b.c.d", "...."] {
            assert!(v.verify(g, now).await.is_err());
        }
    }

    /// server.md S-13.3: a slow or unreachable issuer does not block verification for
    /// other configured issuers. Regression: one mutex was held across every JWKS fetch.
    #[tokio::test]
    async fn slow_issuer_does_not_block_others() {
        let d = tempfile::tempdir().unwrap();
        let clock = ManualClock::new(1_700_000_000_000);
        // A hanging issuer: accepts connections, never answers.
        let hang = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hang_url = format!("http://{}/oidc", hang.local_addr().unwrap());
        let _hang_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((c, _)) = hang.accept().await {
                held.push(c);
            }
        });
        // A working issuer serving discovery and JWKS.
        let ok = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_url = format!("http://{}/oidc", ok.local_addr().unwrap());
        let good = Arc::new(
            DevIssuer::load_or_create(&d.path().join("g.der"), ok_url.clone(), clock.clone())
                .unwrap(),
        );
        let (disc, jwks) = (
            serde_json::json!({"issuer": ok_url, "jwks_uri": format!("{ok_url}/jwks")}),
            good.jwks_json(),
        );
        let app = axum::Router::new()
            .route(
                "/oidc/.well-known/openid-configuration",
                axum::routing::get(move || async move { axum::Json(disc) }),
            )
            .route(
                "/oidc/jwks",
                axum::routing::get(move || async move { axum::Json(jwks) }),
            );
        let _ok_task = tokio::spawn(async move { axum::serve(ok, app).await });
        let slow =
            DevIssuer::load_or_create(&d.path().join("s.der"), hang_url.clone(), clock.clone())
                .unwrap();
        let cfg = OidcConfig {
            issuers: vec![
                OidcIssuer {
                    issuer: hang_url,
                    audiences: None,
                },
                OidcIssuer {
                    issuer: ok_url,
                    audiences: None,
                },
            ],
            ..OidcConfig::default()
        };
        let v = Arc::new(JwksVerifier::new(&cfg, None).unwrap());
        let now = clock.now_ms();
        let slow_token = slow.mint("a@b.c", "app", true, 3600, None).unwrap();
        let v2 = v.clone();
        let _stuck = tokio::spawn(async move { v2.verify(&slow_token, now).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let good_token = good.mint("a@b.c", "app", true, 3600, None).unwrap();
        let id = tokio::time::timeout(Duration::from_secs(3), v.verify(&good_token, now))
            .await
            .expect("verification blocked by another issuer's fetch")
            .unwrap();
        assert_eq!(id.email.as_deref(), Some("a@b.c"));
    }

    /// server.md S-13.3: while the issuer does not answer, a cached key still verifies,
    /// requests do not queue for one attempt each, and an unknown key is a fetch error
    /// rather than an invalid token.
    #[tokio::test]
    async fn unresponsive_issuer_uses_cached_keys_and_shares_a_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let d = tempfile::tempdir().unwrap();
        let clock = ManualClock::new(1_700_000_000_000);
        let now = clock.now_ms();
        let attempts = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/oidc", listener.local_addr().unwrap());
        let count = attempts.clone();
        let _refusing = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                count.fetch_add(1, SeqCst);
                tokio::time::sleep(Duration::from_millis(300)).await;
                drop(socket);
            }
        });
        let mint = |file: &str| {
            let dev = DevIssuer::load_or_create(&d.path().join(file), url.clone(), clock.clone())
                .unwrap();
            let keys = serde_json::from_value::<JwkSet>(dev.jwks_json()).unwrap();
            (dev.mint("a@b.c", "app", true, 3600, None).unwrap(), keys)
        };
        let (known, keys) = mint("known.der");
        let (unknown, _) = mint("unknown.der");
        let cfg = OidcConfig {
            issuers: vec![OidcIssuer {
                issuer: url.clone(),
                audiences: None,
            }],
            ..OidcConfig::default()
        };
        let v = Arc::new(JwksVerifier::new(&cfg, None).unwrap());
        let cache = |age: Duration| {
            v.lock_cache().insert(
                url.clone(),
                IssuerKeys {
                    jwks: Some(JwksEntry {
                        keys: keys.clone(),
                        fetched: Instant::now().checked_sub(age).unwrap(),
                        last_refetch: None,
                    }),
                    failed: None,
                },
            );
        };
        let all = |token: &str| {
            let calls = (0..8).map(|_| {
                let (v, token) = (v.clone(), token.to_string());
                async move { v.verify(&token, now).await }
            });
            futures_util::future::join_all(calls)
        };

        cache(JWKS_TTL);
        for r in all(&known).await {
            assert_eq!(r.unwrap().email.as_deref(), Some("a@b.c"));
        }
        assert_eq!(attempts.swap(0, SeqCst), 1);

        cache(JWKS_TTL);
        for r in all(&unknown).await {
            assert!(matches!(r, Err(IdTokenError::Fetch(_))), "{r:?}");
        }
        assert_eq!(attempts.swap(0, SeqCst), 1);

        // Neither a fresh set nor its keys are lost by a failed refetch.
        cache(Duration::ZERO);
        for r in all(&unknown).await {
            assert!(matches!(r, Err(IdTokenError::Fetch(_))), "{r:?}");
        }
        assert!(v.verify(&known, now).await.is_ok());
        assert_eq!(attempts.swap(0, SeqCst), 1);

        // Cached keys do not outlive the issuer indefinitely.
        cache(JWKS_STALE_MAX);
        assert!(matches!(
            v.verify(&known, now).await,
            Err(IdTokenError::Fetch(_))
        ));
        assert_eq!(attempts.load(SeqCst), 1);
    }
}
