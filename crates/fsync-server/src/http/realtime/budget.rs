//! What all realtime connections of this process may use together.
//!
//! Every connection holds a slot from before its upgrade until its writer ended. Queued
//! payloads are charged to one byte budget in three parts:
//!
//! - a **floor** set aside for each connection slot, a quarter of it for events. Small
//!   messages and events use it, so stalled clients cannot delay those of others;
//! - a **shared** rest, for larger messages. Optional use stops when half of it is
//!   taken: `LIVE`, and events that can be read back from the store. A message to a client
//!   may wait for it, holding no payload; meanwhile clients that hold some without reading
//!   are disconnected ([`Share::must_yield`]);
//! - a **lane** of an eighth for clients that took their last large message promptly, so
//!   they do not queue behind a crowd that does not read.
//!
//! Subscribing and reading a backlog each take turns at the store, so that a crowd that
//! reconnects does not make every other request wait for its transactions.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

use crate::config::RealtimeConfig;

/// Most bytes set aside per connection.
const MAX_FLOOR: usize = 16 << 10;
/// Store transactions run at the same time to subscribe, and as many to read a backlog.
const STORE_TURNS: usize = 8;

/// Use of the realtime limits of this process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RealtimeActivity {
    /// Open connections, including those not authenticated yet.
    pub connections: usize,
    pub connections_peak: usize,
    pub connections_limit: usize,
    /// Upgrades refused with 503 since the process started.
    pub connections_rejected: u64,
    pub subscriptions: usize,
    pub subscriptions_limit: usize,
    /// Payload bytes queued for, or being received from, clients.
    pub queue_bytes: usize,
    pub queue_bytes_peak: usize,
    pub queue_bytes_limit: usize,
    /// Messages waiting for shared queue space now.
    pub queue_waiting: usize,
    /// Connections closed for lack of capacity since the process started: they did not read
    /// while others waited, sent a large message without space for it, or subscribed to
    /// more spaces than were left.
    pub connections_shed: u64,
}

/// The realtime limits of this process (cheap to clone).
#[derive(Clone)]
pub struct Realtime(Arc<Shared>);

struct Shared {
    slots: Arc<Semaphore>,
    max_connections: usize,
    connections_peak: AtomicUsize,
    rejected: AtomicU64,
    subscriptions: Arc<Semaphore>,
    max_subscriptions: usize,
    queue_bytes: usize,
    floor: usize,
    shared_bytes: usize,
    shared: Arc<Semaphore>,
    lane_bytes: usize,
    lane: Arc<Semaphore>,
    subscribing: Semaphore,
    reading: Semaphore,
    used: AtomicUsize,
    used_peak: AtomicUsize,
    waiting: AtomicUsize,
    shed: AtomicU64,
}

impl Realtime {
    pub fn new(cfg: &RealtimeConfig) -> Self {
        let queue_bytes = usize::try_from(cfg.queue_bytes)
            .unwrap_or(usize::MAX)
            .min(u32::MAX as usize);
        let floor = (queue_bytes / 4 / cfg.max_connections.max(1)).min(MAX_FLOOR);
        let rest = queue_bytes - floor * cfg.max_connections;
        let lane_bytes = rest / 8;
        let shared_bytes = rest - lane_bytes;
        Realtime(Arc::new(Shared {
            slots: Arc::new(Semaphore::new(cfg.max_connections)),
            max_connections: cfg.max_connections,
            connections_peak: AtomicUsize::new(0),
            rejected: AtomicU64::new(0),
            subscriptions: Arc::new(Semaphore::new(cfg.max_subscriptions)),
            max_subscriptions: cfg.max_subscriptions,
            queue_bytes,
            floor,
            shared_bytes,
            shared: Arc::new(Semaphore::new(shared_bytes)),
            lane_bytes,
            lane: Arc::new(Semaphore::new(lane_bytes)),
            subscribing: Semaphore::new(STORE_TURNS),
            reading: Semaphore::new(STORE_TURNS),
            used: AtomicUsize::new(0),
            used_peak: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            shed: AtomicU64::new(0),
        }))
    }

    pub fn activity(&self) -> RealtimeActivity {
        let s = &self.0;
        RealtimeActivity {
            connections: s.max_connections - s.slots.available_permits(),
            connections_peak: s.connections_peak.load(Relaxed),
            connections_limit: s.max_connections,
            connections_rejected: s.rejected.load(Relaxed),
            subscriptions: s.max_subscriptions - s.subscriptions.available_permits(),
            subscriptions_limit: s.max_subscriptions,
            queue_bytes: s.used.load(Relaxed),
            queue_bytes_peak: s.used_peak.load(Relaxed),
            queue_bytes_limit: s.queue_bytes,
            queue_waiting: s.waiting.load(Relaxed),
            connections_shed: s.shed.load(Relaxed),
        }
    }

    /// A slot for one more connection. None are left either when every subscription is
    /// taken: a new connection could do nothing with it.
    pub(super) fn admit(&self) -> Option<Arc<Share>> {
        let s = &self.0;
        let slot = (s.subscriptions.available_permits() > 0)
            .then(|| s.slots.clone().try_acquire_owned().ok())
            .flatten();
        let Some(slot) = slot else {
            s.rejected.fetch_add(1, Relaxed);
            return None;
        };
        let open = s.max_connections - s.slots.available_permits();
        s.connections_peak.fetch_max(open, Relaxed);
        Some(Arc::new(Share {
            pool: s.clone(),
            floor: Arc::new(Semaphore::new(s.floor - s.floor / 4)),
            events: Arc::new(Semaphore::new(s.floor / 4)),
            held: AtomicUsize::new(0),
            prompt: AtomicBool::new(false),
            _slot: slot,
        }))
    }
}

/// One connection's part of the limits. The connection ends when this is dropped.
pub(super) struct Share {
    pool: Arc<Shared>,
    floor: Arc<Semaphore>,
    events: Arc<Semaphore>,
    /// Shared bytes this connection holds.
    held: AtomicUsize,
    prompt: AtomicBool,
    _slot: OwnedSemaphorePermit,
}

/// Bytes charged until this is dropped.
pub(super) struct Charge {
    permit: OwnedSemaphorePermit,
    share: Arc<Share>,
    shared: bool,
}

impl Share {
    /// Largest message that never needs shared bytes.
    pub(super) fn floor(&self) -> usize {
        self.pool.floor - self.pool.floor / 4
    }

    /// Shared bytes are getting scarce: use as few as possible.
    pub(super) fn scarce(&self) -> bool {
        self.pool.shared.available_permits() < self.pool.shared_bytes / 2
    }

    /// Someone waits for shared bytes while this connection holds some.
    pub(super) fn must_yield(&self) -> bool {
        self.held.load(Relaxed) > 0 && self.pool.waiting.load(Relaxed) > 0
    }

    /// Whether the client took its last large message promptly.
    pub(super) fn set_prompt(&self, prompt: bool) {
        self.prompt.store(prompt, Relaxed);
    }

    fn lane(&self, bytes: usize) -> Option<Arc<Semaphore>> {
        let usable = self.prompt.load(Relaxed) && bytes <= self.pool.lane_bytes;
        usable.then(|| self.pool.lane.clone())
    }

    /// Counts a connection closed for lack of capacity.
    pub(super) fn shed(&self) {
        self.pool.shed.fetch_add(1, Relaxed);
    }

    fn charge(self: &Arc<Self>, permit: OwnedSemaphorePermit, shared: bool) -> Charge {
        let bytes = permit.num_permits();
        if shared {
            self.held.fetch_add(bytes, Relaxed);
        }
        let used = self.pool.used.fetch_add(bytes, Relaxed) + bytes;
        self.pool.used_peak.fetch_max(used, Relaxed);
        Charge {
            permit,
            share: self.clone(),
            shared,
        }
    }

    pub(super) fn try_floor(self: &Arc<Self>, bytes: usize) -> Option<Charge> {
        let permits = u32::try_from(bytes).ok()?;
        let permit = self.floor.clone().try_acquire_many_owned(permits).ok()?;
        Some(self.charge(permit, false))
    }

    /// Waits for this connection's own messages. `None` after [`Self::end`]. For at most
    /// [`Self::floor`] bytes.
    pub(super) async fn wait_floor(self: &Arc<Self>, bytes: usize) -> Option<Charge> {
        let permit = self.floor.clone().acquire_many_owned(bytes as u32).await;
        Some(self.charge(permit.ok()?, false))
    }

    /// A message larger than everything shared is charged that much.
    fn shared_permits(&self, bytes: usize) -> u32 {
        bytes.min(self.pool.shared_bytes) as u32
    }

    pub(super) fn try_shared(self: &Arc<Self>, bytes: usize) -> Option<Charge> {
        let shared = self.pool.shared.clone();
        let permit = shared.try_acquire_many_owned(self.shared_permits(bytes));
        let permit = permit.ok().or_else(|| {
            let lane = self.lane(bytes)?;
            lane.try_acquire_many_owned(bytes as u32).ok()
        });
        Some(self.charge(permit?, true))
    }

    /// Shared bytes for something optional, which leaves half of them free.
    pub(super) fn try_spare(self: &Arc<Self>, bytes: usize) -> Option<Charge> {
        if self.pool.shared.available_permits() < self.pool.shared_bytes / 2 + bytes {
            return None;
        }
        self.try_shared(bytes)
    }

    /// Bytes for a durable event: spare ones, or else this connection's own, or part of the
    /// lane.
    pub(super) fn try_event(self: &Arc<Self>, bytes: usize) -> Option<Charge> {
        let permits = u32::try_from(bytes).ok()?;
        if let Some(charge) = self.try_spare(bytes) {
            return Some(charge);
        }
        if let Ok(permit) = self.events.clone().try_acquire_many_owned(permits) {
            return Some(self.charge(permit, false));
        }
        // The rest of the lane is for the messages made of these events.
        let lane = self.lane(bytes)?;
        if lane.available_permits() < self.pool.lane_bytes / 2 + bytes {
            return None;
        }
        let permit = lane.try_acquire_many_owned(permits).ok()?;
        Some(self.charge(permit, true))
    }

    /// Waits for shared bytes in turn. Cancel-safe.
    pub(super) async fn wait_shared(self: &Arc<Self>, bytes: usize) -> Option<Charge> {
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Relaxed);
            }
        }
        self.pool.waiting.fetch_add(1, Relaxed);
        let _waiting = Waiting(&self.pool.waiting);
        let shared = self.pool.shared.clone();
        let permit = shared.acquire_many_owned(self.shared_permits(bytes));
        let permit = match self.lane(bytes) {
            Some(lane) => tokio::select! {
                permit = permit => permit,
                permit = lane.acquire_many_owned(bytes as u32) => permit,
            },
            None => permit.await,
        };
        Some(self.charge(permit.ok()?, true))
    }

    /// Most bytes one inbound message is charged, so that the largest one can be received
    /// whatever the configured size.
    pub(super) fn inbound_limit(&self) -> usize {
        self.pool.shared_bytes / 2
    }

    /// Waits for a turn to run one transaction of a SUBSCRIBE.
    pub(super) async fn subscribe_turn(&self) -> Option<SemaphorePermit<'_>> {
        // Never closed.
        self.pool.subscribing.acquire().await.ok()
    }

    /// Waits for a turn to read one page from the store.
    pub(super) async fn read_turn(&self) -> Option<SemaphorePermit<'_>> {
        self.pool.reading.acquire().await.ok()
    }

    /// Room for `n` more subscriptions, if all of them fit.
    pub(super) fn subscriptions(&self, n: usize) -> Option<OwnedSemaphorePermit> {
        let subscriptions = self.pool.subscriptions.clone();
        subscriptions.try_acquire_many_owned(n as u32).ok()
    }

    /// Fails the waits for this connection's own messages.
    pub(super) fn end(&self) {
        self.floor.close();
    }
}

impl Charge {
    pub(super) fn bytes(&self) -> usize {
        self.permit.num_permits()
    }

    pub(super) fn is_all_shared(&self) -> bool {
        self.shared && self.bytes() == self.share.pool.shared_bytes
    }

    /// Gives back what exceeds `bytes`.
    pub(super) fn shrink(&mut self, bytes: usize) {
        let excess = self.bytes().saturating_sub(bytes);
        if excess > 0 {
            self.release(excess);
            drop(self.permit.split(excess));
        }
    }

    fn release(&self, bytes: usize) {
        self.share.pool.used.fetch_sub(bytes, Relaxed);
        if self.shared {
            self.share.held.fetch_sub(bytes, Relaxed);
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.release(self.bytes());
    }
}

#[cfg(test)]
pub(super) fn test_realtime(max_connections: usize, queue_bytes: usize) -> Realtime {
    Realtime::new(&RealtimeConfig {
        max_connections,
        queue_bytes: queue_bytes as u64,
        max_subscriptions: 100,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MIB: usize = 1 << 20;

    #[tokio::test]
    async fn connections_and_subscriptions_are_counted_and_limited() {
        let rt = test_realtime(2, 64 * MIB);
        let a = rt.admit().unwrap();
        let b = rt.admit().unwrap();
        assert!(rt.admit().is_none());
        drop(b);
        let b = rt.admit().unwrap();
        let subs = a.subscriptions(100).unwrap();
        assert!(b.subscriptions(1).is_none());
        drop(b);
        assert!(rt.admit().is_none(), "no subscriptions are left");
        drop(subs);
        drop(a);
        let seen = rt.activity();
        assert_eq!((seen.connections, seen.connections_peak), (0, 2));
        assert_eq!((seen.connections_rejected, seen.subscriptions), (2, 0));
    }

    #[tokio::test]
    async fn optional_use_stops_first_and_floors_stay_available() {
        let rt = test_realtime(4, 64 * MIB);
        let (a, b) = (rt.admit().unwrap(), rt.admit().unwrap());
        let shared = rt.0.shared_bytes;
        let spare = a.try_spare(shared / 2).unwrap();
        assert!(a.try_spare(1).is_none());
        // Durable events still have a little space.
        let event = a.try_event(1000).unwrap();
        assert!(a.try_event(MAX_FLOOR / 4).is_none());
        let rest = a.try_shared(shared / 2).unwrap();
        assert!(a.scarce() && b.try_shared(1).is_none());
        // Another connection's small messages are not affected.
        let small = b.try_floor(b.floor()).unwrap();
        assert_eq!(rt.activity().queue_bytes, shared + 1000 + b.floor());

        assert!(!a.must_yield());
        {
            let mut wait = std::pin::pin!(b.wait_shared(MIB));
            let short = Duration::from_millis(10);
            assert!(tokio::time::timeout(short, &mut wait).await.is_err());
            assert!(a.must_yield() && !b.must_yield());
            drop(rest);
            assert_eq!(wait.await.unwrap().bytes(), MIB);
        }
        assert!(!a.must_yield());
        drop((spare, event, small));
        let seen = rt.activity();
        assert_eq!((seen.queue_bytes, seen.queue_waiting), (0, 0));
        assert_eq!(seen.queue_bytes_peak, shared + 1000 + b.floor());
    }

    #[test]
    fn charges_shrink_and_never_exceed_what_is_shared() {
        let rt = test_realtime(4, 64 * MIB);
        let a = rt.admit().unwrap();
        let mut charge = a.try_shared(usize::MAX).unwrap();
        assert_eq!(charge.bytes(), rt.0.shared_bytes);
        charge.shrink(10);
        charge.shrink(20);
        assert_eq!((charge.bytes(), rt.activity().queue_bytes), (10, 10));
        drop(charge);
        assert_eq!(rt.activity().queue_bytes, 0);
    }
}
