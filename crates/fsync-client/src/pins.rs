//! Device-local offline selections (spec 13.1, 13.2). The content-addressed
//! pinned area is separate from the disposable LRU and from the upload queue.
//! Writes stage verified containers before switching the root's index in one
//! commit. Everything reachable from the last committed index survives a crash.

mod applications;
mod work;
pub use applications::StreamPin;
use applications::{AppKey, AppSaved};
pub(crate) use work::discard_damaged;
use work::{Owner, Retry, Slot, Stamp, Ticket, Work, discard, enter, give_up};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::task::Poll;

use fsync_chunk::container::container_len;
use fsync_prolly::{PageCache, PageStore, StoreError as PageError};
use fsync_proto::ids::{Hash32, ManifestId};
use fsync_tree::{HeadKind, ROOT, TreeState, kind};
use futures::future::poll_fn;
use futures::lock::Mutex;
use futures::task::AtomicWaker;

use crate::inner::{Inner, SpaceCell};
use crate::objects::{Material, read};
use crate::store::{JobChunk, PinDocument, PinFile, PinRecord, put_rec, table};
use crate::tree::{ClientPages, ProvTree, page_error, terr};
use crate::{
    BlobKind, ChunkId, Error, Event, MemberId, Node, NodeId, Space, SpaceId, StoreError, Sync,
    VersionId, WriteBatch,
};

/// A complete copy is usable until its space changes. Call `refresh_pins`
/// to retry a failed refresh, or start the regular background sync loop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinState {
    /// The selected tree and its current file versions are stored locally.
    Ready,
    /// A newer local tree needs checking. Individual files may be stale.
    Refreshing,
    /// The local storage quota was reached.
    StorageFull,
    /// The selection grew beyond the configured budget or index limits.
    TooLarge,
    /// A refresh could not finish. The previous index remains intact.
    Unavailable,
}

/// Offline state of one node, including coverage by a selected folder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PinStatus {
    /// True for a direct selection. Otherwise unpin its selected ancestor.
    pub direct: bool,
    /// Whether this offline copy is current.
    pub state: PinState,
}

/// A selection on this device. File counts exclude other mounted spaces,
/// which have their own access controls and can be pinned separately.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PinInfo {
    /// Selected space.
    pub space: SpaceId,
    /// Explicitly selected file, folder or space root.
    pub node: NodeId,
    /// File count at the last successful refresh.
    pub files: usize,
    /// Collaborative documents retained in the verified local replica.
    pub documents: usize,
    /// Plaintext file sizes plus serialized document replicas, in bytes.
    pub bytes: u64,
    /// Number of nested mounts and unsupported entries left out.
    pub skipped: u32,
    /// Whether the selection is up to date with the local replica.
    pub state: PinState,
}

type Key = (SpaceId, NodeId);

// Bound both traversal work and the size of the durable index. The byte
// budget alone would allow an arbitrary number of folders or shared chunks.
const MAX_ENTRIES: usize = 10_000;
const MAX_REFS: usize = 32_768;

pub(crate) fn too_many() -> Error {
    Error::InvalidArgument(
        "This selection is too large to keep offline. Choose a smaller folder or remove another offline copy.".into(),
    )
}

// A promoted root can still be opened by its original path. Keep only the
// mount IDs needed to reach it, starting at its immediate parent, so a
// refreshed checkpoint or rename can replace just those lookup pages.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Hop {
    seq: u64,
    base: Option<ManifestId>,
    mount: NodeId,
    space: SpaceId,
}
crate::store::cbor_record!(Hop {
    seq: "seq",
    base: "base",
    mount: "mount",
    space: "space",
});

impl Hop {
    fn current(&self, inner: &Inner) -> bool {
        followed(inner, self.space).is_some_and(|c| {
            let rec = c.rec.borrow();
            !c.is_faulted()
                && rec.seq == self.seq
                && rec.tree_base.as_ref().map(|b| b.cp_id) == self.base
        })
    }
}

struct RoutedPin {
    pin: PinRecord,
    route: Vec<Hop>,
}
crate::store::cbor_record!(RoutedPin {
    pin: "pin",
    route: "route"
});

struct Saved {
    record: Rc<PinRecord>,
    route: Vec<Hop>,
    /// The in-process provisional generation. None after a partial local loss.
    generation: Option<u64>,
    issue: Option<PinState>,
    retry: Retry,
}

impl Saved {
    fn state(&self, inner: &Inner, cell: &SpaceCell) -> PinState {
        if let Some(issue) = self.issue {
            return issue;
        }
        let rec = cell.rec.borrow();
        if self.generation == Some(cell.prov_gen.get())
            && self.record.seq == rec.seq
            && self.route.iter().all(|hop| hop.current(inner))
            && self.record.base == rec.tree_base.as_ref().map(|b| b.cp_id)
        {
            PinState::Ready
        } else {
            PinState::Refreshing
        }
    }
}

impl PinRecord {
    fn chunks(&self) -> impl Iterator<Item = &JobChunk> + Clone {
        self.pages
            .iter()
            .chain(self.files.iter().flat_map(|f| &f.chunks))
    }

    fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.folders
            .iter()
            .copied()
            .chain(self.files.iter().map(|f| f.node))
            .chain(self.documents.iter().map(|d| d.node))
    }

    // Overlapping selections may finish refreshing in different orders.
    // Charge the current verified revision once, independently of root IDs.
    fn count_documents(&self, space: SpaceId, counts: &mut HashMap<Key, (u64, u64)>) {
        for doc in &self.documents {
            let entry = counts.entry((space, doc.node)).or_default();
            *entry = (*entry).max((self.seq, doc.size));
        }
    }
}

/// Kept in memory so listing a directory and reading a normal chunk require
/// no additional store operations. The gate serializes local changes to the
/// index and the pinned area. Downloads claim their containers in `work` and
/// never hold the gate while they wait for the network.
#[derive(Default)]
pub(crate) struct Pins {
    gate: Mutex<()>,
    work: Work,
    // Moves with every change to the committed selections.
    revision: Cell<u64>,
    // Moves when they start to use less of the budget.
    freed: Cell<u64>,
    // Moves when the server becomes reachable.
    link: Cell<u64>,
    saved: RefCell<BTreeMap<Key, Saved>>,
    apps: RefCell<BTreeMap<AppKey, AppSaved>>,
    covered: RefCell<HashMap<Key, NodeId>>,
    held: RefCell<HashMap<ChunkId, u64>>,
    document_bytes: Cell<u64>,
    // A missing blob may still be referenced by another pin when a
    // different root finishes refreshing. Never mark it present on rebuild.
    missing: RefCell<HashSet<ChunkId>>,
    // Blobs in the pinned area that cannot be used. Delete one just before
    // storing the verified copy that replaces it.
    damaged: RefCell<HashSet<ChunkId>>,
    // If a host drops a pin future mid-commit, reload the durable index
    // before any later mutation decides which blobs can be collected.
    interrupted: Cell<bool>,
    dirty: Cell<bool>,
    waker: AtomicWaker,
}

impl Pins {
    pub(crate) fn contains(&self, id: &[u8; 32]) -> bool {
        self.held.borrow().contains_key(&ChunkId(*id))
    }

    fn selected(&self, slot: Slot) -> bool {
        match slot {
            Slot::Node(key) => self.saved.borrow().contains_key(&key),
            Slot::Stream(key) => self.apps.borrow().contains_key(&key),
        }
    }

    /// Whether the pinned area should have this blob, including parts of a
    /// selection that is not complete yet.
    pub(crate) fn has_blob(&self, id: &[u8; 32]) -> bool {
        self.contains(id) || self.work.stored(&ChunkId(*id))
    }

    /// The server is reachable again. Shorten the wait of failed downloads.
    pub(crate) fn reconnected(&self) {
        self.link.set(self.link.get().wrapping_add(1));
        self.wake();
    }

    fn stamp(&self, cell: &SpaceCell, keyring: u64) -> Stamp {
        Stamp {
            tree: (cell.prov_gen.get(), keyring),
            freed: self.freed.get(),
            link: self.link.get(),
        }
    }

    /// Whether a committed index or a download needs this blob.
    fn tracked(&self, id: &ChunkId) -> bool {
        self.contains(&id.0) || self.work.claimed(id)
    }

    /// Whether interrupted first saves hold verified containers.
    pub(crate) fn holds_partials(&self) -> bool {
        self.work.partials()
    }

    /// Give them up, because the device needs the space.
    pub(crate) fn release_partials(&self) {
        if self.work.partials() {
            self.work.forget_partials();
            self.wake();
        }
    }

    fn changed(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
    }

    fn used(&self) -> u64 {
        self.held
            .borrow()
            .values()
            .fold(self.document_bytes.get(), |n, &size| n.saturating_add(size))
    }

    pub(crate) fn wake(&self) {
        if !self.saved.borrow().is_empty()
            || !self.apps.borrow().is_empty()
            || self.interrupted.get()
            || !self.work.is_empty()
        {
            self.dirty.set(true);
            self.waker.wake();
        }
    }

    fn rebuild(&self) {
        let before = self.used();
        let saved = self.saved.borrow();
        let mut covered = self.covered.borrow_mut();
        let mut held = self.held.borrow_mut();
        covered.clear();
        held.clear();
        let mut documents = HashMap::new();
        for (&(space, root), pin) in saved.iter() {
            for node in pin.record.nodes() {
                covered.insert((space, node), root);
            }
            for &JobChunk(id, bytes) in pin.record.chunks() {
                held.insert(id, bytes);
            }
            pin.record.count_documents(space, &mut documents);
        }
        for pin in self.apps.borrow().values() {
            for &JobChunk(id, bytes) in pin.record.chunks() {
                held.insert(id, bytes);
            }
        }
        self.document_bytes.set(
            documents
                .values()
                .fold(0u64, |n, &(_, size)| n.saturating_add(size)),
        );
        self.missing
            .borrow_mut()
            .retain(|id| held.remove(id).is_some());
        drop(held);
        if self.used() < before {
            self.freed.set(self.freed.get().wrapping_add(1));
        }
    }
}

fn index_key((space, node): Key) -> Vec<u8> {
    [&space.0[..], &node.0].concat()
}

/// A local copy cannot be recalled from a removed member. Stop showing
/// or refreshing it as soon as loss of membership is known here.
fn followed(inner: &Inner, space: SpaceId) -> Option<Rc<SpaceCell>> {
    let member = MemberId::from(inner.identity().ok()?.account_id());
    let c = inner.space_cell(&space)?;
    if !c.rec.borrow().followed {
        return None;
    }
    let v = c.view()?;
    let m = v.local_member(inner, &member)?;
    if m.expires.is_some_and(|exp| exp <= inner.now_ms() / 1000) {
        return None;
    }
    Some(c)
}

fn info(inner: &Inner, key: Key, pin: &Saved) -> Option<PinInfo> {
    let (space, node) = key;
    let c = followed(inner, space)?;
    if c.is_faulted() {
        return None;
    }
    Some(PinInfo {
        space,
        node,
        files: pin.record.files.len(),
        documents: pin.record.documents.len(),
        bytes: pin
            .record
            .files
            .iter()
            .map(|f| f.size)
            .chain(pin.record.documents.iter().map(|d| d.size))
            .sum(),
        skipped: pin.record.skipped,
        state: pin.state(inner, &c),
    })
}

impl Sync {
    /// Explicit offline selections, with no network access. Local to this device.
    pub fn pins(&self) -> Result<Vec<PinInfo>, Error> {
        self.inner.ready_identity()?;
        Ok(self
            .inner
            .pins
            .saved
            .borrow()
            .iter()
            .filter_map(|(&key, row)| info(&self.inner, key, row))
            .collect())
    }

    /// Get offline status without looking up a name or fetching metadata.
    pub fn pin_status(&self, space: SpaceId, node: NodeId) -> Option<PinStatus> {
        let pins = &self.inner.pins;
        let root = *pins.covered.borrow().get(&(space, node))?;
        let c = followed(&self.inner, space)?;
        if c.is_faulted() {
            return None;
        }
        let rows = pins.saved.borrow();
        let direct = rows.get(&(space, node));
        let row = direct.or_else(|| rows.get(&(space, root)))?;
        Some(PinStatus {
            direct: direct.is_some(),
            state: row.state(&self.inner, &c),
        })
    }

    /// Total file and page ciphertext plus serialized document bytes,
    /// deduplicated across selections, and the configured pin budget.
    /// Excludes the normal cache, storage encryption overhead and local index.
    pub fn pin_usage(&self) -> (u64, u64) {
        let pins = &self.inner.pins;
        (pins.used(), self.inner.config.policy.pin_limit_bytes)
    }

    /// Update changed selections from the local tree. An error in one
    /// selection does not prevent the others from being refreshed.
    pub async fn refresh_pins(&self) -> Result<(), Error> {
        self.inner.ready_identity()?;
        refresh(&self.inner, true).await
    }
}

impl Space {
    /// Keep the current file, document or folder at `path` on this device, or remove
    /// that explicit selection. Use `"/"` for this space. A pin follows node
    /// IDs across renames and moves. A directly selected node promoted for
    /// sharing follows its new space. Folder traversal stops at other mounts.
    pub async fn pin(&self, path: &str, offline: bool) -> Result<Option<PinInfo>, Error> {
        let node = self.node(path).await?.ok_or(Error::NotFound)?;
        node.pin(offline).await
    }

    /// Pin by ID, including the root. Removing a pin needs no tree reads.
    /// It also stops a download of this selection that is still running, which
    /// then returns [`Error::PinCancelled`].
    /// A failed download publishes no partial selection.
    pub async fn pin_node(&self, node: NodeId, offline: bool) -> Result<Option<PinInfo>, Error> {
        self.inner.ready_identity()?;
        let key = (self.id, node);
        let pins = &self.inner.pins;
        if offline {
            let result = {
                let ticket = pins.work.begin(pins, Slot::Node(key));
                let lane = pins.work.lane(ticket.slot);
                let _turn = ticket.run(async { Ok(lane.lock().await) }).await?;
                update(&self.inner, key, true, &ticket).await
            };
            if result.is_err() {
                // Leave nothing behind if this was a new selection.
                drop(enter(&self.inner).await);
            }
            result?;
        } else {
            pins.work.cancel(Slot::Node(key));
            let _guard = enter(&self.inner).await?;
            remove(&self.inner, key).await?;
            // Another selection may fit now.
            pins.wake();
        }
        Ok(pins
            .saved
            .borrow()
            .get(&key)
            .and_then(|p| info(&self.inner, key, p)))
    }
}

impl Node {
    /// Select this item for offline use or remove its explicit pin.
    pub async fn pin(&self, offline: bool) -> Result<Option<PinInfo>, Error> {
        self.space.pin_node(self.id, offline).await
    }

    /// Whether this item is directly selected or covered by a folder.
    pub fn pin_status(&self) -> Option<PinStatus> {
        Sync {
            inner: self.space.inner.clone(),
        }
        .pin_status(self.space.id, self.id)
    }
}

/// At startup, or after an interrupted mutation, keep only committed blobs.
/// Missing data makes a pin stale and is refetched on the next refresh.
pub(crate) async fn load(inner: &Inner) -> Result<(), Error> {
    let pins = &inner.pins;
    let mut saved = BTreeMap::new();
    let mut apps = BTreeMap::new();
    let mut purge = WriteBatch::default();
    let mut pending_in = HashMap::new();
    let mut present: HashSet<_> = inner
        .db
        .blob_list(BlobKind::Pinned)
        .await?
        .into_iter()
        .collect();
    // Known to be unusable, so not a copy of anything.
    let damaged: Vec<_> = {
        let known = pins.damaged.borrow();
        known
            .iter()
            .filter(|c| present.remove(&c.0))
            .copied()
            .collect()
    };
    for (k, bytes) in inner.db.scan_prefix(table::OFFLINE_PIN, &[]).await? {
        let space = k
            .get(..16)
            .and_then(SpaceId::from_bytes)
            .ok_or_else(|| StoreError::Corrupt("pin space".into()))?;
        let Some(cell) = followed(inner, space) else {
            purge.delete(table::OFFLINE_PIN, k);
            continue;
        };
        let pending = match pending_in.entry(space) {
            std::collections::hash_map::Entry::Occupied(e) => *e.get(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let end = crate::store::prefix_end(&space.0);
                *e.insert(
                    !inner
                        .db
                        .scan(table::OUTBOX, &space.0, end.as_deref(), 1)
                        .await?
                        .is_empty(),
                )
            }
        };
        if k.len() == 48 {
            let (key, pin) = applications::load(&cell, &k, &bytes, &present, pending)?;
            apps.insert(key, pin);
            continue;
        }
        let node =
            NodeId::from_bytes(&k[16..]).ok_or_else(|| StoreError::Corrupt("pin root".into()))?;
        // Keep reading and writing the original format for ordinary pins.
        let RoutedPin { pin, route } = fsync_proto::from_slice(&bytes)
            .or_else(|_| {
                fsync_proto::from_slice(&bytes).map(|pin| RoutedPin {
                    pin,
                    route: Vec::new(),
                })
            })
            .map_err(|e| StoreError::Corrupt(format!("pin: {e}")))?;
        let missing = pin.chunks().any(|c| !present.contains(&c.0.0));
        saved.insert(
            (space, node),
            Saved {
                generation: (!pending && !pin.pending && !missing).then(|| cell.prov_gen.get()),
                record: Rc::new(pin),
                route,
                issue: missing.then_some(PinState::Unavailable),
                retry: Retry::default(),
            },
        );
    }
    inner.db.commit(purge).await?;
    pins.saved.replace(saved);
    pins.apps.replace(apps);
    pins.missing.borrow_mut().clear();
    pins.rebuild();
    pins.held.borrow_mut().retain(|id, _| {
        if present.contains(&id.0) {
            true
        } else {
            pins.missing.borrow_mut().insert(*id);
            false
        }
    });
    for id in present {
        if !pins.tracked(&ChunkId(id)) {
            inner.db.blob_delete(BlobKind::Pinned, &id).await?;
        }
    }
    for id in damaged {
        if !pins.missing.borrow().contains(&id) && !pins.tracked(&id) {
            let _ = inner.db.blob_delete(BlobKind::Pinned, &id.0).await;
        }
    }
    pins.changed();
    pins.interrupted.set(false);
    Ok(())
}

async fn remove(inner: &Inner, key: Key) -> Result<(), Error> {
    let pins = &inner.pins;
    let Some(record) = pins.saved.borrow().get(&key).map(|r| r.record.clone()) else {
        return Ok(());
    };
    let mut batch = WriteBatch::default();
    batch.delete(table::OFFLINE_PIN, index_key(key));
    pins.interrupted.set(true);
    inner.db.commit(batch).await?;
    pins.saved.borrow_mut().remove(&key);
    pins.rebuild();
    pins.changed();
    // Overlapping selections can also run out of index entries.
    pins.freed.set(pins.freed.get().wrapping_add(1));
    let chunks = record.chunks().map(|c| c.0).collect();
    discard(inner, Slot::Node(key), chunks).await?;
    pins.interrupted.set(false);
    inner.emit(Event::PinsChanged { space: key.0 });
    Ok(())
}

async fn collect(inner: &Inner, ids: impl Iterator<Item = ChunkId>) -> Result<(), Error> {
    for id in ids {
        if !inner.pins.tracked(&id) {
            match inner.db.blob_delete(BlobKind::Pinned, &id.0).await {
                // A bad sector must not hold up a removal.
                Err(e) if e.unreadable() && inner.pins.damaged.borrow().contains(&id) => {}
                result => {
                    result?;
                    inner.pins.damaged.borrow_mut().remove(&id);
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn run(inner: &Inner) {
    // Drive in parallel with the sync loop, including when the socket is
    // quiet. File downloads do not hold the space mutex across the transfer.
    loop {
        poll_fn(|cx| {
            inner.pins.waker.register(cx.waker());
            if inner.pins.dirty.replace(false) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        let _ = refresh(inner, false).await;
    }
}

/// Unless `force` is set, leave out selections whose last failure cannot
/// have changed yet.
pub(crate) async fn refresh(inner: &Inner, force: bool) -> Result<(), Error> {
    let pins = &inner.pins;
    if pins.saved.borrow().is_empty()
        && pins.apps.borrow().is_empty()
        && !pins.interrupted.get()
        && pins.work.is_empty()
    {
        return Ok(());
    }
    let keys: Vec<_> = {
        let _guard = enter(inner).await?;
        pins.saved.borrow().keys().copied().collect()
    };
    let mut failed = None;
    for key in keys {
        let ticket = pins.work.begin(pins, Slot::Node(key));
        let lane = pins.work.lane(ticket.slot);
        let Ok(_turn) = ticket.run(async { Ok(lane.lock().await) }).await else {
            continue;
        };
        let stamp = {
            let _guard = enter(inner).await?;
            let Some(cell) = followed(inner, key.0) else {
                remove(inner, key).await?;
                continue;
            };
            let stamp = pins.stamp(&cell, 0);
            if cell.is_faulted()
                || pins.saved.borrow().get(&key).is_none_or(|p| {
                    p.state(inner, &cell) == PinState::Ready
                        || !(force || p.retry.due(p.issue, stamp, inner.now_ms()))
                })
            {
                continue;
            }
            stamp
        };
        let kept = pins.work.size(pins, ticket.slot);
        if let Err(e) = update(inner, key, false, &ticket).await {
            if !ticket.live() {
                continue;
            }
            let state = match e {
                Error::Store(StoreError::QuotaExceeded) => PinState::StorageFull,
                Error::InvalidArgument(_) => PinState::TooLarge,
                _ => PinState::Unavailable,
            };
            let progress = pins.work.size(pins, ticket.slot) > kept;
            let changed = pins.saved.borrow_mut().get_mut(&key).is_some_and(|p| {
                p.retry.failed(&e, stamp, inner.now_ms(), progress);
                p.issue.replace(state) != Some(state)
            });
            if changed {
                inner.emit(Event::PinsChanged { space: key.0 });
            }
            failed.get_or_insert(e);
        }
    }
    if let Err(e) = applications::refresh(inner, force).await {
        failed.get_or_insert(e);
    }
    failed.map_or(Ok(()), Err)
}

/// One staged root. Count unique physical bytes across all roots, including
/// tree pages. References are bounded separately to cap the local index.
struct Budget {
    known: RefCell<HashSet<ChunkId>>,
    documents: RefCell<HashMap<Key, u64>>,
    bytes: Cell<u64>,
    entries: Cell<usize>,
    refs: Cell<usize>,
    space: SpaceId,
    owner: Owner,
    revision: u64,
    stored: Cell<bool>,
}

impl Budget {
    /// Everything other selections use. A promotion replaces both the
    /// source that owns it and any selection already at its `target`.
    fn new(pins: &Pins, space: SpaceId, owner: Owner, target: Option<Key>) -> Self {
        let slot = owner.slot;
        let mut known = HashSet::new();
        let mut documents = HashMap::new();
        let (mut bytes, mut entries, mut refs) = (0u64, 0, 0);
        for (&other, p) in pins.saved.borrow().iter() {
            if slot == Slot::Node(other) || target == Some(other) {
                continue;
            }
            entries += p.record.files.len() + p.record.folders.len() + p.record.documents.len();
            p.record.count_documents(other.0, &mut documents);
            for &JobChunk(id, n) in p.record.chunks() {
                if known.insert(id) {
                    bytes = bytes.saturating_add(n);
                }
                refs += 1;
            }
        }
        for (&key, pin) in pins.apps.borrow().iter() {
            if slot == Slot::Stream(key) {
                continue;
            }
            entries += 1;
            for &JobChunk(id, n) in pin.record.chunks() {
                if known.insert(id) {
                    bytes = bytes.saturating_add(n);
                }
                refs += 1;
            }
        }
        let documents = documents
            .into_iter()
            .map(|(key, (_, size))| {
                bytes = bytes.saturating_add(size);
                (key, size)
            })
            .collect();
        Self {
            known: RefCell::new(known),
            documents: RefCell::new(documents),
            bytes: Cell::new(bytes),
            entries: Cell::new(entries),
            refs: Cell::new(refs),
            space,
            owner,
            revision: pins.revision.get(),
            stored: Cell::new(false),
        }
    }

    fn charge(&self, inner: &Inner, chunk: JobChunk) -> Result<(), Error> {
        let JobChunk(id, size) = chunk;
        self.refs.set(self.refs.get() + 1);
        if self.known.borrow_mut().insert(id) {
            self.bytes.set(self.bytes.get().saturating_add(size));
        }
        if self.refs.get() > MAX_REFS || self.bytes.get() > inner.config.policy.pin_limit_bytes {
            return Err(too_many());
        }
        Ok(())
    }

    fn charge_document(&self, inner: &Inner, doc: PinDocument) -> Result<(), Error> {
        let old = self
            .documents
            .borrow_mut()
            .insert((self.space, doc.node), doc.size)
            .unwrap_or(0);
        let total = self
            .bytes
            .get()
            .saturating_sub(old)
            .saturating_add(doc.size);
        if total > inner.config.policy.pin_limit_bytes {
            return Err(too_many());
        }
        self.bytes.set(total);
        Ok(())
    }

    /// Keep the containers of an unchanged object without reading them.
    /// Claim all of them before the next await, or none.
    fn reuse(&self, inner: &Inner, chunks: &[JobChunk]) -> Result<bool, Error> {
        if !chunks.iter().all(|c| inner.pins.contains(&c.0.0)) {
            return Ok(false);
        }
        for &chunk in chunks {
            self.charge(inner, chunk)?;
            inner.pins.work.claim(self.owner, chunk, true);
        }
        Ok(true)
    }

    /// Another selection may have been stored while this one downloaded.
    /// Check the finished index against the current total under the gate.
    fn settle<'a>(
        &self,
        inner: &Inner,
        target: Option<Key>,
        entries: usize,
        chunks: impl Iterator<Item = &'a JobChunk> + Clone,
        documents: &[PinDocument],
    ) -> Result<(), Error> {
        let pins = &inner.pins;
        if !pins
            .work
            .complete(self.owner.slot, chunks.clone().map(|c| c.0))
        {
            return Err(StoreError::Corrupt("an offline copy was lost".into()).into());
        }
        if pins.revision.get() == self.revision {
            return Ok(());
        }
        let now = Self::new(pins, self.space, self.owner, target);
        if now.entries.get().saturating_add(entries) > MAX_ENTRIES {
            return Err(too_many());
        }
        for &chunk in chunks {
            now.charge(inner, chunk)?;
        }
        for &doc in documents {
            now.charge_document(inner, doc)?;
        }
        Ok(())
    }

    /// Download objects in order. Open every manifest first, and stop before
    /// the first content read if the whole selection cannot fit.
    async fn download(
        &self,
        inner: &Inner,
        cell: &SpaceCell,
        objects: &[Material],
    ) -> Result<Vec<Vec<JobChunk>>, Error> {
        let mut planned = HashSet::new();
        let (mut bytes, mut refs) = (0u64, 0);
        let mut opened = Vec::with_capacity(objects.len());
        for object in objects {
            let sink = self.sink();
            let file =
                read::open_with(inner, &cell.id, cell.base(), object, Some(&sink), false).await?;
            let mut own = HashSet::new();
            for chunk in file.refs.iter().filter(|c| own.insert(c.id)) {
                refs += 1;
                if !self.known.borrow().contains(&chunk.id) && planned.insert(chunk.id) {
                    bytes = bytes.saturating_add(container_len(u64::from(chunk.len)));
                }
            }
            if self.refs.get() + refs > MAX_REFS
                || self.bytes.get().saturating_add(bytes) > inner.config.policy.pin_limit_bytes
            {
                return Err(too_many());
            }
            // Inline files are already complete. Do not collect their bytes.
            opened.push(((!file.refs.is_empty()).then_some(file), sink));
        }
        let mut out = Vec::with_capacity(objects.len());
        for ((file, sink), object) in opened.into_iter().zip(objects) {
            if let Some(file) = file {
                read::pin_content(inner, cell.id, cell.base(), file, object.size, &sink).await?;
            }
            out.push(sink.finish());
        }
        Ok(out)
    }

    fn sink(&self) -> Sink<'_> {
        Sink {
            budget: self,
            chunks: RefCell::default(),
        }
    }
}

/// Receives complete, encrypted containers from the verified object reader
/// or from a fresh tree reader. Per-object lists allow unchanged versions
/// to be retained on refresh without reading their bytes again.
pub(crate) struct Sink<'a> {
    budget: &'a Budget,
    chunks: RefCell<BTreeMap<ChunkId, u64>>,
}

impl Sink<'_> {
    pub(crate) async fn keep(&self, inner: &Inner, id: ChunkId, bytes: &[u8]) -> Result<(), Error> {
        if self.chunks.borrow().contains_key(&id) {
            return Ok(());
        }
        if inner.shutdown.get() || followed(inner, self.budget.space).is_none() {
            return Err(Error::KeyUnavailable);
        }
        let n = bytes.len() as u64;
        let chunk = JobChunk(id, n);
        self.budget.charge(inner, chunk)?;
        let pins = &inner.pins;
        let owner = self.budget.owner;
        if !pins.work.claim(owner, chunk, pins.contains(&id.0)) {
            match self.store(inner, chunk, bytes).await {
                // Cached copies can be fetched again. Make room outside the
                // gate, so that other selections and removals can go on.
                Err(StoreError::QuotaExceeded)
                    if crate::objects::cache::reclaim(inner, n).await =>
                {
                    self.store(inner, chunk, bytes).await?;
                }
                result => result?,
            }
            self.budget.stored.set(true);
        }
        self.chunks.borrow_mut().insert(id, n);
        Ok(())
    }

    async fn store(&self, inner: &Inner, chunk: JobChunk, bytes: &[u8]) -> Result<(), StoreError> {
        let pins = &inner.pins;
        let id = chunk.0;
        // A cleanup may be deleting an earlier copy right now.
        let _guard = pins.gate.lock().await;
        if pins.damaged.borrow().contains(&id) {
            inner.db.blob_delete(BlobKind::Pinned, &id.0).await?;
            pins.damaged.borrow_mut().remove(&id);
        }
        inner.db.blob_put(BlobKind::Pinned, &id.0, bytes).await?;
        pins.work.claim(self.budget.owner, chunk, true);
        Ok(())
    }

    /// Whether this attempt received anything new so far.
    pub(crate) fn progressed(&self) -> bool {
        self.budget.stored.get()
    }

    fn finish(self) -> Vec<JobChunk> {
        self.chunks
            .into_inner()
            .into_iter()
            .map(|(id, n)| JobChunk(id, n))
            .collect()
    }
}

struct PinPages<'a> {
    source: &'a ClientPages,
    inner: &'a Inner,
    sink: &'a Sink<'a>,
}

impl PageStore for PinPages<'_> {
    fn plaintext_scope(&self) -> Option<fsync_chunk::plaintext::Plaintext> {
        self.source.plaintext_scope()
    }

    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, PageError> {
        let pages = self.source.get_pages(via, ids).await?;
        for (&id, bytes) in ids.iter().zip(&pages) {
            // The reader checks the parent references, tags, hashes, counts
            // and page structure before this selection can be published.
            self.sink
                .keep(self.inner, id, bytes)
                .await
                .map_err(page_error)?;
        }
        Ok(pages)
    }
}

enum Capture {
    Ready(PinRecord),
    Hidden,
    Promoted(Key, Option<NodeId>),
}

/// A promotion records a destination for each moved node. Only the selected
/// subtree root changes ID. A descendant keeps its ID in the child. During
/// multi-batch promotion an ancestor can be hidden before its descendants
/// receive their own marker, so inspect the chain before treating it as trash.
async fn hidden<S: PageStore>(state: &TreeState<S>, node: NodeId) -> Result<Capture, Error> {
    let Some(ancestors) = state.ancestors(node).await.map_err(terr)? else {
        return Ok(Capture::Hidden);
    };
    let mut moved = None;
    for id in std::iter::once(node).chain(ancestors) {
        let rec = state
            .record(id)
            .await
            .map_err(terr)?
            .ok_or(Error::NotFound)?;
        match rec.moved_to {
            Some(child) if moved.as_ref().is_none_or(|(s, _, _)| *s == child) => {
                moved = Some((child, id, rec));
            }
            _ if moved.is_some() || rec.deleted => break,
            _ => {}
        }
    }
    let Some((child, top, rec)) = moved else {
        return Ok(Capture::Hidden);
    };
    let target = if top == node { ROOT } else { node };
    // A concurrent rename can make this optional path disappear. The
    // destination selection itself remains usable by its child-space ID.
    let mount = match (rec.parent, rec.name) {
        (Some(folder), Some(name)) => state.lookup(folder, &name).await.map_err(terr)?,
        _ => None,
    };
    Ok(Capture::Promoted((child, target), mount))
}

fn cold_tree<'a>(
    inner: &'a Inner,
    prov: &'a ProvTree,
    pages: &'a Sink<'a>,
) -> TreeState<PinPages<'a>> {
    // Even a hot folder needs a fresh reader. A hit in the ordinary
    // in-memory page cache says nothing about durable availability.
    prov.state.fork_with_store(
        PinPages {
            source: prov.state.reader().store(),
            inner,
            sink: pages,
        },
        PageCache::new(crate::config::PAGE_CACHE_BYTES),
    )
}

async fn keep_route(inner: &Inner, pages: &Sink<'_>, route: &mut Vec<Hop>) -> Result<(), Error> {
    let mut child = pages.budget.space;
    let mut live = 0;
    for hop in route.iter_mut() {
        let Some(parent) = followed(inner, hop.space) else {
            break;
        };
        if parent.is_faulted()
            || followed(inner, child)
                .and_then(|c| c.view())
                .and_then(|v| v.state.parent())
                != Some(hop.space)
        {
            break;
        }
        let prov = crate::tree::prov(inner, &parent).await?;
        let state = cold_tree(inner, &prov, pages);
        let rec = parent.rec();
        let Some(path) = state.path(hop.mount).await.map_err(terr)? else {
            break;
        };
        if state
            .record(hop.mount)
            .await
            .map_err(terr)?
            .and_then(|r| r.mount)
            != Some(child)
        {
            break;
        }
        let names = path.iter().map(String::as_str).collect::<Vec<_>>();
        state.resolve(&names).await.map_err(terr)?;
        hop.seq = rec.seq;
        hop.base = rec.tree_base.map(|b| b.cp_id);
        child = hop.space;
        live += 1;
    }
    route.truncate(live);
    Ok(())
}

async fn capture(
    inner: &Inner,
    cell: &SpaceCell,
    root: NodeId,
    budget: &Budget,
    previous: Option<&PinRecord>,
    route: &mut Vec<Hop>,
) -> Result<(Capture, u64), Error> {
    let prov = crate::tree::prov(inner, cell).await?;
    let generation = cell.prov_gen.get();
    let rec = cell.rec();
    let mut row = PinRecord {
        seq: rec.seq,
        base: rec.tree_base.map(|b| b.cp_id),
        pending: prov.next_seq > rec.seq.saturating_add(1),
        ..PinRecord::default()
    };
    let pages = budget.sink();
    let state = cold_tree(inner, &prov, &pages);
    let Some(path) = state.path(root).await.map_err(terr)? else {
        return Ok((hidden(&state, root).await?, generation));
    };
    // Cover lookup pages for each path component, as well as direct ID reads.
    let names: Vec<_> = path.iter().map(String::as_str).collect();
    state.resolve(&names).await.map_err(terr)?;
    let reusable: HashMap<_, _> = previous
        .into_iter()
        .flat_map(|p| &p.files)
        .map(|file| (file.node, file))
        .collect();
    let documents: HashMap<_, _> = previous
        .into_iter()
        .flat_map(|p| &p.documents)
        .map(|doc| (doc.node, *doc))
        .collect();
    // Walk the whole selection before downloading any file or document.
    let mut files = Vec::new();
    let mut pending_docs = Vec::new();
    // Append children behind the unprocessed records in the current batch.
    let mut queue = VecDeque::from([(root, None)]);
    let mut records = Vec::new().into_iter();
    let mut seen = BTreeSet::new();
    let mut logical = 0u64;
    while let Some((node, listing)) = queue.pop_front() {
        if !seen.insert(node) {
            return Err(Error::Protocol("repeated node in offline folder".into()));
        }
        budget.entries.set(budget.entries.get() + 1);
        if budget.entries.get() > MAX_ENTRIES {
            return Err(too_many());
        }
        if records.len() == 0 {
            let ids = std::iter::once(node).chain(queue.iter().map(|(id, _)| *id));
            records = crate::tree::walk_records(&state, ids).await?.into_iter();
        }
        let rec = records.next().flatten().ok_or(Error::NotFound)?;
        if rec.deleted
            || rec.moved_to.is_some()
            || listing.is_some_and(|(parent, name)| {
                rec.parent != Some(parent) || rec.name.as_ref() != Some(&name)
            })
        {
            return Err(Error::Protocol("invalid node in offline folder".into()));
        }
        match rec.kind {
            kind::FOLDER => {
                row.folders.push(node);
                let mut after = None;
                loop {
                    let children = state
                        .children(
                            node,
                            after
                                .as_ref()
                                .map(|(name, id): &(String, NodeId)| (name.as_str(), *id)),
                            128,
                        )
                        .await
                        .map_err(terr)?;
                    if budget.entries.get() + queue.len() + children.len() > MAX_ENTRIES {
                        return Err(too_many());
                    }
                    let more = children.len() == 128;
                    after = children.last().cloned();
                    queue.extend(
                        children
                            .into_iter()
                            .map(|(name, id)| (id, Some((node, name)))),
                    );
                    if !more {
                        break;
                    }
                }
            }
            kind::FILE => {
                let head = rec
                    .winner()
                    .filter(|h| h.kind == HeadKind::Version)
                    .ok_or(Error::VersionGone)?;
                let version = VersionId(head.version_id);
                let size = head
                    .size
                    .ok_or_else(|| Error::Protocol("file without size".into()))?;
                logical = logical.saturating_add(size);
                if logical > inner.config.policy.pin_limit_bytes {
                    return Err(too_many());
                }
                files.push(PinFile {
                    node,
                    size,
                    version,
                    chunks: Vec::new(),
                });
            }
            kind::DOCUMENT => {
                match documents.get(&node) {
                    Some(old) if rec.doc.as_ref().is_some_and(|d| d.state == old.state.0) => {
                        logical = logical.saturating_add(old.size);
                        budget.charge_document(inner, *old)?;
                        row.documents.push(*old);
                    }
                    _ => {
                        pending_docs.push((row.documents.len(), node));
                        // Replaced below, in the order of the walk.
                        row.documents.push(PinDocument {
                            node,
                            state: Hash32([0; 32]),
                            size: 0,
                        });
                    }
                }
                if logical > inner.config.policy.pin_limit_bytes {
                    return Err(too_many());
                }
            }
            _ if node == root && previous.is_some() => return Ok((Capture::Hidden, generation)),
            _ if node == root => {
                return Err(Error::InvalidArgument(
                    "Choose a file, document or folder in an open space.".into(),
                ));
            }
            _ => row.skipped += 1,
        }
    }
    for (index, node) in pending_docs {
        // A verified row is durable independently of the LRU. Cold
        // checkpoint documents are opened before we advertise a pin.
        let doc = crate::document::snapshot::retain(inner, cell, node).await?;
        logical = logical.saturating_add(doc.size);
        if logical > inner.config.policy.pin_limit_bytes {
            return Err(too_many());
        }
        budget.charge_document(inner, doc)?;
        row.documents[index] = doc;
    }
    let mut changed = Vec::new();
    let mut objects = Vec::new();
    for (index, file) in files.iter_mut().enumerate() {
        if let Some(&old) = reusable.get(&file.node)
            && old.version == file.version
            && old.size == file.size
            && budget.reuse(inner, &old.chunks)?
        {
            file.chunks.clone_from(&old.chunks);
            continue;
        }
        changed.push(index);
        objects.push(
            crate::versions::material(inner, &cell.id, &state, file.node, file.version).await?,
        );
    }
    for (index, chunks) in changed
        .into_iter()
        .zip(budget.download(inner, cell, &objects).await?)
    {
        files[index].chunks = chunks;
    }
    row.files = files;
    drop(state);
    keep_route(inner, &pages, route).await?;
    row.pages = pages.finish();
    Ok((Capture::Ready(row), generation))
}

async fn update(
    inner: &Inner,
    source: Key,
    explicit: bool,
    ticket: &Ticket<'_>,
) -> Result<(), Error> {
    let mut key = source;
    let mut route = inner
        .pins
        .saved
        .borrow()
        .get(&source)
        .map(|p| p.route.clone())
        .unwrap_or_default();
    // Match the path resolver's maximum number of nested mounts. A moved
    // marker alone never authorizes downloading an unrelated space.
    for _ in 0..64 {
        let Some(next) = update_at(inner, source, key, explicit, &mut route, ticket).await? else {
            return Ok(());
        };
        let child = followed(inner, next.0).ok_or(Error::KeyUnavailable)?;
        if child.view().and_then(|v| v.state.parent()) != Some(key.0) {
            return Err(Error::Protocol("Invalid offline promotion target".into()));
        }
        key = next;
    }
    Err(Error::Protocol("Too many nested offline promotions".into()))
}

async fn update_at(
    inner: &Inner,
    source: Key,
    key: Key,
    explicit: bool,
    route: &mut Vec<Hop>,
    ticket: &Ticket<'_>,
) -> Result<Option<Key>, Error> {
    let (space, root) = key;
    let cell = followed(inner, space).ok_or(Error::KeyUnavailable)?;
    cell.check_not_faulted()?;
    // A promotion always creates a genesis checkpoint, including for a
    // single file. Wait for it before considering even ROOT, which would
    // otherwise appear to be an empty folder while the child initializes.
    if source != key && cell.rec.borrow().tree_base.is_none() {
        return Err(Error::KeyUnavailable);
    }
    let pins = &inner.pins;
    let old = pins.saved.borrow().get(&key).map(|p| p.record.clone());
    let budget = Budget::new(pins, key.0, ticket.owner(), Some(key));
    let captured = ticket
        .run(capture(inner, &cell, root, &budget, old.as_deref(), route))
        .await;
    // From here on only local state changes, all under the gate. A removal
    // either stops this attempt first or finds its result committed.
    let _guard = enter(inner).await?;
    ticket.check()?;
    let check = captured.and_then(|row| {
        cell.check_not_faulted()?;
        followed(inner, space).ok_or(Error::KeyUnavailable)?;
        if let (Capture::Ready(record), _) = &row {
            let entries = record.nodes().count();
            budget.settle(
                inner,
                Some(key),
                entries,
                record.chunks(),
                &record.documents,
            )?;
        }
        Ok(row)
    });
    let (record, generation) = match check {
        Ok((Capture::Ready(row), generation)) => (row, generation),
        outcome => {
            let (result, generation) = match outcome {
                Ok(value) => value,
                Err(e) => {
                    give_up(inner, ticket.slot, &e).await?;
                    return Err(e);
                }
            };
            if !explicit && cell.prov_gen.get() == generation {
                if let Capture::Promoted(next, mount) = result {
                    if let Some(mount) = mount {
                        if route.len() >= 64 {
                            return Err(too_many());
                        }
                        route.insert(
                            0,
                            Hop {
                                seq: 0,
                                base: None,
                                mount,
                                space,
                            },
                        );
                    } else {
                        route.clear();
                    }
                    return Ok(Some(next));
                }
                remove(inner, source).await?;
                return Ok(None);
            }
            give_up(inner, ticket.slot, &Error::NotFound).await?;
            return Err(Error::NotFound);
        }
    };
    // Keep the old selection, including its protected file chunks, until the
    // new root and its ciphertext are durable. A refresh error is retryable.
    let old = pins.saved.borrow().get(&key).map(|p| p.record.clone());
    let selection = RoutedPin {
        pin: record,
        route: std::mem::take(route),
    };
    pins.interrupted.set(true);
    if source != key
        || old.as_deref() != Some(&selection.pin)
        || pins
            .saved
            .borrow()
            .get(&key)
            .is_some_and(|p| p.route != selection.route)
    {
        let mut batch = WriteBatch::default();
        if source != key {
            batch.delete(table::OFFLINE_PIN, index_key(source));
        }
        if selection.route.is_empty() {
            put_rec(
                &mut batch,
                table::OFFLINE_PIN,
                index_key(key),
                &selection.pin,
            );
        } else {
            put_rec(&mut batch, table::OFFLINE_PIN, index_key(key), &selection);
        }
        if let Err(e) = inner.db.commit(batch).await {
            // A failed atomic replacement leaves the previous root intact.
            // Reconcile against the store in case the host lost a reply.
            load(inner).await?;
            let e = e.into();
            give_up(inner, ticket.slot, &e).await?;
            return Err(e);
        }
        pins.changed();
    }
    let retired = if source != key {
        pins.saved.borrow_mut().remove(&source)
    } else {
        None
    };
    pins.saved.borrow_mut().insert(
        key,
        Saved {
            record: Rc::new(selection.pin),
            route: selection.route,
            generation: Some(generation),
            issue: None,
            retry: Retry::default(),
        },
    );
    pins.missing
        .borrow_mut()
        .retain(|&id| !pins.work.complete(ticket.slot, std::iter::once(id)));
    pins.rebuild();
    let replaced = old
        .iter()
        .chain(retired.as_ref().map(|r| &r.record))
        .flat_map(|r| r.chunks())
        .map(|c| c.0)
        .collect();
    discard(inner, ticket.slot, replaced).await?;
    if retired.is_some() {
        inner.emit(Event::PinsChanged { space: source.0 });
    }
    pins.interrupted.set(false);
    if cell.prov_gen.get() != generation || followed(inner, space).is_none() {
        pins.wake();
    }
    inner.emit(Event::PinsChanged { space });
    Ok(None)
}

#[cfg(test)]
mod tests;
