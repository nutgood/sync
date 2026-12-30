//! Portable Sync client. See `docs/impl/decisions/client.md`, sections C-2 through C-17.
//!
//! [`Host`] supplies HTTP and realtime transports, local storage, a clock and ID tokens.
//! The single-threaded core returns futures and spawns no tasks. Drive [`Sync::run`]
//! on your executor to receive updates and retry queued changes.
//!
//! Write a file with [`Space::put`] or commit a selection atomically with
//! [`Space::put_many`]. Both return after the local commit. Await [`Space::flush`]
//! to confirm publication. Stream verified bytes into a [`ByteSink`] with
//! [`Node::read_to`]. For progress and cancellation, create a handle with
//! [`Sync::transfer`] and wrap the operation in [`Transfer::run`].
#![forbid(unsafe_code)]
#![allow(async_fn_in_trait)]
#![warn(missing_docs)]

mod account;
pub mod api;
pub mod blobs;
mod checkpoint;
#[cfg(test)]
mod checkpoint_tests;
mod config;
mod copy;
mod directory;
pub mod document;
mod error;
mod events;
pub mod filesystem;
mod home;
mod host;
mod inner;
mod invites;
mod keyring;
pub mod live;
mod log;
pub mod machine;
mod native;
pub use fsync_proto::native::{
    ImportPlan, ImportReview, Layout, Publication, ReviewCommand, ReviewState, ServerAccess,
    ServerSharing, SkippedItems, StorageIssue, StorageStatus,
};
mod membership;
mod meta;
pub mod metadata;
mod objects;
mod outbox;
mod pins;
pub mod references;
mod retry;
mod session;
pub mod store;
pub mod streams;
mod sync_loop;
mod transfer;
mod trash;
mod tree;
mod versions;
pub mod views;

#[cfg(test)]
mod testing;
#[cfg(test)]
mod vectors;
#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests;

use std::rc::Rc;

pub use fsync_proto::api::{HomeRoot, HomeSettings, SignInOptions, SpacePolicy};
pub use fsync_proto::api::{
    InvitePublic, Me, MyInvite, NamespaceInfo, ResetInfo, SpaceUsage, Usage,
};
pub use fsync_proto::ids::{
    AccountId, ChunkId, DeviceId, InviteId, KeyId, ManifestId, MemberId, NodeId, SpaceId, VersionId,
};
pub use fsync_proto::keyring::{Confidentiality, MemberKind, Role};
pub use fsync_proto::{ErrorCode as ProtoErrorCode, Problem};
use futures::future::LocalBoxFuture;

pub use account::{
    AccountStatus, DeviceInfo, EnrollmentOutcome, EnrollmentRequest, KeyChoice, MasterKeyCeremony,
    PendingEnrollment, Recovery, RevokeOutcome, SignUpOutcome, pairing_fingerprint, safety_number,
};
pub use config::{AutoComplete, Follow, SyncConfig, SyncPolicy};
pub use directory::{Directory, NodeInfo};
pub use error::{Error, TamperCheck, TamperReport};
pub use events::{Event, EventStream, NewAccountWarning, Status};
pub use host::{
    BlobKind, BlobWrite, ByteSink, ByteSource, Clock, Host, HostError, HttpRequest, HttpResponse,
    IdTokenSource, LocalStore, Method, RealtimeConnection, StoreError, TableId, Transport,
    TransportError, UploadPolicy, WriteBatch, WriteOp,
};
pub use inner::SpaceStatus;
pub use live::{LiveOp, LiveOps, LiveUpdate, Presence};
pub use meta::MetaValue;
pub use outbox::{FileWriteGroup, PendingItems, PendingWrite};
pub use pins::{PinInfo, PinState, PinStatus, StreamPin};
pub use store::memory::MemoryStore;
pub use transfer::{Transfer, TransferPhase, TransferProgress};
pub use trash::TrashPlan;

use crate::inner::{Inner, SpaceCell};
use crate::store::{put_rec, space_name_key, table};

/// Shorthand for the futures the API returns.
pub type LocalFuture<'a, T> = LocalBoxFuture<'a, T>;

/// The client (C-3.1). Cheap to clone; `!Send`.
#[derive(Clone)]
pub struct Sync {
    inner: Rc<Inner>,
}

impl core::fmt::Debug for Sync {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Sync")
            .field("instance", &self.inner.config.instance)
            .finish_non_exhaustive()
    }
}

/// Space metadata (C-3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceInfo {
    /// Fixed by the signed genesis. Unknown until the keyring has been verified.
    pub confidentiality: Option<Confidentiality>,
    /// Space.
    pub space_id: SpaceId,
    /// Namespace.
    pub namespace: String,
    /// Name (root `fsync.space.name`), when known.
    pub name: Option<String>,
    /// Owner.
    pub owner: AccountId,
    /// Parent space.
    pub parent: Option<SpaceId>,
    /// This account's role.
    pub role: Role,
    /// The verified local membership uses the grant to everyone on this server.
    pub via_server: bool,
    /// Checkpoint role.
    pub checkpointer: bool,
    /// Verified seq.
    pub seq: u64,
    /// Verified keyring index.
    pub keyring_n: u32,
    /// Fault, if any.
    pub fault: Option<TamperReport>,
}

/// A member of a space (C-3.5 `Space::members`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    /// Member ID (account or link).
    pub member: MemberId,
    /// Kind.
    pub kind: MemberKind,
    /// Role.
    pub role: Role,
    /// Inherited from the parent space.
    pub inherited: bool,
    /// Checkpoint role.
    pub checkpointer: bool,
    /// Safety number with this account (persons and machines, C-6.6).
    pub safety_number: Option<String>,
}

/// A checkpoint as listed by the server (C-3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointInfo {
    /// Keyring index of the checkpoint entry.
    pub keyring_n: u32,
    /// Seq.
    pub seq: u64,
    /// Signed at (ms).
    pub signed_at_ms: u64,
    /// Number of objections.
    pub objections: usize,
}

/// Admin view of an invitation (C-3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteAdminView {
    /// Invitation.
    pub invite_id: InviteId,
    /// Invited address.
    pub email: String,
    /// Role.
    pub role: Role,
    /// Share earlier versions available to the person granting access.
    pub with_history: bool,
    /// Whether the link carries a secret and only its creator can deliver it. Otherwise the
    /// server sends it, again with [`Space::resend_invite`].
    pub self_delivered: bool,
    /// Status (`pending`, `accepted`, ...).
    pub status: String,
    /// Whether this device holds a wrap of the MAC key (C-23.7).
    pub completable_here: bool,
}

/// Kind of a tree node (C-3.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// Folder.
    Folder,
    /// File.
    File,
    /// Document.
    Document,
    /// Mount of a child space.
    Mount,
    /// A kind this client does not know.
    Other(u64),
}

/// A directory entry (C-3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Node.
    pub node_id: NodeId,
    /// Name.
    pub name: String,
    /// Kind.
    pub kind: NodeKind,
    /// Deleted.
    pub deleted: bool,
}

/// Optional trusted local adapter for [`fsync_chunk::open_data_chunk`].
/// Receives a single chunk key and its ciphertext. Only the authenticated
/// plaintext from that function may be returned. None requests synchronous
/// verification, including on worker startup or processing errors.
pub trait ChunkVerifier {
    /// Authenticate a complete data chunk, or request the in-process fallback.
    fn verify<'a>(
        &'a self,
        reference: &'a fsync_chunk::ChunkRef,
        sealed: &'a [u8],
    ) -> LocalFuture<'a, Option<Vec<u8>>>;
}

/// Optional CPU workers installed by a trusted platform adapter. The
/// portable client still controls ordering, durability, keys and fallback.
/// Ordinary application sources must never receive scanning or sealing keys.
pub trait TransferWorkers {
    /// Wrap large inputs in a bounded [`ScannedSource`] when appropriate.
    /// Keep already accelerated sources and small inputs unchanged.
    fn prepare(&self, source: PutSource) -> PutSource {
        source
    }

    /// Supply a trusted verifier for whole chunks of a read of this size.
    /// Partial chunks always use the portable authenticated range reader.
    fn verifier(&self, _bytes: u64) -> Option<Rc<dyn ChunkVerifier>> {
        None
    }
}

/// A block and optional candidate boundaries from trusted local workers.
pub struct ScannedBlock {
    /// At most one scan block of file data, empty at end of file.
    pub bytes: Vec<u8>,
    /// Positions returned by the scanner, or None to use serial chunking.
    pub candidates: Option<Vec<u32>>,
}

/// Trusted local adapter. Ordinary byte sources never receive any keys.
pub trait ScannedSource {
    /// Expected remaining bytes if the host knows the length.
    fn size_hint(&self) -> Option<u64> {
        None
    }

    /// Use a trusted local worker to seal complete chunks on capable devices.
    fn sealer(&self) -> Option<fsync_chunk::StartSeal> {
        None
    }

    /// The first call provides the derived scanning material for this file.
    fn next_block<'a>(
        &'a mut self,
        material: Option<&'a [u8; 176]>,
    ) -> LocalFuture<'a, Result<ScannedBlock, HostError>>;
}

/// Data for `put`/`write` (C-3.5).
pub enum PutSource {
    /// In memory.
    Bytes(Vec<u8>),
    /// Streamed.
    Reader(Box<dyn ByteSource>),
    /// Platform-owned parallel scanner. Only use with a trusted local host.
    Scanned(Box<dyn ScannedSource>),
}

impl PutSource {
    /// Use a byte stream without buffering it in memory.
    pub fn reader(reader: impl ByteSource + 'static) -> Self {
        Self::Reader(Box::new(reader))
    }

    /// Expected remaining bytes, if known. Reading never stops at this hint.
    pub fn size_hint(&self) -> Option<u64> {
        match self {
            Self::Bytes(data) => Some(data.len() as u64),
            Self::Reader(reader) => reader.size_hint(),
            Self::Scanned(reader) => reader.size_hint(),
        }
    }
}

impl From<Vec<u8>> for PutSource {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(bytes)
    }
}

impl core::fmt::Debug for PutSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PutSource::Bytes(b) => write!(f, "PutSource::Bytes({} bytes)", b.len()),
            PutSource::Reader(_) => write!(f, "PutSource::Reader"),
            PutSource::Scanned(_) => write!(f, "PutSource::Scanned"),
        }
    }
}

/// Options of `put`/`write` (C-3.5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PutOptions {
    /// Metadata fields set in the same batch.
    pub meta: Vec<(String, MetaValue)>,
    /// Media type (default `application/octet-stream`).
    pub media_type: Option<String>,
    /// Modification time (default: now).
    pub mtime_ms: Option<u64>,
}

/// A version (C-3.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionInfo {
    /// Version.
    pub id: VersionId,
    /// Parents.
    pub parents: Vec<VersionId>,
    /// Seq; `None` while local.
    pub seq: Option<u64>,
    /// Author account.
    pub author: AccountId,
    /// Author device.
    pub device: DeviceId,
    /// Kind.
    pub kind: VersionKind,
    /// Whether it is a current head.
    pub is_head: bool,
}

/// Kind of a version (C-3.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionKind {
    /// Content.
    Content {
        /// Size.
        size: u64,
        /// Media type.
        media_type: String,
        /// Name.
        name: String,
        /// Modification time.
        mtime_ms: u64,
    },
    /// Tombstone.
    Tombstone,
    /// Moved to another space.
    Moved {
        /// Destination.
        to: SpaceId,
    },
}

/// Invitation delivery (C-3.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The instance sends the email.
    Instance,
    /// The host delivers the link with its secret.
    SelfDelivered,
}

/// Sharing options (C-3.8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareOptions {
    /// Invitee's email (spec 7.4: never an account ID).
    pub to_email: String,
    /// Role.
    pub role: Role,
    /// Share earlier versions available to the person granting access.
    pub with_history: bool,
    /// Delivery.
    pub delivery: Delivery,
    /// Expiry (default 7 days).
    pub expires_in_ms: Option<u64>,
}

/// A created invitation (C-3.8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invitation {
    /// Invitation.
    pub invite_id: InviteId,
    /// Space.
    pub space_id: SpaceId,
    /// Link (with the secret fragment when self-delivered).
    pub link: String,
}

/// Share-link rights (C-3.8; read-only in M1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkRights {
    /// Read.
    Read,
}

/// A share link (C-3.8).
#[derive(Clone, PartialEq, Eq)]
pub struct ShareLink {
    /// URL.
    pub url: String,
    /// Space it opens.
    pub space_id: SpaceId,
    /// The member to pass to `Space::remove_link` in this space.
    pub member: MemberId,
}

impl core::fmt::Debug for ShareLink {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ShareLink")
            .field("space_id", &self.space_id)
            .field("member", &self.member)
            .finish_non_exhaustive()
    }
}

/// A space opened through a share link without an account (C-14.6): read-only.
#[derive(Clone, Debug)]
pub struct LinkSpace {
    space: Space,
}

/// Test-only view of a space's verified state (C-2.12).
#[cfg(feature = "test-hooks")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugSpaceState {
    /// Verified seq.
    pub seq: u64,
    /// Verified head.
    pub head: fsync_proto::ids::Head,
    /// Verified keyring index.
    pub keyring_n: i64,
    /// Hash of that entry.
    pub keyring_hash: fsync_proto::ids::EntryHash,
    /// Base seq.
    pub base_seq: u64,
    /// Last signed device_seq.
    pub device_seq: u64,
    /// Outbox length.
    pub outbox: usize,
    /// C-9.2 step 6 skips (`seen_seq < base_seq`).
    pub seen_skips: u64,
}

impl Sync {
    /// Opens the local replica, loads (or fetches) discovery and restores the identity
    /// (C-3.1). Never requires network if identity and a fresh discovery are stored.
    pub async fn open(config: SyncConfig, host: Host) -> Result<Sync, Error> {
        config.validate()?;
        let inner = Inner::new(host, config);
        inner.db.check_schema().await?;
        account::onboard::ensure_discovery(&inner).await?;
        account::load_identity(&inner).await?;
        sync_loop::load_spaces(&inner).await?;
        sync_loop::collect_blobs(&inner).await?;
        pins::load(&inner).await?;
        objects::cache::load(&inner).await?;
        outbox::prune_recovery(&inner).await?;
        outbox::refresh_counts(&inner).await?;
        // C-5.3 item 5: pending history-break duties resume at open (the local rewrap
        // stage; the checkpoint stage runs with the sync loop).
        let duty_spaces: std::collections::BTreeSet<SpaceId> = inner
            .db
            .scan(store::table::BREAK_DUTY, &[], None, usize::MAX)
            .await?
            .iter()
            .filter_map(|(k, _)| k.get(..16).and_then(SpaceId::from_bytes))
            .collect();
        for s in duty_spaces {
            if let Some(c) = inner.space_cell(&s) {
                let mut st = c.state.lock().await;
                if let Err(Error::Store(e)) = membership::run_duties_for(&inner, &c, &mut st).await
                {
                    return Err(Error::Store(e));
                }
            }
        }
        Ok(Sync { inner })
    }

    /// The background loop (C-15). Returns on [`Sync::shutdown`] or a fatal store error.
    pub fn run(&self) -> LocalBoxFuture<'static, Result<(), Error>> {
        let inner = self.inner.clone();
        Box::pin(sync_loop::run(inner))
    }

    /// Stops [`Sync::run`].
    pub fn shutdown(&self) {
        self.inner.shutdown.set(true);
        self.inner.wake(inner::Wake::Shutdown);
    }

    /// Drives catch-up and the outbox for followed spaces (C-3.1).
    /// Check [`Sync::status`] for blocked writes, faults and spaces that
    /// require an update. Other spaces can progress while these are paused.
    pub async fn flush(&self) -> Result<(), Error> {
        sync_loop::flush(&self.inner).await
    }

    /// The account status (C-3.1). A pending reset takes precedence over
    /// enrollment here. For sign-in decisions, see [`Sync::device_status`].
    pub fn account_status(&self) -> AccountStatus {
        if let Some(effective_at_ms) = self.inner.status.borrow().reset_at_ms {
            AccountStatus::Reset { effective_at_ms }
        } else {
            self.device_status()
        }
    }

    /// This device's enrollment state, including during a pending reset.
    /// Show [`Status::reset_at_ms`] separately so an enrolled user can act
    /// on the notice. A confirmed removal still yields [`AccountStatus::NoAccount`].
    pub fn device_status(&self) -> AccountStatus {
        account::device_status(&self.inner)
    }

    // ---------------------------------------------------------------- onboarding (C-3.2)

    /// First sign-in (C-18.1).
    pub async fn sign_up(&self) -> Result<SignUpOutcome, Error> {
        account::onboard::sign_up(&self.inner).await
    }

    /// The pending master key ceremony, if any (C-6.8).
    pub fn master_key_ceremony(&self) -> Option<MasterKeyCeremony> {
        account::onboard::master_key_ceremony(&self.inner)
    }

    /// Checks re-entered groups `(1-based index, text)`; success wipes the local copy of
    /// the master key (C-6.8).
    pub async fn confirm_master_key(&self, answers: &[(u8, String)]) -> Result<(), Error> {
        account::onboard::confirm_master_key(&self.inner, answers).await
    }

    /// Asks an existing device to enroll this one (C-18.2). Returns the open request for
    /// the same key if there is one, so two tabs show the same code. For an upgrade
    /// from server-readable access use [`Self::request_primary_access`] instead.
    pub async fn request_enrollment(&self, want: KeyChoice) -> Result<PendingEnrollment, Error> {
        account::onboard::request_enrollment(&self.inner, want).await
    }

    /// Ask for primary access or complete an upgrade that was already approved.
    /// Call this on an explicit request to pair or unlock encrypted spaces.
    /// If another device approved a withdrawn request, this verifies the grant,
    /// finishes pairing in place and returns [`None`]. Otherwise show the returned
    /// code and fingerprint and call [`Self::await_enrollment`].
    pub async fn request_primary_access(&self) -> Result<Option<PendingEnrollment>, Error> {
        if let Some(request) = self.pending_upgrade() {
            return Ok(Some(request));
        }
        account::onboard::request_primary_access(&self.inner).await
    }

    /// Resume an existing device's request to unlock encrypted spaces.
    /// A readable home stays usable while approval is pending.
    pub fn pending_upgrade(&self) -> Option<PendingEnrollment> {
        if !self.plaintext_only() {
            return None;
        }
        let en = self.inner.enrollment.borrow();
        let en = en.as_ref().filter(|e| e.expires_ms > self.inner.now_ms())?;
        let id = self.inner.identity().ok()?;
        let fingerprint = account::pairing_fingerprint(
            &id.device_id(),
            id.creds.keys.kem.public_key().as_bytes(),
            id.creds.keys.sig.public_key().as_bytes(),
        )
        .1;
        Some(PendingEnrollment {
            enrollment_id: en.enrollment_id.clone(),
            code: en.code.clone(),
            fingerprint,
            expires_at_ms: en.expires_ms,
        })
    }

    /// Polls until the enrollment is approved, declined or expired (C-18.2). A short loss
    /// of connection or a failing server does not end the wait. After an error or a
    /// restart, call it again: an approval is found even when the request has expired
    /// since. Several callers may wait for one request. All of them get its outcome.
    pub async fn await_enrollment(&self) -> Result<EnrollmentOutcome, Error> {
        account::onboard::await_enrollment(&self.inner).await
    }

    /// Abandon this device's pending enrollment to use account recovery. Its
    /// remote request remains visible until declined or expired. Also abandons a
    /// self-enrollment or recovery that was interrupted. Refused once this device has an
    /// account, so a late call never removes a working device.
    pub async fn cancel_enrollment(&self) -> Result<(), Error> {
        account::onboard::cancel_enrollment(&self.inner).await
    }

    /// Forget this device's pending request without the network and return
    /// its ID, or `None` if nothing is pending. The remote request remains
    /// until declined or expired. A device that already signed in can pass
    /// the ID to [`Devices::decline`] later.
    pub async fn withdraw_enrollment(&self) -> Result<Option<String>, Error> {
        account::onboard::withdraw_enrollment(&self.inner).await
    }

    /// Enrolls with a key of its own and no approval (C-18.3). After an error or a
    /// restart, call it again to continue with the same device.
    pub async fn self_enroll(&self, account_id: AccountId) -> Result<(), Error> {
        account::onboard::self_enroll(&self.inner, account_id, store::IdentityState::Ready).await
    }

    /// Explicitly opt this device into the instance's server-readable spaces.
    /// A fresh device uses only the host identity provider. It receives no
    /// credentials for encrypted vaults. The first device may later enable
    /// encrypted spaces by completing its pending master-key ceremony.
    pub async fn sign_in_plaintext(&self) -> Result<AccountId, Error> {
        if !self.space_policy()?.plaintext_login {
            return Err(Error::InvalidArgument(
                "Plaintext sign-in is disabled on this server.".into(),
            ));
        }
        account::onboard::sign_in_plaintext(&self.inner).await
    }

    /// Whether this enrolled device holds the account's current primary key.
    /// Reads only local, verified state. An approval is saved here before the
    /// last requests of an enrollment, so this also answers after one fails.
    pub async fn holds_primary_key(&self) -> Result<bool, Error> {
        account::onboard::holds_primary(&self.inner).await
    }

    /// Whether this device signed in without enrolling for encrypted spaces.
    pub fn plaintext_only(&self) -> bool {
        self.inner.plaintext_only()
    }

    /// Grant an already enrolled device access to this account's server-readable
    /// space key. Does not change any encrypted membership.
    pub async fn request_plaintext_access(&self) -> Result<fsync_proto::ids::KeyId, Error> {
        if !self.space_policy()?.plaintext_login {
            return Err(Error::InvalidArgument(
                "Plaintext sign-in is disabled on this server.".into(),
            ));
        }
        self.inner.ready_identity()?;
        account::onboard::request_plaintext_access(&self.inner).await
    }

    /// Recovery with the master key text (C-18.4). Replaces a pending enrollment once the
    /// key is verified. Refused if this device already has an account.
    pub async fn recover(&self, master_key: &str) -> Result<Recovery, Error> {
        account::onboard::recover(&self.inner, master_key).await
    }

    /// Device management (C-3.3).
    pub fn devices(&self) -> Devices {
        Devices {
            inner: self.inner.clone(),
        }
    }

    /// Recovery, master key and reset (C-3.4).
    pub fn recovery(&self) -> RecoveryApi {
        RecoveryApi {
            inner: self.inner.clone(),
        }
    }

    // ---------------------------------------------------------------- spaces (C-3.5)

    /// Operator policy for creating a new root. This is advisory for the UI.
    /// Existing roots always use their original verified genesis.
    pub fn space_policy(&self) -> Result<SpacePolicy, Error> {
        let policy = self.inner.api.instance()?.spaces.unwrap_or_default();
        if !policy.valid() {
            return Err(Error::Protocol("inconsistent space policy".into()));
        }
        Ok(policy)
    }

    /// This account's root space named `name` in the configured namespace, created if
    /// none exists (C-11.4). Requires the profile selected in [`SyncPolicy`]
    /// (E2EE by default).
    pub async fn space(&self, name: &str) -> Result<Space, Error> {
        self.space_with_confidentiality(name, self.inner.config.policy.default_confidentiality)
            .await
    }

    /// Look up a named space or create it in the requested mode. An existing
    /// space with a different profile is never silently converted or replaced.
    pub async fn space_with_confidentiality(
        &self,
        name: &str,
        expected: Confidentiality,
    ) -> Result<Space, Error> {
        let inner = &self.inner;
        let _lookup = inner.lookup_lock.lock().await;
        if let Some(s) = self.find_named_space(name, Some(expected)).await? {
            return Ok(s);
        }
        self.create_space_with_confidentiality(name, expected).await
    }

    // The caller holds lookup_lock. A missing name is distinct from a root
    // whose identity or name could not yet be verified.
    async fn find_named_space(
        &self,
        name: &str,
        expected: Option<Confidentiality>,
    ) -> Result<Option<Space>, Error> {
        let inner = &self.inner;
        let id = inner.ready_identity()?;
        let ns = inner.config.namespace.clone();
        resume_creates(inner, Some(name)).await?;
        if let Some(v) = inner
            .db
            .get(table::SPACE_NAME, &space_name_key(&ns, name))
            .await?
            && let Some(s) = SpaceId::from_bytes(&v)
            && inner.space_cell(&s).is_some()
        {
            let space = self.handle(s);
            return Ok(Some(if let Some(mode) = expected {
                space.require_confidentiality(mode)?
            } else {
                space
            }));
        }
        let listed = sync_loop::list_and_follow(inner).await?;
        let mut matches = Vec::new();
        let mut unresolved = None;
        for sum in listed {
            // The listing is unverified: it only narrows the candidates.
            if sum.owner != id.account_id()
                || sum.parent.is_some()
                || sum.namespace != ns
                || sum.role != Role::Owner
            {
                continue;
            }
            let Some(cell) = inner.space_cell(&sum.space_id) else {
                continue;
            };
            if let Err(e) = sync_loop::catch_up(inner, &cell).await {
                unresolved.get_or_insert(e);
                continue;
            }
            // Owner, parent and namespace from the verified genesis (C-18: nothing served
            // is used before it is verified).
            let Some(view) = cell.view() else {
                unresolved.get_or_insert(Error::KeyUnavailable);
                continue;
            };
            let Some(member) = view.local_member(inner, &MemberId::from(id.account_id())) else {
                continue;
            };
            if view.state.owner() != id.account_id()
                || member.role != Role::Owner
                || view.state.parent().is_some()
                || view.state.namespace() != ns
            {
                continue;
            }
            let mut st = cell.state.lock().await;
            if let Err(e) = cell.check_engine() {
                unresolved.get_or_insert(e);
                continue;
            }
            if *cell.status.borrow() == SpaceStatus::KeyUnavailable
                || !log::ensure_tree(inner, &cell, &mut st).await?
            {
                unresolved.get_or_insert(Error::KeyUnavailable);
                continue;
            }
            if let Some(t) = &st.tree
                && tree::root_meta_text(t, SPACE_NAME_FIELD).await?.as_deref() == Some(name)
            {
                // Master recovery can give the same device direct grants
                // to a private app root and a personal root of this name.
                // Preserve the primary's choice across that recovery.
                let personal = inner
                    .chain(&id.account_id())
                    .is_some_and(|chain| chain.primary_key_id() == member.key_id);
                matches.push((!personal, sum.space_id));
            }
        }
        matches.sort_unstable();
        if let Some((_, s)) = matches.first() {
            let space = self.handle(*s);
            let space = if let Some(mode) = expected {
                space.require_confidentiality(mode)?
            } else {
                space
            };
            let mut b = WriteBatch::default();
            b.put(table::SPACE_NAME, space_name_key(&ns, name), s.0.to_vec());
            inner.db.commit(b).await?;
            return Ok(Some(space));
        }
        // A root we could not check may be the requested drive. Creating a
        // second empty one here would hide the real drive behind SPACE_NAME.
        if let Some(e) = unresolved {
            return Err(e);
        }
        Ok(None)
    }

    /// Creates a new root space (C-18.5).
    pub async fn create_space(&self, name: &str) -> Result<Space, Error> {
        self.create_space_with_confidentiality(
            name,
            self.inner.config.policy.default_confidentiality,
        )
        .await
    }

    /// Create a distinct space. The user must consent to storing readable
    /// content before an application requests `Confidentiality::Plaintext`.
    pub async fn create_space_with_confidentiality(
        &self,
        name: &str,
        confidentiality: Confidentiality,
    ) -> Result<Space, Error> {
        self.create_root(name, confidentiality, false).await
    }

    async fn create_root(
        &self,
        name: &str,
        confidentiality: Confidentiality,
        home: bool,
    ) -> Result<Space, Error> {
        let inner = &self.inner;
        let id = inner.ready_identity()?;
        if confidentiality == Confidentiality::E2ee && inner.plaintext_only() {
            return Err(Error::KeyUnavailable);
        }
        let policy = self.space_policy()?;
        if !policy.allows(confidentiality) {
            return Err(Error::InvalidArgument(format!(
                "This server does not allow new {} spaces.",
                confidentiality.as_str()
            )));
        }
        let plaintext_key =
            if confidentiality == Confidentiality::Plaintext && policy.plaintext_login {
                Some(self.request_plaintext_access().await?)
            } else {
                None
            };
        let chain = account::onboard::own_chain(inner).await?;
        if chain.machine_owner().is_some() {
            return Err(Error::InvalidArgument(
                "machine accounts can only open delegated spaces".into(),
            ));
        }
        // Use the dedicated key for a server-readable home. It must never be
        // a fallback for the primary or this device's own key (C-18.5 step 2).
        let pk = chain.primary_key_id();
        let pgen = chain
            .current_generation(&pk)
            .ok_or_else(|| Error::Protocol("no primary key".into()))?;
        let (key_id, key_gen, public) = if let Some(k) = plaintext_key {
            let key = chain
                .key(&k)
                .filter(|key| key.plaintext_only())
                .ok_or(Error::KeyUnavailable)?;
            (k, key.current().generation, key.current().public.clone())
        } else if id.akey(&pk, pgen.generation).is_some() {
            (pk, pgen.generation, pgen.public.clone())
        } else {
            let k = chain
                .keys()
                .find(|k| {
                    !k.primary
                        && !k.plaintext_only()
                        && k.current().holders.contains_key(&id.device_id())
                        && id.akey(&k.key_id, k.current().generation).is_some()
                })
                .ok_or(Error::KeyUnavailable)?;
            (k.key_id, k.current().generation, k.current().public.clone())
        };
        let ns = keyring::build::new_space(
            confidentiality,
            &inner.config.namespace,
            &keyring::build::Signer {
                account_id: id.account_id(),
                device_id: id.device_id(),
                dsig: &id.creds.keys.sig,
            },
            &keyring::build::Recipient {
                member: MemberId::from(id.account_id()),
                key_id,
                key_gen,
                public,
                link: false,
            },
            chain.len(),
        )?;
        let s = ns.space_id;
        // Implementation note client-6: no resumption while this creation is in flight.
        let _creating = inner.create_lock.lock().await;
        let pending = store::PendingCreate {
            body: fsync_proto::codec::Bytes(keyring::build::space_create_body(&ns)),
            idem: retry::idempotency_key()?,
            name: name.to_string(),
        };
        // Step 4, with the request itself so an outcome-unknown create is resumed with the
        // same bytes and idempotency key (C-17.3).
        let rec = store::SpaceRecord::new(inner.config.namespace.clone(), id.account_id(), None);
        let mut b = WriteBatch::default();
        put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
        b.put(
            table::EPOCH_KEY,
            store::epoch_key(&s, 0),
            ns.secrets.sek.expose_secret().to_vec(),
        );
        if home {
            b.put(table::META, store::home_create_key(&s), vec![1]);
        }
        put_rec(&mut b, table::META, store::space_create_key(&s), &pending);
        inner.db.commit(b).await?;
        let cell = SpaceCell::new(s, rec);
        // Only this fresh genesis can be known empty without a pull.
        // A resumed creation may come from a restored copy of the store.
        cell.initial_log_covered.set(true);
        inner.spaces.borrow_mut().insert(s, cell.clone());
        finish_create(inner, &cell, &pending).await?;
        Ok(self.handle(s))
    }

    /// A handle on a known space.
    pub async fn space_by_id(&self, id: SpaceId) -> Result<Space, Error> {
        self.inner.ready_identity()?;
        if self.inner.space_cell(&id).is_none() {
            sync_loop::refresh_spaces(&self.inner).await?;
        }
        let cell = self.inner.space_cell(&id).ok_or(Error::NotFound)?;
        if self.inner.plaintext_only()
            && cell
                .view()
                .is_some_and(|v| v.state.confidentiality() == Confidentiality::E2ee)
        {
            return Err(Error::KeyUnavailable);
        }
        Ok(self.handle(id))
    }

    /// `GET /v1/spaces`, merged with the local state (C-3.5).
    pub async fn spaces(&self) -> Result<Vec<SpaceInfo>, Error> {
        let me = MemberId::from(self.inner.ready_identity()?.account_id());
        let listed = sync_loop::refresh_spaces(&self.inner).await?;
        let mut out = Vec::new();
        for sum in listed {
            if let Some(c) = self.inner.space_cell(&sum.space_id) {
                let via_server = c.view().is_some_and(|v| {
                    v.local_member(&self.inner, &me)
                        .is_some_and(|m| m.kind == MemberKind::Server)
                });
                out.push(space_info(&c, Some(&sum), via_server));
            }
        }
        Ok(out)
    }

    /// Local, verified memberships for navigation, without fetching server summaries.
    /// Only followed spaces whose keyring has already been verified are returned.
    /// For a name, read the root entry of the space's directory.
    pub fn followed_spaces(&self) -> Result<Vec<SpaceInfo>, Error> {
        let me = MemberId::from(self.inner.ready_identity()?.account_id());
        Ok(self
            .inner
            .spaces
            .borrow()
            .values()
            .filter_map(|c| verified_info(&self.inner, c, &me))
            .collect())
    }

    fn handle(&self, id: SpaceId) -> Space {
        Space {
            inner: self.inner.clone(),
            id,
        }
    }

    // ---------------------------------------------------------------- sharing (C-3.8)

    /// `GET /v1/me/invites`.
    pub async fn invitations(&self) -> Result<Vec<MyInvite>, Error> {
        self.inner.ready_identity()?;
        self.inner.api.my_invites().await
    }

    /// `GET /v1/invites/{id}` from a link.
    pub async fn inspect_invite(&self, link: &str) -> Result<InvitePublic, Error> {
        let id = parse_invite_ref(link)?;
        self.inner.api.invite_public(&id).await
    }

    /// Accepts an invitation (C-13.3): `link_or_id` is the link (with the secret fragment
    /// when self-delivered) or the bare hex invite ID; `key` overrides the account key.
    /// If the reply was lost, call it again on the same device with the same arguments.
    pub async fn accept_invite(
        &self,
        link_or_id: &str,
        key: Option<KeyId>,
    ) -> Result<SpaceId, Error> {
        invites::accept(&self.inner, link_or_id, key).await
    }

    /// Opens a share link without an account (C-14.6): read-only.
    pub async fn open_link(config: SyncConfig, host: Host, link: &str) -> Result<LinkSpace, Error> {
        membership::open_link(config, host, link).await
    }

    // ---------------------------------------------------------------- status (C-3.9)

    /// Current status.
    pub fn status(&self) -> Status {
        self.inner.status.borrow().clone()
    }

    /// A new event receiver.
    pub fn events(&self) -> EventStream {
        self.inner.events.subscribe()
    }

    /// `GET /v1/me/usage`.
    pub async fn usage(&self) -> Result<Usage, Error> {
        self.inner.ready_identity()?;
        self.inner.api.usage().await
    }

    /// `GET /v1/namespaces/{ns}`.
    pub async fn namespace_info(&self, ns: &str) -> Result<NamespaceInfo, Error> {
        self.inner.ready_identity()?;
        self.inner.api.namespace(ns).await
    }

    /// `GET /v1/me`.
    pub async fn me(&self) -> Result<Me, Error> {
        self.inner.identity()?;
        account::onboard::me(&self.inner).await
    }

    /// `DELETE /v1/sessions/current`.
    pub async fn sign_out(&self) -> Result<(), Error> {
        self.inner.identity()?;
        self.inner.api.sessions.sign_out(&self.inner.api).await
    }

    /// Clear a fault after manual review and request a fresh sync (C-9.4).
    /// Success means the retry was scheduled. Verification continues from the
    /// last pinned state when connected and can report the same fault again.
    pub async fn clear_fault(&self, space: SpaceId) -> Result<(), Error> {
        let cell = self.inner.space_cell(&space).ok_or(Error::NotFound)?;
        let _g = cell.state.lock().await;
        let mut rec = cell.rec();
        if rec.fault.take().is_none() {
            return Ok(());
        }
        let mut b = WriteBatch::default();
        put_rec(&mut b, table::SPACE, space.0.to_vec(), &rec);
        self.inner.db.commit(b).await?;
        *cell.rec.borrow_mut() = rec;
        *cell.status.borrow_mut() = SpaceStatus::Ok;
        self.inner.update_status(|s| {
            s.faulted.retain(|x| *x != space);
            if cell.needs_update() {
                s.update_required.insert(space);
            }
        });
        self.inner.wake(crate::inner::Wake::Refresh);
        Ok(())
    }

    /// Makes blocked intents ready again (C-16.4).
    pub async fn retry_blocked(&self) -> Result<(), Error> {
        outbox::unblock_all(&self.inner).await
    }

    // ---------------------------------------------------------------- test hooks (C-2.12)

    /// IDs on the first page of an older client's direct-membership list.
    #[cfg(feature = "test-hooks")]
    pub async fn debug_direct_spaces(&self) -> Result<Vec<SpaceId>, Error> {
        let page = self
            .inner
            .api
            .spaces_page(None, None, config::SPACE_PAGE_LIMIT)
            .await?;
        Ok(page.items.into_iter().map(|s| s.space_id).collect())
    }

    /// Verified state of a space, for assertions (C-2.12).
    #[cfg(feature = "test-hooks")]
    pub async fn debug_state(&self, space: SpaceId) -> Result<DebugSpaceState, Error> {
        let cell = self.inner.space_cell(&space).ok_or(Error::NotFound)?;
        let rec = cell.rec();
        let outbox = outbox::intents(&self.inner, &space).await?.len();
        Ok(DebugSpaceState {
            seq: rec.seq,
            head: rec.head,
            keyring_n: rec.keyring_n,
            keyring_hash: rec.keyring_hash,
            base_seq: rec.base_seq,
            device_seq: rec.device_seq,
            outbox,
            seen_skips: self.inner.seen_skips.get(),
        })
    }

    /// A genuinely signed `Acceptance` with the given `mac`, not posted (C-2.12, C-20.3
    /// E-14).
    #[cfg(feature = "test-hooks")]
    pub fn debug_build_acceptance(
        &self,
        invite_id: InviteId,
        space_id: SpaceId,
        mac: Option<[u8; 32]>,
    ) -> Result<Vec<u8>, Error> {
        let id = self.inner.ready_identity()?;
        let key = id
            .akeys
            .borrow()
            .keys()
            .next()
            .map(|(k, _)| *k)
            .ok_or(Error::KeyUnavailable)?;
        let mut acc = invites::build_acceptance(&id, invite_id, space_id, key, None)?;
        acc.mac = mac;
        acc.sign(&id.creds.keys.sig)?;
        Ok(fsync_proto::codec::Encode::to_cbor(&acc))
    }

    /// The device signing key seed, for injecting entries signed by a legitimate device
    /// (C-2.12).
    #[cfg(feature = "test-hooks")]
    pub fn debug_device_secret_keys(&self) -> Option<[u8; 32]> {
        self.inner
            .identity
            .borrow()
            .as_ref()
            .map(|i| *i.creds.keys.sig.seed().expose_secret())
    }
}

/// The root metadata field holding a space's name (C-11.4).
pub(crate) const SPACE_NAME_FIELD: &str = "fsync.space.name";

/// C-18.5 steps 5–7 for a space whose local record and `PendingCreate` row exist: sends
/// `POST /v1/spaces` (same bytes and idempotency key on every attempt, C-17.3), verifies
/// the keyring, enqueues the root name and drops the row. A definitive refusal removes
/// the local space; an unknown outcome keeps it for [`resume_creates`].
pub(crate) async fn finish_create(
    inner: &Inner,
    cell: &SpaceCell,
    pending: &store::PendingCreate,
) -> Result<(), Error> {
    let s = cell.id;
    // Step 5.
    let r = match inner
        .api
        .space_create(
            inner
                .db
                .get(table::META, &store::home_create_key(&s))
                .await?
                .is_some(),
            pending.body.0.clone(),
            pending.idem.clone(),
        )
        .await
    {
        Ok(r) => r,
        Err(e @ Error::Server { .. }) if !e.outcome_unknown() => {
            drop_local_space(inner, &s).await?;
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    if r.space_id != s {
        let rep = TamperReport::space(
            s,
            TamperCheck::ServerResponse,
            "POST /v1/spaces returned another space ID",
        );
        let _state = cell.state.lock().await;
        log::fault_space(inner, cell, rep.clone()).await?;
        return Err(Error::Tamper(rep));
    }
    // Step 6: verify like any other keyring.
    {
        let _g = cell.state.lock().await;
        let r = keyring::fetch_keyring(inner, cell).await;
        log::guard(inner, cell, r).await?;
    }
    // Step 7: name the space with a `meta` op on the root; the pending row goes with it.
    let mut set = std::collections::BTreeMap::new();
    set.insert(
        SPACE_NAME_FIELD.to_string(),
        Some(MetaValue::Text(pending.name.clone()).to_bytes()),
    );
    let op = log::build::plain_meta(&fsync_tree::MetaOp {
        node: fsync_tree::ROOT,
        set,
    });
    let mut extra = WriteBatch::default();
    extra.put(
        table::SPACE_NAME,
        space_name_key(&cell.rec().namespace, &pending.name),
        s.0.to_vec(),
    );
    extra.delete(table::META, store::space_create_key(&s));
    extra.delete(table::META, store::home_create_key(&s));
    {
        let _g = cell.state.lock().await;
        outbox::enqueue(
            inner,
            &s,
            format!("name space {}", pending.name),
            vec![op],
            Vec::new(),
            0,
            |_| extra,
        )
        .await?;
    }
    inner.emit(Event::SpaceAdded { space: s });
    inner.wake(inner::Wake::Followed);
    Ok(())
}

/// Removes a space whose creation the server refused: its record, epoch key and pending
/// row (nothing else exists for it).
async fn drop_local_space(inner: &Inner, s: &SpaceId) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    b.delete(table::SPACE, s.0.to_vec());
    b.delete(table::EPOCH_KEY, store::epoch_key(s, 0));
    b.delete(table::META, store::space_create_key(s));
    b.delete(table::META, store::home_create_key(s));
    inner.db.commit(b).await?;
    inner.spaces.borrow_mut().remove(s);
    inner.sek_cache.borrow_mut().retain(|(x, _), _| x != s);
    Ok(())
}

/// Resumes every space creation whose outcome was unknown (Implementation note client-6).
/// A named lookup must resolve its own pending creation before searching
/// the server. The new root has no name until finish_create succeeds, so
/// overlooking it here could create a second drive. Background refreshes
/// can still proceed past unrelated failures.
pub(crate) async fn resume_creates(inner: &Inner, lookup: Option<&str>) -> Result<(), Error> {
    let _creating = inner.create_lock.lock().await;
    let rows = inner
        .db
        .scan_prefix(table::META, store::SPACE_CREATE_PREFIX)
        .await?;
    for (k, v) in rows {
        let Some(s) = k
            .get(store::SPACE_CREATE_PREFIX.len()..)
            .and_then(SpaceId::from_bytes)
        else {
            continue;
        };
        let pending: store::PendingCreate = fsync_proto::from_slice(&v)
            .map_err(|e| Error::Store(host::StoreError::Corrupt(format!("space create: {e}"))))?;
        let Some(cell) = inner.space_cell(&s) else {
            continue;
        };
        match finish_create(inner, &cell, &pending).await {
            Ok(()) => {}
            Err(e) if lookup == Some(pending.name.as_str()) => return Err(e),
            Err(Error::Store(e)) => return Err(Error::Store(e)),
            Err(_) => {}
        }
    }
    Ok(())
}

fn parse_invite_ref(link: &str) -> Result<InviteId, Error> {
    if let Some(i) = InviteId::from_hex(link.trim()) {
        return Ok(i);
    }
    let path = link.split('#').next().unwrap_or(link);
    let id = path
        .rsplit_once("/invite/")
        .map(|(_, id)| id)
        .ok_or_else(|| Error::InvalidArgument("not an invitation link".into()))?;
    InviteId::from_hex(id).ok_or_else(|| Error::InvalidArgument("bad invitation ID".into()))
}

fn verified_info(inner: &Inner, c: &SpaceCell, me: &MemberId) -> Option<SpaceInfo> {
    let now = inner.now_ms() / 1000;
    if !c.rec.borrow().followed {
        return None;
    }
    let v = c.view()?;
    let member = v.local_member(inner, me)?;
    if member.expires.is_some_and(|t| t <= now) {
        return None;
    }
    let mut info = space_info(c, None, member.kind == MemberKind::Server);
    info.owner = v.state.owner();
    info.parent = v.state.parent();
    info.namespace = v.state.namespace().to_owned();
    info.role = member.role;
    info.checkpointer = member.checkpointer || member.role.is_admin();
    Some(info)
}

fn space_info(
    c: &SpaceCell,
    sum: Option<&fsync_proto::api::SpaceSummary>,
    via_server: bool,
) -> SpaceInfo {
    let rec = c.rec();
    let view = c.view();
    let me_role = sum.map(|s| (s.role, s.checkpointer));
    SpaceInfo {
        confidentiality: view.as_ref().map(|v| v.state.confidentiality()),
        space_id: c.id,
        namespace: rec.namespace.clone(),
        name: None,
        via_server,
        owner: rec.owner,
        parent: rec.parent,
        role: me_role.map(|r| r.0).unwrap_or(Role::Reader),
        checkpointer: me_role.map(|r| r.1).unwrap_or(false),
        seq: rec.seq,
        keyring_n: view.map(|v| v.state.len().saturating_sub(1)).unwrap_or(0),
        fault: rec.fault_report(),
    }
}

/// Devices of the own account (C-3.3).
#[derive(Clone)]
pub struct Devices {
    inner: Rc<Inner>,
}

impl core::fmt::Debug for Devices {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Devices")
    }
}

impl Devices {
    /// A removal or a related key update is still pending on this device.
    pub async fn revocation_pending(&self) -> Result<bool, Error> {
        Ok(self
            .inner
            .db
            .get(table::META, store::meta_key::REVOKE_DUTY)
            .await?
            .is_some())
    }

    /// Check an existing device before unlocking a local replica. A rejected
    /// session alone is insufficient to conclude that the device was removed.
    /// A true result means the host should preserve or discard the old replica
    /// separately and use a fresh store for another enrollment.
    pub async fn removed(&self) -> Result<bool, Error> {
        let inner = &self.inner;
        // A device whose enrollment did not finish was never added, not removed.
        if inner.identity().is_ok() && !account::onboard::unfinished(inner) {
            match account::onboard::me(inner).await {
                Ok(_) => return Ok(false),
                Err(e) if e.code() == Some(&ProtoErrorCode::Unauthorized) => {
                    account::onboard::check_removed(inner).await?;
                    if inner.identity().is_ok() {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(inner
            .db
            .get(table::META, store::meta_key::REMOVED)
            .await?
            .is_some())
    }

    /// A label from this account's locally verified chain, if this device
    /// is known and active. This is a display hint only. No network access.
    pub fn cached_label(&self, device: DeviceId) -> Option<String> {
        let id = self.inner.ready_identity().ok()?;
        let chain = self.inner.chain(&id.account_id())?;
        let entry = chain.device(&device)?;
        entry.removed_n.is_none().then(|| entry.label.clone())
    }

    /// Whether this device may remove other devices. An approved pairing
    /// must finish on this device first. Call [`Self::list`] to refresh this
    /// display hint. Changes check the chain again.
    pub fn can_remove(&self) -> bool {
        self.inner.ready_identity().is_ok_and(|id| {
            self.inner
                .chain(&id.account_id())
                .is_some_and(|chain| membership::can_remove(&self.inner, &chain, &id.device_id()))
        })
    }

    /// Pairing also requires setup of the encrypted account. The browser
    /// that created a server-readable account can remove devices before then.
    pub fn can_approve(&self) -> bool {
        !self.inner.plaintext_only() && self.can_remove()
    }

    /// Connected devices on the verified account chain. This excludes the
    /// server's enrollment service, which cannot open a session.
    pub async fn list(&self) -> Result<Vec<DeviceInfo>, Error> {
        let mut devices = self.list_with_services().await?;
        devices.retain(|d| !d.is_enrollment_service());
        Ok(devices)
    }

    /// Include the enrollment service when inspecting an account. Do not
    /// offer ordinary device removal for it. Revoking its signing identity
    /// permanently stops new server-readable grants for this account.
    pub async fn list_with_services(&self) -> Result<Vec<DeviceInfo>, Error> {
        let id = self.inner.identity()?;
        let chain = account::onboard::own_chain(&self.inner).await?;
        Ok(account::devices_of(&chain, &id))
    }

    /// `GET /v1/enrollments` with locally computed fingerprints.
    pub async fn pending(&self) -> Result<Vec<EnrollmentRequest>, Error> {
        account::onboard::pending_enrollments(&self.inner).await
    }

    /// Approves a request after the person compared code and fingerprint (spec 13.3).
    pub async fn approve(&self, enrollment_id: &str, key: KeyChoice) -> Result<(), Error> {
        account::onboard::approve(&self.inner, enrollment_id, key, None).await
    }

    /// Bind approval to the exact code and locally calculated fingerprint that
    /// the user compared, even if the request changes before it is signed.
    pub async fn approve_checked(
        &self,
        enrollment_id: &str,
        key: KeyChoice,
        code: &str,
        fingerprint: &str,
    ) -> Result<(), Error> {
        let expected = account::onboard::Compared::Values(code, fingerprint);
        account::onboard::approve(&self.inner, enrollment_id, key, Some(expected)).await
    }

    /// Approve exactly the pending request presented to the user. Recheck the
    /// application, label, requested key, code and fingerprint under the account
    /// lock before signing. The user's explicit key choice overrides the hint.
    pub async fn approve_request(
        &self,
        request: &EnrollmentRequest,
        key: KeyChoice,
    ) -> Result<(), Error> {
        let expected = account::onboard::Compared::Request(request);
        account::onboard::approve(&self.inner, &request.enrollment_id, key, Some(expected)).await
    }

    /// Declines a request.
    pub async fn decline(&self, enrollment_id: &str) -> Result<(), Error> {
        account::onboard::decline(&self.inner, enrollment_id).await
    }

    /// Revokes a device (C-14.4): `remove-device`, key rotations, `account-key` entries and
    /// epoch rotations where this account is admin.
    pub async fn revoke(&self, device: DeviceId) -> Result<RevokeOutcome, Error> {
        membership::revoke_device(&self.inner, device).await
    }
}

impl Recovery {
    /// Removes devices, rotates keys and issues a new master key (C-18.4 step 7, spec 4.6).
    /// An empty `remove` removes every other device. Check [`Recovery::unrecoverable`]
    /// first. Removing a device with [`DeviceInfo::recovery_unavailable`] can
    /// leave the account without any device able to open that app's data.
    pub async fn complete(
        self,
        sync: &Sync,
        remove: Vec<DeviceId>,
    ) -> Result<MasterKeyCeremony, Error> {
        let remove = if remove.is_empty() {
            self.other_devices.iter().map(|d| d.device_id).collect()
        } else {
            remove
        };
        // Both parts resume with the next sync if this fails.
        membership::complete_recovery(&sync.inner, remove).await
    }
}

/// Recovery, master key and reset (C-3.4).
#[derive(Clone)]
pub struct RecoveryApi {
    inner: Rc<Inner>,
}

impl core::fmt::Debug for RecoveryApi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RecoveryApi")
    }
}

impl RecoveryApi {
    /// Issues a new master key (`master-key` entry + `PUT master-blob`). After an error
    /// the replacement may still finish with the next sync, or when this is called again:
    /// the account status then asks for the ceremony of the new key. Until that ceremony
    /// appears, keep the old key. Finish any pending primary pairing on this device
    /// before requesting a replacement.
    pub async fn replace_master_key(&self) -> Result<MasterKeyCeremony, Error> {
        account::onboard::replace_master_key(&self.inner).await
    }

    /// `POST /v1/me/reset`.
    pub async fn start_reset(&self) -> Result<ResetInfo, Error> {
        account::onboard::start_reset(&self.inner).await
    }

    /// `DELETE /v1/me/reset`.
    pub async fn cancel_reset(&self) -> Result<(), Error> {
        account::onboard::cancel_reset(&self.inner).await
    }
}

/// A space (C-3.5). Cheap to clone; `!Send`.
#[derive(Clone)]
pub struct Space {
    inner: Rc<Inner>,
    id: SpaceId,
}

impl core::fmt::Debug for Space {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Space").field("id", &self.id).finish()
    }
}

impl Space {
    fn cell(&self) -> Result<Rc<SpaceCell>, Error> {
        self.inner.space_cell(&self.id).ok_or(Error::NotFound)
    }

    /// The space ID.
    pub fn id(&self) -> SpaceId {
        self.id
    }

    /// Read the verified profile without contacting the server.
    pub fn confidentiality(&self) -> Result<Confidentiality, Error> {
        self.cell()?.confidentiality()
    }

    fn require_confidentiality(self, expected: Confidentiality) -> Result<Self, Error> {
        let actual = self.confidentiality()?;
        if expected != actual {
            return Err(Error::InvalidArgument(format!(
                "This space uses {} storage. Requested {}. Select the existing mode or a different space.",
                actual.as_str(),
                expected.as_str()
            )));
        }
        Ok(self)
    }

    fn other(&self, id: SpaceId) -> Space {
        Space {
            inner: self.inner.clone(),
            id,
        }
    }

    fn node_handle(&self, id: NodeId) -> Node {
        Node {
            space: self.clone(),
            id,
        }
    }

    /// The last verified membership, without network or storage access.
    /// The optional name lives in the directory and is omitted here.
    pub fn verified_info(&self) -> Result<SpaceInfo, Error> {
        let c = self.cell()?;
        let me = MemberId::from(self.inner.ready_identity()?.account_id());
        verified_info(&self.inner, &c, &me).ok_or(Error::KeyUnavailable)
    }

    /// The verified local membership and the current directory name.
    pub async fn info(&self) -> Result<SpaceInfo, Error> {
        let c = self.cell()?;
        let mut info = self.verified_info()?;
        let name = {
            let st = c.state.lock().await;
            match &st.tree {
                Some(t) => tree::root_meta_text(t, SPACE_NAME_FIELD).await?,
                None => None,
            }
        };
        info.name = name;
        Ok(info)
    }

    /// Why the space is not progressing, if it is not.
    pub fn status(&self) -> SpaceStatus {
        self.cell()
            .map(|c| c.status.borrow().clone())
            .unwrap_or_default()
    }

    /// Follows `comps` (the folders of a path) through mounts (C-11.5): the space whose tree
    /// holds the rest, and the components left. A mount whose child space this client does
    /// not know cannot be crossed.
    async fn route(&self, comps: &[&str]) -> Result<(Space, Vec<String>), Error> {
        let mut space = self.clone();
        let mut rest: Vec<String> = comps.iter().map(|s| s.to_string()).collect();
        for _ in 0..64 {
            let c = space.cell()?;
            let prov = tree::prov(&space.inner, &c).await?;
            let r: Vec<&str> = rest.iter().map(String::as_str).collect();
            match tree::walk(&prov.state, &r).await? {
                tree::Walk::Mount { child, at, .. } => {
                    if self.inner.space_cell(&child).is_none() {
                        return Err(Error::KeyUnavailable);
                    }
                    rest = rest.split_off(at);
                    space = space.other(child);
                }
                _ => return Ok((space, rest)),
            }
        }
        Err(Error::InvalidArgument("too many nested mounts".into()))
    }

    /// Runs `f` on a stage of this space under the space mutex (C-10.1 "under the space
    /// mutex") and commits it as one intent.
    async fn staged<T>(
        &self,
        label: String,
        f: impl AsyncFnOnce(&Inner, &SpaceCell, &mut objects::Stage) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let c = self.check_writable()?;
        let inner = &self.inner;
        let mut st = c.state.lock().await;
        let prov = tree::prov_locked(inner, &c, &mut st).await?;
        let mut stage = objects::Stage::new(inner, &c, &prov)?;
        let out = f(inner, &c, &mut stage).await?;
        if stage.ops.is_empty() {
            return Ok(out);
        }
        check_tx_size(inner, &stage.ops)?;
        stage.commit(inner, &c, label).await?;
        drop(st);
        Ok(out)
    }

    async fn write_path(&self, path: &str) -> Result<(Space, String), Error> {
        let comps = tree::parse_path(path)?;
        let Some((last, parents)) = comps.split_last() else {
            return Err(Error::InvalidArgument("cannot write the space root".into()));
        };
        let (space, mut rest) = self.route(parents).await?;
        rest.push((*last).to_string());
        Ok((space, format!("/{}", rest.join("/"))))
    }

    /// Write a file and return after the local commit. An online client can
    /// upload durable encrypted chunks while reading, even without [`Sync::run`].
    /// Publication always follows commit. See [`UploadPolicy`].
    /// Paths below a mount are written in the child space.
    pub async fn put(&self, path: &str, data: PutSource, opts: PutOptions) -> Result<Node, Error> {
        // Concurrent in-memory puts can share the next background wake.
        // Never delay a ready file behind an arbitrary reader or large stream.
        let _group = matches!(&data, PutSource::Bytes(b) if b.len() <= fsync_proto::api::COMMIT_BYTES as usize)
            .then(|| FileWriteGroup::new(&self.inner));
        let (space, p) = self.write_path(path).await?;
        let label = format!("put {path}");
        // C-10.1 step 3 before the space mutex (the host stream may be slow).
        let c = space.check_writable()?;
        let data = objects::prechunk(
            &space.inner,
            &c,
            data,
            &opts,
            objects::Destination::Path(&p),
            None,
        )
        .await?;
        let n = space
            .staged(label, async |inner, c, stage| {
                stage.put(inner, c, &p, data, opts).await
            })
            .await?;
        Ok(space.node_handle(n))
    }

    /// Create or replace files together in input order, with one durable
    /// commit and one signed change. Paths must be distinct and resolve
    /// into the same space. Failure, including [`Error::TxTooLarge`],
    /// publishes none of the selection. For create-only sibling files use
    /// [`Node::create_files`]. Empty input is a no-op.
    pub async fn put_many(
        &self,
        files: Vec<(String, PutSource, PutOptions)>,
    ) -> Result<Vec<Node>, Error> {
        let mut target: Option<Space> = None;
        let mut paths = std::collections::HashSet::new();
        let mut inputs = Vec::with_capacity(files.len());
        for (path, source, opts) in files {
            let (space, path) = self.write_path(&path).await?;
            if target.as_ref().is_some_and(|s| s.id != space.id) {
                return Err(Error::InvalidArgument(
                    "a file batch cannot span spaces".into(),
                ));
            }
            if !paths.insert(path.clone()) {
                return Err(Error::InvalidArgument(
                    "duplicate file path in batch".into(),
                ));
            }
            target = Some(space);
            inputs.push((path, source, opts));
        }
        let Some(space) = target else {
            return Ok(Vec::new());
        };
        let cell = space.check_writable()?;
        let mut tails = objects::PendingTails::default();
        let mut ready = Vec::with_capacity(inputs.len());
        for (path, source, opts) in inputs {
            let data = objects::prechunk(
                &space.inner,
                &cell,
                source,
                &opts,
                objects::Destination::Path(&path),
                Some(&mut tails),
            )
            .await?;
            ready.push((path, data, opts));
        }
        tails.flush(&space.inner).await?;
        let ids = space
            .staged(
                format!("put {} files", ready.len()),
                async move |inner, c, stage| {
                    let mut nodes = Vec::with_capacity(ready.len());
                    for (path, data, opts) in ready {
                        nodes.push(stage.put(inner, c, &path, data, opts).await?);
                    }
                    Ok(nodes)
                },
            )
            .await?;
        Ok(ids.into_iter().map(|n| space.node_handle(n)).collect())
    }

    /// Resolves a path (C-11.3) in the provisional layer, continuing through mounts into
    /// child spaces this client follows (C-11.5).
    pub async fn node(&self, path: &str) -> Result<Option<Node>, Error> {
        let comps = tree::parse_path(path)?;
        let mut space = self.clone();
        let mut rest: Vec<String> = comps.iter().map(|s| s.to_string()).collect();
        for _ in 0..64 {
            let c = space.cell()?;
            let prov = tree::prov(&space.inner, &c).await?;
            let r: Vec<&str> = rest.iter().map(String::as_str).collect();
            match tree::walk(&prov.state, &r).await? {
                tree::Walk::Found(n) => return Ok(Some(space.node_handle(n))),
                tree::Walk::Missing { .. } => return Ok(None),
                tree::Walk::Mount { node, child, at } => {
                    if self.inner.space_cell(&child).is_none() {
                        // Listed but not opened: the mount node itself (C-14.6 step 5).
                        return Ok((at == rest.len()).then(|| space.node_handle(node)));
                    }
                    rest = rest.split_off(at);
                    space = space.other(child);
                }
            }
        }
        Err(Error::InvalidArgument("too many nested mounts".into()))
    }

    /// A node by ID (C-11.2); deleted nodes are reachable.
    pub async fn node_by_id(&self, id: NodeId) -> Result<Option<Node>, Error> {
        let c = self.cell()?;
        let prov = tree::prov(&self.inner, &c).await?;
        Ok(prov
            .state
            .record(id)
            .await
            .map_err(tree::terr)?
            .map(|_| self.node_handle(id)))
    }

    /// Lists a folder (C-11.3): listed children, ordered by name bytes then `node_id`.
    pub async fn list(&self, path: &str) -> Result<Vec<DirEntry>, Error> {
        let Some(n) = self.node(path).await? else {
            return Err(Error::NotFound);
        };
        n.space.list_node(n.id).await
    }

    async fn list_node(&self, id: NodeId) -> Result<Vec<DirEntry>, Error> {
        let c = self.cell()?;
        let prov = tree::prov(&self.inner, &c).await?;
        let mut out = Vec::new();
        tree::visit_children(
            &prov.state,
            id,
            None,
            usize::MAX,
            |name, node_id, record| {
                out.push(DirEntry {
                    node_id,
                    name,
                    kind: tree::node_kind(record.kind),
                    deleted: record.deleted,
                });
            },
        )
        .await?;
        Ok(out)
    }

    /// Creates a folder and its parents (C-11.3).
    pub async fn mkdir(&self, path: &str) -> Result<Node, Error> {
        let comps = tree::parse_path(path)?;
        let (space, rest) = self.route(&comps).await?;
        let p = format!("/{}", rest.join("/"));
        let label = format!("mkdir {path}");
        let n = space
            .staged(label, async |_, _, stage| stage.mkdir(&p).await)
            .await?;
        Ok(space.node_handle(n))
    }

    /// A transaction (C-3.7).
    pub fn tx(&self) -> Tx {
        Tx {
            space: self.clone(),
            stage: None,
            queued: Vec::new(),
            error: None,
        }
    }

    /// Shares the space (`path = "/"`) or a node, which is first promoted to its own space
    /// (C-3.8, C-13.1, C-14.2).
    pub async fn share(&self, path: &str, opts: ShareOptions) -> Result<Invitation, Error> {
        invites::share(&self.inner, self.id, path, opts).await
    }

    /// Whether the locally verified keyring grants access to other people,
    /// including links and the server-wide audience. For display only.
    /// Service accounts such as a native folder's publisher are separate.
    /// A pending invitation does not grant access.
    pub fn shared_with_people(&self) -> Result<bool, Error> {
        let cell = self.cell()?;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        let owner = MemberId::from(view.state.owner());
        let now = self.inner.now_ms() / 1000;
        Ok(view.state.members_at(view.state.len()).any(|m| {
            m.kind != MemberKind::Machine
                && m.member != owner
                && m.expires.is_none_or(|expires| expires > now)
        }))
    }

    /// Members as of the verified keyring.
    pub async fn members(&self) -> Result<Vec<Member>, Error> {
        let me = self.inner.identity()?.account_id();
        let c = self.cell()?;
        let view = c.view().ok_or(Error::KeyUnavailable)?;
        let k = view.state.len();
        Ok(view
            .state
            .members_at(k)
            .map(|r| Member {
                member: r.member,
                kind: r.kind,
                role: r.role,
                inherited: r.inherited,
                checkpointer: r.checkpointer || r.role.is_admin(),
                safety_number: r
                    .kind
                    .is_account()
                    .then(|| safety_number(&me, &AccountId::from(r.member))),
            })
            .collect())
    }

    /// Removes a member or link (C-14.3): removal entry and a new epoch, here and in every
    /// mounted descendant.
    pub async fn remove_member(&self, account: AccountId) -> Result<(), Error> {
        membership::remove_member(&self.inner, self.id, MemberId::from(account)).await
    }

    /// Removes a share link (C-14.6 step 6, C-14.3).
    pub async fn remove_link(&self, link: MemberId) -> Result<(), Error> {
        membership::remove_member(&self.inner, self.id, link).await?;
        let mut b = WriteBatch::default();
        b.delete(table::SECRETS, membership::link_key(self.id, link));
        self.inner.db.commit(b).await?;
        Ok(())
    }

    /// The URL for an active link explicitly saved by this replica. Other
    /// devices see its membership and can revoke it, but never receive its secret.
    pub async fn saved_link(&self, link: MemberId) -> Result<Option<ShareLink>, Error> {
        let cell = self.cell()?;
        cell.check_not_faulted()?;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        if !view
            .state
            .member_at(view.state.len(), &link)
            .is_some_and(|m| m.kind == MemberKind::Link)
        {
            return Ok(None);
        }
        membership::saved_link(&self.inner, self.id, link).await
    }

    /// Changes a direct member's role (spec 7.3 `member` change; admins only).
    /// An admin needs to be one in every nested space too. While a direct grant there gives
    /// them less, `InvalidArgument` names the nested space to change first.
    pub async fn set_role(&self, account: AccountId, role: Role) -> Result<(), Error> {
        membership::set_role(&self.inner, self.id, MemberId::from(account), role).await
    }

    /// Sets (or with `None` removes) a direct writer's per-writer byte limit (spec 7.3,
    /// 11.3; admins only).
    pub async fn set_writer_limit(
        &self,
        account: AccountId,
        limit: Option<u64>,
    ) -> Result<(), Error> {
        membership::set_writer_limit(&self.inner, self.id, MemberId::from(account), limit).await
    }

    /// `GET /v1/spaces/{id}/invites`, with whether this device can complete each (C-13.4).
    pub async fn invites(&self) -> Result<Vec<InviteAdminView>, Error> {
        self.inner.ready_identity()?;
        invites::admin_views(&self.inner, self.id).await
    }

    /// Completes an accepted invitation (C-13.4); `confirm` overrides the policy wait.
    pub async fn complete_invite(&self, invite: InviteId, confirm: bool) -> Result<(), Error> {
        invites::complete(&self.inner, self.id, invite, confirm, None).await
    }

    /// Verify the acceptance before displaying its account and safety number.
    pub async fn invite_recipient(&self, invite: InviteId) -> Result<AccountId, Error> {
        invites::recipient_account(&self.inner, self.id, invite).await
    }

    /// Complete only for the recipient whose safety number the person saw.
    pub async fn complete_invite_for(
        &self,
        invite: InviteId,
        account: AccountId,
    ) -> Result<(), Error> {
        invites::complete(&self.inner, self.id, invite, true, Some(account)).await
    }

    /// Has the server email a pending [`Delivery::Instance`] invitation again, for instance
    /// after [`Error::InviteNotSent`]. The server limits how often it sends one. A
    /// self-delivered invitation is refused: share its [`Space::invite_link`].
    pub async fn resend_invite(&self, invite: InviteId) -> Result<(), Error> {
        invites::resend(&self.inner, self.id, invite).await
    }

    /// Cancels an invitation (C-13.5).
    pub async fn cancel_invite(&self, invite: InviteId) -> Result<(), Error> {
        invites::cancel(&self.inner, self.id, invite).await
    }

    /// The link (with its secret) of a self-delivered invitation this device created
    /// (C-13.1 step 3: kept only to show the link again).
    pub async fn invite_link(&self, invite: InviteId) -> Result<Option<String>, Error> {
        invites::stored_link(&self.inner, self.id, invite).await
    }

    /// Checkpoints now, ignoring the cadence (C-12.2).
    pub async fn checkpoint_now(&self) -> Result<CheckpointInfo, Error> {
        let c = self.check_writable()?;
        checkpoint::write(&self.inner, &c, None).await
    }

    /// `GET /v1/spaces/{id}/checkpoints`.
    pub async fn checkpoints(&self) -> Result<Vec<CheckpointInfo>, Error> {
        self.inner.ready_identity()?;
        let c = self.cell()?;
        let r = self.inner.api.checkpoints(&self.id, c.base()).await?;
        Ok(r.checkpoints
            .into_iter()
            .map(|x| CheckpointInfo {
                keyring_n: x.keyring_n,
                seq: x.seq,
                signed_at_ms: x.signed_at.0 * 1000,
                objections: x.objections.len(),
            })
            .collect())
    }

    /// `GET /v1/spaces/{id}/usage`.
    pub async fn usage(&self) -> Result<SpaceUsage, Error> {
        self.inner.ready_identity()?;
        let c = self.cell()?;
        self.inner.api.space_usage(&self.id, c.base()).await
    }

    /// `DELETE /v1/spaces/{id}`; the local data stays readable but is no longer followed.
    pub async fn delete(&self) -> Result<(), Error> {
        self.inner.ready_identity()?;
        let c = self.cell()?;
        self.inner.api.space_delete(&self.id).await?;
        // A delete covers every mounted descendant. Finish older listings first,
        // then use the lock order of list_for_sync and multi-space keyring writes.
        let _listing = self.inner.list_lock.lock().await;
        let mut cells = vec![c];
        cells.extend(
            keyring::change::descendants(&self.inner, &self.id)
                .iter()
                .filter_map(|id| self.inner.space_cell(id)),
        );
        cells.sort_by_key(|cell| cell.id);
        let mut locks = Vec::with_capacity(cells.len());
        let mut b = WriteBatch::default();
        for cell in &cells {
            locks.push(cell.state.lock().await);
            let mut rec = cell.rec();
            rec.followed = false;
            put_rec(&mut b, table::SPACE, cell.id.0.to_vec(), &rec);
        }
        self.inner.db.commit(b).await?;
        for cell in &cells {
            cell.mount_deleted.set(true);
            cell.rec.borrow_mut().followed = false;
            self.inner.refresh_engine_status(cell);
            self.inner
                .emit(Event::SpaceAccessChanged { space: cell.id });
        }
        drop(locks);
        self.inner.live.prune(&self.inner);
        self.inner.pins.wake();
        Ok(())
    }

    /// Finish pending writes for this space, independently of other spaces.
    /// A blocked write in this space returns an error without discarding it.
    pub async fn flush(&self) -> Result<(), Error> {
        let c = self.check_writable()?;
        outbox::settle(&self.inner, &c).await?;
        // Recovery records allow unrelated writes and checkpoint duties to
        // proceed. Still report them to a caller awaiting this space's writes.
        if outbox::intents(&self.inner, &self.id)
            .await?
            .iter()
            .any(|i| i.blocked.is_some())
        {
            return Err(Error::InvalidArgument(
                "A conflicting write is available for export in Sync details.".into(),
            ));
        }
        Ok(())
    }

    /// The outbox of this space (C-16).
    pub async fn pending(&self) -> Result<Vec<PendingWrite>, Error> {
        Ok(outbox::intents(&self.inner, &self.id)
            .await?
            .iter()
            .map(PendingWrite::from)
            .collect())
    }

    /// Cancels a pending write (C-16.5).
    pub async fn cancel_pending(&self, intent: u64) -> Result<(), Error> {
        let c = self.cell()?;
        outbox::cancel(&self.inner, &c, intent).await
    }

    /// Builds and signs the next batch of `meta` ops (consuming a `device_seq` locally) but
    /// does not enqueue it (C-2.12): a genuinely signed batch a "malicious server" can
    /// later replay.
    #[cfg(feature = "test-hooks")]
    pub async fn debug_sign_batch_without_sending(
        &self,
        meta: Vec<(NodeId, String, Option<MetaValue>)>,
    ) -> Result<Vec<u8>, Error> {
        self.debug_sign(meta, None).await
    }

    /// As [`Space::debug_sign_batch_without_sending`] with every op sealed under `epoch`
    /// instead of the newest one (C-2.12, C-20.4 T-19).
    #[cfg(feature = "test-hooks")]
    pub async fn debug_sign_batch_with_epoch(
        &self,
        meta: Vec<(NodeId, String, Option<MetaValue>)>,
        epoch: u32,
    ) -> Result<Vec<u8>, Error> {
        self.debug_sign(meta, Some(epoch)).await
    }

    #[cfg(feature = "test-hooks")]
    async fn debug_sign(
        &self,
        meta: Vec<(NodeId, String, Option<MetaValue>)>,
        epoch: Option<u32>,
    ) -> Result<Vec<u8>, Error> {
        let c = self.check_writable()?;
        let id = self.inner.ready_identity()?;
        let _g = c.state.lock().await;
        let mut ops = Vec::new();
        for (n, f, v) in meta {
            let mut set = std::collections::BTreeMap::new();
            set.insert(f, v.map(|x| x.to_bytes()));
            ops.push(log::build::plain_meta(&fsync_tree::MetaOp { node: n, set }));
        }
        let view = c.view().ok_or(Error::KeyUnavailable)?;
        let e = match epoch {
            Some(e) => e,
            None => view.state.current_epoch().ok_or(Error::KeyUnavailable)?,
        };
        let keys = keyring::keys::Deriver::new(&self.inner)
            .epoch_keys(&self.id, e)
            .ok_or(Error::KeyUnavailable)?;
        let mut rec = c.rec();
        let max = self.inner.api.instance()?.limits.max_batch_bytes;
        let built = log::build::build_batch_in_epoch(&self.id, &view, &keys, &id, &rec, &ops, max)?;
        rec.device_seq = built.batch.device_seq;
        let mut b = WriteBatch::default();
        put_rec(&mut b, table::SPACE, self.id.0.to_vec(), &rec);
        self.inner.db.commit(b).await?;
        *c.rec.borrow_mut() = rec;
        Ok(built.bytes)
    }

    /// Runs C-12.2 with a wrong `state_hash` in the `CheckpointRoot` and the entry (C-2.12,
    /// C-20.3 E-21).
    #[cfg(feature = "test-hooks")]
    pub async fn debug_checkpoint_with_state_hash(
        &self,
        fake: [u8; 32],
    ) -> Result<CheckpointInfo, Error> {
        let c = self.check_writable()?;
        checkpoint::write(&self.inner, &c, Some(fake)).await
    }

    /// Writes a version whose registered edge list and `edges_hash` are `edges` instead of
    /// the manifest's (C-2.12, C-20.4 T-15).
    #[cfg(feature = "test-hooks")]
    pub async fn debug_put_with_edges(
        &self,
        path: &str,
        bytes: Vec<u8>,
        edges: Vec<ChunkId>,
    ) -> Result<Node, Error> {
        let p = path.to_string();
        let n = self
            .staged(format!("put {path}"), async |inner, c, stage| {
                stage.debug_edges = Some(edges);
                stage
                    .put(inner, c, &p, PutSource::Bytes(bytes), PutOptions::default())
                    .await
            })
            .await?;
        Ok(self.node_handle(n))
    }

    /// Runs `op` against the space after checking the identity, the fault state and the
    /// role (a reader's batches are refused by every verifier, spec 6.5 step 3).
    fn check_writable(&self) -> Result<Rc<SpaceCell>, Error> {
        let id = self.inner.ready_identity()?;
        let c = self.cell()?;
        c.check_not_faulted()?;
        c.check_engine()?;
        if self.inner.plaintext_only()
            && c.view()
                .is_some_and(|v| v.state.confidentiality() == Confidentiality::E2ee)
        {
            return Err(Error::KeyUnavailable);
        }
        if let Some(v) = c.view()
            && !v
                .local_member(&self.inner, &MemberId::from(id.account_id()))
                .is_some_and(|m| m.role.can_write())
        {
            return Err(Error::InvalidArgument(
                "this account cannot write in this space".into(),
            ));
        }
        Ok(c)
    }
}

/// C-3.7 / C-9.5: the worst-case encoded size of every op plus a 4 KiB margin must fit
/// `limits.max_batch_bytes`.
pub(crate) fn check_tx_size(inner: &Inner, ops: &[store::PlainOp]) -> Result<(), Error> {
    let max = inner.api.instance()?.limits.max_batch_bytes;
    if tx_estimate(ops) > max {
        return Err(Error::TxTooLarge);
    }
    Ok(())
}

/// Worst-case encoded size of a batch of `ops` (C-3.7).
pub(crate) fn tx_estimate(ops: &[store::PlainOp]) -> u64 {
    4096 + ops.iter().map(op_estimate).sum::<u64>()
}

/// Worst-case encoded size of one sealed op (C-3.7): padded payload with header and a
/// 73-byte `fk_wrap`, plain fields and envelope overhead.
pub(crate) fn op_estimate(o: &store::PlainOp) -> u64 {
    let body = o.body.len() + 2 + 73 + 64;
    let padded = (body + 16).div_ceil(256) * 256;
    (padded + o.plain.len() + 256) as u64
}

fn stale_write() -> Error {
    Error::InvalidArgument(
        "This file changed while it was open. Save a copy or reopen the current version.".into(),
    )
}

/// A node handle (C-3.6).
#[derive(Clone)]
pub struct Node {
    space: Space,
    id: NodeId,
}

impl core::fmt::Debug for Node {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Node")
            .field("space", &self.space.id)
            .field("id", &self.id)
            .finish()
    }
}

/// A read stream (C-3.6): pieces of plaintext in order, each verified (chunk IDs and tags,
/// C-10.4).
pub struct ReadStream {
    state: objects::read::StreamState,
}

impl core::fmt::Debug for ReadStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReadStream")
            .field("space", &self.state.space)
            .field("done", &self.state.done)
            .finish_non_exhaustive()
    }
}

impl ReadStream {
    fn new(space: &Space, target: objects::read::Target, range: Option<(u64, u64)>) -> Self {
        ReadStream {
            state: objects::read::StreamState {
                inner: space.inner.clone(),
                space: space.id,
                target,
                range,
                interactive: range.is_some(),
                reader: None,
                ready: Default::default(),
                done: false,
            },
        }
    }

    /// The next piece of plaintext; `None` at the end.
    pub async fn next(&mut self) -> Option<Result<Vec<u8>, Error>> {
        let result = self.state.next().await;
        if let Some(Ok(bytes)) = &result {
            self.state.inner.transfers.delivered(bytes.len());
        }
        result
    }

    /// Stream the remaining verified bytes to a destination in order and
    /// return the number written. Fetching and verifying the next piece can
    /// overlap one pending write. Dropping this future stops further reads.
    ///
    /// A failed or cancelled download can leave a prefix at the destination.
    /// For atomic publication, write to a temporary file and rename on success.
    pub async fn read_to(mut self, sink: &mut (impl ByteSink + ?Sized)) -> Result<u64, Error> {
        let mut total = 0;
        let mut piece = self.state.next().await.transpose()?;
        while let Some(bytes) = piece {
            let transfers = &self.state.inner.clone().transfers;
            let (_, next) = futures::try_join!(
                async {
                    sink.write(&bytes).await?;
                    transfers.delivered(bytes.len());
                    Ok(())
                },
                async { self.state.next().await.transpose() }
            )?;
            total += bytes.len() as u64;
            piece = next;
        }
        Ok(total)
    }

    /// Everything left, concatenated.
    pub async fn read_to_end(&mut self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        while let Some(p) = self.next().await {
            out.extend(p?);
        }
        Ok(out)
    }
}

/// A historical version (C-3.6).
#[derive(Clone, Debug)]
pub struct VersionView {
    node: Node,
    /// The version.
    pub info: VersionInfo,
}

impl VersionView {
    /// Streams `[start, end)` of this version's content.
    pub fn read(&self, range: Option<(u64, u64)>) -> ReadStream {
        ReadStream::new(
            &self.node.space,
            objects::read::Target::Version(self.node.id, self.info.id),
            range,
        )
    }

    /// Stream this version's verified content to a destination.
    pub async fn read_to(&self, sink: &mut (impl ByteSink + ?Sized)) -> Result<u64, Error> {
        self.read(None).read_to(sink).await
    }

    /// Reads all of this version's content.
    pub async fn read_all(&self) -> Result<Vec<u8>, Error> {
        self.read(None).read_to_end().await
    }
}

/// Metadata of a node (C-3.6).
#[derive(Clone, Debug)]
pub struct Meta {
    node: Node,
}

impl Node {
    /// The node ID.
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// The space this node is in.
    pub fn space(&self) -> Space {
        self.space.clone()
    }

    /// Metadata handle.
    pub fn meta(&self) -> Meta {
        Meta { node: self.clone() }
    }

    async fn prov(&self) -> Result<Rc<tree::ProvTree>, Error> {
        let c = self.space.cell()?;
        tree::prov(&self.space.inner, &c).await
    }

    async fn record(&self) -> Result<fsync_tree::NodeRecord, Error> {
        self.prov()
            .await?
            .state
            .record(self.id)
            .await
            .map_err(tree::terr)?
            .ok_or(Error::NotFound)
    }

    /// The node's path (C-11.3); `None` if unreachable or deleted.
    pub async fn path(&self) -> Result<Option<String>, Error> {
        tree::path_of(&self.prov().await?.state, self.id).await
    }

    /// The node's kind and whether it is deleted.
    pub async fn kind(&self) -> Result<(NodeKind, bool), Error> {
        let r = self.record().await?;
        Ok((tree::node_kind(r.kind), r.deleted))
    }

    /// Streams `[start, end)` of the winner head's content (C-10.4).
    pub fn read(&self, range: Option<(u64, u64)>) -> ReadStream {
        ReadStream::new(
            &self.space,
            objects::read::Target::Head(self.id, None),
            range,
        )
    }

    /// Read a half-open byte range only if this version is still the live
    /// winner. A reader seeking across independent requests can use this to
    /// avoid combining revisions or silently switching to historical data.
    pub fn read_current_range(&self, version: VersionId, range: (u64, u64)) -> ReadStream {
        ReadStream::new(
            &self.space,
            objects::read::Target::Head(self.id, Some(version)),
            Some(range),
        )
    }

    /// Inspect the current file and stream that exact revision. Use this to
    /// choose a destination or concurrency limit based on the file's size.
    /// A concurrent edit cannot silently substitute a different revision.
    pub async fn read_snapshot(&self) -> Result<(NodeInfo, ReadStream), Error> {
        let record = self.record().await?;
        let head = record.winner().ok_or(Error::NotFound)?;
        if record.mount.is_some() || head.kind != fsync_tree::HeadKind::Version {
            return Err(Error::NotFound);
        }
        let target = objects::read::Target::Version(self.id, VersionId(head.version_id));
        Ok((
            NodeInfo::new(self.id, record),
            ReadStream::new(&self.space, target, None),
        ))
    }

    /// Stream the winner head's verified content to a destination.
    pub async fn read_to(&self, sink: &mut (impl ByteSink + ?Sized)) -> Result<u64, Error> {
        self.read(None).read_to(sink).await
    }

    /// Reads all content of the winner head (C-10.4).
    pub async fn read_all(&self) -> Result<Vec<u8>, Error> {
        self.read(None).read_to_end().await
    }

    /// The known version DAG, newest first (C-10.3).
    pub async fn versions(&self) -> Result<Vec<VersionInfo>, Error> {
        let p = self.prov().await?;
        versions::versions(&self.space.inner, &self.space.id, &p.state, self.id).await
    }

    /// A view of version `v` (C-10.4). A version this replica knows only as the parent of
    /// a known version, when this member cannot open the space's early epochs (history
    /// before a join without history), is `KeyUnavailable`, not `NotFound`
    /// (Implementation note e2e-9).
    pub async fn at(&self, v: VersionId) -> Result<VersionView, Error> {
        let p = self.prov().await?;
        let info = versions::at(&self.space.inner, &self.space.id, &p.state, self.id, v).await?;
        Ok(VersionView {
            node: self.clone(),
            info,
        })
    }

    /// Restores version `v` (C-10.5): a version with every head as parent.
    pub async fn restore(&self, v: VersionId) -> Result<VersionId, Error> {
        let n = self.id;
        self.space
            .staged(format!("restore {}", v.to_hex()), async |inner, _, st| {
                versions::restore(inner, st, n, v).await
            })
            .await
    }

    /// Restore a version only if the complete set of current heads still
    /// matches the versions reviewed by the caller. Ordering is irrelevant.
    /// The check and restore share a local write transaction. Edits made
    /// concurrently on other devices can still arrive as new conflicts.
    pub async fn restore_if_heads(
        &self,
        version: VersionId,
        expected: &[VersionId],
    ) -> Result<VersionId, Error> {
        let n = self.id;
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        if expected.is_empty() || expected.windows(2).any(|w| w[0] == w[1]) {
            return Err(Error::InvalidArgument(
                "Expected distinct current versions.".into(),
            ));
        }
        self.space
            .staged(
                format!("restore {}", version.to_hex()),
                async |inner, _, st| {
                    let rec = st.record(n).await?.ok_or(Error::NotFound)?;
                    let mut current = versions::head_ids(&rec);
                    current.sort_unstable();
                    if !rec.listed(n) || expected != current {
                        return Err(stale_write());
                    }
                    versions::restore(inner, st, n, version).await
                },
            )
            .await
    }

    /// Current heads, the winner first (C-10.5, spec 8.2).
    pub async fn conflicts(&self) -> Result<Vec<VersionInfo>, Error> {
        let p = self.prov().await?;
        versions::heads(&self.space.inner, &self.space.id, &p.state, self.id).await
    }

    /// Resolves a conflict keeping head `keep` (C-10.5).
    pub async fn resolve(&self, keep: VersionId) -> Result<VersionId, Error> {
        let n = self.id;
        self.space
            .staged(
                format!("resolve {}", keep.to_hex()),
                async |inner, _, st| versions::resolve(inner, st, n, keep).await,
            )
            .await
    }

    /// Writes a new version (C-10.1).
    pub async fn write(&self, data: PutSource, opts: PutOptions) -> Result<VersionId, Error> {
        self.write_checked(data, opts, None, None).await
    }

    /// Write an edit based on a version the user opened. A new winner during editing
    /// or streaming must never silently become the parent of this stale edit.
    pub async fn write_if_current(
        &self,
        expected: VersionId,
        data: PutSource,
        opts: PutOptions,
    ) -> Result<VersionId, Error> {
        self.write_checked(data, opts, Some(expected), None).await
    }

    /// Save a revision derived from a particular retained version. If
    /// another writer advanced the head, this creates a normal conflict
    /// instead of adopting the intervening changes as parents of this edit.
    pub async fn write_from_version(
        &self,
        base: VersionId,
        data: PutSource,
        opts: PutOptions,
    ) -> Result<VersionId, Error> {
        self.at(base).await?;
        self.write_checked(data, opts, None, Some(base)).await
    }

    async fn write_checked(
        &self,
        data: PutSource,
        opts: PutOptions,
        expected: Option<VersionId>,
        base: Option<VersionId>,
    ) -> Result<VersionId, Error> {
        let n = self.id;
        let current = self.space.directory().await?.entry(n).await?;
        if let Some(id) = expected
            && current.version != Some(id)
        {
            return Err(stale_write());
        }
        let name = current.name;
        // C-10.1 step 3 before the space mutex (the host stream may be slow).
        let c = self.space.check_writable()?;
        let data = objects::prechunk(
            &self.space.inner,
            &c,
            data,
            &opts,
            objects::Destination::Node(n),
            None,
        )
        .await?;
        self.space
            .staged(format!("write {name}"), async |inner, c, st| {
                if let Some(id) = expected {
                    let r = st.record(n).await?.ok_or(Error::NotFound)?;
                    if r.winner().is_none_or(|h| h.version_id != id.0) {
                        return Err(stale_write());
                    }
                }
                st.write_version_after(inner, c, (n, &name), data, opts, base)
                    .await
            })
            .await
    }

    /// Renames (PT-7.4 `rename`).
    pub async fn rename(&self, new_name: &str) -> Result<(), Error> {
        let n = self.id;
        check_name(new_name)?;
        let name = new_name.to_string();
        self.space
            .staged(format!("rename to {new_name}"), async |_, _, st| {
                st.tree(fsync_tree::TreeOp::Rename { node: n, name }).await
            })
            .await
    }

    /// Moves under the folder at `new_parent_path` of the same space (PT-7.3).
    pub async fn move_to(&self, new_parent_path: &str) -> Result<(), Error> {
        let n = self.id;
        let comps = tree::parse_path(new_parent_path)?;
        let comps: Vec<String> = comps.iter().map(|s| s.to_string()).collect();
        self.space
            .staged(format!("move to {new_parent_path}"), async |_, _, st| {
                let r: Vec<&str> = comps.iter().map(String::as_str).collect();
                let parent = objects::expect_found(tree::walk(&st.state, &r).await?)?;
                st.tree(fsync_tree::TreeOp::Move {
                    node: n,
                    parent,
                    name: None,
                })
                .await
            })
            .await
    }

    /// Deletes: tombstone (spec 8.3) and tree delete, one batch (C-10.5).
    pub async fn delete(&self) -> Result<(), Error> {
        let n = self.id;
        self.space
            .staged("delete".into(), async |_, _, st| {
                versions::delete(st, n).await
            })
            .await
    }

    /// Undeletes: tree restore and, after a tombstone, a version with parent = tombstone
    /// (C-10.5).
    pub async fn undelete(&self) -> Result<(), Error> {
        let n = self.id;
        self.space
            .staged("undelete".into(), async |inner, _, st| {
                versions::undelete(inner, st, n).await
            })
            .await
    }

    /// A read-only share link (C-14.6): promotes the node first unless it is a space root.
    pub async fn share_link(&self, rights: LinkRights) -> Result<ShareLink, Error> {
        let LinkRights::Read = rights;
        membership::share_link(&self.space.inner, self.share_target().await?, false).await
    }

    /// As `share_link`, saving the secret in this device's protected local store
    /// before granting access so the URL survives an interrupted response.
    pub async fn create_saved_link(&self, rights: LinkRights) -> Result<ShareLink, Error> {
        let LinkRights::Read = rights;
        membership::share_link(&self.space.inner, self.share_target().await?, true).await
    }

    /// Invite to this exact node. This remains unambiguous even for duplicate names.
    pub async fn share(&self, opts: ShareOptions) -> Result<Invitation, Error> {
        let target = self.share_target().await?;
        invites::create(&self.space.inner, target, opts).await
    }

    async fn share_target(&self) -> Result<SpaceId, Error> {
        if self.id == fsync_tree::ROOT {
            return Ok(self.space.id);
        }
        let r = self.record().await?;
        if !r.listed(self.id) || self.path().await?.is_none() {
            // Only the exact promoted root can be retried. A descendant
            // marked moved_to must never grant access to the whole space.
            let cell = self.space.cell()?;
            let mount = cell.recovered_mounts.borrow().get(&self.id).copied();
            if let Some((_, child)) = mount
                && r.moved_to == Some(child)
            {
                return membership::promote::promote(&self.space.inner, self.space.id, self.id)
                    .await;
            }
            return Err(Error::NotFound);
        }
        if let Some(child) = r.mount {
            return Ok(child);
        }
        if self.space.confidentiality()? == Confidentiality::Plaintext {
            let status = self.space.storage_status().await?;
            // Older servers only advertise sharing after initial publication.
            if status.imported || status.server_sharing.is_some() || status.import.is_some() {
                return Err(Error::InvalidArgument(
                    "Share the whole imported space or make a copy outside it before sharing."
                        .into(),
                ));
            }
        }
        membership::promote::promote(&self.space.inner, self.space.id, self.id).await
    }
}

fn check_name(name: &str) -> Result<(), Error> {
    if fsync_tree::keys::valid_name(name) {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!("invalid name {name:?}")))
    }
}

impl Meta {
    /// One field (C-11.2 provisional layer); undecodable values read as absent (C-3.5).
    pub async fn get(&self, field: &str) -> Result<Option<MetaValue>, Error> {
        let r = self.node.record().await?;
        Ok(r.meta.get(field).and_then(|v| MetaValue::decode_bytes(v)))
    }

    /// Every application field (`fsync.` fields are the client's, C-3.6).
    pub async fn all(&self) -> Result<Vec<(String, MetaValue)>, Error> {
        let r = self.node.record().await?;
        Ok(r.meta
            .iter()
            .filter(|(k, _)| !k.starts_with("fsync."))
            .filter_map(|(k, v)| MetaValue::decode_bytes(v).map(|x| (k.clone(), x)))
            .collect())
    }

    /// Sets a field (one `meta` op, one batch). Field names starting with `fsync.` are
    /// reserved (C-3.6).
    pub async fn set(&self, field: &str, value: MetaValue) -> Result<(), Error> {
        let mut tx = self.node.space.tx();
        tx.meta_set(self.node.id, field, value);
        tx.commit().await
    }

    /// Removes a field.
    pub async fn remove(&self, field: &str) -> Result<(), Error> {
        let mut tx = self.node.space.tx();
        tx.meta_remove(self.node.id, field);
        tx.commit().await
    }
}

/// A transaction: one intent, one batch (C-3.7, spec 13.2). Paths resolve against the
/// provisional layer plus the transaction's own earlier operations (C-11.2).
pub struct Tx {
    space: Space,
    stage: Option<objects::Stage>,
    /// `meta` ops queued by the synchronous setters, applied in call order.
    queued: Vec<(NodeId, String, Option<Vec<u8>>)>,
    error: Option<Error>,
}

impl core::fmt::Debug for Tx {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Tx")
            .field("space", &self.space.id)
            .field("ops", &self.stage.as_ref().map(|s| s.ops.len()))
            .finish_non_exhaustive()
    }
}

impl Tx {
    async fn stage(&mut self) -> Result<&mut objects::Stage, Error> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        if self.stage.is_none() {
            let c = self.space.check_writable()?;
            let prov = tree::prov(&self.space.inner, &c).await?;
            self.stage = Some(objects::Stage::new(&self.space.inner, &c, &prov)?);
        }
        let Some(st) = self.stage.as_mut() else {
            return Err(Error::Protocol("stage".into()));
        };
        for (n, f, v) in self.queued.drain(..) {
            st.meta(n, &f, v).await?;
        }
        Ok(st)
    }

    /// Writes a file (C-10.1).
    pub async fn put(
        &mut self,
        path: &str,
        data: PutSource,
        opts: PutOptions,
    ) -> Result<Node, Error> {
        let inner = self.space.inner.clone();
        let c = self.space.cell()?;
        let st = self.stage().await?;
        let n = st.put(&inner, &c, path, data, opts).await?;
        Ok(self.space.node_handle(n))
    }

    /// Creates folders (C-11.3).
    pub async fn mkdir(&mut self, path: &str) -> Result<Node, Error> {
        let st = self.stage().await?;
        let n = st.mkdir(path).await?;
        Ok(self.space.node_handle(n))
    }

    fn queue(&mut self, node: NodeId, field: &str, value: Option<Vec<u8>>) {
        if self.error.is_some() {
            return;
        }
        if let Err(e) = objects::check_field(field) {
            self.error = Some(e);
            return;
        }
        if value
            .as_ref()
            .is_some_and(|v| v.len() > fsync_tree::MAX_META_VALUE)
        {
            self.error = Some(Error::InvalidArgument("metadata value too large".into()));
            return;
        }
        self.queued.push((node, field.to_string(), value));
    }

    /// Sets a metadata field of `node`.
    pub fn meta_set(&mut self, node: NodeId, field: &str, value: MetaValue) {
        self.queue(node, field, Some(value.to_bytes()));
    }

    /// Removes a metadata field of `node`.
    pub fn meta_remove(&mut self, node: NodeId, field: &str) {
        self.queue(node, field, None);
    }

    /// Renames (PT-7.4).
    pub async fn rename(&mut self, node: NodeId, new_name: &str) -> Result<(), Error> {
        check_name(new_name)?;
        let st = self.stage().await?;
        st.tree(fsync_tree::TreeOp::Rename {
            node,
            name: new_name.to_string(),
        })
        .await
    }

    /// Moves under the folder at `new_parent_path` (PT-7.3).
    pub async fn move_to(&mut self, node: NodeId, new_parent_path: &str) -> Result<(), Error> {
        let comps = tree::parse_path(new_parent_path)?;
        let st = self.stage().await?;
        let parent = objects::expect_found(tree::walk(&st.state, &comps).await?)?;
        st.tree(fsync_tree::TreeOp::Move {
            node,
            parent,
            name: None,
        })
        .await
    }

    /// Deletes (C-10.5).
    pub async fn delete(&mut self, node: NodeId) -> Result<(), Error> {
        let st = self.stage().await?;
        versions::delete(st, node).await
    }

    /// Validates the size bound, then enqueues exactly one intent (C-3.7).
    pub async fn commit(mut self) -> Result<(), Error> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        if self.stage.is_none() && self.queued.is_empty() {
            return Ok(());
        }
        self.stage().await?;
        let Some(stage) = self.stage.take() else {
            return Ok(());
        };
        if stage.ops.is_empty() {
            return Ok(());
        }
        check_tx_size(&self.space.inner, &stage.ops)?;
        let c = self.space.check_writable()?;
        let _g = c.state.lock().await;
        stage
            .commit(&self.space.inner, &c, "transaction".into())
            .await?;
        Ok(())
    }
}
