//! Offline downloads that no committed index references yet. They run outside
//! the pin gate, so a stalled transfer never delays a removal or another
//! selection. Every container an attempt relies on is claimed here first,
//! which keeps concurrent cleanup away from it.

use std::rc::Weak;

use futures::future::{AbortHandle, Abortable};
use futures::lock::MutexGuard;

use super::*;
use crate::host::HostError;

/// A selection of either kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Slot {
    Node(Key),
    Stream(AppKey),
}

/// A container claimed by one selection's download.
struct Part {
    /// False until the bytes are known to be in the pinned area.
    stored: bool,
}

#[derive(Default)]
pub(super) struct Work {
    next: Cell<u64>,
    /// Running and queued attempts. Removing one stops its transfer.
    active: RefCell<BTreeMap<u64, (Slot, Option<AbortHandle>)>>,
    /// Attempts at the same selection take turns. Others run independently.
    lanes: RefCell<BTreeMap<Slot, Weak<Mutex<()>>>>,
    parts: RefCell<BTreeMap<Slot, HashMap<ChunkId, Part>>>,
}

impl Work {
    pub(super) fn is_empty(&self) -> bool {
        self.parts.borrow().is_empty()
    }

    pub(super) fn begin<'a>(&self, pins: &'a Pins, slot: Slot) -> Ticket<'a> {
        let id = self.next.get();
        self.next.set(id + 1);
        self.active.borrow_mut().insert(id, (slot, None));
        Ticket { pins, id, slot }
    }

    /// Stop every attempt that began before this call, without waiting.
    pub(super) fn cancel(&self, slot: Slot) {
        let mut stopped = Vec::new();
        self.active.borrow_mut().retain(|_, (other, handle)| {
            if *other == slot {
                stopped.extend(handle.take());
                return false;
            }
            true
        });
        for handle in stopped {
            handle.abort();
        }
    }

    pub(super) fn lane(&self, slot: Slot) -> Rc<Mutex<()>> {
        let mut lanes = self.lanes.borrow_mut();
        lanes.retain(|_, lane| lane.strong_count() != 0);
        if let Some(lane) = lanes.get(&slot).and_then(Weak::upgrade) {
            return lane;
        }
        let lane = Rc::new(Mutex::new(()));
        lanes.insert(slot, Rc::downgrade(&lane));
        lane
    }

    /// Whether any download still relies on this container.
    pub(super) fn claimed(&self, id: &ChunkId) -> bool {
        self.parts.borrow().values().any(|p| p.contains_key(id))
    }

    /// Protect `id` from cleanup. Returns true if it is already durable.
    pub(super) fn claim(&self, slot: Slot, id: ChunkId, durable: bool) -> bool {
        let mut parts = self.parts.borrow_mut();
        let part = parts
            .entry(slot)
            .or_default()
            .entry(id)
            .or_insert(Part { stored: false });
        part.stored |= durable;
        part.stored
    }

    pub(super) fn complete(&self, slot: Slot, mut ids: impl Iterator<Item = ChunkId>) -> bool {
        let parts = self.parts.borrow();
        let slot = parts.get(&slot);
        ids.all(|id| slot.and_then(|p| p.get(&id)).is_some_and(|p| p.stored))
    }

    /// Give up every claim of one selection. The caller collects the result.
    pub(super) fn release(&self, slot: Slot) -> Vec<ChunkId> {
        self.parts
            .borrow_mut()
            .remove(&slot)
            .map(|p| p.into_keys().collect())
            .unwrap_or_default()
    }

    fn abandoned(&self, pins: &Pins) -> Vec<Slot> {
        let active = self.active.borrow();
        self.parts
            .borrow()
            .keys()
            .copied()
            .filter(|s| !pins.selected(*s) && !active.values().any(|(a, _)| a == s))
            .collect()
    }
}

/// One attempt to store a selection. Dropping it leaves the claims of a new
/// selection to the next holder of the gate, since cleanup has to await.
pub(super) struct Ticket<'a> {
    pins: &'a Pins,
    id: u64,
    pub(super) slot: Slot,
}

impl Ticket<'_> {
    pub(super) fn live(&self) -> bool {
        self.pins.work.active.borrow().contains_key(&self.id)
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        if self.live() {
            Ok(())
        } else {
            Err(HostError::Cancelled.into())
        }
    }

    /// Drive `work` until it ends or the selection is removed. Never commit
    /// inside: a cancelled future stops at whichever await it had reached.
    pub(super) async fn run<T>(
        &self,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let (handle, registration) = AbortHandle::new_pair();
        match self.pins.work.active.borrow_mut().get_mut(&self.id) {
            Some((_, current)) => *current = Some(handle),
            None => return Err(HostError::Cancelled.into()),
        }
        Abortable::new(work, registration)
            .await
            .unwrap_or_else(|_| Err(HostError::Cancelled.into()))
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.pins.work.active.borrow_mut().remove(&self.id);
        if !self.pins.selected(self.slot) {
            self.pins.wake();
        }
    }
}

/// Take the pin gate, for local index and blob changes only. Never await the
/// network, a space or the cache while holding it.
pub(super) async fn enter(inner: &Inner) -> Result<MutexGuard<'_, ()>, Error> {
    let pins = &inner.pins;
    let guard = pins.gate.lock().await;
    if pins.interrupted.get() {
        load(inner).await?;
    }
    // A dropped or cancelled first download has no selection to retry.
    for slot in pins.work.abandoned(pins) {
        discard(inner, slot, Vec::new()).await?;
    }
    Ok(guard)
}

/// Release a selection's claims, then delete what nothing references. `more`
/// adds containers of a replaced or removed index. The gate must be held.
pub(super) async fn discard(inner: &Inner, slot: Slot, more: Vec<ChunkId>) -> Result<(), Error> {
    let pins = &inner.pins;
    let before = pins.interrupted.replace(true);
    let ids = pins.work.release(slot);
    collect(inner, ids.into_iter().chain(more)).await?;
    pins.interrupted.set(before);
    Ok(())
}
