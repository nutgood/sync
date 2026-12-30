//! Shared server admission, fail-closed reconnect and worker lifetime.
mod backend;
#[cfg(test)]
mod drain_tests;
#[cfg(feature = "foundationdb")]
mod foundation;
pub use backend::ClusterStore;
mod events;
mod live;
#[cfg(not(target_arch = "wasm32"))]
mod postgres;
mod status;
pub use status::{Replica, ReplicaSample};
#[cfg(test)]
mod tests;

pub(crate) use events::enqueue;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tower::{Layer, ServiceExt};

use crate::{ApiError, AppState, Workers};

/// Shutdown first refuses new work while admission stays valid for the requests
/// already running. Only then does it interrupt what is left.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Draining,
    Stopped,
}

pub(crate) struct Coordination {
    pub(crate) required: bool,
    ready: AtomicBool,
    phase: watch::Sender<Phase>,
    probe: Arc<tokio::sync::Semaphore>,
    pub(crate) wake: tokio::sync::Notify,
    pub(crate) live_dropped: std::sync::atomic::AtomicU64,
    started: crate::runtime::Instant,
    relay_polls: std::sync::atomic::AtomicU64,
    relay_records: std::sync::atomic::AtomicU64,
    relay_gap_ms: std::sync::atomic::AtomicU64,
    leader: AtomicBool,
    /// Losses of an established admission. Failed attempts to rejoin and an
    /// orderly shutdown do not count.
    disconnects: std::sync::atomic::AtomicU64,
    restart: watch::Sender<u64>,
    pid: std::sync::atomic::AtomicI32,
    live: live::Channel,
    /// One more reference per running task of [`AppState::detach`].
    detached: Arc<()>,
}

impl Coordination {
    pub(crate) fn new(required: bool) -> Self {
        Self {
            required,
            ready: AtomicBool::new(!required),
            phase: watch::channel(Phase::Running).0,
            probe: Arc::new(tokio::sync::Semaphore::new(1)),
            wake: tokio::sync::Notify::new(),
            live_dropped: std::sync::atomic::AtomicU64::new(0),
            started: crate::runtime::Instant::now(),
            relay_polls: Default::default(),
            relay_records: Default::default(),
            relay_gap_ms: Default::default(),
            leader: AtomicBool::new(false),
            disconnects: Default::default(),
            restart: watch::channel(0).0,
            pid: std::sync::atomic::AtomicI32::new(0),
            live: live::Channel::default(),
            detached: Arc::default(),
        }
    }

    pub(crate) fn publisher(&self) -> i32 {
        self.pid.load(Ordering::Acquire)
    }

    pub(crate) fn restarts(&self) -> watch::Receiver<u64> {
        self.restart.subscribe()
    }

    /// Refuse new requests and end sockets and long polls. Keep the admission
    /// session, since running requests still depend on it.
    pub(crate) fn drain(&self) {
        self.phase.send_if_modified(|phase| {
            let first = *phase == Phase::Running;
            if first {
                *phase = Phase::Draining;
            }
            first
        });
        self.leader.store(false, Ordering::Release);
    }

    /// Resolves once the server no longer takes new work.
    pub(crate) async fn draining(&self) {
        let mut phase = self.phase.subscribe();
        // The sender lives as long as this borrow.
        let _ = phase.wait_for(|phase| *phase != Phase::Running).await;
    }

    pub(crate) fn stopping(&self) -> bool {
        *self.phase.borrow() != Phase::Running
    }

    fn stopped(&self) -> bool {
        *self.phase.borrow() == Phase::Stopped
    }

    /// Interrupt everything that is still running.
    pub(crate) fn stop(&self) {
        self.phase.send_replace(Phase::Stopped);
        self.disconnect();
    }

    fn disconnect(&self) {
        if self.ready.swap(false, Ordering::AcqRel) && !self.stopping() {
            self.disconnects.fetch_add(1, Ordering::Relaxed);
        }
        self.leader.store(false, Ordering::Release);
        // A subscriber may have missed a session revocation or space update.
        // Reconnect and prove from scratch without reporting a false logout.
        self.restart.send_modify(|v| *v = v.wrapping_add(1));
    }
}

impl AppState {
    pub fn serving(&self) -> bool {
        !self.coordination.stopping()
            && self.coordination.ready.load(Ordering::Acquire)
            && self.meta.cluster_store().is_none_or(|db| db.active())
    }

    pub fn worker_leader(&self) -> bool {
        self.coordination.leader.load(Ordering::Acquire) && self.serving()
    }

    /// Runs work which must outlive the request that started it. A shutdown waits for it
    /// as it does for a request, even if the client has already disconnected.
    pub(crate) fn detach<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> crate::runtime::JoinHandle<T> {
        let running = self.coordination.detached.clone();
        crate::runtime::spawn(async move {
            let _running = running;
            work.await
        })
    }
}

/// Stop taking traffic during loss of the session or once shutdown begins. A live
/// process must still answer its liveness probe while it waits for a new primary.
/// Requests admitted before a shutdown run on until the drain deadline.
pub(crate) async fn available(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    let method = req.method().clone();
    let mut epoch = state.coordination.restarts();
    if !state.serving() {
        return unavailable(&state, method).await;
    }
    // A request might be waiting for a pool slot, a backend query or a
    // long poll. A lost session must release it even behind a TCP proxy.
    tokio::select! {
        biased;
        _ = epoch.changed() => unavailable(&state, method).await,
        response = next.run(req) => response,
    }
}

/// This gate is outside the router. Its refusals need the same CORS (S-7.8) and `Date`
/// (S-7.3.1) headers, or a browser reports a network error instead of a retryable one.
async fn unavailable(state: &AppState, method: Method) -> Response {
    let mut request = Request::new(axum::body::Body::empty());
    *request.method_mut() = method;
    let refuse = tower::service_fn(|_: Request| async {
        Ok::<_, std::convert::Infallible>(ApiError::unavailable().into_response())
    });
    let Ok(response) = crate::http::cors().layer(refuse).oneshot(request).await;
    crate::http::dated(state, response.map(axum::body::Body::new))
}

#[derive(Default)]
pub(crate) struct Tasks(Vec<JoinHandle<()>>);

impl Drop for Tasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

fn maintenance(state: &AppState) -> Tasks {
    if !state.cfg.workers.enabled {
        return Tasks::default();
    }
    state.coordination.leader.store(true, Ordering::Release);
    Tasks(Workers::new(state.clone()).spawn_periodic())
}

/// Wait for the next heartbeat. Maintenance ends as soon as the server drains, while
/// the lease itself survives until the remaining requests are done.
async fn next_beat(
    state: &AppState,
    tick: &mut tokio::time::Interval,
    workers: &mut Option<Tasks>,
) {
    tokio::select! {
        biased;
        () = state.coordination.draining(), if workers.is_some() => {
            *workers = None;
            tick.tick().await;
        }
        _ = tick.tick() => {}
    }
}

/// How long sockets get to finish their current message and send a close frame, and
/// native storage passes to release their spaces. A client that does not read or a
/// mount that hangs must not hold up a restart.
const SOCKETS: Duration = Duration::from_secs(5);
/// How long interrupted requests get to report the interruption.
const FLUSH: Duration = Duration::from_secs(2);

#[cfg(not(target_arch = "wasm32"))]
fn passes_idle(state: &AppState) -> bool {
    crate::pools::native::idle(state)
}

#[cfg(target_arch = "wasm32")]
fn passes_idle(_: &AppState) -> bool {
    true
}

/// Drive the HTTP server through a bounded shutdown. `http` ends after the shutdown
/// signal, once no connection is left. Detached work can outlast it. The caller releases
/// admission afterwards.
pub(crate) async fn serve(
    state: &AppState,
    limit: Duration,
    http: impl Future<Output = io::Result<()>>,
) -> io::Result<()> {
    let coordination = &state.coordination;
    let mut http = std::pin::pin!(http);
    let mut result = None;
    let drained = async {
        result = Some(http.as_mut().await);
        // An upgraded socket is no longer a connection of the HTTP server.
        let settled = tokio::time::timeout(SOCKETS, async {
            while state.realtime.activity().connections > 0 || !passes_idle(state) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if settled.is_err() && !passes_idle(state) {
            tracing::warn!(
                "native storage did not respond during shutdown; its spaces resume within two minutes"
            );
        }
        // A disconnected client's commit still needs admission until its
        // effects are complete.
        while Arc::strong_count(&coordination.detached) > 1 {
            sleep(Duration::from_millis(20)).await;
        }
    };
    let expired = async {
        coordination.draining().await;
        sleep(limit).await;
    };
    tokio::select! {
        biased;
        () = drained => {}
        () = expired => {
            // Its client may be long gone, so nothing else would report this work.
            let detached = Arc::strong_count(&coordination.detached) - 1;
            if detached > 0 {
                tracing::warn!(
                    "commits or file operations still running {} seconds after the shutdown \
                     signal: {detached}; their outcome is unknown, consider a longer shutdown \
                     timeout",
                    limit.as_secs()
                );
            }
        }
    }
    coordination.stop();
    match result {
        Some(result) => result,
        None => {
            tracing::warn!(
                "interrupting requests that did not finish within {} seconds of the shutdown signal",
                limit.as_secs()
            );
            // A stalled client can keep its connection open regardless.
            tokio::time::timeout(FLUSH, http).await.unwrap_or(Ok(()))
        }
    }
}

pub(crate) async fn start(state: &AppState) -> io::Result<Tasks> {
    #[cfg_attr(target_arch = "wasm32", expect(unused_mut))]
    let mut tasks = coordinate(state).await?;
    #[cfg(not(target_arch = "wasm32"))]
    if state.pools.enabled() {
        let state = state.clone();
        let watch = async move { state.pools.watch().await };
        tasks.0.push(tokio::spawn(watch));
    }
    Ok(tasks)
}

async fn coordinate(state: &AppState) -> io::Result<Tasks> {
    if !state.coordination.required {
        let workers = maintenance(state);
        let state = state.clone();
        // No heartbeat ends maintenance here when the server drains.
        return Ok(Tasks(vec![tokio::spawn(async move {
            let _workers = workers;
            state.coordination.draining().await;
        })]));
    }
    let (started, started_rx) = oneshot::channel();
    let state = state.clone();
    let mut tasks = Tasks::default();
    if state.cfg.cluster {
        tasks.0.push(tokio::spawn(status::publish(state.clone())));
    }
    tasks.0.push(tokio::spawn(supervise(state, started)));
    started_rx
        .await
        .map_err(|_| io::Error::other("coordination task stopped"))??;
    Ok(tasks)
}

pub type Startup = oneshot::Sender<io::Result<()>>;

async fn supervise(state: AppState, started: Startup) {
    let backend = state
        .meta
        .cluster_store()
        .expect("coordinator selected at startup");
    let mut started = Some(started);
    let mut delay = 250_u64;
    loop {
        let result = backend.participate(&state, &mut started).await;
        // participate may already have fenced itself on the way out.
        // Reset the reconnect delay whenever this session reached readiness.
        if state.coordination.ready.load(Ordering::Acquire) {
            delay = 250;
        }
        state.coordination.disconnect();
        backend.disconnect();
        if state.coordination.stopping() {
            return;
        }
        if let Some(started) = started.take() {
            let _ = started.send(result);
            return;
        }
        if let Err(e) = result {
            tracing::warn!("coordination interrupted, reconnecting: {e}");
        }
        // Stagger re-admissions after a shared outage. A healthy session
        // always resets the base, including after it fences itself.
        let jitter = crate::ids::random_u64().unwrap_or(0) % (delay / 2);
        sleep(Duration::from_millis(delay + jitter)).await;
        delay = (delay * 2).min(2000);
    }
}

#[cfg(all(test, feature = "testing"))]
mod gate_tests {
    use super::*;
    use crate::testing::TestServer;

    /// S-7.8, S-7.3.1: a browser can read a refusal of a server that is not serving.
    #[tokio::test]
    async fn refusals_are_readable_across_origins() {
        let server = TestServer::start(Default::default()).await;
        let state = server.server().state().clone();
        let gate = axum::middleware::from_fn_with_state(state.clone(), available);
        let app = server.server().router().layer(gate);
        let send = |method: Method, path: &str| {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("origin", "https://app.example.org")
                .header("access-control-request-method", "POST")
                .body(axum::body::Body::empty())
                .unwrap();
            let app = app.clone();
            async move { app.oneshot(request).await.unwrap() }
        };
        let path = "/.well-known/fsync.json";
        assert_eq!(send(Method::GET, path).await.status(), 200);
        state.coordination.stop();
        let refused = send(Method::GET, path).await;
        assert_eq!(refused.status(), 503);
        assert_eq!(refused.headers()["access-control-allow-origin"], "*");
        assert_eq!(refused.headers()["retry-after"], "1");
        assert!(refused.headers().contains_key("date"));
        // Otherwise the browser never sends the actual request.
        let preflight = send(Method::OPTIONS, path).await;
        assert_eq!(preflight.status(), 200);
        assert!(
            preflight
                .headers()
                .contains_key("access-control-allow-headers")
        );
    }
}
