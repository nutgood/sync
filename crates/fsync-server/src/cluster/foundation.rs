//! One admitted FoundationDB replica. Losing a heartbeat or the ordered
//! relay cursor closes sockets and restarts the entire admission, including
//! its peer identity. Nothing is served from a partially rebuilt view.
mod transport;

use super::{Startup, events, live, maintenance, next_beat};
use crate::{
    AppState, Replica, StoreError,
    ratelimit::{Budget, Charge, Rate},
    store::{
        ClusterStore, DatabaseActivity, FoundationStore,
        foundation::{Admission, CONTROL_TIMEOUT_MS, Control, Cursor, Peer, Pulse},
    },
};
use bytes::Bytes;
use std::{
    io,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::{sleep, timeout},
};

const SECOND: Duration = Duration::from_secs(1);
const HEARTBEAT_DEADLINE: Duration = Duration::from_millis(CONTROL_TIMEOUT_MS as u64 + 200);
const LIVE_AGE: Duration = Duration::from_secs(2);
const MAX_GAP: Duration = SECOND.saturating_mul(20);
const RETENTION: Duration = SECOND.saturating_mul(60);
type Pending = (Instant, Bytes);

fn unavailable<E>(_: E) -> io::Error {
    io::Error::other("FoundationDB coordination interrupted")
}

async fn control<T: Send + 'static>(
    work: Control,
    db: &FoundationStore,
    f: impl FnOnce(&FoundationStore) -> Result<T, StoreError> + Send + 'static,
) -> io::Result<T> {
    db.control(work, f).await.map_err(|e| match e {
        StoreError::Backend(msg) => io::Error::other(msg),
        StoreError::Interrupted => {
            io::Error::new(io::ErrorKind::ConnectionReset, "admission interrupted")
        }
        StoreError::Conflict => io::Error::new(io::ErrorKind::WouldBlock, "admission changed"),
        StoreError::Superseded => io::Error::new(
            io::ErrorKind::AddrInUse,
            "another server holds the deployment or LIVE address",
        ),
        _ => unavailable(e),
    })
}

#[async_trait::async_trait]
impl ClusterStore for FoundationStore {
    async fn participate(&self, state: &AppState, started: &mut Option<Startup>) -> io::Result<()> {
        session(self, state, started).await
    }
    fn disconnect(&self) {
        self.offline();
    }
    async fn shutdown(&self) {
        if !matches!(
            timeout(
                HEARTBEAT_DEADLINE,
                control(Control::Heartbeat, self, FoundationStore::leave)
            )
            .await,
            Ok(Ok(()))
        ) {
            tracing::warn!("FoundationDB admission will be released by expiry");
        }
    }
    fn active(&self) -> bool {
        self.current().is_ok()
    }
    fn check_replication(&self) -> Result<(), StoreError> {
        self.current().map(drop)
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
    fn traffic_batch_limit(&self) -> usize {
        128
    }
    fn charge(
        &self,
        buckets: &mut [([u8; 32], Rate)],
        cost: f64,
        budget: Budget,
        requests: usize,
    ) -> Result<Charge, StoreError> {
        self.charge(buckets, cost, budget, requests)
    }
    fn sweep_limits(&self) -> Result<u64, StoreError> {
        self.sweep_limits()
    }
    fn scan_lanes(&self) -> usize {
        4
    }
}

struct Session<'a>(&'a FoundationStore);
impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.0.offline();
    }
}

async fn beat(
    db: &FoundationStore,
    admission: &Arc<Admission>,
    join: bool,
    workers: bool,
) -> io::Result<Pulse> {
    timeout(HEARTBEAT_DEADLINE, async {
        loop {
            let a = admission.clone();
            let start = Instant::now();
            let result = control(Control::Heartbeat, db, move |db| {
                if join {
                    db.pulse(&a, true, workers)
                } else {
                    db.renew(&a, workers)
                }
            })
            .await;
            if matches!(&result, Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
                // A wave of new replicas serializes on the registry.
                // Keep this session and jitter outside the transaction.
                sleep(crate::store::write_backoff(3)).await;
                continue;
            }
            let pulse = result?;
            db.bind(admission, start).map_err(unavailable)?;
            return Ok(pulse);
        }
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

async fn session(
    db: &FoundationStore,
    state: &AppState,
    started: &mut Option<Startup>,
) -> io::Result<()> {
    let _guard = Session(db);
    let transport = if state.cfg.cluster {
        let addr = state
            .cfg
            .foundationdb
            .live_addr
            .ok_or_else(|| unavailable(()))?;
        Some(transport::Transport::bind(addr).await?)
    } else {
        None
    };
    let joining = Instant::now();
    let (admission, pulse) = loop {
        let admission =
            Admission::new(transport.as_ref().map(|t| t.endpoint())).map_err(unavailable)?;
        match beat(db, &admission, true, state.cfg.workers.enabled).await {
            Err(e)
                if joining.elapsed() < SECOND * 10
                    && matches!(
                        e.kind(),
                        io::ErrorKind::AddrInUse
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::TimedOut
                    ) =>
            {
                sleep(SECOND / 4).await
            }
            result => break (admission, result?),
        }
    };
    let (peers, view) = watch::channel(Arc::new(pulse.peers.clone()));
    let (input, incoming) = mpsc::channel(128);
    let cursor = db.after(pulse.version);
    let local = admission.live.subscribe();
    let steward = heartbeat(db, state, &admission, &peers, pulse, started);
    let events = async {
        if let Some(t) = transport {
            tokio::select! {
                result=t.run(state,&admission,view,input)=>result,
                result=relay(db,state,cursor,local,incoming)=>result,
            }
        } else {
            std::future::pending().await
        }
    };
    tokio::select! {
        biased;
        result=steward=>result,
        result=events=>result,
        result=cleanup(db,state,&admission,peers.subscribe())=>result,
    }
}

async fn heartbeat(
    db: &FoundationStore,
    state: &AppState,
    a: &Arc<Admission>,
    peers: &watch::Sender<Arc<Vec<Peer>>>,
    mut pulse: Pulse,
    started: &mut Option<Startup>,
) -> io::Result<()> {
    // The listener and relay are already running while a new member joins.
    // Do not accept subscriptions until earlier replicas have read a roster
    // that includes its address and certificate. An expired peer no longer
    // contributes to the minimum. The first replica never waits for itself.
    let barrier = if pulse.peers.is_empty() {
        i64::MIN
    } else {
        control(Control::Heartbeat, db, FoundationStore::live_barrier).await?
    };
    let mut workers = None;
    let mut ready = false;
    let mut tick = tokio::time::interval(SECOND);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    loop {
        if state.coordination.stopped() {
            return Ok(());
        }
        if !pulse.leader && workers.is_some() {
            return Err(unavailable(()));
        }
        if **peers.borrow() != pulse.peers {
            peers.send_replace(Arc::new(pulse.peers));
        }
        let observed = ready || pulse.min_peer_version >= barrier;
        // A draining server keeps a lease it has but never takes a new one.
        if observed && pulse.leader && workers.is_none() && !state.coordination.stopping() {
            workers = Some(maintenance(state));
        }
        if !ready && observed {
            state.coordination.pid.store(a.id(), Ordering::Release);
            state.coordination.ready.store(true, Ordering::Release);
            if let Some(sender) = started.take() {
                let _ = sender.send(Ok(()));
            }
            ready = true;
        }
        next_beat(state, &mut tick, &mut workers).await;
        let candidate = state.cfg.workers.enabled && !state.coordination.stopping();
        pulse = beat(db, a, false, candidate).await?;
    }
}

async fn cleanup(
    db: &FoundationStore,
    state: &AppState,
    a: &Arc<Admission>,
    peers: watch::Receiver<Arc<Vec<Peer>>>,
) -> io::Result<()> {
    // Also run in deployments without periodic protocol workers. Orphans
    // and the relay are properties of the database, not user retention.
    // A database recovery can jump many seconds of versions at once.
    // Trim only through a read version observed a full minute ago here.
    let mut history = std::collections::VecDeque::<(Instant, i64)>::new();
    loop {
        sleep(SECOND * 10).await;
        if peers.borrow().iter().any(|other| other.id < a.id()) {
            continue;
        }
        let mut before = None;
        while history
            .front()
            .is_some_and(|(at, _)| at.elapsed() >= RETENTION)
        {
            before = history.pop_front().map(|(_, version)| version);
        }
        let store = db.clone();
        match tokio::task::spawn_blocking(move || store.maintain(before)).await {
            Ok(Ok(version)) if state.cfg.cluster => history.push_back((Instant::now(), version)),
            Ok(Ok(_)) => {}
            _ => tracing::warn!("FoundationDB relay and orphan cleanup deferred"),
        }
    }
}

fn dropped(state: &AppState, n: u64) {
    state
        .coordination
        .live_dropped
        .fetch_add(n, Ordering::Relaxed);
}

/// A batch is eligible for delivery only after the receiver has processed
/// a durable snapshot *newer* than its arrival. This includes removals
/// and revocations that committed before a cursor was sent.
async fn relay(
    db: &FoundationStore,
    state: &AppState,
    mut cursor: Cursor,
    mut local: broadcast::Receiver<Bytes>,
    mut incoming: mpsc::Receiver<Pending>,
) -> io::Result<()> {
    let mut waiting = Vec::new();
    let mut behind = false;
    let mut last = Instant::now();
    loop {
        if !behind {
            tokio::select! {
                _=sleep(Duration::from_millis(75))=>{},
                _=state.coordination.wake.notified()=>{},
                Some(frame)=incoming.recv()=>waiting.push(frame),
                msg=local.recv()=>match msg {
                    Ok(frame)=>waiting.push((Instant::now(),frame)),
                    Err(broadcast::error::RecvError::Lagged(n))=>dropped(state,n),
                    Err(_)=>return Err(unavailable(())),
                },
            }
            if last.elapsed() < Duration::from_millis(2) {
                sleep(Duration::from_millis(2)).await;
            }
            while waiting.len() < 128 {
                match local.try_recv() {
                    Ok(frame) => waiting.push((Instant::now(), frame)),
                    Err(broadcast::error::TryRecvError::Lagged(n)) => dropped(state, n),
                    Err(_) => break,
                }
            }
            while waiting.len() < 256 {
                let Ok(frame) = incoming.try_recv() else {
                    break;
                };
                waiting.push(frame);
            }
        }
        let page = timeout(
            HEARTBEAT_DEADLINE,
            control(Control::Relay, db, move |db| db.poll(&cursor)),
        )
        .await
        .map_err(unavailable)??;
        cursor = page.cursor;
        // poll checks the exact retained floor. Versions can jump on
        // recovery, so measure the operator-facing gap on a local clock.
        let gap = last.elapsed();
        if gap > MAX_GAP {
            return Err(unavailable(()));
        }
        last = Instant::now();
        let c = &state.coordination;
        c.relay_polls.fetch_add(1, Ordering::Relaxed);
        c.relay_records
            .fetch_add(page.records.len() as u64, Ordering::Relaxed);
        c.relay_gap_ms
            .store(gap.as_millis() as u64, Ordering::Relaxed);
        for record in page.records {
            state.apply_effects(events::decode(&record)?).await;
        }
        behind = !page.caught_up;
        if !behind {
            for (at, frame) in waiting.drain(..) {
                if at.elapsed() <= LIVE_AGE {
                    live::publish(state, frame);
                } else {
                    dropped(state, 1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
