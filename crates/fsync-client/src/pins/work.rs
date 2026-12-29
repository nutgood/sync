//! Offline downloads that no committed index references yet. They run outside
//! the pin gate, so a stalled transfer never delays a removal or another
//! selection. Every container an attempt relies on is claimed here first,
//! which keeps concurrent cleanup away from it.

use std::rc::Weak;

use futures::future::{AbortHandle, Abortable};
use futures::lock::MutexGuard;

use super::*;

/// A selection of either kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Slot {
    Node(Key),
    Stream(AppKey),
}

impl Slot {
    fn space(&self) -> SpaceId {
        match self {
            Self::Node(key) => key.0,
            Self::Stream(key) => key.0,
        }
    }
}

/// The attempt that claims containers.
#[derive(Clone, Copy)]
pub(super) struct Owner {
    pub(super) slot: Slot,
    attempt: u64,
}

/// A container claimed by one selection's download.
struct Part {
    size: u64,
    /// The last attempt that used it.
    attempt: u64,
    /// False until the bytes are known to be in the pinned area.
    stored: bool,
}

// How long a selection that could not be saved the first time keeps what it
// verified. Nothing lists it, so only another attempt can use it.
const PARTIAL_MS: u64 = 60 * 60_000;

// Background retries run on the sync loop's ticks and wakeups. An attempt
// that kept new bytes starts over at the shortest delay.
const RETRY_MIN_MS: u64 = 30_000;
const RETRY_MAX_MS: u64 = 30 * 60_000;

/// What a failed refresh depended on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    /// Provisional generation of the space, and its keyring for streams.
    pub(super) tree: (u64, u64),
    /// Times that another selection released some of the budget.
    pub(super) freed: u64,
    /// Transitions from offline to online.
    pub(super) link: u64,
}

/// When the background loop may try a failed selection again. An explicit
/// refresh always tries. Kept in memory, so a restart (the only way to
/// change the limit) also does.
#[derive(Default)]
pub(super) struct Retry {
    failures: u32,
    at: u64,
    delay: u64,
    stamp: Option<Stamp>,
}

impl Retry {
    pub(super) fn due(&self, issue: Option<PinState>, now: Stamp, ms: u64) -> bool {
        let (Some(issue), Some(then)) = (issue, self.stamp) else {
            return true;
        };
        let freed = then.freed != now.freed;
        if issue == PinState::TooLarge {
            return freed || then.tree != now.tree;
        }
        if issue == PinState::StorageFull && freed {
            return true;
        }
        // The clock may jump. Never wait for a time in the distant future.
        let Some(waited) = ms.checked_sub(self.at) else {
            return true;
        };
        waited >= self.delay
            || (waited >= RETRY_MIN_MS && (then.tree, then.link) != (now.tree, now.link))
    }

    pub(super) fn failed(&mut self, err: &Error, stamp: Stamp, ms: u64, progress: bool) {
        self.failures = if progress {
            1
        } else {
            self.failures.saturating_add(1)
        };
        self.at = ms;
        self.stamp = Some(stamp);
        self.delay = match err {
            // Waits for local state, such as a promoted folder's first
            // checkpoint. Checking again costs no transfer.
            Error::KeyUnavailable | Error::NotFound => 0,
            _ => RETRY_MIN_MS
                .saturating_mul(1 << (self.failures - 1).min(16))
                .min(RETRY_MAX_MS),
        };
    }
}

#[derive(Default)]
pub(super) struct Work {
    next: Cell<u64>,
    /// Running and queued attempts. Removing one stops its transfer.
    active: RefCell<BTreeMap<u64, (Slot, Option<AbortHandle>)>>,
    /// Attempts at the same selection take turns. Others run independently.
    lanes: RefCell<BTreeMap<Slot, Weak<Mutex<()>>>>,
    parts: RefCell<BTreeMap<Slot, HashMap<ChunkId, Part>>>,
    /// Interrupted first saves whose parts another attempt can still use, and
    /// when they were interrupted.
    partial: RefCell<BTreeMap<Slot, u64>>,
}

impl Work {
    pub(super) fn is_empty(&self) -> bool {
        self.parts.borrow().is_empty()
    }

    pub(super) fn begin<'a>(&self, pins: &'a Pins, slot: Slot) -> Ticket<'a> {
        let id = self.next.get();
        self.next.set(id + 1);
        self.partial.borrow_mut().remove(&slot);
        self.active.borrow_mut().insert(id, (slot, None));
        Ticket { pins, id, slot }
    }

    /// Stop every attempt that began before this call, without waiting.
    /// Nor does a failed attempt before it keep anything.
    pub(super) fn cancel(&self, slot: Slot) {
        self.partial.borrow_mut().remove(&slot);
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

    /// Protect a container from cleanup. True if it is already durable.
    pub(super) fn claim(&self, owner: Owner, chunk: JobChunk, durable: bool) -> bool {
        let mut parts = self.parts.borrow_mut();
        let part = parts
            .entry(owner.slot)
            .or_default()
            .entry(chunk.0)
            .or_insert(Part {
                size: chunk.1,
                attempt: owner.attempt,
                stored: false,
            });
        part.attempt = owner.attempt;
        part.stored |= durable;
        part.stored
    }

    /// Whether a download, or a failed attempt before it, stored this blob.
    pub(super) fn stored(&self, id: &ChunkId) -> bool {
        self.parts
            .borrow()
            .values()
            .any(|p| p.get(id).is_some_and(|p| p.stored))
    }

    /// The stored bytes are gone. An attempt that relied on them cannot commit.
    fn lost(&self, id: &ChunkId) {
        for parts in self.parts.borrow_mut().values_mut() {
            if let Some(part) = parts.get_mut(id) {
                part.stored = false;
            }
        }
    }

    /// Bytes this selection holds outside every committed index.
    pub(super) fn size(&self, pins: &Pins, slot: Slot) -> u64 {
        self.parts.borrow().get(&slot).map_or(0, |parts| {
            parts
                .iter()
                .filter(|(id, _)| !pins.contains(&id.0))
                .map(|(_, p)| p.size)
                .sum()
        })
    }

    /// Keep the verified containers of a failed attempt for the next one, up
    /// to `limit` bytes across all selections. Returns the claims given up,
    /// starting with those left from the oldest attempts.
    fn retain(&self, pins: &Pins, slot: Slot, limit: u64) -> Vec<ChunkId> {
        let mut parts = self.parts.borrow_mut();
        let mut dropped = Vec::new();
        if let Some(mine) = parts.get_mut(&slot) {
            mine.retain(|id, part| {
                let keep = part.stored && !pins.contains(&id.0);
                if !keep {
                    dropped.push(*id);
                }
                keep
            });
        }
        let mut total: u64 = parts
            .values()
            .flatten()
            .filter(|(id, _)| !pins.contains(&id.0))
            .map(|(_, p)| p.size)
            .sum();
        if let Some(mine) = parts.get_mut(&slot) {
            if total > limit {
                let mut order: Vec<_> = mine.iter().map(|(id, p)| (p.attempt, *id)).collect();
                order.sort_unstable_by_key(|(attempt, _)| *attempt);
                for (_, id) in order {
                    if total <= limit {
                        break;
                    }
                    total -= mine.remove(&id).map_or(0, |p| p.size);
                    dropped.push(id);
                }
            }
            if mine.is_empty() {
                parts.remove(&slot);
            }
        }
        dropped
    }

    pub(super) fn complete(&self, slot: Slot, mut ids: impl Iterator<Item = ChunkId>) -> bool {
        let parts = self.parts.borrow();
        let slot = parts.get(&slot);
        ids.all(|id| slot.and_then(|p| p.get(&id)).is_some_and(|p| p.stored))
    }

    /// Give up every claim of one selection. The caller collects the result.
    pub(super) fn release(&self, slot: Slot) -> Vec<ChunkId> {
        self.partial.borrow_mut().remove(&slot);
        self.parts
            .borrow_mut()
            .remove(&slot)
            .map(|p| p.into_keys().collect())
            .unwrap_or_default()
    }

    pub(super) fn partials(&self) -> bool {
        !self.partial.borrow().is_empty()
    }

    pub(super) fn forget_partials(&self) {
        self.partial.borrow_mut().clear();
    }

    fn abandoned(&self, inner: &Inner) -> Vec<Slot> {
        let pins = &inner.pins;
        let now = inner.now_ms();
        let active = self.active.borrow();
        // The clock may jump. Never keep them because of a time to come.
        self.partial.borrow_mut().retain(|slot, since| {
            now.checked_sub(*since).is_some_and(|age| age < PARTIAL_MS)
                && followed(inner, slot.space()).is_some()
        });
        let partial = self.partial.borrow();
        self.parts
            .borrow()
            .keys()
            .copied()
            .filter(|s| {
                !pins.selected(*s)
                    && !partial.contains_key(s)
                    && !active.values().any(|(a, _)| a == s)
            })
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
    pub(super) fn owner(&self) -> Owner {
        Owner {
            slot: self.slot,
            attempt: self.id,
        }
    }

    pub(super) fn live(&self) -> bool {
        self.pins.work.active.borrow().contains_key(&self.id)
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        if self.live() {
            Ok(())
        } else {
            Err(Error::PinCancelled)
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
            None => return Err(Error::PinCancelled),
        }
        Abortable::new(work, registration)
            .await
            .unwrap_or_else(|_| Err(Error::PinCancelled))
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
/// network, a space or a cached read while holding it. A commit may still
/// evict cached blobs to make room, which waits only for the store.
pub(super) async fn enter(inner: &Inner) -> Result<MutexGuard<'_, ()>, Error> {
    let pins = &inner.pins;
    let guard = pins.gate.lock().await;
    if pins.interrupted.get() {
        load(inner).await?;
    }
    // A dropped or cancelled first download has no selection to retry. An
    // interrupted one keeps its parts for a while.
    for slot in pins.work.abandoned(inner) {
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

/// Stop using a pinned container that is unreadable or whose bytes no longer
/// match its ID. Selections that need it become unavailable until a refresh
/// stores it again.
pub(crate) async fn discard_damaged(inner: &Inner, id: &[u8; 32]) -> Result<(), Error> {
    let pins = &inner.pins;
    if !pins.has_blob(id) {
        return Ok(());
    }
    let _guard = enter(inner).await?;
    let chunk = ChunkId(*id);
    let wrong = match inner.db.blob_get(BlobKind::Pinned, id).await {
        Ok(Some(bytes)) if fsync_chunk::chunk_id(&bytes) == chunk => return Ok(()),
        Ok(_) => true,
        Err(e) if e.unreadable() => false,
        Err(e) => return Err(e.into()),
    };
    // Hosts skip a write if the blob exists, so it has to go first. If it can
    // only not be read, that may pass: leave it until there is a new copy.
    pins.interrupted.set(true);
    if !wrong || inner.db.blob_delete(BlobKind::Pinned, id).await.is_err() {
        pins.damaged.borrow_mut().insert(chunk);
    }
    pins.work.lost(&chunk);
    if pins.held.borrow_mut().remove(&chunk).is_some() {
        pins.missing.borrow_mut().insert(chunk);
    }
    let mut spaces = BTreeSet::new();
    for (key, pin) in pins.saved.borrow_mut().iter_mut() {
        if pin.record.chunks().any(|c| c.0 == chunk) {
            pin.generation = None;
            pin.issue = Some(PinState::Unavailable);
            pin.retry = Retry::default();
            spaces.insert(key.0);
        }
    }
    for (key, pin) in pins.apps.borrow_mut().iter_mut() {
        if pin.record.chunks().any(|c| c.0 == chunk) {
            pin.lost();
            spaces.insert(key.0);
        }
    }
    pins.interrupted.set(false);
    for space in spaces {
        inner.emit(Event::PinsChanged { space });
    }
    pins.wake();
    Ok(())
}

/// End a failed attempt under the gate. A selection that is still listed is
/// retried, so it keeps what was verified. A new one keeps it for the next
/// attempt if the connection or the server failed. Drop everything when that
/// cannot help, or when the device needs the space.
pub(super) async fn give_up(inner: &Inner, slot: Slot, err: &Error) -> Result<(), Error> {
    let pins = &inner.pins;
    let new = !pins.selected(slot);
    if new && !crate::membership::transient(err)
        || matches!(
            err,
            Error::InvalidArgument(_)
                | Error::KeyUnavailable
                | Error::SpaceFaulted(_)
                | Error::Store(StoreError::QuotaExceeded)
        )
    {
        return discard(inner, slot, Vec::new()).await;
    }
    let limit = inner.config.policy.pin_limit_bytes;
    let dropped = pins.work.retain(pins, slot, limit);
    if new && pins.work.parts.borrow().contains_key(&slot) {
        pins.work.partial.borrow_mut().insert(slot, inner.now_ms());
    }
    let before = pins.interrupted.replace(true);
    collect(inner, dropped.into_iter()).await?;
    pins.interrupted.set(before);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Stamp = Stamp {
        tree: (1, 0),
        freed: 1,
        link: 0,
    };

    #[test]
    fn failed_refreshes_back_off_until_something_changes() {
        let issue = Some(PinState::Unavailable);
        let mut retry = Retry::default();
        assert!(retry.due(issue, NOW, 0));
        retry.failed(&Error::Offline, NOW, 1_000, false);
        assert!(!retry.due(issue, NOW, 30_999));
        assert!(retry.due(issue, NOW, 31_000));
        assert!(retry.due(issue, NOW, 999), "the clock went back");
        for _ in 0..40 {
            retry.failed(&Error::Offline, NOW, 0, false);
        }
        assert!(!retry.due(issue, NOW, RETRY_MAX_MS - 1));
        assert!(retry.due(issue, NOW, RETRY_MAX_MS));
        for changed in [
            Stamp {
                tree: (2, 0),
                ..NOW
            },
            Stamp { link: 1, ..NOW },
        ] {
            assert!(!retry.due(issue, changed, RETRY_MIN_MS - 1));
            assert!(retry.due(issue, changed, RETRY_MIN_MS));
        }
        retry.failed(&Error::Offline, NOW, 0, true);
        assert!(retry.due(issue, NOW, RETRY_MIN_MS));
        retry.failed(&Error::KeyUnavailable, NOW, 0, false);
        assert!(retry.due(issue, NOW, 0));
    }

    #[test]
    fn an_oversized_selection_waits_for_the_tree_or_the_budget() {
        let issue = Some(PinState::TooLarge);
        let mut retry = Retry::default();
        retry.failed(&too_many(), NOW, 0, false);
        assert!(!retry.due(issue, NOW, u64::MAX));
        assert!(!retry.due(issue, Stamp { link: 9, ..NOW }, u64::MAX));
        assert!(retry.due(issue, Stamp { freed: 2, ..NOW }, 0));
        assert!(retry.due(
            issue,
            Stamp {
                tree: (2, 0),
                ..NOW
            },
            0
        ));
    }

    #[test]
    fn retained_parts_are_bounded_and_drop_the_oldest_attempt_first() {
        let pins = Pins::default();
        let slot = Slot::Node((SpaceId([1; 16]), NodeId([1; 16])));
        let add = |attempt, id: u8, stored| {
            let owner = Owner { slot, attempt };
            let chunk = JobChunk(ChunkId([id; 32]), 10);
            pins.work.claim(owner, chunk, stored);
        };
        for (attempt, id) in [(1, 1), (1, 2), (2, 3), (2, 4)] {
            add(attempt, id, true);
        }
        add(2, 5, false);
        // Reused by the second attempt, so no longer the oldest.
        add(2, 1, false);
        let mut dropped = pins.work.retain(&pins, slot, 30);
        dropped.sort_unstable();
        assert_eq!(dropped, [ChunkId([2; 32]), ChunkId([5; 32])]);
        assert_eq!(pins.work.size(&pins, slot), 30);
        assert_eq!(pins.work.retain(&pins, slot, 0).len(), 3);
        assert!(pins.work.is_empty());
    }
}
