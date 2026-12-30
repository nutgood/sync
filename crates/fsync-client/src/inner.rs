//! Shared client state (client.md C-2.11): `Inner`, the per-space cells and caches.

use core::cell::{Cell, RefCell};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use fsync_crypto::kem::KemKeyPair;
use fsync_proto::chain::state::AccountState;
use fsync_proto::ids::{AccountId, KeyId, SpaceId};
use fsync_proto::keyring::KeyringEntry;
use fsync_proto::keyring::state::KeyringState;
use futures::channel::mpsc;
use futures::lock::Mutex;
use zeroize::Zeroizing;

use crate::api::Api;
use crate::config::SyncConfig;
use crate::error::{Error, TamperReport};
use crate::events::{Event, Events, Status};
use crate::host::Host;
use crate::keyring::keys::EpochKeys;
use crate::session::Creds;
use crate::store::{Db, IdentityRecord, SpaceRecord};
use crate::tree::VerifiedTree;

/// This device's identity (C-6.1) and the account key generations it holds (C-6.3).
pub(crate) struct Identity {
    pub creds: Rc<Creds>,
    pub akeys: RefCell<BTreeMap<(KeyId, u32), Rc<KemKeyPair>>>,
}

impl Identity {
    pub(crate) fn account_id(&self) -> AccountId {
        self.creds.account_id
    }

    pub(crate) fn device_id(&self) -> fsync_proto::ids::DeviceId {
        self.creds.device_id
    }

    /// The private half of `(key_id, generation)`, if held.
    pub(crate) fn akey(&self, key: &KeyId, generation: u32) -> Option<Rc<KemKeyPair>> {
        self.akeys.borrow().get(&(*key, generation)).cloned()
    }
}

/// The verified keyring of a space: the proto state machine plus decoded entries (C-8.3).
#[derive(Clone)]
pub(crate) struct KeyringView {
    pub state: KeyringState,
    pub entries: Vec<Rc<KeyringEntry>>,
}

impl KeyringView {
    /// Only the signed role is trusted. A summary alone cannot authorize
    /// offline access, and explicit grants take priority over the audience.
    pub(crate) fn local_member(
        &self,
        inner: &Inner,
        me: &crate::MemberId,
    ) -> Option<Cow<'_, fsync_proto::keyring::MemberRecord>> {
        let k = self.state.len();
        if let Some(record) = self.state.member_at(k, me) {
            // A key recovered through the primary permits reading the
            // signed membership. Only a holder may act in its signed role.
            if let Ok(id) = inner.identity()
                && me.0 == id.account_id().0
                && inner
                    .chain(&id.account_id())
                    .is_some_and(|c| c.reads_via_primary(&id.device_id(), &record.key_id))
            {
                return Some(Cow::Owned(fsync_proto::keyring::MemberRecord {
                    role: crate::Role::Reader,
                    checkpointer: false,
                    ..record.clone()
                }));
            }
            return Some(Cow::Borrowed(record));
        }
        let group = self.state.server_access_at(k)?;
        let id = inner.ready_identity().ok()?;
        if me.0 != id.account_id().0 || inner.link.borrow().is_some() {
            return None;
        }
        let chain = inner.chain(&id.account_id())?;
        chain
            .server_share_holder(&id.device_id())
            .then_some(Cow::Borrowed(group))
    }
}

/// Why a space is not progressing (C-3.5 `Space::status`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum SpaceStatus {
    /// Verified and in sync as far as known.
    #[default]
    Ok,
    /// A batch names a keyring entry the server does not serve yet (C-9.2 step 2).
    KeyringIncomplete,
    /// This device cannot decrypt the ops it would have to apply (C-9.3 step 0, C-9.7
    /// case 3).
    KeyUnavailable,
    /// The policy requires a newer tree engine (spec 6.8).
    UnsupportedEngine,
    /// Every checkpoint candidate has objections (spec 6.7).
    Disputed,
    /// Faulted after a tamper finding (C-9.4).
    Faulted(TamperReport),
}

/// Lock-protected state of one space (C-2.11).
pub(crate) struct SpaceState {
    pub tree: Option<VerifiedTree>,
    /// Page sealing keys per DK (C-11.1), used by checkpoints (C-12.2).
    #[allow(dead_code)]
    pub chunking: fsync_tree::ChunkingCache,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DocumentStop {
    Memory,
    Engine,
}

impl DocumentStop {
    fn from_error(cause: Option<&Error>) -> Option<Self> {
        match cause {
            Some(Error::DocumentMemory) => Some(Self::Memory),
            Some(Error::DocumentEngine) => Some(Self::Engine),
            _ => None,
        }
    }

    fn error(self) -> Error {
        match self {
            Self::Memory => Error::DocumentMemory,
            Self::Engine => Error::DocumentEngine,
        }
    }
}

/// One space (C-2.11).
pub(crate) struct SpaceCell {
    pub id: SpaceId,
    pub state: Mutex<SpaceState>,
    /// A recent positive retention check, only for idle catch-ups. Never persisted.
    pub retained_base: Cell<Option<(crate::checkpoint::RetentionCheck, u64)>>,
    /// Serializes the outbox worker of this space (C-16.3: one worker per space). `run()`
    /// and `Sync::flush` may both drive it; without this lock two workers could interleave
    /// on the same intent (e2e fix).
    pub outbox: Mutex<()>,
    /// At most one scheduled checkpoint attempt at a time (C-12.1). A
    /// foreground one may hold this while it waits for the outbox, so the
    /// outbox worker and the sync loop must only ever try to acquire it.
    pub checkpoint: Mutex<()>,
    /// Snapshots staged since the last checkpoint. Background attempts are
    /// separate calls, so they cannot remember these on their own.
    pub snapshots: RefCell<BTreeMap<crate::NodeId, crate::document::snapshot::Submitted>>,
    /// Reopened roots and mounted children can both have unseen batches
    /// from this device. Check the log before choosing our first sequence.
    pub initial_log_covered: Cell<bool>,
    /// Lost promotion replies resolved by a verified pull. Only a handle
    /// from this session can still point to the original, replaced node.
    pub recovered_mounts: RefCell<BTreeMap<crate::NodeId, (crate::NodeId, SpaceId)>>,
    /// The sole in-flight outbox append. A pull can overtake its reply.
    pub append: Cell<Option<crate::outbox::Appending>>,
    // Replay and reapplying a local edit make progress independently. An
    // empty successful pull says nothing about an edit waiting to be signed.
    replay_stop: Cell<Option<DocumentStop>>,
    // New log records can arrive while the replay of retained ones for a
    // checkpoint is stopped. Keep the time so that they do not repeat it.
    checkpoint_stop: Cell<Option<(DocumentStop, Option<u64>)>>,
    signing_stop: Cell<Option<(u64, DocumentStop)>>,
    /// The stored tree is known to follow this build's document rules
    /// (C-12.5). `false` also if nobody has looked yet.
    pub rules_current: Cell<bool>,
    /// The last rebuild lacked keys, records or objects.
    pub rebuild_failed: Cell<Option<crate::checkpoint::rules::Failed>>,
    /// A commit of the tree whose end nobody has seen (`log::commit_tree`).
    pub commit_open: Cell<bool>,
    /// A local DELETE or confirmed absence of this mount. Never infer deletion from
    /// the followed flag. Account-key reconciliation also visits unfollowed spaces.
    pub mount_deleted: Cell<bool>,
    /// Last committed record (mutated only under `state`).
    pub rec: RefCell<SpaceRecord>,
    /// Last committed keyring view.
    pub view: RefCell<Option<Rc<KeyringView>>>,
    pub status: RefCell<SpaceStatus>,
    /// The last committed provisional layer (C-11.2); `None` = rebuild on next read.
    pub prov: RefCell<Option<Rc<crate::tree::ProvTree>>>,
    /// Counts invalidations of `prov`, so a stage can tell whether the layer it started
    /// from is still the current one when it commits (C-11.2, incremental layer).
    pub prov_gen: core::cell::Cell<u64>,
    /// Application-supplied views of this space (spec 9). No code comes from peers.
    pub views: crate::views::Registry,
    /// Object chunking keys per DK (C-8.4 `KeyCache`, C-10.1 step 3).
    pub obj_chunking: RefCell<fsync_tree::ChunkingCache>,
}

impl SpaceCell {
    pub(crate) fn new(id: SpaceId, rec: SpaceRecord) -> Rc<SpaceCell> {
        let status = match rec.fault_report() {
            Some(r) => SpaceStatus::Faulted(r),
            None => SpaceStatus::Ok,
        };
        Rc::new(SpaceCell {
            id,
            state: Mutex::new(SpaceState {
                tree: None,
                chunking: fsync_tree::ChunkingCache::new(),
            }),
            retained_base: Cell::new(None),
            outbox: Mutex::new(()),
            checkpoint: Mutex::new(()),
            snapshots: RefCell::new(BTreeMap::new()),
            initial_log_covered: Cell::new(false),
            recovered_mounts: RefCell::new(BTreeMap::new()),
            append: Cell::new(None),
            replay_stop: Cell::new(None),
            checkpoint_stop: Cell::new(None),
            rules_current: Cell::new(false),
            rebuild_failed: Cell::new(None),
            commit_open: Cell::new(false),
            signing_stop: Cell::new(None),
            mount_deleted: Cell::new(false),
            rec: RefCell::new(rec),
            view: RefCell::new(None),
            status: RefCell::new(status),
            prov: RefCell::new(None),
            prov_gen: core::cell::Cell::new(0),
            views: crate::views::Registry::default(),
            obj_chunking: RefCell::new(fsync_tree::ChunkingCache::new()),
        })
    }

    pub(crate) fn replay_stopped(&self) -> bool {
        self.replay_stop.get().is_some()
    }

    pub(crate) fn checkpoint_stopped(&self) -> bool {
        self.checkpoint_stop.get().is_some()
    }

    /// The stop of a checkpoint replay that is not due for a retry yet.
    pub(crate) fn recent_checkpoint_stop(&self, now: u64) -> Option<Error> {
        self.checkpoint_stop
            .get()
            .filter(|(_, at)| {
                at.is_some_and(|at| now.abs_diff(at) < crate::config::DOCUMENT_RETRY_MS)
            })
            .map(|(stop, _)| stop.error())
    }

    /// Someone asked for a sync. Try a stopped replay once more, and keep
    /// showing the stop until that has succeeded.
    pub(crate) fn retry_checkpoint(&self) {
        if let Some((stop, _)) = self.checkpoint_stop.get() {
            self.checkpoint_stop.set(Some((stop, None)));
        }
    }

    pub(crate) fn rec(&self) -> SpaceRecord {
        self.rec.borrow().clone()
    }

    pub(crate) fn view(&self) -> Option<Rc<KeyringView>> {
        self.view.borrow().clone()
    }

    /// The last verified genesis remains authoritative for old reads even
    /// when the device has stopped following a broken chain. New writes and
    /// updates still require the normal fault and membership checks.
    pub(crate) fn confidentiality(&self) -> Result<fsync_proto::Confidentiality, Error> {
        self.view()
            .map(|v| v.state.confidentiality())
            .ok_or(Error::KeyUnavailable)
    }

    pub(crate) fn is_faulted(&self) -> bool {
        self.rec.borrow().fault.is_some()
    }

    /// `Err(SpaceFaulted)` when faulted (C-9.4).
    pub(crate) fn check_not_faulted(&self) -> Result<(), Error> {
        if self.is_faulted() {
            Err(Error::SpaceFaulted(self.id))
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_engine(&self) -> Result<(), Error> {
        if self
            .view()
            .is_some_and(|v| crate::log::apply::unsupported_engine(&v))
        {
            *self.status.borrow_mut() = SpaceStatus::UnsupportedEngine;
            return Err(Error::UnsupportedEngine);
        }
        if *self.status.borrow() == SpaceStatus::UnsupportedEngine {
            *self.status.borrow_mut() = SpaceStatus::Ok;
        }
        Ok(())
    }

    /// Only verified policies count. An unsupported space can have neither
    /// pending writes nor a new log record to announce the policy change.
    pub(crate) fn needs_update(&self) -> bool {
        self.rec.borrow().followed && !self.is_faulted() && self.check_engine().is_err()
    }

    /// A remote page read might be the first to observe a released base.
    /// Force the next catch-up to recheck retention even if this read fails.
    pub(crate) fn page_fetch_base(&self) -> Option<String> {
        self.retained_base.set(None);
        self.base()
    }

    /// The API base override (`wrong_region`, C-17.4).
    pub(crate) fn base(&self) -> Option<String> {
        self.rec.borrow().api.clone()
    }
}

/// Messages to the background loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Wake {
    /// An intent was queued or became ready in this space.
    Outbox(SpaceId),
    /// Refresh the followed spaces.
    Refresh,
    /// An existing session can now read encrypted spaces. Catch up
    /// spaces we already follow but couldn't read while locked.
    Unlocked,
    /// The set of followed spaces grew (a space was created, found or added outside the
    /// loop): subscribe or long-poll the new ones (C-15.1).
    Followed,
    /// New ephemeral traffic. The payload only lives in the bounded queue.
    Live,
    /// Stop.
    Shutdown,
}

/// The shared core behind every handle.
pub(crate) struct Inner {
    /// Weak self-reference (for page stores held inside the state, C-11.1).
    pub me: std::rc::Weak<Inner>,
    pub host: Host,
    pub db: Db,
    pub config: SyncConfig,
    pub api: Api,
    pub events: Events,
    pub identity: RefCell<Option<Rc<Identity>>>,
    pub identity_rec: RefCell<Option<IdentityRecord>>,
    pub enrollment: RefCell<Option<crate::store::EnrollmentRecord>>,
    pub master_pending: RefCell<Option<Zeroizing<String>>>,
    /// The two groups the pending ceremony asks for (C-6.8), drawn once per ceremony and
    /// redrawn after a failed confirmation.
    pub ceremony_groups: core::cell::Cell<Option<[u8; 2]>>,
    pub account_lock: Mutex<()>,
    /// Detect a newer observation without locking across a network call
    /// or an interactive sign-in that the host may leave pending.
    pub reset_revision: Cell<u64>,
    /// Last account chain length hint and time of the check. Avoid a
    /// separate account request for every unchanged space listing.
    pub account_hint: Cell<Option<(u32, u64)>>,
    /// Serializes space creation and its resumption (Implementation note client-6), so a
    /// space-list refresh never resumes a creation that is still in flight.
    pub create_lock: Mutex<()>,
    /// One named lookup through possible creation at a time. Background
    /// refreshes only need create_lock and may still run while we list roots.
    pub lookup_lock: Mutex<()>,
    /// Apply complete listings in order. A delayed reconnect must not
    /// undo a newer foreground refresh after a grant or revocation.
    pub list_lock: Mutex<()>,
    /// Publish a new space exactly once, even if listing discovers a
    /// promoted child before the request returns. Acquire after space locks
    /// and release before contacting the server or acquiring another lock.
    pub install_lock: Mutex<()>,
    /// Spaces share a single durable intent counter. Keep allocation and the
    /// outbox commit together even when the host yields between store calls.
    pub intent_lock: Mutex<()>,
    /// A cancelled store callback can leave the outbox ahead of Status.
    pub outbox_counts_stale: Cell<bool>,
    pub chain_lock: Mutex<()>,
    /// Compare and advance durable journal pins across open library handles.
    pub reference_lock: Mutex<crate::references::FeedHandles>,
    pub chains: RefCell<HashMap<AccountId, Arc<AccountState>>>,
    pub spaces: RefCell<BTreeMap<SpaceId, Rc<SpaceCell>>>,
    pub sek_cache: RefCell<HashMap<(SpaceId, u32), Rc<EpochKeys>>>,
    pub status: RefCell<Status>,
    pub shutdown: Cell<bool>,
    pub file_groups: Cell<usize>,
    pub queued_file: Cell<Option<SpaceId>>,
    pub wake_tx: mpsc::UnboundedSender<Wake>,
    pub wake_rx: RefCell<Option<mpsc::UnboundedReceiver<Wake>>>,
    /// Count of `seen_seq < base_seq` skips of C-9.2 step 6 (`debug_state`).
    pub seen_skips: Cell<u64>,
    /// Versions whose `edges_hash` was checked in this process (C-10.4 step 3).
    pub edges_checked: RefCell<std::collections::HashSet<(SpaceId, fsync_proto::ids::VersionId)>>,
    /// LRU order of `Cache` blobs (C-10.6).
    pub cache_lru: RefCell<crate::objects::cache::Lru>,
    /// Coalesce concurrent small cache commits without delaying a lone reader.
    pub cache_writes: crate::objects::cache::Writes,
    /// Explicit offline copies, independent of the evictable cache.
    pub pins: crate::pins::Pins,
    /// Pending objects currently being assembled outside an outbox row.
    pub staging: crate::objects::Staging,
    pub transfers: crate::transfer::Transfers,
    /// In-flight durable containers from large local writes.
    pub streaming: crate::objects::streaming::Queue,
    /// Reservations of interrupted uploads, for their retries.
    pub reservations: crate::objects::reservations::Open,
    /// A short-lived, in-memory bandwidth hint for consecutive reads.
    pub recent_read: crate::objects::read::RecentRead,
    /// Short, bounded groups of concurrent whole-container reads.
    pub small_reads: crate::objects::read_batch::Reads,
    /// Current realtime subscriptions and their volatile live data (spec 6.6).
    pub live: crate::live::State,
    /// The share link this client was opened with (C-14.6), if any.
    pub link: RefCell<Option<Rc<crate::membership::LinkIdentity>>>,
    /// When a space's checkpoint condition first held, plus the jitter (C-12.1).
    pub ckpt_due: RefCell<HashMap<SpaceId, u64>>,
    /// Checkpoints whose verification finished in this process (C-12.4).
    pub ckpt_seen: RefCell<std::collections::HashSet<(SpaceId, u32)>>,
    /// Invitations already reported as awaiting confirmation (C-13.4 step 5).
    pub awaiting: RefCell<std::collections::HashSet<(SpaceId, fsync_proto::ids::InviteId)>>,
}

impl Inner {
    pub(crate) fn new(host: Host, config: SyncConfig) -> Rc<Inner> {
        let (wake_tx, wake_rx) = mpsc::unbounded();
        Rc::new_cyclic(|me| {
            let db = Db::new(host.store.clone(), me.clone());
            let api = Api::new(host.clone(), config.origin().to_string(), db.clone());
            Inner {
                me: me.clone(),
                host,
                db,
                config,
                api,
                events: Events::default(),
                identity: RefCell::new(None),
                identity_rec: RefCell::new(None),
                enrollment: RefCell::new(None),
                master_pending: RefCell::new(None),
                ceremony_groups: core::cell::Cell::new(None),
                account_lock: Mutex::new(()),
                reset_revision: Cell::default(),
                account_hint: Cell::new(None),
                create_lock: Mutex::new(()),
                lookup_lock: Mutex::new(()),
                list_lock: Mutex::new(()),
                install_lock: Mutex::new(()),
                intent_lock: Mutex::new(()),
                outbox_counts_stale: Cell::new(false),
                chain_lock: Mutex::new(()),
                reference_lock: Mutex::new(Default::default()),
                chains: RefCell::new(HashMap::new()),
                spaces: RefCell::new(BTreeMap::new()),
                sek_cache: RefCell::new(HashMap::new()),
                status: RefCell::new(Status::default()),
                shutdown: Cell::new(false),
                file_groups: Cell::default(),
                queued_file: Cell::default(),
                wake_tx,
                wake_rx: RefCell::new(Some(wake_rx)),
                seen_skips: Cell::new(0),
                edges_checked: RefCell::new(Default::default()),
                cache_lru: RefCell::new(Default::default()),
                cache_writes: Default::default(),
                pins: crate::pins::Pins::default(),
                staging: Default::default(),
                transfers: Default::default(),
                streaming: crate::objects::streaming::Queue::default(),
                reservations: Default::default(),
                recent_read: Default::default(),
                small_reads: Default::default(),
                live: crate::live::State::default(),
                link: RefCell::new(None),
                ckpt_due: RefCell::new(HashMap::new()),
                ckpt_seen: RefCell::new(Default::default()),
                awaiting: RefCell::new(Default::default()),
            }
        })
    }

    pub(crate) fn now_ms(&self) -> u64 {
        self.host.now_ms()
    }

    pub(crate) fn identity(&self) -> Result<Rc<Identity>, Error> {
        self.identity.borrow().clone().ok_or(Error::NoAccount)
    }

    /// The identity, refusing space operations while the master key is unconfirmed
    /// (C-6.8).
    pub(crate) fn ready_identity(&self) -> Result<Rc<Identity>, Error> {
        let id = self.identity()?;
        match self.identity_rec.borrow().as_ref().map(|r| r.state) {
            Some(crate::store::IdentityState::Ready | crate::store::IdentityState::Plaintext) => {
                Ok(id)
            }
            Some(crate::store::IdentityState::Unconfirmed) => Err(Error::MasterKeyNotConfirmed),
            _ => Err(Error::NoAccount),
        }
    }

    pub(crate) fn plaintext_only(&self) -> bool {
        self.identity_rec
            .borrow()
            .as_ref()
            .is_some_and(|rec| rec.state == crate::store::IdentityState::Plaintext)
    }

    /// A pairing approval can appear in the chain before local enrollment
    /// finishes. The browser that created a server-readable account already
    /// has its grant and a pending recovery ceremony.
    pub(crate) fn needs_primary_pairing(&self) -> bool {
        self.plaintext_only() && self.master_pending.borrow().is_none()
    }

    pub(crate) fn wake(&self, w: Wake) {
        if matches!(w, Wake::Outbox(_)) {
            self.pins.wake();
        }
        let _ = self.wake_tx.unbounded_send(w);
    }

    pub(crate) fn space_cell(&self, id: &SpaceId) -> Option<Rc<SpaceCell>> {
        self.spaces.borrow().get(id).cloned()
    }

    pub(crate) fn chain(&self, a: &AccountId) -> Option<Arc<AccountState>> {
        self.chains.borrow().get(a).cloned()
    }

    pub(crate) fn emit(&self, e: Event) {
        self.transfers.observe(&e);
        if matches!(
            e,
            Event::SpaceUpdated { .. } | Event::WriteCommitted { .. } | Event::DeviceRemoved
        ) {
            self.pins.wake();
        }
        if matches!(e, Event::DeviceRemoved | Event::DeviceVerificationRequired) {
            self.live.disconnect(self);
        }
        self.events.emit(e);
    }

    /// Updates the status and emits `StatusChanged` when it changed.
    pub(crate) fn update_status(&self, f: impl FnOnce(&mut Status)) {
        let changed = {
            let mut s = self.status.borrow_mut();
            let before = s.clone();
            f(&mut s);
            *s != before
        };
        if changed {
            let s = self.status.borrow().clone();
            self.emit(Event::StatusChanged(s));
        }
    }

    pub(crate) fn set_online(&self, online: bool) {
        if !online {
            self.recent_read.reset();
        } else if !self.status.borrow().online {
            self.pins.reconnected();
        }
        self.update_status(|s| s.online = online);
    }

    pub(crate) fn set_storage_full(&self, full: bool) {
        if self.status.borrow().storage_full != full {
            self.update_status(|s| s.storage_full = full);
        }
    }

    pub(crate) fn document_wait(&self, cell: &SpaceCell, cause: Option<&Error>) {
        cell.replay_stop.set(DocumentStop::from_error(cause));
        self.refresh_document_status(cell);
    }

    /// `None` once the retained log was replayed. Other failures say nothing
    /// about an earlier stop.
    pub(crate) fn checkpoint_wait(&self, cell: &SpaceCell, cause: Option<&Error>) {
        let stop = DocumentStop::from_error(cause);
        if cause.is_some() && stop.is_none() {
            return;
        }
        cell.checkpoint_stop
            .set(stop.map(|stop| (stop, Some(self.now_ms()))));
        self.refresh_document_status(cell);
    }

    pub(crate) fn signing_wait(&self, cell: &SpaceCell, id: u64, cause: Option<&Error>) {
        if let Some(stop) = DocumentStop::from_error(cause) {
            cell.signing_stop.set(Some((id, stop)));
        } else if cause.is_none()
            && cell
                .signing_stop
                .get()
                .is_some_and(|(pending, _)| pending == id)
        {
            cell.signing_stop.set(None);
        } else {
            return;
        }
        self.refresh_document_status(cell);
    }

    /// Only the current intent can own a signing stop. Snapshot its ID
    /// before a scan so a newer edit cannot lose its warning on return.
    pub(crate) fn signing_stops(&self) -> BTreeMap<SpaceId, u64> {
        let status = self.status.borrow();
        status
            .waiting_for_memory
            .union(&status.document_errors)
            .filter_map(|id| {
                let (intent, _) = self.space_cell(id)?.signing_stop.get()?;
                Some((*id, intent))
            })
            .collect()
    }

    pub(crate) fn reconcile_signing_stop(&self, cell: &SpaceCell, active: &[crate::store::Intent]) {
        if let Some((id, _)) = cell.signing_stop.get()
            && !active
                .iter()
                .any(|i| i.id == id && i.state != crate::store::IntentState::Blocked)
        {
            self.signing_wait(cell, id, None);
        }
    }

    fn refresh_document_status(&self, cell: &SpaceCell) {
        if !cell.rec.borrow().followed || cell.is_faulted() {
            cell.replay_stop.set(None);
            cell.checkpoint_stop.set(None);
            cell.signing_stop.set(None);
            cell.rebuild_failed.set(None);
        }
        let stop = cell
            .replay_stop
            .get()
            .or_else(|| cell.checkpoint_stop.get().map(|(cause, _)| cause))
            .or_else(|| cell.signing_stop.get().map(|(_, cause)| cause));
        let memory = stop == Some(DocumentStop::Memory);
        let engine = stop == Some(DocumentStop::Engine);
        let incomplete = cell.rebuild_failed.get().is_some();
        {
            let status = self.status.borrow();
            if status.waiting_for_memory.contains(&cell.id) == memory
                && status.document_errors.contains(&cell.id) == engine
                && status.history_incomplete.contains(&cell.id) == incomplete
            {
                return;
            }
        }
        self.update_status(|s| {
            s.waiting_for_memory.remove(&cell.id);
            s.document_errors.remove(&cell.id);
            s.history_incomplete.remove(&cell.id);
            if incomplete {
                s.history_incomplete.insert(cell.id);
            }
            if memory {
                s.waiting_for_memory.insert(cell.id);
            } else if engine {
                s.document_errors.insert(cell.id);
            }
        });
    }

    pub(crate) fn refresh_engine_status(&self, cell: &SpaceCell) {
        if !cell.rec.borrow().followed {
            self.document_wait(cell, None);
        }
        let required = cell.needs_update();
        if self.status.borrow().update_required.contains(&cell.id) != required {
            self.update_status(|s| {
                if required {
                    s.update_required.insert(cell.id);
                } else {
                    s.update_required.remove(&cell.id);
                }
            });
        }
    }
}
