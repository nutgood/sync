//! Ephemeral, member-authenticated traffic on the existing realtime channel
//! (spec §6.6, encoding E-12). A live MAC cannot establish authorship. Never
//! persist or apply these updates to the verified tree or a durable document.
//! The application must still commit edits in signed batches at least once
//! per second while editing.

pub mod cursor;
mod ops;
mod receive;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use fsync_crypto::live::ReplayGuard;
use fsync_proto::codec::Bytes;
use fsync_proto::live::{Live, LivePlain, seal_live};
pub use fsync_proto::live::{LiveOp, LiveOps};
use futures::lock::Mutex;

use crate::inner::{Inner, KeyringView, SpaceCell, Wake};
use crate::keyring::keys::{Deriver, EpochKeys};
use crate::store::{dev_seq_key, table};
use crate::{
    AccountId, DeviceId, Error, Event, MemberId, MemberKind, NodeId, Space, SpaceId, StoreError,
    TableId, WriteBatch,
};

/// Lifetime of a remote presence value. Refresh before expiry or explicitly leave.
pub const PRESENCE_MS: u64 = 6_000;
/// Provisional changes disappear at the earlier of a durable commit or this timeout.
pub const LIVE_OP_MS: u64 = 5_000;
/// Maximum application presence payload per document.
pub const MAX_PRESENCE_BYTES: usize = 4096;

const MAX_CT: usize = 65_536;
const MAX_QUEUE: usize = 64;
const MAX_PRESENCES: usize = 256;
const INTERVAL_MS: u64 = 50;

// Application envelope inside LivePlain::Presence. The authenticated, encrypted
// account hint lets a receiver check a newly enrolled device against a verified
// member chain without fetching every member of a large space.
const PRESENCE_PREFIX: &[u8; 4] = b"FSP1";

/// A current remote participant. Its device ID is a hint, never a signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presence {
    /// Device that sent this update.
    pub device: DeviceId,
    /// Application-defined presence value.
    pub data: Vec<u8>,
}

/// An uncommitted update from a member device. Do not merge this into persistent state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveUpdate {
    /// Sender hint. A member could spoof another member's device.
    pub device: DeviceId,
    /// Monotonic within this space and device, across reconnects.
    pub counter: u64,
    /// The provisional operations and their commit boundary.
    pub ops: LiveOps,
}

struct Outbound {
    frame: Live,
    expires: u64,
    // One pending presence update per document. Ops retain delivery order.
    node: Option<NodeId>,
    until: Option<u64>,
}

struct Remote<T> {
    space: SpaceId,
    account: AccountId,
    device: DeviceId,
    epoch: u32,
    expires: u64,
    value: T,
}

impl<T> Remote<T> {
    fn current(&self, inner: &Inner, writer: bool) -> bool {
        if self.expires <= inner.now_ms() {
            return false;
        }
        let Ok(c) = access(inner, self.space, false) else {
            return false;
        };
        self.epoch == c.keys.epoch
            && active_device(inner, &c.view, self.account, self.device, writer)
    }
}

type RemotePresence = Remote<(NodeId, Vec<u8>)>;

/// All ephemeral storage is bounded across the entire client, not per peer.
#[derive(Default)]
pub(crate) struct State {
    sending: Mutex<()>,
    subscribed: RefCell<BTreeSet<SpaceId>>,
    outgoing: RefCell<VecDeque<Outbound>>,
    next_send: Cell<u64>,
    presence: RefCell<VecDeque<RemotePresence>>,
    updates: RefCell<VecDeque<Remote<LiveUpdate>>>,
    guard: RefCell<ReplayGuard>,
    // A member-supplied hint may cause at most one chain request per second.
    next_lookup: Cell<u64>,
}

struct Access {
    cell: Rc<SpaceCell>,
    view: Rc<KeyringView>,
    keys: Rc<EpochKeys>,
    device: DeviceId,
    account: AccountId,
}

fn member<'a>(
    inner: &Inner,
    view: &'a KeyringView,
    account: AccountId,
    writer: bool,
) -> Option<&'a fsync_proto::keyring::MemberRecord> {
    let k = view.state.len();
    let m = view
        .state
        .member_at(k, &MemberId::from(account))
        .or_else(|| view.state.server_access_at(k))?;
    if m.kind == MemberKind::Link
        || m.expires.is_some_and(|t| t <= inner.now_ms() / 1000)
        || (writer && !m.role.can_write())
    {
        return None;
    }
    Some(m)
}

fn active_device(
    inner: &Inner,
    view: &KeyringView,
    account: AccountId,
    device: DeviceId,
    writer: bool,
) -> bool {
    let Some(m) = member(inner, view, account, writer) else {
        return false;
    };
    inner.chain(&account).is_some_and(|chain| {
        chain.len() >= view.state.min_chain_len(&account, view.state.len())
            && if m.kind == MemberKind::Server {
                chain.server_share_holder(&device)
            } else {
                chain.holds_key(&device, &m.key_id)
                    && chain.device_held_key(&device, &m.key_id, m.key_gen)
            }
    })
}

fn access(inner: &Inner, space: SpaceId, writer: bool) -> Result<Access, Error> {
    let id = inner.ready_identity()?;
    let device = id.device_id();
    let account = id.account_id();
    let cell = inner.space_cell(&space).ok_or(Error::NotFound)?;
    cell.check_not_faulted()?;
    if inner.shutdown.get() || !cell.rec.borrow().followed {
        return Err(Error::KeyUnavailable);
    }
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let m = member(inner, &view, account, writer).ok_or(Error::KeyUnavailable)?;
    // A cold replica may not have replayed its own account chain yet. It
    // must at least possess the precise account key named by the grant.
    if (m.kind != MemberKind::Server && id.akey(&m.key_id, m.key_gen).is_none())
        || ((m.kind == MemberKind::Server || inner.chain(&account).is_some())
            && !active_device(inner, &view, account, device, writer))
    {
        return Err(Error::KeyUnavailable);
    }
    let epoch = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
    let keys = Deriver::new(inner)
        .epoch_keys(&space, epoch)
        .ok_or(Error::KeyUnavailable)?;
    Ok(Access {
        cell,
        view,
        keys,
        device,
        account,
    })
}

/// Counter values use the same big-endian u64 encoding as DEV_SEQ. LIVE_COUNTER
/// holds the last sent value for this device and the receive floor for others.
async fn sequence(
    inner: &Inner,
    table: TableId,
    space: SpaceId,
    device: DeviceId,
) -> Result<u64, Error> {
    let Some(bytes) = inner.db.get(table, &dev_seq_key(&space, &device)).await? else {
        return Ok(0);
    };
    let encoded = bytes
        .try_into()
        .map_err(|_| StoreError::Corrupt("live counter".into()))?;
    Ok(u64::from_be_bytes(encoded))
}

async fn save_counter(inner: &Inner, frame: &Live) -> Result<(), Error> {
    let mut batch = WriteBatch::default();
    batch.put(
        table::LIVE_COUNTER,
        dev_seq_key(&frame.space_id, &frame.device_id),
        frame.counter.to_be_bytes().to_vec(),
    );
    inner.db.commit(batch).await?;
    Ok(())
}

impl Space {
    /// Send application data under this space's current epoch and document ID.
    /// Pass `None` to leave. An empty value is distinct from leaving. Members
    /// with read-only access may send presence. Returns false if no live
    /// subscription is active or the bounded queue is full. Never retried.
    pub async fn set_presence(&self, node: NodeId, data: Option<Vec<u8>>) -> Result<bool, Error> {
        if data.as_ref().is_some_and(|b| b.len() > MAX_PRESENCE_BYTES) {
            return Err(Error::InvalidArgument(
                "Presence exceeds 4096 bytes.".into(),
            ));
        }
        let account = self.inner.ready_identity()?.account_id();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(PRESENCE_PREFIX);
        bytes.extend_from_slice(&account.0);
        bytes.extend_from_slice(&node.0);
        bytes.push(u8::from(data.is_some()));
        if let Some(value) = data {
            bytes.extend_from_slice(&value);
        }
        self.enqueue_live(LivePlain::Presence { data: Bytes(bytes) }, Some(node))
            .await
    }

    /// Current remote presence in this document, sorted by device. Never includes
    /// the local device. Expired or no longer authorized peers are excluded.
    pub fn presence(&self, node: NodeId) -> Result<Vec<Presence>, Error> {
        access(&self.inner, self.id, false)?;
        let state = &self.inner.live;
        state.prune(&self.inner);
        let mut peers: Vec<_> = state
            .presence
            .borrow()
            .iter()
            .filter(|p| p.space == self.id && p.value.0 == node)
            .map(|p| Presence {
                device: p.device,
                data: p.value.1.clone(),
            })
            .collect();
        peers.sort_by_key(|p| p.device);
        Ok(peers)
    }

    async fn enqueue_live(&self, plain: LivePlain, node: Option<NodeId>) -> Result<bool, Error> {
        let inner = &self.inner;
        let state = &inner.live;
        let _lock = state.sending.lock().await;
        let space = self.id;
        let writer = node.is_none();
        let c = access(inner, space, writer)?;
        let until = match &plain {
            LivePlain::Ops(ops) => {
                if ops.until_device_seq <= c.cell.rec.borrow().device_seq || !ops::valid(&c, ops) {
                    return Err(Error::InvalidArgument(
                        "Invalid provisional operations or commit position.".into(),
                    ));
                }
                Some(ops.until_device_seq)
            }
            _ => None,
        };
        if !state.active(space) {
            return Ok(false);
        }
        // Recheck the local device's signed chain before transmitting even on
        // a fresh startup where only its account keys were loaded.
        crate::account::chain::load_chain(inner, &c.account).await?;
        if !active_device(inner, &c.view, c.account, c.device, writer) {
            return Err(Error::KeyUnavailable);
        }
        if state.outgoing.borrow().len() >= MAX_QUEUE && !state.can_replace(space, node) {
            return Ok(false);
        }
        let counter = sequence(inner, table::LIVE_COUNTER, space, c.device)
            .await?
            .checked_add(1)
            .ok_or_else(|| Error::Protocol("live counter exhausted".into()))?;
        let (seq, head) = {
            let rec = c.cell.rec.borrow();
            (rec.seq, rec.head)
        };
        let frame = seal_live(
            &c.keys.sek.live_root(),
            space,
            c.keys.epoch,
            c.device,
            counter,
            seq,
            head,
            &plain,
        )?;
        if frame.ct.len() > MAX_CT {
            return Err(Error::InvalidArgument(
                "Live message exceeds the realtime limit.".into(),
            ));
        }
        // Persist the monotonic counter before any attempt to send. Crashes
        // may leave a gap, never a reuse. No plaintext or frame is persisted.
        save_counter(inner, &frame).await?;
        let current = access(inner, space, writer)?;
        if !state.active(space)
            || current.keys.epoch != frame.epoch
            || current.device != frame.device_id
            || until.is_some_and(|n| n <= current.cell.rec.borrow().device_seq)
        {
            return Ok(false);
        }
        let expires = inner
            .now_ms()
            .saturating_add(if writer { LIVE_OP_MS } else { PRESENCE_MS });
        let mut queue = state.outgoing.borrow_mut();
        let wake = queue.is_empty();
        if let Some(id) = node {
            queue.retain(|p| p.node != Some(id) || p.frame.space_id != space);
        }
        queue.push_back(Outbound {
            frame,
            expires,
            node,
            until,
        });
        drop(queue);
        if wake {
            inner.wake(Wake::Live);
        }
        Ok(true)
    }
}

impl State {
    fn active(&self, space: SpaceId) -> bool {
        self.subscribed.borrow().contains(&space)
    }

    fn can_replace(&self, space: SpaceId, node: Option<NodeId>) -> bool {
        node.is_some()
            && self
                .outgoing
                .borrow()
                .iter()
                .any(|p| p.frame.space_id == space && p.node == node)
    }

    pub(crate) fn subscribed(&self, spaces: Vec<SpaceId>) {
        self.subscribed.borrow_mut().extend(spaces);
    }

    /// Called after a verified commit and before any subsequent await.
    pub(crate) fn committed(&self, inner: &Inner, space: SpaceId, seqs: &BTreeMap<DeviceId, u64>) {
        let mut removed = false;
        self.updates.borrow_mut().retain(|p| {
            let discard = p.space == space
                && seqs
                    .get(&p.device)
                    .is_some_and(|&seq| seq >= p.value.ops.until_device_seq);
            removed |= discard;
            !discard
        });
        self.outgoing.borrow_mut().retain(|p| {
            p.frame.space_id != space
                || !p
                    .until
                    .is_some_and(|n| seqs.get(&p.frame.device_id).is_some_and(|&seq| seq >= n))
        });
        if removed {
            inner.emit(Event::LiveChanged { space });
        }
    }

    pub(crate) fn disconnect(&self, inner: &Inner) {
        self.subscribed.borrow_mut().clear();
        self.outgoing.borrow_mut().clear();
        self.next_send.set(0);
        self.prune(inner);
    }

    pub(crate) fn prune(&self, inner: &Inner) {
        let mut changed = BTreeSet::new();
        self.presence.borrow_mut().retain(|p| {
            let keep = self.active(p.space) && p.current(inner, false);
            if !keep {
                changed.insert(p.space);
            }
            keep
        });
        self.updates.borrow_mut().retain(|p| {
            let keep = self.active(p.space) && p.current(inner, true);
            if !keep {
                changed.insert(p.space);
            }
            keep
        });
        for space in changed {
            inner.emit(Event::LiveChanged { space });
        }
    }

    pub(crate) fn deadline(&self) -> Option<u64> {
        let send = (!self.outgoing.borrow().is_empty()).then(|| self.next_send.get());
        self.presence
            .borrow()
            .iter()
            .map(|p| p.expires)
            .chain(self.updates.borrow().iter().map(|p| p.expires))
            .chain(send)
            .min()
    }

    /// Called only from the connection's single writer. The timer paces
    /// frames without delaying PING, handshakes, ordinary push or outbox work.
    pub(crate) fn next(&self, inner: &Inner) -> Option<Live> {
        self.prune(inner);
        let now = inner.now_ms();
        if now < self.next_send.get() {
            return None;
        }
        while let Some(p) = self.outgoing.borrow_mut().pop_front() {
            let frame = p.frame;
            if p.expires > now
                && self.active(frame.space_id)
                && let Ok(c) = access(inner, frame.space_id, p.until.is_some())
                && c.device == frame.device_id
                && c.keys.epoch == frame.epoch
                && p.until.is_none_or(|n| n > c.cell.rec.borrow().device_seq)
            {
                self.next_send.set(now.saturating_add(INTERVAL_MS));
                return Some(frame);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
