//! Sequencers, event bus, notifications, connection registry (server.md S-11.6, S-2.3).
//!
//! - **Sequencers** (spec 6.4 "SHOULD route through one sequencer"): one async mutex per
//!   space. An operation that appends to a space's log or keyring or changes its lease
//!   locks the sequencers of every space it touches ([`Hub::lock_spaces`], ascending
//!   `space_id`), runs its single write transaction, publishes its events and only then
//!   releases the guard, so per-space publication follows commit order.
//! - **Space bus**: a broadcast topic per space carrying [`SpaceEvent`]s (at most 1024
//!   and 4 MiB unread; a lagging receiver re-reads from the store, S-11.5).
//! - **Account bus**: a broadcast topic per account carrying [`Notify`] (at most 256 and
//!   64 KiB unread).
//! - **Connection registry**: realtime connections register with their account, device
//!   and session; [`Hub::kill`] tells the matching connections to close with 4401
//!   (session deletion, device removal, machine revocation, account reset).
//!
//! Sequencers and topics exist only while they are used, on every replica: the last guard
//! or receiver to drop removes them.

mod bus;
mod sequencer;

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use bytes::Bytes;
use tokio::sync::watch;

use bus::{Bus, Receiver};
pub use sequencer::SequencerGuard;
use sequencer::Sequencers;

/// Capacity of each space bus (S-11.6).
pub const SPACE_BUS_CAPACITY: usize = 1024;
/// Most payload bytes each space bus retains.
pub const SPACE_BUS_MAX_BYTES: usize = 4 << 20;
/// Capacity of each account bus (S-11.6).
pub const ACCOUNT_BUS_CAPACITY: usize = 256;
/// Most payload bytes each account bus retains.
pub const ACCOUNT_BUS_MAX_BYTES: usize = 64 << 10;

/// Receives a space's events.
pub type SpaceReceiver = Receiver<[u8; 16], SpaceEvent>;
/// Receives an account's notifications.
pub type AccountReceiver = Receiver<[u8; 32], Notify>;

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
    /// Recheck subscribers and signal a visibility change to online
    /// accounts, without sending this space's identity to nonmembers.
    ServerAccessChanged,
}

impl SpaceEvent {
    /// Approximate memory held by the event.
    fn bytes(&self) -> usize {
        let payload = match self {
            SpaceEvent::Keyring { entries, .. } => {
                entries.iter().map(|e| size_of::<Bytes>() + e.len()).sum()
            }
            SpaceEvent::Batches { records } => records
                .iter()
                .map(|r| size_of_val(r) + r.2.len())
                .sum::<usize>(),
            SpaceEvent::Live { frame, .. } => frame.len(),
            SpaceEvent::LogAdvanced { .. }
            | SpaceEvent::KeyringRange { .. }
            | SpaceEvent::Removed { .. }
            | SpaceEvent::ServerAccessChanged
            | SpaceEvent::Deleted => 0,
        };
        size_of::<SpaceEvent>() + payload
    }

    /// Replaces durable contents too large for the bus by their position in the store.
    /// Unlike lag, this keeps the event's place: a removed member still gets the keyring
    /// range with its removal.
    fn compact(self) -> SpaceEvent {
        if self.bytes() <= SPACE_BUS_MAX_BYTES {
            return self;
        }
        match self {
            SpaceEvent::Batches { records } => SpaceEvent::LogAdvanced {
                seq: records.last().map_or(0, |r| r.0),
            },
            SpaceEvent::Keyring { first_n, entries } => SpaceEvent::KeyringRange {
                first_n,
                last_n: first_n + (entries.len() as u32).saturating_sub(1),
            },
            other => other,
        }
    }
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

struct Shared {
    sequencers: Arc<Sequencers>,
    spaces: Arc<Bus<[u8; 16], SpaceEvent>>,
    accounts: Arc<Bus<[u8; 32], Notify>>,
    server_access: watch::Sender<()>,
    conns: Mutex<HashMap<ConnId, ConnEntry>>,
    next_conn: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Removes `key`, and most of the table once it is nearly empty: a peak of short-lived
/// entries must not pin its memory.
fn remove_and_shrink<K: Eq + Hash + Borrow<Q>, V, Q: Eq + Hash>(map: &mut HashMap<K, V>, key: &Q) {
    map.remove(key);
    if map.capacity() > 1024 && map.len() < map.capacity() / 8 {
        map.shrink_to(map.len() * 2);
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

impl Hub {
    pub fn new() -> Self {
        Hub(Arc::new(Shared {
            sequencers: Arc::default(),
            spaces: Bus::new(SPACE_BUS_CAPACITY, SPACE_BUS_MAX_BYTES),
            accounts: Bus::new(ACCOUNT_BUS_CAPACITY, ACCOUNT_BUS_MAX_BYTES),
            server_access: watch::channel(()).0,
            conns: Mutex::default(),
            next_conn: AtomicU64::new(1),
        }))
    }

    /// Locks the sequencers of `spaces` (sorted and deduplicated here) in ascending order.
    pub async fn lock_spaces(&self, spaces: &[[u8; 16]]) -> SequencerGuard {
        self.0.sequencers.lock(spaces).await
    }

    /// Subscribes to a space's events.
    pub fn space_bus(&self, s: [u8; 16]) -> SpaceReceiver {
        self.0.spaces.subscribe(s)
    }

    /// Subscribes to an account's notifications.
    pub fn account_bus(&self, a: [u8; 32]) -> AccountReceiver {
        self.0.accounts.subscribe(a)
    }

    /// Coalesce changes to all-user imports. Never enumerate accounts or
    /// store one notification per account.
    pub(crate) fn server_access(&self) -> watch::Receiver<()> {
        self.0.server_access.subscribe()
    }

    /// Publishes a space event to current subscribers (none: dropped).
    pub fn publish_space(&self, s: [u8; 16], e: SpaceEvent) {
        if matches!(e, SpaceEvent::ServerAccessChanged) {
            self.0.server_access.send_replace(());
        }
        let e = e.compact();
        let bytes = e.bytes();
        self.0.spaces.publish(&s, e, bytes);
    }

    /// Sends a notification to the account's connections (none: dropped).
    pub fn notify(&self, account: [u8; 32], n: Notify) {
        let bytes = size_of::<Notify>() + n.r#ref.len();
        self.0.accounts.publish(&account, n, bytes);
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
        lock(&self.0.conns).insert(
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
        let conns = lock(&self.0.conns);
        let mut n = 0;
        for c in conns.values() {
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
        let conns = lock(&self.0.conns);
        let mut n = 0;
        for c in conns.values() {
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
        lock(&self.0.conns).len()
    }

    /// Kept for callers that used to schedule periodic topic cleanup.
    #[deprecated(note = "topics and sequencers are removed when the last handle drops")]
    pub fn sweep(&self) {}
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
            && let Some(c) = lock(&h.conns).get_mut(&self.id)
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
            remove_and_shrink(&mut lock(&h.conns), &self.id);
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
        assert_eq!((hub.0.spaces.len(), hub.0.accounts.len()), (0, 0));
    }

    /// Unread payloads are bounded by bytes, and contents that alone exceed the bound keep
    /// their place as a position to read from the store.
    #[tokio::test]
    async fn space_payloads_are_bounded() {
        let hub = Hub::new();
        let s = [9u8; 16];
        let mut rx = hub.space_bus(s);
        let mib = Bytes::from(vec![0u8; 1 << 20]);
        let batches = |seqs: std::ops::Range<u64>| SpaceEvent::Batches {
            records: seqs.map(|n| (n, [0; 32], mib.clone())).collect(),
        };
        for n in 1..=10 {
            hub.publish_space(s, batches(n..n + 1));
        }
        assert!(matches!(
            rx.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(7))
        ));
        for n in 8..=10 {
            assert_eq!(*rx.recv().await.unwrap(), batches(n..n + 1));
        }

        let keyring = SpaceEvent::Keyring {
            first_n: 5,
            entries: vec![mib.clone(); 4],
        };
        hub.publish_space(s, keyring);
        hub.publish_space(s, SpaceEvent::Removed { subject: [1; 32] });
        hub.publish_space(s, batches(11..16));
        for want in [
            SpaceEvent::KeyringRange {
                first_n: 5,
                last_n: 8,
            },
            SpaceEvent::Removed { subject: [1; 32] },
            SpaceEvent::LogAdvanced { seq: 15 },
        ] {
            assert_eq!(*rx.recv().await.unwrap(), want);
        }
    }

    /// A sequencer goes away with its last holder or waiter, including a cancelled one,
    /// and stays the same mutex until then.
    #[tokio::test]
    async fn sequencers_are_removed_when_unused() {
        let hub = Hub::new();
        let (a, b) = ([1u8; 16], [2u8; 16]);
        let held = hub.lock_spaces(&[b]).await;
        let both = [a, b];
        // Holds `a`, waits for `b`, then is cancelled.
        let waiter = tokio::time::timeout(Duration::from_millis(10), hub.lock_spaces(&both));
        assert!(waiter.await.is_err());
        assert_eq!(hub.0.sequencers.len(), 1, "only `b` is in use");
        drop(hub.lock_spaces(&[a]).await);

        let hub2 = hub.clone();
        let next = tokio::spawn(async move { hub2.lock_spaces(&[b]).await });
        tokio::task::yield_now().await;
        drop(held);
        let next = next.await.unwrap();
        let blocked = tokio::time::timeout(Duration::from_millis(10), hub.lock_spaces(&both));
        assert!(
            blocked.await.is_err(),
            "the handed-over lock still excludes"
        );
        drop(next);
        assert_eq!(hub.0.sequencers.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sequencers_exclude_under_contention() {
        let hub = Hub::new();
        let busy: Arc<[std::sync::atomic::AtomicBool; 3]> = Arc::default();
        let tasks: Vec<_> = (0..8u8)
            .map(|t| {
                let (hub, busy) = (hub.clone(), busy.clone());
                tokio::spawn(async move {
                    for i in 0..500u32 {
                        let x = (u32::from(t) + i) as u8 % 3;
                        let pair = [[x; 16], [(x + 1) % 3; 16]];
                        let wait = Duration::from_micros(u64::from(i % 5) * 50);
                        let lock = tokio::time::timeout(wait, hub.lock_spaces(&pair));
                        let Ok(guard) = lock.await else { continue };
                        for s in guard.spaces() {
                            assert!(!busy[usize::from(s[0])].swap(true, Ordering::SeqCst));
                        }
                        tokio::task::yield_now().await;
                        for s in guard.spaces() {
                            busy[usize::from(s[0])].store(false, Ordering::SeqCst);
                        }
                    }
                })
            })
            .collect();
        for t in tasks {
            tokio::time::timeout(Duration::from_secs(30), t)
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(hub.0.sequencers.len(), 0);
    }

    /// Resident memory of idle subscriptions, each to its own space and account:
    /// `HUB_BENCH_TOPICS=10000 cargo test --release -p fsync-server --lib hub_idle_memory --
    /// --ignored --nocapture` (default 50,000). Run it alone.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "memory benchmark"]
    fn hub_idle_memory() {
        fn rss() -> i64 {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        }
        let n: u64 = std::env::var("HUB_BENCH_TOPICS").map_or(50_000, |v| v.parse().unwrap());
        let hub = Hub::new();
        let mut key = [0u8; 32];
        let start = rss();
        // Later rounds show that memory the allocator keeps after a drop is reused.
        for round in 1..=4 {
            let (mut spaces, mut accounts) = (Vec::new(), Vec::new());
            for i in 0..n {
                key[..8].copy_from_slice(&i.to_le_bytes());
                spaces.push(hub.space_bus(key[..16].try_into().unwrap()));
            }
            let with_spaces = rss();
            for i in 0..n {
                key[..8].copy_from_slice(&i.to_le_bytes());
                accounts.push(hub.account_bus(key));
            }
            let with_both = rss();
            drop((spaces, accounts));
            let topics = hub.0.spaces.len() + hub.0.accounts.len();
            println!(
                "round {round}, RSS over start: {n} spaces {} KiB, with {n} accounts {} KiB, \
                 after drop {} KiB and {topics} topics",
                with_spaces - start,
                with_both - start,
                rss() - start,
            );
            assert_eq!(topics, 0);
        }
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
