//! A dedicated PostgreSQL session gates every serving pool and owns the
//! maintenance lease. File installations also require an exclusive data
//! directory lock. Only shared object stores allow concurrent API replicas.
//!
//! Two-int advisory keys in this database use 65109, then 1 for migrations,
//! 2 for the deployment mode, and 3 for periodic workers. Advisory locks
//! expire with the database session. Never put this through a transaction
//! pooler.

mod events;
use super::{
    Startup,
    live::{Channel, SCOPE},
    maintenance, next_beat,
};
use crate::{
    AppState, PostgresStore, Replica, StoreError,
    ratelimit::{Budget, Charge, Rate},
    store::{ClusterStore, DatabaseActivity},
};
use crate::{Table, ids};
use std::{future::poll_fn, io, sync::atomic::Ordering, time::Duration};
use tokio::{
    sync::mpsc,
    time::{interval, timeout},
};
use tokio_postgres::Client;
use zeroize::Zeroizing;

pub(super) const HEARTBEAT: Duration = Duration::from_secs(2);
pub(super) const TIMEOUT: Duration = Duration::from_secs(8);

#[async_trait::async_trait]
impl ClusterStore for PostgresStore {
    async fn participate(&self, state: &AppState, started: &mut Option<Startup>) -> io::Result<()> {
        session(state, started).await
    }
    fn disconnect(&self) {
        self.disconnect()
    }
    fn check_replication(&self) -> Result<(), StoreError> {
        self.check_replication()
    }
    fn activity(&self) -> DatabaseActivity {
        self.activity()
    }
    fn report(&self, id: i32, body: &str) -> Result<(), StoreError> {
        self.report(id, body)
    }
    fn replicas(&self, local: i32) -> Result<Vec<Replica>, StoreError> {
        self.replicas(local)
    }
    fn transactional_traffic(&self) -> bool {
        true
    }
    fn charge(
        &self,
        buckets: &mut [([u8; 32], Rate)],
        cost: f64,
        budget: Budget,
        requests: usize,
    ) -> Result<Charge, StoreError> {
        if requests != 1 {
            return Err(StoreError::Aborted);
        }
        let wait = self.charge(buckets, cost, budget)?;
        Ok(Charge::Charged {
            granted: usize::from(wait.is_zero()),
            retry_after: wait,
        })
    }
    fn sweep_limits(&self) -> Result<u64, StoreError> {
        self.sweep_limits()
    }
    fn scan_lanes(&self) -> usize {
        self.scan_lanes()
    }
}
// Only static messages cross this boundary. A driver error can carry
// server-supplied text, database names or connection information.
pub(super) fn disconnected<E>(_: E) -> io::Error {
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

pub(super) async fn participate(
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
        return Err(io::Error::other(if state.cfg.cluster {
            "a server outside cluster mode still holds this database, stop it before setting FSYNC_CLUSTER"
        } else {
            "another server still holds this database. Stop it first. After losing its node, fence that node and \
             start again once PostgreSQL has dropped the session, usually within 20 seconds"
        }));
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
        next_beat(state, &mut tick, &mut workers).await;
        if state.coordination.stopped() {
            return Ok(());
        }
        // Never acquire a second copy of a session-level lock. A worker
        // candidate tries again only if another replica held the lease.
        // A draining server keeps a lease it has but never takes a new one.
        let candidate =
            state.cfg.workers.enabled && workers.is_none() && !state.coordination.stopping();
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

impl Channel {
    pub(super) async fn join(&self, client: &Client) -> io::Result<()> {
        let t = i16::from(Table::Transient.id());
        let candidate = Zeroizing::new(ids::random_bytes::<32>().map_err(disconnected)?);
        client
            .execute(
                "INSERT INTO fsync_transient(t,k,v) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING",
                &[&t, &SCOPE, &&candidate[..]],
            )
            .await
            .map_err(disconnected)?;
        let row = client
            .query_one(
                "SELECT v FROM fsync_transient WHERE t=$1 AND k=$2",
                &[&t, &SCOPE],
            )
            .await
            .map_err(disconnected)?;
        self.install(row.try_get(0).map_err(disconnected)?)
    }
}
