//! Coordination for shared object stores. A dedicated PostgreSQL session
//! both gates admission and owns the maintenance lease. File installations
//! continue to use the host's data directory lock, without an extra client.
//!
//! Two-int advisory keys in this database use 65109, then 1 for migrations,
//! 2 for the deployment mode, and 3 for periodic workers. Advisory locks
//! expire with the database session. Never put this through a transaction
//! pooler.

mod events;
mod live;
mod status;
pub use status::{Replica, ReplicaSample};
#[cfg(test)]
mod tests;

pub(crate) use events::enqueue;
use std::future::poll_fn;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep, timeout};
use tokio_postgres::Client;

use crate::{ApiError, AppState, Workers};

const HEARTBEAT: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(8);

pub(crate) struct Coordination {
    pub(crate) required: bool,
    ready: AtomicBool,
    stopping: AtomicBool,
    probe: Arc<tokio::sync::Semaphore>,
    pub(crate) wake: tokio::sync::Notify,
    pub(crate) live_dropped: std::sync::atomic::AtomicU64,
    started: std::time::Instant,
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
            started: std::time::Instant::now(),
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
    }

    pub fn worker_leader(&self) -> bool {
        self.coordination.leader.load(Ordering::Acquire)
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

type Startup = oneshot::Sender<io::Result<()>>;

async fn supervise(state: AppState, started: Startup) {
    let mut started = Some(started);
    let mut delay = 1;
    loop {
        let result = session(&state, &mut started).await;
        if state.serving() {
            delay = 1;
        }
        state.coordination.disconnect();
        if let Some(pg) = state.meta.postgres() {
            pg.disconnect();
        }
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
        sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(10);
    }
}

// Only static messages cross this boundary. A driver error can carry
// server-supplied text, database names or connection information.
fn disconnected<E>(_: E) -> io::Error {
    io::Error::other("PostgreSQL coordination session unavailable")
}

async fn session(state: &AppState, started: &mut Option<Startup>) -> io::Result<()> {
    let (mut options, tls) = state
        .meta
        .postgres()
        .ok_or_else(|| disconnected(()))?
        .target();
    options.application_name("fsync-coordination");
    let (client, mut connection) = timeout(TIMEOUT, options.connect(tls))
        .await
        .map_err(disconnected)?
        .map_err(disconnected)?;
    // Poll the driver in this future so cancellation always drops the
    // connection (and both advisory locks), even during a reconnect.
    let (tx, rx) = mpsc::channel(1024);
    let driver = async {
        loop {
            let msg = poll_fn(|cx| connection.poll_message(cx))
                .await
                .ok_or_else(|| disconnected(()))?
                .map_err(disconnected)?;
            if let tokio_postgres::AsyncMessage::Notification(n) = msg
                && n.channel() == "fsync_live_v1"
            {
                // Only best-effort LIVE enters this bounded queue. Dropping a
                // fragment is safe, and must never interrupt durable delivery.
                match tx.try_reserve() {
                    Ok(slot) => slot.send(events::Ticket {
                        payload: n.payload().to_owned(),
                        sender: n.process_id(),
                        received: tokio::time::Instant::now(),
                    }),
                    Err(_) => {
                        state
                            .coordination
                            .live_dropped
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    };
    tokio::select! {
        result = driver => result,
        result = participate(state, started, &client, rx) => result,
    }
}

/// Check in a new statement after admission. A query that checked in
/// the same snapshot could admit a paused binary after a migration.
async fn compatible(client: &Client) -> io::Result<()> {
    use crate::store::postgres::{VERSION, VERSION_SQL};
    let row = timeout(TIMEOUT, client.query_typed_one(VERSION_SQL, &[]))
        .await
        .map_err(disconnected)?
        .map_err(disconnected)?;
    if row.try_get::<_, i32>(0).map_err(disconnected)? != VERSION {
        return Err(io::Error::other("unsupported PostgreSQL schema version"));
    }
    Ok(())
}

async fn participate(
    state: &AppState,
    started: &mut Option<Startup>,
    client: &Client,
    rx: mpsc::Receiver<events::Ticket>,
) -> io::Result<()> {
    // A fresh identity for this admission, in a positive bigint range
    // disjoint from table locks (0x5359...), row gates and two-int locks.
    let token = (crate::ids::random_u64().map_err(disconnected)? as i64 & 0x1fff_ffff_ffff_ffff)
        | 0x2000_0000_0000_0000;
    let admission = if state.cfg.cluster {
        "SELECT pg_backend_pid(), pg_try_advisory_lock_shared(65109, 2), pg_try_advisory_lock($1::bigint)"
    } else {
        "SELECT pg_backend_pid(), pg_try_advisory_lock(65109, 2), pg_try_advisory_lock($1::bigint)"
    };
    let row = timeout(TIMEOUT, client.query_one(admission, &[&token]))
        .await
        .map_err(disconnected)?
        .map_err(disconnected)?;
    let pid: i32 = row.get(0);
    if !row.get::<_, bool>(1) {
        return Err(io::Error::other(
            "another server holds this database in an incompatible mode, stop it before changing FSYNC_CLUSTER",
        ));
    }

    if !row.get::<_, bool>(2) {
        return Err(disconnected(()));
    }
    compatible(client).await?;
    state.coordination.pid.store(pid, Ordering::Release);
    if state.cfg.cluster {
        timeout(TIMEOUT, state.coordination.live.join(client))
            .await
            .map_err(disconnected)??;
        timeout(TIMEOUT, client.batch_execute("LISTEN fsync_live_v1"))
            .await
            .map_err(disconnected)?
            .map_err(disconnected)?;
    }

    // The listener uses a dedicated connection. Also prove an ordinary
    // checkout works after primary loss before returning to the load balancer.
    // A timed-out driver call must not accumulate probes on every retry.
    let permit = state
        .coordination
        .probe
        .clone()
        .try_acquire_owned()
        .map_err(disconnected)?;
    let meta = state.meta.clone();
    let mut lease = meta
        .postgres()
        .ok_or_else(|| disconnected(()))?
        .bind_session(token);
    timeout(
        TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let pg = meta.postgres().ok_or_else(|| disconnected(()))?;
            pg.verify_primary().map_err(disconnected)
        }),
    )
    .await
    .map_err(disconnected)?
    .map_err(disconnected)??;

    let beats = heartbeat(state, started, client, pid);
    // A replacement pool connection may find the new primary before the
    // original coordinator socket detects its loss. Stop serving immediately.
    tokio::select! {
        biased;
        _ = lease.wait_for(|v| *v != crate::store::postgres::Admission::Bound(token)) => Err(disconnected(())),
        result = async {
            if state.cfg.cluster {
                events::relay(state, rx, token, beats).await
            } else {
                beats.await
            }
        } => result,
    }
}

async fn heartbeat(
    state: &AppState,
    started: &mut Option<Startup>,
    client: &Client,
    pid: i32,
) -> io::Result<()> {
    let mut tick = interval(HEARTBEAT);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut workers = None;
    loop {
        tick.tick().await;
        if state.coordination.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        // Never acquire a second copy of a session-level lock. A worker
        // candidate tries again only if another replica held the lease.
        let candidate = state.cfg.workers.enabled && workers.is_none();
        let row = timeout(
            TIMEOUT,
            client.query_one(
                "SELECT pg_backend_pid() = $1 AND NOT pg_is_in_recovery()
                 AND (NOT $3::bool OR EXISTS (SELECT FROM pg_listening_channels() channel
                         WHERE channel = 'fsync_live_v1')),
                CASE WHEN $2::bool THEN pg_try_advisory_lock(65109, 3)
                     ELSE false END",
                &[&pid, &candidate, &state.cfg.cluster],
            ),
        )
        .await
        .map_err(disconnected)?
        .map_err(disconnected)?;
        if !row.get::<_, bool>(0) {
            return Err(io::Error::other("lost dedicated PostgreSQL session"));
        }
        if row.get::<_, bool>(1) {
            workers = Some(maintenance(state));
        }
        state.coordination.ready.store(true, Ordering::Release);
        if let Some(started) = started.take() {
            let _ = started.send(Ok(()));
        }
    }
}
