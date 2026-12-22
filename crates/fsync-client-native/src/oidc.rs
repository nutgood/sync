//! Explicitly pinned public OIDC client with a temporary RFC 8252 loopback
//! receiver. Only the system browser handles passwords or provider cookies.
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use fsync_client::{Clock, HostError, IdTokenSource};
use fsync_oidc::{Grant, Provider, Settings};
use futures_util::future::LocalBoxFuture;
use serde::Deserialize;
use tokio::{net::TcpListener, sync::oneshot};
use url::Url;

use crate::{IdTokenSourceSend, NativeClock};

const CALLBACK: &str = "/fsync/oidc/callback";
const TIMEOUT: Duration = Duration::from_secs(300);
type Reply = Result<String, HostError>;
type Show = dyn Fn(&Url) -> Result<(), HostError> + Send + Sync;

fn failed() -> HostError {
    HostError::Other("Could not verify the provider sign-in. Start a new sign-in.".into())
}

fn now() -> i64 {
    i64::try_from(NativeClock.now_unix_ms()).unwrap_or(i64::MAX)
}

/// Interactive ID token source for a native public client. The host supplies
/// a way to open or display the authorization URL in an external browser.
/// Tokens live in memory and are never saved in the replica directory.
pub struct LoopbackLogin {
    issuer: String,
    client_id: String,
    port: u16,
    allow_loopback_http: bool,
    show: Box<Show>,
    cached: tokio::sync::Mutex<Option<Grant>>,
}

impl LoopbackLogin {
    /// Register `http://127.0.0.1:{port}/fsync/oidc/callback` with the
    /// provider. Use port zero to request a fresh port at each sign-in.
    /// Only enable HTTP for development against a loopback issuer.
    pub fn new(
        issuer: String,
        client_id: String,
        port: u16,
        allow_loopback_http: bool,
        show: impl Fn(&Url) -> Result<(), HostError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            issuer,
            client_id,
            port,
            allow_loopback_http,
            show: Box::new(show),
            cached: tokio::sync::Mutex::new(None),
        }
    }

    async fn interactive(&self, fresh: bool) -> Result<Grant, HostError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, self.port))
            .await
            .map_err(|_| HostError::Other("Cannot listen for sign-in on the local port.".into()))?;
        let host = listener.local_addr().map_err(|_| failed())?.to_string();
        let provider = Provider::new(Settings {
            issuer: self.issuer.clone(),
            client_id: self.client_id.clone(),
            client_secret: None,
            native_ids: Vec::new(),
            callback: format!("http://{host}{CALLBACK}"),
            allow_loopback_http: self.allow_loopback_http,
            ca_bundle: None,
        })
        .map_err(|e| HostError::Other(e.into()))?;
        let created = now();
        let (url, state, challenge) = provider.begin(fresh).await.map_err(|_| {
            HostError::Other("Cannot discover the configured OpenID provider.".into())
        })?;
        let (send, receive) = oneshot::channel();
        let pending = Arc::new(Pending {
            host,
            state,
            issuer: self.issuer.clone(),
            send: Mutex::new(Some(send)),
        });
        let callback = Router::new()
            .route(CALLBACK, get(return_code))
            .with_state(pending);
        let (stop, stopped) = oneshot::channel::<()>();
        // Sending or dropping stop also closes the listener when the host
        // cancels sign-in before a response. Do not wait on idle connections.
        let server = tokio::spawn(async move {
            axum::serve(listener, callback)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        (self.show)(&url)?;
        let result = tokio::time::timeout(TIMEOUT, receive).await;
        let _ = stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
        let code = result
            .map_err(|_| HostError::Other("Sign-in timed out.".into()))?
            .map_err(|_| failed())??;
        provider
            .exchange(challenge, code, created, now())
            .await
            .map_err(|_| failed())
    }

    async fn cached_token(&self) -> Option<String> {
        self.cached
            .lock()
            .await
            .as_ref()
            .filter(|g| g.identity.exp_ms > now() + 60_000)
            .map(|g| g.id_token.to_string())
    }

    async fn token(&self, fresh: bool) -> Reply {
        // Enrollment polls and the final account-chain fetch use the same
        // identity. Never silently switch accounts during an interactive flow.
        let mut cache = self.cached.lock().await;
        if !fresh
            && let Some(current) = cache
                .as_ref()
                .filter(|g| g.identity.exp_ms > now() + 60_000)
        {
            return Ok(current.id_token.to_string());
        }
        let grant = self.interactive(fresh).await?;
        if let Some(previous) = &*cache
            && previous.identity.subject != grant.identity.subject
        {
            return Err(HostError::Other(
                "Choose the same provider account to continue.".into(),
            ));
        }
        let raw = grant.id_token.to_string();
        *cache = Some(grant);
        Ok(raw)
    }
}

impl IdTokenSource for LoopbackLogin {
    async fn id_token(&self, fresh: bool) -> Reply {
        self.token(fresh).await
    }

    async fn session_id_token(&self) -> Result<Option<String>, HostError> {
        Ok(self.cached_token().await)
    }
}

impl IdTokenSourceSend for LoopbackLogin {
    fn id_token(&self, fresh: bool) -> LocalBoxFuture<'_, Reply> {
        Box::pin(self.token(fresh))
    }

    fn session_id_token(&self) -> LocalBoxFuture<'_, Result<Option<String>, HostError>> {
        Box::pin(async { Ok(self.cached_token().await) })
    }
}

struct Pending {
    host: String,
    state: String,
    issuer: String,
    send: Mutex<Option<oneshot::Sender<Reply>>>,
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    iss: Option<String>,
    error: Option<String>,
}

impl Pending {
    fn accept(&self, headers: &HeaderMap, query: Callback) -> bool {
        if headers.get(header::HOST).and_then(|v| v.to_str().ok()) != Some(&self.host)
            || query.state != self.state
            || query.iss.as_ref().is_some_and(|iss| iss != &self.issuer)
        {
            return false;
        }
        let result = match (query.code, query.error) {
            (Some(code), None) if !code.is_empty() && code.len() <= 8192 => Ok(code),
            (None, Some(error)) if error == "access_denied" => Err(HostError::Cancelled),
            (None, Some(_)) => Err(failed()),
            _ => return false,
        };
        self.send
            .lock()
            .ok()
            .and_then(|mut send| send.take())
            .is_some_and(|send| send.send(result).is_ok())
    }
}

async fn return_code(
    State(login): State<Arc<Pending>>,
    headers: HeaderMap,
    query: Result<Query<Callback>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let (status, text) = if query.is_ok_and(|Query(q)| login.accept(&headers, q)) {
        (
            StatusCode::OK,
            "Sync received the response. Close this tab and return to the application.",
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            "This response does not match the pending sign-in.",
        )
    };
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONNECTION, "close"),
        ],
        text,
    )
        .into_response()
}
