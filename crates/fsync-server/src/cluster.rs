//! Shared server admission, fail-closed reconnect and worker lifetime.
mod backend;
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
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::{ApiError, AppState, Workers};

pub(crate) struct Coordination {
    pub(crate) required: bool,
    ready: AtomicBool,
    stopping: AtomicBool,
    probe: Arc<tokio::sync::Semaphore>,
    pub(crate) wake: tokio::sync::Notify,
    pub(crate) live_dropped: std::sync::atomic::AtomicU64,
    started: crate::runtime::Instant,
    relay_polls: std::sync::atomic::AtomicU64,
    relay_records: std::sync::atomic::AtomicU64,
    relay_gap_ms: std::sync::atomic::AtomicU64,
    leader: AtomicBool,
    restart: watch::Sender<u64>,
    pid: std::sync::atomic::AtomicI32,
    live: live::Channel,
}

impl Coordination {
    pub(crate) fn new(required: bool) -> Self {
        Self {
            required,
            ready: AtomicBool::new(!required),
            stopping: AtomicBool::new(false),
            probe: Arc::new(tokio::sync::Semaphore::new(1)),
            wake: tokio::sync::Notify::new(),
            live_dropped: std::sync::atomic::AtomicU64::new(0),
            started: crate::runtime::Instant::now(),
            relay_polls: Default::default(),
            relay_records: Default::default(),
            relay_gap_ms: Default::default(),
            leader: AtomicBool::new(false),
            restart: watch::channel(0).0,
            pid: std::sync::atomic::AtomicI32::new(0),
            live: live::Channel::default(),
        }
    }

    pub(crate) fn publisher(&self) -> i32 {
        self.pid.load(Ordering::Acquire)
    }

    pub(crate) fn restarts(&self) -> watch::Receiver<u64> {
        self.restart.subscribe()
    }

    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.disconnect();
    }

    fn disconnect(&self) {
        self.ready.store(false, Ordering::Release);
        self.leader.store(false, Ordering::Release);
        // A subscriber may have missed a session revocation or space update.
        // Reconnect and prove from scratch without reporting a false logout.
        self.restart.send_modify(|v| *v = v.wrapping_add(1));
    }
}

impl AppState {
    pub fn serving(&self) -> bool {
        !self.coordination.stopping.load(Ordering::Acquire)
            && self.coordination.ready.load(Ordering::Acquire)
            && self.meta.cluster_store().is_none_or(|db| db.active())
    }

    pub fn worker_leader(&self) -> bool {
        self.coordination.leader.load(Ordering::Acquire) && self.serving()
    }
}

/// Stop taking traffic during loss of the session. A live process must
/// still answer its liveness probe while it waits for a new primary.
pub(crate) async fn available(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    let mut epoch = state.coordination.restarts();
    if !state.serving() {
        return ApiError::unavailable().into_response();
    }
    // A request might be waiting for a pool slot, a backend query or a
    // long poll. A lost session must release it even behind a TCP proxy.
    tokio::select! {
        biased;
        _ = epoch.changed() => ApiError::unavailable().into_response(),
        response = next.run(req) => response,
    }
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

pub(crate) async fn start(state: &AppState) -> io::Result<Tasks> {
    if !state.coordination.required {
        return Ok(maintenance(state));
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
        if state.coordination.stopping.load(Ordering::Acquire) {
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
