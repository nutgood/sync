//! Which account the provider asks for after Drive refused one.
use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use std::sync::{Arc, Mutex};
use url::Url;

#[derive(Default)]
struct Api {
    /// A server from before `fresh` rejects the field.
    old: bool,
    origin: String,
    finish: StatusCode,
    starts: Vec<Value>,
}
type Shared = Arc<Mutex<Api>>;

async fn start(State(api): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut api = api.lock().unwrap();
    api.starts.push(body.clone());
    if api.old && body.get("fresh").is_some() {
        return (StatusCode::UNPROCESSABLE_ENTITY, "unknown field `fresh`").into_response();
    }
    let mut url = Url::parse("http://127.0.0.1:1/authorize").unwrap();
    url.query_pairs_mut().append_pair("state", "s").append_pair(
        "redirect_uri",
        &format!("{}/drive/oidc/callback", api.origin),
    );
    if body.get("fresh").is_some() {
        url.query_pairs_mut().append_pair("prompt", "login");
    }
    Json(json!({"url": url.as_str(), "state": "s", "browser": "b".repeat(64)})).into_response()
}

async fn finish(State(api): State<Shared>) -> Response {
    let status = api.lock().unwrap().finish;
    let grant = json!({
        "token": "a".repeat(64), "lifetime": 900_000, "replica": "oidc:1", "username": "alex",
    });
    (status, Json(grant)).into_response()
}

struct Fixture {
    worker: Worker,
    api: Shared,
    _data: tempfile::TempDir,
}

impl Fixture {
    async fn new(old: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let api = Shared::default();
        *api.lock().unwrap() = Api {
            old,
            origin: origin.clone(),
            ..Api::default()
        };
        let routes = Router::new()
            .route("/v1/identity/oidc/start", post(start))
            .route("/v1/identity/oidc/finish", post(finish))
            .with_state(api.clone());
        tokio::spawn(async move { axum::serve(listener, routes).await });
        let data = tempfile::tempdir().unwrap();
        let (tx, _) = mpsc::unbounded_channel();
        let mut worker = Worker::new(data.path().into(), tx, Box::new(io::sink())).unwrap();
        worker.key = Some(Zeroizing::new([0; 32]));
        worker.site = Some(Site {
            drive: origin.clone(),
            api: origin,
            local: false,
            provider: Some("Northwind".into()),
            issuer: Some("https://id.example".into()),
            salt: "salt".into(),
        });
        Self {
            worker,
            api,
            _data: data,
        }
    }

    /// Whether the next sign-in lets the person choose an account.
    async fn asks(&mut self) -> bool {
        self.worker.phase = "login";
        let reply = self.worker.handle(1, Command::BeginOidc).await;
        let url = reply.unwrap().unwrap()["url"].as_str().unwrap().to_owned();
        let url = Url::parse(&url).unwrap();
        let prompts: Vec<_> = url.query_pairs().filter(|(k, _)| k == "prompt").collect();
        assert!(prompts.len() < 2);
        prompts.first().is_some_and(|(_, v)| v == "login")
    }

    async fn finish(&mut self, status: StatusCode) -> Result<Option<Value>> {
        self.api.lock().unwrap().finish = status;
        #[cfg(target_os = "ios")]
        let (scheme, app) = ("org.fsync.drive.ios", "ios");
        #[cfg(not(target_os = "ios"))]
        let (scheme, app) = ("org.fsync.drive.mac", "mac");
        let callback = format!("{scheme}://login/callback?code=c&state=drive-{app}-v1.s");
        self.worker
            .handle(1, Command::FinishOidc { callback })
            .await
    }
}

#[test]
fn a_refused_account_is_not_offered_again_until_a_sign_in_succeeds() {
    fsync_e2e::run_local(async {
        for old in [false, true] {
            let mut f = Fixture::new(old).await;
            // Neither a first attempt nor an outage needs another account.
            assert!(!f.asks().await);
            let failed = f.finish(StatusCode::SERVICE_UNAVAILABLE).await;
            assert!(matches!(failed, Err(Error::Network)));
            assert!(!f.asks().await);
            let failed = f.finish(StatusCode::FORBIDDEN).await.unwrap_err();
            assert!(failed.public().starts_with("Access denied."));
            // A cancelled browser never calls back.
            assert!(f.asks().await);
            assert!(f.asks().await);
            let starts = std::mem::take(&mut f.api.lock().unwrap().starts);
            let sent = |body: Value| starts.iter().filter(|s| **s == body).count();
            assert_eq!(sent(json!({"fresh": true})), 2);
            assert_eq!(sent(json!({})), if old { 4 } else { 2 });
            // This fixture has no Sync API, so only the sign-in succeeds.
            let _ = f.finish(StatusCode::OK).await;
            assert!(!f.asks().await);
        }
    });
}

#[test]
fn another_server_starts_without_the_refusal() {
    fsync_e2e::run_local(async {
        let mut f = Fixture::new(false).await;
        assert!(!f.asks().await);
        assert!(f.finish(StatusCode::FORBIDDEN).await.is_err());
        let site = f.worker.site.clone();
        f.worker.handle(1, Command::Back).await.unwrap();
        f.worker.site = site;
        assert!(!f.asks().await);
    });
}

#[test]
fn provider_must_match_the_saved_profile_before_silent_sign_in_resumes() {
    fsync_e2e::run_local(async {
        let mut f = Fixture::new(false).await;
        let mut other = Profile {
            site: f.worker.site().unwrap().clone(),
            identity: "another-profile".into(),
            name: "Taylor".into(),
            unverified: false,
            label: "Phone".into(),
            space: None,
            binding: None,
            locations: vec![],
            selection: Selection::default(),
            paused: false,
            has_primary: false,
            readable_home: false,
            ask_before_delete: false,
        };
        f.worker.db.configure(&other).unwrap();

        assert!(!f.asks().await);
        let error = f.finish(StatusCode::OK).await.unwrap_err();
        assert!(error.public().contains("Choose the same account"));
        assert_eq!(f.worker.profile().unwrap().identity, other.identity);
        assert!(f.asks().await);
        // A cancelled attempt and a network error both leave the choice open.
        assert!(f.asks().await);
        assert!(matches!(
            f.finish(StatusCode::SERVICE_UNAVAILABLE).await,
            Err(Error::Network)
        ));
        assert!(f.asks().await);
        // Match the fixture's grant. The Sync API itself is still absent.
        other.identity = "oidc:1".into();
        f.worker.db.configure(&other).unwrap();
        let _ = f.finish(StatusCode::OK).await;
        assert!(!f.asks().await);
    });
}
