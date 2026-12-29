//! A loopback provider whose signing key, availability and speed can change
//! between requests. The keys are fixed test values.
use std::sync::{Mutex as Lock, atomic::*};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::engine::general_purpose::STANDARD;
use fsync_issuer_keys::{RETRY, STALE_MAX};
use openidconnect::{
    Audience, EmptyAdditionalClaims, JsonWebKeyId, PrivateSigningKey, StandardClaims,
    SubjectIdentifier, core::CoreEdDsaPrivateSigningKey,
};
use serde_json::{Value, json};

use super::*;

const APP: &str = "org.example.app";
const NOW: i64 = 1_900_000_000;

#[derive(Default)]
struct Site {
    issuer: String,
    /// Selects both the published key and the one signing new tokens.
    key: AtomicU8,
    published: AtomicU8,
    down: AtomicBool,
    slow: AtomicBool,
    token_status: AtomicU16,
    fetches: AtomicUsize,
    nonce: Lock<Option<Nonce>>,
}

/// Moves the clock of the key cache without waiting.
async fn advance(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

fn signer(n: u8) -> CoreEdDsaPrivateSigningKey {
    // A PKCS #8 wrapper around the 32-byte Ed25519 seed.
    let mut der = vec![
        0x30, 0x2e, 2, 1, 0, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 4, 0x22, 4, 0x20,
    ];
    der.extend([n; 32]);
    let label = "PRIVATE KEY";
    let pem = format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        STANDARD.encode(der)
    );
    CoreEdDsaPrivateSigningKey::from_ed25519_pem(&pem, Some(JsonWebKeyId::new(format!("key-{n}"))))
        .unwrap()
}

impl Site {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = Arc::new(Self {
            issuer: format!("http://{}", listener.local_addr().unwrap()),
            ..Self::default()
        });
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/keys", get(keys))
            .route("/token", post(token))
            .with_state(site.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        site
    }

    fn client(&self) -> Provider {
        Provider::new(Settings {
            issuer: self.issuer.clone(),
            allow_loopback_http: true,
            client_id: "web".into(),
            client_secret: None,
            callback: "http://127.0.0.1/callback".into(),
            ca_bundle: None,
            native_ids: vec![APP.into()],
        })
        .unwrap()
    }

    fn rotate(&self, n: u8) {
        self.key.store(n, Ordering::SeqCst);
        self.published.store(n, Ordering::SeqCst);
    }

    fn token(&self, audience: &str, nonce: Option<Nonce>) -> String {
        let at = |s: i64| std::time::UNIX_EPOCH + Duration::from_secs(s as u64);
        // The library checks expiry against the real clock.
        let claims = CoreIdTokenClaims::new(
            IssuerUrl::new(self.issuer.clone()).unwrap(),
            vec![Audience::new(audience.into())],
            at(NOW * 2).into(),
            at(NOW).into(),
            StandardClaims::new(SubjectIdentifier::new("user".into())),
            EmptyAdditionalClaims {},
        )
        .set_nonce(nonce);
        CoreIdToken::new(
            claims,
            &signer(self.key.load(Ordering::SeqCst)),
            Alg::EdDsa,
            None,
            None,
        )
        .unwrap()
        .to_string()
    }

    fn fetched(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }

    async fn sign_in(&self, client: &Provider) -> Result<Grant, Error> {
        let (_, _, challenge) = client.begin(false).await?;
        self.redeem(client, challenge).await
    }

    async fn redeem(&self, client: &Provider, challenge: Challenge) -> Result<Grant, Error> {
        *self.nonce.lock().unwrap() = Some(challenge.nonce.clone());
        client
            .exchange(challenge, "code".into(), NOW * 1000, NOW * 1000)
            .await
    }
}

async fn discovery(State(site): State<Arc<Site>>) -> Response {
    site.fetches.fetch_add(1, Ordering::SeqCst);
    if site.slow.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    if site.down.load(Ordering::SeqCst) {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let url = &site.issuer;
    Json(json!({
        "issuer": url,
        "authorization_endpoint": format!("{url}/authorize"),
        "token_endpoint": format!("{url}/token"),
        "jwks_uri": format!("{url}/keys"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["EdDSA"],
    }))
    .into_response()
}

async fn keys(State(site): State<Arc<Site>>) -> Json<Value> {
    let key = signer(site.published.load(Ordering::SeqCst)).as_verification_key();
    Json(json!({"keys": [key]}))
}

async fn token(State(site): State<Arc<Site>>) -> Response {
    let status = site.token_status.load(Ordering::SeqCst);
    if status != 0 {
        let status = StatusCode::from_u16(status).unwrap();
        return (status, Json(json!({"error": "invalid_grant"}))).into_response();
    }
    let nonce = site.nonce.lock().unwrap().clone();
    Json(json!({"access_token": "a", "token_type": "Bearer", "id_token": site.token("web", nonce)}))
        .into_response()
}

#[tokio::test]
async fn a_rotated_key_verifies_the_code_exchange_already_in_progress() {
    let site = Site::start().await;
    let client = site.client();
    site.sign_in(&client).await.unwrap();
    assert_eq!(site.fetched(), 1);
    let (_, _, challenge) = client.begin(false).await.unwrap();
    let (_, _, waiting) = client.begin(false).await.unwrap();
    site.rotate(1);
    let grant = site.redeem(&client, challenge).await.unwrap();
    assert_eq!(grant.identity.subject, "user");
    assert_eq!(site.fetched(), 2);
    // A challenge from before the rotation uses the set already fetched.
    site.redeem(&client, waiting).await.unwrap();
    site.sign_in(&client).await.unwrap();
    assert_eq!(site.fetched(), 2);
}

#[tokio::test]
async fn native_tokens_follow_a_rotation_without_repeated_requests() {
    let site = Site::start().await;
    let client = Arc::new(site.client());
    let verify = |token: String| {
        let client = client.clone();
        async move { client.native(&token, NOW * 1000).await.map(|id| id.subject) }
    };
    verify(site.token(APP, None)).await.unwrap();
    site.rotate(1);
    let raw = site.token(APP, None);
    let (a, b) = tokio::join!(verify(raw.clone()), verify(raw));
    assert_eq!((a, b), (Ok("user".into()), Ok("user".into())));
    assert_eq!(site.fetched(), 2);
    // Keys the provider never published cannot trigger more traffic.
    for n in 2..6 {
        site.key.store(n, Ordering::SeqCst);
        assert_eq!(verify(site.token(APP, None)).await, Err(INVALID));
    }
    assert_eq!(site.fetched(), 2);
    site.rotate(1);
    verify(site.token(APP, None)).await.unwrap();
    // Neither can a known key ID with somebody else's signature.
    let good = site.token(APP, None);
    site.key.store(9, Ordering::SeqCst);
    let other = site.token(APP, None);
    let forged = format!(
        "{}.{}",
        good.rsplit_once('.').unwrap().0,
        other.rsplit_once('.').unwrap().1
    );
    assert_eq!(verify(forged).await, Err(INVALID));
    assert_eq!(site.fetched(), 2);
}

#[tokio::test]
async fn an_outage_during_a_rotation_is_not_an_invalid_sign_in() {
    let site = Site::start().await;
    let client = site.client();
    site.sign_in(&client).await.unwrap();
    site.rotate(3);
    site.down.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert_eq!(site.sign_in(&client).await.err(), Some(UNAVAILABLE));
    }
    assert_eq!(site.fetched(), 2);
    // The previous keys still work.
    site.key.store(0, Ordering::SeqCst);
    site.sign_in(&client).await.unwrap();
    site.key.store(3, Ordering::SeqCst);
    site.down.store(false, Ordering::SeqCst);
    advance(RETRY).await;
    site.sign_in(&client).await.unwrap();
    assert_eq!(site.fetched(), 3);
    // The provider has answered. A key it did not publish is not an outage.
    site.key.store(4, Ordering::SeqCst);
    assert_eq!(site.sign_in(&client).await.err(), Some(INVALID));
}

#[tokio::test]
async fn native_tokens_verify_with_the_last_known_keys_during_an_outage() {
    let site = Site::start().await;
    let client = site.client();
    let known = site.token(APP, None);
    client.native(&known, NOW * 1000).await.unwrap();
    site.down.store(true, Ordering::SeqCst);
    advance(CACHE).await;
    client.native(&known, NOW * 1000).await.unwrap();
    // Nothing else about the token is taken on trust.
    let expired = client.native(&known, NOW * 2000).await;
    assert_eq!(expired.err(), Some(INVALID));
    let other = client.native(&site.token("web", None), NOW * 1000).await;
    assert_eq!(other.err(), Some(INVALID));
    site.key.store(1, Ordering::SeqCst);
    let unknown = client.native(&site.token(APP, None), NOW * 1000).await;
    assert_eq!(unknown.err(), Some(UNAVAILABLE));
    // A browser sign-in needs the provider itself.
    assert_eq!(client.begin(false).await.err(), Some(UNAVAILABLE));
    advance(STALE_MAX - CACHE).await;
    let old = client.native(&known, NOW * 1000).await;
    assert_eq!(old.err(), Some(UNAVAILABLE));
}

#[tokio::test]
async fn waiting_sign_ins_share_a_failed_discovery_and_the_next_one_recovers() {
    let site = Site::start().await;
    let client = site.client();
    site.down.store(true, Ordering::SeqCst);
    site.slow.store(true, Ordering::SeqCst);
    let (a, b, c) = tokio::join!(
        client.begin(false),
        client.begin(false),
        client.begin(false)
    );
    for result in [a, b, c] {
        assert_eq!(result.err(), Some(UNAVAILABLE));
    }
    assert_eq!(site.fetched(), 1);
    site.down.store(false, Ordering::SeqCst);
    client.begin(false).await.unwrap();
    assert_eq!(site.fetched(), 2);
}

#[tokio::test]
async fn only_a_refused_code_is_an_invalid_sign_in() {
    let site = Site::start().await;
    let client = site.client();
    for (status, expected) in [
        (400, INVALID),
        (401, INVALID),
        (408, UNAVAILABLE),
        (429, UNAVAILABLE),
        (500, UNAVAILABLE),
        (503, UNAVAILABLE),
    ] {
        site.token_status.store(status, Ordering::SeqCst);
        assert_eq!(
            site.sign_in(&client).await.err(),
            Some(expected),
            "{status}"
        );
    }
}
