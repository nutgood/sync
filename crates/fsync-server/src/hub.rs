//! Sequencers, event bus, notifications, connection registry (server.md S-11.6, S-2.3).
//!
//! - **Sequencers** (spec 6.4 "SHOULD route through one sequencer"): one async mutex per
//!   space. An operation that appends to a space's log or keyring or changes its lease
//!   locks the sequencers of every space it touches ([`Hub::lock_spaces`], ascending
//!   `space_id`), runs its single write transaction, publishes its events and only then
//!   releases the guard, so per-space publication follows commit order.
//! - **Space bus**: a broadcast channel per space carrying [`SpaceEvent`]s (capacity
//!   1024; a lagging receiver re-reads from the store, S-11.5).
//! - **Account bus**: a broadcast channel per account carrying [`Notify`] (capacity 256).
//! - **Connection registry**: realtime connections register with their account, device
//!   and session; [`Hub::kill`] tells the matching connections to close with 4401
//!   (session deletion, device removal, machine revocation, account reset).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use bytes::Bytes;
use tokio::sync::{OwnedMutexGuard, broadcast, watch};

/// Capacity of each space bus (S-11.6).
pub const SPACE_BUS_CAPACITY: usize = 1024;
/// Capacity of each account bus (S-11.6).
pub const ACCOUNT_BUS_CAPACITY: usize = 256;

/// Identifies one realtime connection.
pub type ConnId = u64;

/// A durable or transient event of one space (S-11.6).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SpaceEvent {
    /// Keyring entries `first_n ..` (raw canonical bytes), in commit order.
    Keyring { first_n: u32, entries: Vec<Bytes> },
    /// Log records `(seq, head, raw batch)`, in commit order.
    Batches {
        records: Vec<(u64, [u8; 32], Bytes)>,
    },
    /// A large cluster commit. Subscribed sockets refill from the log.
    LogAdvanced { seq: u64 },
    /// An exact keyring range, up to and including a possible removal.
    KeyringRange { first_n: u32, last_n: u32 },
    /// A pre-encoded `LIVE` message from connection `from` (never echoed to it, SI-43).
    #[serde(skip)]
    Live { from: ConnId, frame: Bytes },
    /// A member was removed: connections of that subject stop for this space.
    Removed { subject: [u8; 32] },
    /// The space was deleted.
    Deleted,
}

/// `NOTIFY` kinds (API Realtime, S-11.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum NotifyKind {
    EnrollmentRequested,
    InviteReceived,
    InviteAccepted,
    SpaceAdded,
    ResetStarted,
    MasterBlobFetched,
    CheckpointObjection,
}

impl NotifyKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            NotifyKind::EnrollmentRequested => "enrollment_requested",
            NotifyKind::InviteReceived => "invite_received",
            NotifyKind::InviteAccepted => "invite_accepted",
            NotifyKind::SpaceAdded => "space_added",
            NotifyKind::ResetStarted => "reset_started",
            NotifyKind::MasterBlobFetched => "master_blob_fetched",
            NotifyKind::CheckpointObjection => "checkpoint_objection",
        }
    }
}

/// One `NOTIFY {kind, ref}`; `ref` is lowercase hex for IDs, the raw string for an
/// `enrollment_id` (S-11.5).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Notify {
    pub kind: NotifyKind,
    pub r#ref: String,
}

/// Which connections [`Hub::kill`] closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum KillSelector {
    /// Connections currently authenticated by this session (`token_hash`).
    Session([u8; 32]),
    /// Every connection of this device of this account.
    Device([u8; 32], [u8; 16]),
    /// Every connection of this account.
    Account([u8; 32]),
    /// Every connection (server shutdown).
    All,
}

struct ConnEntry {
    account: [u8; 32],
    device: [u8; 16],
    session: [u8; 32],
    kill: watch::Sender<bool>,
    /// Bumped by [`Hub::reauth`]: the connection re-authorizes its subscriptions.
    reauth: watch::Sender<u64>,
}

#[derive(Default)]
struct Inner {
    sequencers: HashMap<[u8; 16], Weak<tokio::sync::Mutex<()>>>,
    space_buses: HashMap<[u8; 16], broadcast::Sender<Arc<SpaceEvent>>>,
    account_buses: HashMap<[u8; 32], broadcast::Sender<Arc<Notify>>>,
    conns: HashMap<ConnId, ConnEntry>,
}

struct Shared {
    inner: Mutex<Inner>,
    next_conn: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }
}

/// The hub (cheap to clone).
#[derive(Clone)]
pub struct Hub(Arc<Shared>);

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

/// Held while a transaction that touches the locked spaces runs and its events are
/// published (S-2.3).
pub struct SequencerGuard {
    _guards: Vec<OwnedMutexGuard<()>>,
    spaces: Vec<[u8; 16]>,
}

impl SequencerGuard {
    /// The locked spaces, ascending.
    pub fn spaces(&self) -> &[[u8; 16]] {
        &self.spaces
    }
}

impl Hub {
    pub fn new() -> Self {
        Hub(Arc::new(Shared {
            inner: Mutex::new(Inner::default()),
            next_conn: AtomicU64::new(1),
        }))
    }

    /// Locks the sequencers of `spaces` (sorted and deduplicated here) in ascending order.
    pub async fn lock_spaces(&self, spaces: &[[u8; 16]]) -> SequencerGuard {
        let mut sorted = spaces.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mutexes: Vec<Arc<tokio::sync::Mutex<()>>> = {
            let mut g = self.0.lock();
            g.sequencers.retain(|_, w| w.strong_count() > 0);
            sorted
                .iter()
                .map(|s| {
                    if let Some(m) = g.sequencers.get(s).and_then(Weak::upgrade) {
                        m
                    } else {
                        let m = Arc::new(tokio::sync::Mutex::new(()));
                        g.sequencers.insert(*s, Arc::downgrade(&m));
                        m
                    }
                })
                .collect()
        };
        let mut guards = Vec::with_capacity(mutexes.len());
        for m in mutexes {
            guards.push(m.lock_owned().await);
        }
        SequencerGuard {
            _guards: guards,
            spaces: sorted,
        }
    }

    /// Subscribes to a space's events.
    pub fn space_bus(&self, s: [u8; 16]) -> broadcast::Receiver<Arc<SpaceEvent>> {
        let mut g = self.0.lock();
        g.space_buses
            .entry(s)
            .or_insert_with(|| broadcast::channel(SPACE_BUS_CAPACITY).0)
            .subscribe()
    }

    /// Subscribes to an account's notifications.
    pub fn account_bus(&self, a: [u8; 32]) -> broadcast::Receiver<Arc<Notify>> {
        let mut g = self.0.lock();
        g.account_buses
            .entry(a)
            .or_insert_with(|| broadcast::channel(ACCOUNT_BUS_CAPACITY).0)
            .subscribe()
    }

    /// Publishes a space event to current subscribers (none: dropped).
    pub fn publish_space(&self, s: [u8; 16], e: SpaceEvent) {
        let mut g = self.0.lock();
        if let Some(tx) = g.space_buses.get(&s) {
            if tx.receiver_count() == 0 {
                g.space_buses.remove(&s);
            } else {
                let _ = tx.send(Arc::new(e));
            }
        }
    }

    /// Sends a notification to the account's connections (none: dropped).
    pub fn notify(&self, account: [u8; 32], n: Notify) {
        let mut g = self.0.lock();
        if let Some(tx) = g.account_buses.get(&account) {
            if tx.receiver_count() == 0 {
                g.account_buses.remove(&account);
            } else {
                let _ = tx.send(Arc::new(n));
            }
        }
    }

    /// Registers a realtime connection; it is deregistered when the handle drops.
    pub fn register_conn(
        &self,
        account: [u8; 32],
        device: [u8; 16],
        session: [u8; 32],
    ) -> ConnHandle {
        let id = self.0.next_conn.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(false);
        let (rtx, rrx) = watch::channel(0u64);
        self.0.lock().conns.insert(
            id,
            ConnEntry {
                account,
                device,
                session,
                kill: tx,
                reauth: rtx,
            },
        );
        ConnHandle {
            id,
            hub: Arc::downgrade(&self.0),
            killed: rx,
            reauth: rrx,
        }
    }

    /// Tells every matching connection to close (with 4401); returns how many matched.
    pub fn kill(&self, sel: KillSelector) -> usize {
        let g = self.0.lock();
        let mut n = 0;
        for c in g.conns.values() {
            let hit = match sel {
                KillSelector::Session(t) => c.session == t,
                KillSelector::Device(a, d) => c.account == a && c.device == d,
                KillSelector::Account(a) => c.account == a,
                KillSelector::All => true,
            };
            if hit {
                let _ = c.kill.send(true);
                n += 1;
            }
        }
        n
    }

    /// Tells every matching connection to re-authorize its subscriptions (spec 14.2: the
    /// account chain changed which keys its devices hold, AUTHZ-2); returns how many
    /// matched.
    pub fn reauth(&self, sel: KillSelector) -> usize {
        let g = self.0.lock();
        let mut n = 0;
        for c in g.conns.values() {
            let hit = match sel {
                KillSelector::Session(t) => c.session == t,
                KillSelector::Device(a, d) => c.account == a && c.device == d,
                KillSelector::Account(a) => c.account == a,
                KillSelector::All => true,
            };
            if hit {
                c.reauth.send_modify(|v| *v = v.wrapping_add(1));
                n += 1;
            }
        }
        n
    }

    /// Number of registered connections.
    pub fn connection_count(&self) -> usize {
        self.0.lock().conns.len()
    }

    /// Drops buses without subscribers (housekeeping).
    pub fn sweep(&self) {
        let mut g = self.0.lock();
        g.space_buses.retain(|_, tx| tx.receiver_count() > 0);
        g.account_buses.retain(|_, tx| tx.receiver_count() > 0);
        g.sequencers.retain(|_, w| w.strong_count() > 0);
    }
}

/// A registered realtime connection.
pub struct ConnHandle {
    id: ConnId,
    hub: Weak<Shared>,
    killed: watch::Receiver<bool>,
    reauth: watch::Receiver<u64>,
}

impl ConnHandle {
    pub fn id(&self) -> ConnId {
        self.id
    }

    /// After a session refresh (S-11.2): the connection now runs under `session`.
    pub fn set_session(&self, session: [u8; 32]) {
        if let Some(h) = self.hub.upgrade()
            && let Some(c) = h.lock().conns.get_mut(&self.id)
        {
            c.session = session;
        }
    }

    /// Whether the connection was told to close.
    pub fn is_killed(&self) -> bool {
        *self.killed.borrow()
    }

    /// Resolves once the connection must close (4401). Cancel-safe.
    pub async fn killed(&mut self) {
        loop {
            if *self.killed.borrow_and_update() {
                return;
            }
            if self.killed.changed().await.is_err() {
                // The hub is gone (shutdown): close too.
                return;
            }
        }
    }
}

impl ConnHandle {
    /// A receiver that changes whenever [`Hub::reauth`] targets this connection; wait on
    /// it with [`reauth_requested`].
    pub fn reauth_receiver(&self) -> watch::Receiver<u64> {
        self.reauth.clone()
    }
}

/// Resolves when [`Hub::reauth`] targeted the connection of `rx` since the last call.
/// Cancel-safe; never resolves once the hub is gone.
pub async fn reauth_requested(rx: &mut watch::Receiver<u64>) {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

impl Drop for ConnHandle {
    fn drop(&mut self) {
        if let Some(h) = self.hub.upgrade() {
            h.lock().conns.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// server.md S-2.3: sequencers serialize operations per space and lock in ascending
    /// order regardless of the caller's order.
    #[tokio::test]
    async fn sequencers_serialize_per_space() {
        let hub = Hub::new();
        let a = [1u8; 16];
        let b = [2u8; 16];
        let g = hub.lock_spaces(&[b, a, b]).await;
        assert_eq!(g.spaces(), &[a, b]);
        let hub2 = hub.clone();
        let t = tokio::spawn(async move {
            let _g = hub2.lock_spaces(&[a]).await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!t.is_finished(), "second locker must wait");
        // Another space is independent.
        let _c = tokio::time::timeout(Duration::from_secs(1), hub.lock_spaces(&[[3u8; 16]]))
            .await
            .unwrap();
        drop(g);
        tokio::time::timeout(Duration::from_secs(1), t)
            .await
            .unwrap()
            .unwrap();
    }

    /// server.md S-11.6: space and account buses deliver in order; publishing without
    /// subscribers is a no-op.
    #[tokio::test]
    async fn buses_deliver_in_order() {
        let hub = Hub::new();
        let s = [9u8; 16];
        hub.publish_space(s, SpaceEvent::Deleted); // nobody listening
        let mut rx = hub.space_bus(s);
        hub.publish_space(
            s,
            SpaceEvent::Keyring {
                first_n: 1,
                entries: vec![Bytes::from_static(b"a")],
            },
        );
        hub.publish_space(s, SpaceEvent::Deleted);
        assert!(matches!(
            *rx.recv().await.unwrap(),
            SpaceEvent::Keyring { first_n: 1, .. }
        ));
        assert_eq!(*rx.recv().await.unwrap(), SpaceEvent::Deleted);

        let acct = [7u8; 32];
        let mut ab = hub.account_bus(acct);
        hub.notify(
            acct,
            Notify {
                kind: NotifyKind::ResetStarted,
                r#ref: hex::encode(acct),
            },
        );
        let n = ab.recv().await.unwrap();
        assert_eq!(n.kind.as_str(), "reset_started");
        drop(ab);
        drop(rx);
        hub.sweep();
        assert!(hub.0.lock().space_buses.is_empty());
        assert!(hub.0.lock().account_buses.is_empty());
    }

    /// server.md S-11.2: kill by session, device, account; handles deregister on drop.
    #[tokio::test]
    async fn kill_selectors() {
        let hub = Hub::new();
        let a = [1u8; 32];
        let mut c1 = hub.register_conn(a, [1; 16], [11; 32]);
        let mut c2 = hub.register_conn(a, [2; 16], [12; 32]);
        let c3 = hub.register_conn([3; 32], [3; 16], [13; 32]);
        assert_eq!(hub.connection_count(), 3);
        assert_eq!(hub.kill(KillSelector::Session([11; 32])), 1);
        tokio::time::timeout(Duration::from_secs(1), c1.killed())
            .await
            .unwrap();
        assert!(!c2.is_killed());
        c2.set_session([99; 32]);
        assert_eq!(hub.kill(KillSelector::Session([12; 32])), 0);
        assert_eq!(hub.kill(KillSelector::Device(a, [2; 16])), 1);
        tokio::time::timeout(Duration::from_secs(1), c2.killed())
            .await
            .unwrap();
        assert_eq!(hub.kill(KillSelector::Account([3; 32])), 1);
        assert!(c3.is_killed());
        drop((c1, c2, c3));
        assert_eq!(hub.connection_count(), 0);
    }
}
