//! `keyring::KeyringState`: the incremental keyring verifier shared by server and client
//! (encoding.md E-21.2; spec 7.3-7.7; E-2.9 checklist).

use crate::Confidentiality;
use std::collections::BTreeMap;
use std::sync::Arc;

use fsync_crypto::kem::KemPublicKey;
use fsync_crypto::sig::{SigPublicKey, Signature};
use fsync_crypto::suite::Suite;
use fsync_crypto::wrap::KEM_WRAP_LEN;

use super::{
    CheckpointBody, EpochBody, GenesisBody, History, InviteBody, InviteCreate, KeyringBody,
    KeyringEntry, KeyringKind, MemberBody, MemberKind, MemberRecord, ParentWrap, Role, WrapType,
};
use crate::chain::state::AccountState;
use crate::codec::{Decode, DecodeError, Decoder, Encode, Encoder, Result as DResult, from_slice};
use crate::ids::{
    self, AccountId, DeviceId, EntryHash, HEAD_0, Head, InviteId, KeyId, MemberId, MountKeyId,
    SpaceId,
};
use crate::log::{Batch, BatchError};
use crate::pin::{Pin, PinError};

const SNAPSHOT_FORMAT: u64 = 1;

/// Device validity is the caller's policy (E-21.2): the server requires a current device,
/// the client applies client.md C-6.7.
pub trait SignerLookup {
    /// The signing key of `device` of `account`, valid for a structure evaluated with
    /// minimum chain length `min_chain_len` (E-6.2 `L(A, k)`).
    fn signer_key(
        &self,
        account: &AccountId,
        device: &DeviceId,
        min_chain_len: u32,
    ) -> Result<SigPublicKey, SignerError>;

    /// Whether `device` of `account` holds the account key `key_id` that the signer's
    /// membership names, at generation `key_gen` or later (spec 4.2 "Authority": "a device
    /// holding only another key can affect nothing outside it"; API "Authorization": "a
    /// device reaches a space only if ... the device holds the account key that membership
    /// names"). Without this a device the server self-enrolled into a member's chain could
    /// sign that member's keyring entries and batches (implementation note encoding-SEC-1).
    fn check_key_held(
        &self,
        account: &AccountId,
        device: &DeviceId,
        key_id: &KeyId,
        key_gen: u32,
        min_chain_len: u32,
    ) -> Result<(), SignerError>;

    /// Whether this caller already verified the signature of `entry` (its full canonical
    /// encoding) under `pk`, e.g. on a read snapshot before the same bytes are applied
    /// again inside a single writer (server.md implementation note server-review-1,
    /// DOS-2). The signature is a pure function of `entry` and `pk`, so `apply` and
    /// `genesis` then skip only the ML-DSA/P-384 check; device validity, key holding and
    /// every rule still run. Default: never.
    fn sig_preverified(&self, _entry: &[u8], _pk: &SigPublicKey) -> bool {
        false
    }
}

/// Why a signer's device is not acceptable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SignerError {
    /// No chain is known for the account.
    #[error("unknown account")]
    UnknownAccount,
    /// The known chain is shorter than the keyring requires (client: fetch, then retry).
    #[error("account chain shorter than required ({need} entries)")]
    ChainTooShort {
        /// Required chain length.
        need: u32,
    },
    /// The device is not valid under the caller's policy.
    #[error("device not valid")]
    DeviceNotValid,
    /// The device does not hold the account key the signer's membership names (spec 4.2
    /// "Authority"; client: refetch the chain once, since a later `grant-key` may add it,
    /// then `DeviceNotValid`; server: `key_not_held`).
    #[error("device does not hold the account key the membership names")]
    KeyNotHeld,
}

/// Server policy: the device must be current in the account's chain now (spec 6.4 step 1).
pub struct CurrentDevices<F>(pub F);

impl<F: Fn(&AccountId) -> Option<Arc<AccountState>>> SignerLookup for CurrentDevices<F> {
    fn signer_key(
        &self,
        account: &AccountId,
        device: &DeviceId,
        _min_chain_len: u32,
    ) -> Result<SigPublicKey, SignerError> {
        let chain = (self.0)(account).ok_or(SignerError::UnknownAccount)?;
        if !chain.device_current(device) {
            return Err(SignerError::DeviceNotValid);
        }
        chain
            .device(device)
            .map(|d| d.dsig_public.clone())
            .ok_or(SignerError::DeviceNotValid)
    }

    /// The device holds the current generation of `key_id` now (the server's
    /// `key_not_held` rule, server.md `authorize_space`).
    fn check_key_held(
        &self,
        account: &AccountId,
        device: &DeviceId,
        key_id: &KeyId,
        key_gen: u32,
        _min_chain_len: u32,
    ) -> Result<(), SignerError> {
        let chain = (self.0)(account).ok_or(SignerError::UnknownAccount)?;
        let ok = chain.holds_key(device, key_id)
            && chain
                .current_generation(key_id)
                .is_some_and(|g| g.generation >= key_gen);
        if ok {
            Ok(())
        } else {
            Err(SignerError::KeyNotHeld)
        }
    }
}

/// Client policy (client.md C-6.7): the chain has at least `L` entries and the device was
/// not removed before `L`; key holding is time-tolerant like removal: the device was
/// granted generation `key_gen` or a later one of the named key at some point in the chain.
pub struct AtMinChainLen<F>(pub F);

impl<F: Fn(&AccountId) -> Option<Arc<AccountState>>> SignerLookup for AtMinChainLen<F> {
    fn signer_key(
        &self,
        account: &AccountId,
        device: &DeviceId,
        min_chain_len: u32,
    ) -> Result<SigPublicKey, SignerError> {
        let chain = (self.0)(account).ok_or(SignerError::UnknownAccount)?;
        if chain.len() < min_chain_len {
            return Err(SignerError::ChainTooShort {
                need: min_chain_len,
            });
        }
        if !chain.device_valid(device, min_chain_len) {
            return Err(SignerError::DeviceNotValid);
        }
        chain
            .device(device)
            .map(|d| d.dsig_public.clone())
            .ok_or(SignerError::DeviceNotValid)
    }

    fn check_key_held(
        &self,
        account: &AccountId,
        device: &DeviceId,
        key_id: &KeyId,
        key_gen: u32,
        min_chain_len: u32,
    ) -> Result<(), SignerError> {
        let chain = (self.0)(account).ok_or(SignerError::UnknownAccount)?;
        if chain.len() < min_chain_len {
            return Err(SignerError::ChainTooShort {
                need: min_chain_len,
            });
        }
        if chain.device_held_key(device, key_id, key_gen) {
            Ok(())
        } else {
            Err(SignerError::KeyNotHeld)
        }
    }
}

/// What `apply` needs from the caller before it can verify an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignerRequirement {
    /// Signing account.
    pub account: AccountId,
    /// Signing device.
    pub device: DeviceId,
    /// `L(account, n)`.
    pub min_chain_len: u32,
    /// `(key_id, key_gen)` of the signer's member record as of prefix `n` (for genesis, its
    /// record in `GenesisBody.members`); the signing device must hold that key
    /// ([`SignerLookup::check_key_held`]). `None` when the signer is not a member, which
    /// `apply` rejects anyway.
    pub key: Option<(KeyId, u32)>,
}

/// The effect of one entry (E-21.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Kind 1.
    Genesis {
        /// Derived space ID.
        space_id: SpaceId,
        /// Owner account.
        owner: AccountId,
        /// Namespace.
        namespace: String,
        /// Minimum suite.
        min_suite: u8,
        /// Parent space.
        parent: Option<SpaceId>,
        /// Initial members.
        members: Vec<MemberRecord>,
    },
    /// Invite created.
    InviteCreate {
        /// ID.
        invite_id: InviteId,
        /// Address.
        email: String,
        /// Role.
        role: Role,
        /// With history.
        with_history: bool,
        /// Expiry.
        expires: u64,
        /// Self-delivered (has a verification key).
        has_secret: bool,
    },
    /// Invite cancelled.
    InviteCancel {
        /// ID.
        invite_id: InviteId,
    },
    /// Member added.
    MemberAdd {
        /// The record.
        record: MemberRecord,
        /// Completed invitation.
        invite_id: Option<InviteId>,
    },
    /// Member removed; `before.inherited` is the directness of the removal (E-6.4).
    MemberRemove {
        /// The record as of entry n-1.
        before: MemberRecord,
    },
    /// Member changed.
    MemberChange {
        /// Before.
        before: MemberRecord,
        /// After (`inherited` unchanged).
        after: MemberRecord,
    },
    /// Epoch.
    Epoch {
        /// Epoch number.
        epoch: u32,
        /// Wrap recipients (may be empty).
        recipients: Vec<MemberId>,
        /// History break.
        history_break: bool,
        /// Bridge wrap recipients.
        bridge_recipients: Vec<MemberId>,
        /// Non-null `mount_public`.
        mount_rotated: bool,
        /// `EpochBody.parent_wrap.mount_key_id`.
        parent_mount_key_id: Option<MountKeyId>,
        /// `HistoryBridge.parent_wrap.mount_key_id`.
        bridge_parent_mount_key_id: Option<MountKeyId>,
    },
    /// `account-key`.
    AccountKey {
        /// The member (signer).
        account_id: AccountId,
        /// Key.
        key_id: KeyId,
        /// Generation.
        key_gen: u32,
        /// Minimum chain length.
        chain_len: u32,
    },
    /// Policy.
    Policy {
        /// Engine minimums.
        min_engine: BTreeMap<String, u32>,
    },
    /// Checkpoint.
    Checkpoint(CheckpointBody),
}

/// An applied entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedEntry {
    /// Index.
    pub n: u32,
    /// `keyring_entry_hash`.
    pub hash: EntryHash,
    /// Signing account.
    pub account_id: AccountId,
    /// Signing device.
    pub device_id: DeviceId,
    /// Log anchor.
    pub log_seq: u64,
    /// Log anchor head.
    pub log_head: Head,
    /// Effect.
    pub applied: Applied,
}

/// Why an entry was rejected (E-21.2).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KeyringError {
    /// L1 (E-2.9 items 1, 8) → `invalid_request` / client `NonCanonical`.
    #[error("malformed keyring entry: {0}")]
    Malformed(DecodeError),
    /// `n` or `prev` mismatch → `stale_keyring` / client `KeyringFork`.
    #[error("entry does not extend the keyring (expected n = {expected_n})")]
    Stale {
        /// Index the next entry must have.
        expected_n: u32,
    },
    /// `space_id` mismatch → `invalid_request`.
    #[error("entry names another space")]
    WrongSpace,
    /// Device validity → `unauthorized` / client `DeviceNotValid` (or fetch and retry).
    #[error("signer: {0}")]
    Signer(SignerError),
    /// → `unauthorized`.
    #[error("bad signature")]
    BadSignature,
    /// Who-may-sign (spec 7.3) → `not_admin` / client `KeyringRule`.
    #[error("signer may not sign this entry")]
    NotAdmin,
    /// E-2.8 suite rule → `suite_rejected`.
    #[error("suite rejected")]
    Suite,
    /// L2 rules of E-6.4 / E-2.9 items 2-7 → `invalid_request` / client `KeyringRule`.
    #[error("keyring rule violated: {0}")]
    Rule(&'static str),
}

impl From<DecodeError> for KeyringError {
    fn from(e: DecodeError) -> Self {
        KeyringError::Malformed(e)
    }
}

fn malformed(msg: &'static str) -> KeyringError {
    KeyringError::Malformed(DecodeError::Invalid(msg))
}

fn rule(msg: &'static str) -> KeyringError {
    KeyringError::Rule(msg)
}

/// An invitation as of a keyring prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteInfo {
    /// The create body.
    pub invite: InviteCreate,
    /// Index of the create entry.
    pub n: u32,
    /// Index of the cancel entry (within the prefix).
    pub cancelled_n: Option<u32>,
    /// Index of the completing `member` add (within the prefix).
    pub completed_n: Option<u32>,
    /// The member that completed it.
    pub completed_by: Option<MemberId>,
}

impl InviteInfo {
    /// Neither cancelled nor completed.
    pub fn is_open(&self) -> bool {
        self.cancelled_n.is_none() && self.completed_n.is_none()
    }

    fn at(&self, k: u32) -> InviteInfo {
        let mut v = self.clone();
        if v.cancelled_n.is_some_and(|c| c >= k) {
            v.cancelled_n = None;
        }
        if v.completed_n.is_some_and(|c| c >= k) {
            v.completed_n = None;
            v.completed_by = None;
        }
        v
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    None,
    RemovalRun,
    HistorylessAdd,
}

#[derive(Clone, Debug)]
struct EntryMeta {
    hash: EntryHash,
    log_seq: u64,
    log_head: Head,
    kind: KeyringKind,
}

#[derive(Clone, Debug)]
struct EpochMeta {
    epoch: u32,
    n: u32,
    is_break: bool,
    parent_wrap: Option<ParentWrap>,
}

#[derive(Clone, Debug)]
struct MountKey {
    n: u32,
    key: Arc<KemPublicKey>,
    id: MountKeyId,
}

/// A member's record history: `(entry index, record)`, `None` = removed.
type MemberHistory = Vec<(u32, Option<MemberRecord>)>;

/// The verified state of one space's keyring (E-21.2). Every attribute is kept with the
/// index of the entry that set it, so queries take a prefix length `k` (entries `0..k-1`).
///
/// `Clone` is O(1) in the keyring size (E-21 "cheap enough for the server's per-request
/// copy"): every collection is `Arc`-shared and copied on first write (`Arc::make_mut` in
/// `apply`/`commit`), so a clone that is discarded or applies one entry copies only the
/// collections that entry touches.
#[derive(Clone, Debug)]
pub struct KeyringState {
    confidentiality: Confidentiality,
    space_id: SpaceId,
    owner: AccountId,
    namespace: String,
    min_suite: u8,
    parent: Option<SpaceId>,
    pending: Pending,
    entries: Arc<Vec<EntryMeta>>,
    members: Arc<BTreeMap<MemberId, MemberHistory>>,
    min_chain: Arc<BTreeMap<AccountId, Vec<(u32, u32)>>>,
    epochs: Arc<Vec<EpochMeta>>,
    mounts: Arc<Vec<MountKey>>,
    invites: Arc<BTreeMap<InviteId, InviteInfo>>,
    policies: Arc<Vec<(u32, BTreeMap<String, u32>)>>,
    checkpoints: Arc<Vec<(u32, CheckpointBody)>>,
}

/// Mutation computed by validation, applied infallibly (atomic `apply`).
enum Effect {
    Invite(InviteCreate),
    Cancel(InviteId),
    SetMember(MemberRecord, Option<InviteId>),
    Remove(MemberId),
    Epoch(EpochMeta, Option<MountKey>),
    Policy(BTreeMap<String, u32>),
    Checkpoint(CheckpointBody),
}

fn check_wrap_len(b: &[u8]) -> Result<(), KeyringError> {
    if b.len() == KEM_WRAP_LEN {
        Ok(())
    } else {
        Err(malformed("KEM wrap has the wrong length"))
    }
}

fn check_record_keys(r: &MemberRecord) -> Result<(), KeyringError> {
    if let Some(l) = &r.link {
        KemPublicKey::from_bytes(&l.kem_public).map_err(|_| malformed("invalid link KEM key"))?;
        if let Some(s) = &l.sig_public {
            SigPublicKey::from_bytes(s).map_err(|_| malformed("invalid link signing key"))?;
        }
    }
    Ok(())
}

fn check_parent_wrap_keys(p: &ParentWrap) -> Result<(), KeyringError> {
    check_wrap_len(&p.wrapped)?;
    KemPublicKey::from_bytes(&p.mount_public).map_err(|_| malformed("invalid parent mount key"))?;
    Ok(())
}

/// Crypto-level L1 checks of a body (key parsing, wrap lengths; E-2.6, checked by crypto).
fn check_body_keys(body: &KeyringBody) -> Result<Option<KemPublicKey>, KeyringError> {
    match body {
        KeyringBody::Genesis(g) => {
            for m in &g.members {
                check_record_keys(m)?;
            }
            let k = KemPublicKey::from_bytes(&g.mount_public)
                .map_err(|_| malformed("invalid mount public key"))?;
            Ok(Some(k))
        }
        KeyringBody::Invite(InviteBody::Create(c)) => {
            for w in c.secret.iter().flatten() {
                check_wrap_len(&w.wrapped)?;
            }
            Ok(None)
        }
        KeyringBody::Member(MemberBody::Add(a)) => {
            check_record_keys(&a.record)?;
            for w in &a.wraps {
                check_wrap_len(&w.wrapped)?;
            }
            Ok(None)
        }
        KeyringBody::Member(MemberBody::Change { record }) => {
            check_record_keys(record)?;
            Ok(None)
        }
        KeyringBody::Epoch(b) => {
            for w in &b.wraps {
                check_wrap_len(&w.wrapped)?;
            }
            if let Some(p) = &b.parent_wrap {
                check_parent_wrap_keys(p)?;
            }
            if let Some(History::Bridge {
                wraps, parent_wrap, ..
            }) = &b.history
            {
                for w in wraps {
                    check_wrap_len(&w.wrapped)?;
                }
                if let Some(p) = parent_wrap {
                    check_parent_wrap_keys(p)?;
                }
            }
            match &b.mount_public {
                Some(m) => Ok(Some(
                    KemPublicKey::from_bytes(m)
                        .map_err(|_| malformed("invalid mount public key"))?,
                )),
                None => Ok(None),
            }
        }
        KeyringBody::AccountKey(b) => {
            KemPublicKey::from_bytes(&b.public).map_err(|_| malformed("invalid account key"))?;
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn check_suite(suite: u8, min_suite: u8) -> Result<(), KeyringError> {
    Suite::from_id(suite).map_err(|_| KeyringError::Suite)?;
    if suite < min_suite {
        return Err(KeyringError::Suite);
    }
    Ok(())
}

/// `(key_id, key_gen)` of the genesis signer's own record.
fn genesis_signer_key(g: &GenesisBody, signer: &AccountId) -> Option<(KeyId, u32)> {
    let m = MemberId::from(*signer);
    g.members
        .iter()
        .find(|r| r.member == m)
        .map(|r| (r.key_id, r.key_gen))
}

fn verify_sig(
    entry: &[u8],
    e: &KeyringEntry,
    s: &dyn SignerLookup,
    min_chain_len: u32,
) -> Result<(), KeyringError> {
    let pk = s
        .signer_key(&e.account_id, &e.device_id, min_chain_len)
        .map_err(KeyringError::Signer)?;
    if s.sig_preverified(entry, &pk) {
        return Ok(());
    }
    let sig = Signature::from_bytes(&e.sig).map_err(|_| KeyringError::BadSignature)?;
    pk.verify(KeyringEntry::SIG_CTX, &[&e.signed_body()], &sig)
        .map_err(|_| KeyringError::BadSignature)
}

impl KeyringState {
    /// Decodes `entry` and reports whose device must have signed it, with `L(A, n)`, so
    /// an asynchronous caller can fetch chains before `apply` (client.md C-6.7).
    pub fn signer_requirement(&self, entry: &[u8]) -> Result<SignerRequirement, KeyringError> {
        let e: KeyringEntry = from_slice(entry)?;
        let k = e.n.min(self.len());
        Ok(SignerRequirement {
            account: e.account_id,
            device: e.device_id,
            min_chain_len: self.min_chain_len(&e.account_id, k),
            key: self.key_at(k, &MemberId::from(e.account_id)),
        })
    }

    /// Signer requirement of a genesis entry (`L = 0`).
    pub fn genesis_signer_requirement(entry: &[u8]) -> Result<SignerRequirement, KeyringError> {
        let e: KeyringEntry = from_slice(entry)?;
        let key = match &e.body {
            KeyringBody::Genesis(g) => genesis_signer_key(g, &e.account_id),
            _ => None,
        };
        Ok(SignerRequirement {
            account: e.account_id,
            device: e.device_id,
            min_chain_len: 0,
            key,
        })
    }

    /// The signing key of `device` of `account` for a structure evaluated at keyring prefix
    /// `k` (a batch with `keyring_len = k`, spec 6.5 step 2; a keyring entry `n = k`): the
    /// caller's device-validity policy at `L(account, k)` **and** key holding: the device
    /// must hold the account key named by `account`'s member record at prefix `k`, at that
    /// record's `key_gen` or later (spec 4.2 "Authority", API "Authorization"). A
    /// non-member holds no key the membership names (`KeyNotHeld`). Implementation note
    /// encoding-SEC-1.
    pub fn member_signer_key(
        &self,
        k: u32,
        account: &AccountId,
        device: &DeviceId,
        s: &dyn SignerLookup,
    ) -> Result<SigPublicKey, SignerError> {
        let l = self.min_chain_len(account, k);
        let pk = s.signer_key(account, device, l)?;
        let (key_id, key_gen) = self
            .key_at(k, &MemberId::from(*account))
            .ok_or(SignerError::KeyNotHeld)?;
        s.check_key_held(account, device, &key_id, key_gen, l)?;
        Ok(pk)
    }

    /// Verifies the genesis entry and returns the new state (E-21.2).
    pub fn genesis(
        entry: &[u8],
        s: &dyn SignerLookup,
    ) -> Result<(KeyringState, AppliedEntry), KeyringError> {
        let e: KeyringEntry = from_slice(entry)?;
        let KeyringBody::Genesis(g) = &e.body else {
            return Err(KeyringError::Stale { expected_n: 0 });
        };
        let mount = check_body_keys(&e.body)?.ok_or(malformed("missing mount key"))?;
        check_suite(g.min_suite, 0)?;
        check_suite(e.suite, g.min_suite)?;
        verify_sig(entry, &e, s, 0)?;
        // Who may sign genesis (E-6.4): the owner or a genesis member with role admin.
        let signer = MemberId::from(e.account_id);
        let ok = g
            .members
            .iter()
            .any(|m| m.member == signer && m.role.is_admin());
        if !ok {
            return Err(KeyringError::NotAdmin);
        }
        // Key holding (spec 4.2 "Authority"; implementation note encoding-SEC-1).
        let (key_id, key_gen) =
            genesis_signer_key(g, &e.account_id).ok_or(KeyringError::NotAdmin)?;
        s.check_key_held(&e.account_id, &e.device_id, &key_id, key_gen, 0)
            .map_err(KeyringError::Signer)?;
        let owner = g
            .owner()
            .map(|o| AccountId::from(o.member))
            .ok_or(malformed("no owner"))?;
        let space_id = ids::space_id_of_bytes(entry);
        let hash = ids::keyring_entry_hash(entry);
        let mut members = BTreeMap::new();
        let mut min_chain = BTreeMap::new();
        for m in &g.members {
            members.insert(m.member, vec![(0u32, Some(m.clone()))]);
            if m.kind.is_account() {
                min_chain.insert(AccountId::from(m.member), vec![(0u32, m.chain_len)]);
            }
        }
        let mount_id = ids::mount_key_id(&g.mount_public);
        let st = KeyringState {
            confidentiality: g.confidentiality,
            space_id,
            owner,
            namespace: g.namespace.clone(),
            min_suite: g.min_suite,
            parent: g.parent,
            pending: Pending::None,
            entries: Arc::new(vec![EntryMeta {
                hash,
                log_seq: 0,
                log_head: HEAD_0,
                kind: KeyringKind::Genesis,
            }]),
            members: Arc::new(members),
            min_chain: Arc::new(min_chain),
            epochs: Arc::default(),
            mounts: Arc::new(vec![MountKey {
                n: 0,
                key: Arc::new(mount),
                id: mount_id,
            }]),
            invites: Arc::default(),
            policies: Arc::default(),
            checkpoints: Arc::default(),
        };
        let applied = AppliedEntry {
            n: 0,
            hash,
            account_id: e.account_id,
            device_id: e.device_id,
            log_seq: 0,
            log_head: HEAD_0,
            applied: Applied::Genesis {
                space_id,
                owner,
                namespace: g.namespace.clone(),
                min_suite: g.min_suite,
                parent: g.parent,
                members: g.members.clone(),
            },
        };
        Ok((st, applied))
    }

    /// Verifies and applies entry `n = len` (E-21.2). Atomic: on `Err` the state is
    /// unchanged.
    pub fn apply(
        &mut self,
        entry: &[u8],
        s: &dyn SignerLookup,
    ) -> Result<AppliedEntry, KeyringError> {
        // L1
        let e: KeyringEntry = from_slice(entry)?;
        if e.n == 0 {
            return Err(KeyringError::Stale {
                expected_n: self.len(),
            });
        }
        let new_mount = check_body_keys(&e.body)?;
        // Position
        if e.n != self.len() || e.prev.0 != self.head_hash().0 {
            return Err(KeyringError::Stale {
                expected_n: self.len(),
            });
        }
        if e.space_id != self.space_id {
            return Err(KeyringError::WrongSpace);
        }
        check_suite(e.suite, self.min_suite)?;
        let n = e.n;
        let l = self.min_chain_len(&e.account_id, n);
        verify_sig(entry, &e, s, l)?;
        self.who_may_sign(&e)?;
        // Key holding at prefix n (spec 4.2 "Authority"; implementation note encoding-SEC-1).
        // who_may_sign guarantees a record for every kind that reaches here.
        let (key_id, key_gen) = self
            .key_at(n, &MemberId::from(e.account_id))
            .ok_or(KeyringError::NotAdmin)?;
        s.check_key_held(&e.account_id, &e.device_id, &key_id, key_gen, l)
            .map_err(KeyringError::Signer)?;
        let (effect, applied) = self.rules(&e, new_mount)?;
        let hash = ids::keyring_entry_hash(entry);
        self.commit(effect, n, &e);
        Arc::make_mut(&mut self.entries).push(EntryMeta {
            hash,
            log_seq: e.log_seq,
            log_head: e.log_head,
            kind: e.kind(),
        });
        Ok(AppliedEntry {
            n,
            hash,
            account_id: e.account_id,
            device_id: e.device_id,
            log_seq: e.log_seq,
            log_head: e.log_head,
            applied,
        })
    }

    /// Spec 7.3 who-may-sign: admin or owner (direct or inherited) as of prefix `n`;
    /// `checkpoint` by a checkpointer; `account-key` by the member it concerns.
    fn who_may_sign(&self, e: &KeyringEntry) -> Result<(), KeyringError> {
        let k = e.n;
        let signer = MemberId::from(e.account_id);
        let ok = match e.kind() {
            KeyringKind::Genesis => false,
            KeyringKind::Checkpoint => self.is_checkpointer_at(k, &signer),
            KeyringKind::AccountKey => self
                .member_at(k, &signer)
                .is_some_and(|r| r.kind.is_account()),
            _ => self.role_at(k, &signer).is_some_and(Role::is_admin),
        };
        if ok {
            Ok(())
        } else {
            Err(KeyringError::NotAdmin)
        }
    }

    fn rules(
        &self,
        e: &KeyringEntry,
        new_mount: Option<KemPublicKey>,
    ) -> Result<(Effect, Applied), KeyringError> {
        let n = e.n;
        // Log anchors never go backwards (client.md C-8.2; server S-9.3 step 6.2b).
        let last = &self.entries[self.entries.len() - 1];
        if e.log_seq < last.log_seq || (e.log_seq == last.log_seq && e.log_head != last.log_head) {
            return Err(rule("log anchor goes backwards"));
        }
        // Entry 1 is epoch 0 (API "first two keyring entries").
        let is_epoch0 = matches!(&e.body, KeyringBody::Epoch(b) if b.epoch == 0);
        if (n == 1) != is_epoch0 {
            return Err(rule("entry 1 must be epoch 0, and epoch 0 only entry 1"));
        }
        // Adjacency (E-6.4, E-2.9 item 2; history-less adds, E-17 issue 44).
        match self.pending {
            Pending::None => {}
            Pending::RemovalRun => {
                if !matches!(
                    &e.body,
                    KeyringBody::Epoch(_) | KeyringBody::Member(MemberBody::Remove { .. })
                ) {
                    return Err(rule("a removal run must be followed by an epoch entry"));
                }
            }
            Pending::HistorylessAdd => {
                if !matches!(&e.body, KeyringBody::Epoch(_)) {
                    return Err(rule(
                        "a history-less add must be followed by its epoch entry",
                    ));
                }
            }
        }
        match &e.body {
            KeyringBody::Genesis(_) => Err(rule("genesis only at n = 0")),
            KeyringBody::Invite(InviteBody::Create(c)) => {
                if self.invites.contains_key(&c.invite_id) {
                    return Err(rule("invite_id already used in this keyring"));
                }
                Ok((
                    Effect::Invite(c.clone()),
                    Applied::InviteCreate {
                        invite_id: c.invite_id,
                        email: c.email.clone(),
                        role: c.role,
                        with_history: c.with_history,
                        expires: c.expires,
                        has_secret: c.secret.is_some(),
                    },
                ))
            }
            KeyringBody::Invite(InviteBody::Cancel { invite_id }) => {
                let inv = self
                    .invites
                    .get(invite_id)
                    .ok_or(rule("cancel of an unknown invite"))?;
                if !inv.is_open() {
                    return Err(rule("invite already cancelled or completed"));
                }
                Ok((
                    Effect::Cancel(*invite_id),
                    Applied::InviteCancel {
                        invite_id: *invite_id,
                    },
                ))
            }
            KeyringBody::Member(MemberBody::Add(a)) => {
                if a.record.kind == MemberKind::Server
                    && (self.confidentiality != Confidentiality::Plaintext
                        || self.parent.is_some()
                        || e.account_id != self.owner
                        || a.invite_id.is_some()
                        || a.wraps.is_empty())
                {
                    return Err(rule(
                        "only the owner can share a plaintext root with the server",
                    ));
                }
                self.rule_member_add(a, n)
            }
            KeyringBody::Member(MemberBody::Remove { member }) => {
                let before = self
                    .current_member(member)
                    .ok_or(rule("removal of a non-member"))?;
                if before.kind == MemberKind::Server && e.account_id != self.owner {
                    return Err(rule("only the owner can revoke server access"));
                }
                if before.role == Role::Owner {
                    return Err(rule("the owner cannot be removed"));
                }
                self.check_inherited_signer(before, e)?;
                Ok((
                    Effect::Remove(*member),
                    Applied::MemberRemove {
                        before: before.clone(),
                    },
                ))
            }
            KeyringBody::Member(MemberBody::Change { record }) => {
                let before = self
                    .current_member(&record.member)
                    .ok_or(rule("change of a non-member"))?;
                if before.kind == MemberKind::Server
                    && (e.account_id != self.owner || before.key_id != record.key_id)
                {
                    return Err(rule(
                        "only the owner can change the server role, keeping its key",
                    ));
                }
                if before.kind != record.kind {
                    return Err(rule("a change keeps the member kind"));
                }
                if before.inherited != record.inherited {
                    return Err(rule("a change keeps the inherited flag (E-6.4)"));
                }
                if (before.role == Role::Owner) != (record.role == Role::Owner) {
                    return Err(rule("the owner role cannot be granted or taken"));
                }
                self.check_inherited_signer(before, e)?;
                Ok((
                    Effect::SetMember(record.clone(), None),
                    Applied::MemberChange {
                        before: before.clone(),
                        after: record.clone(),
                    },
                ))
            }
            KeyringBody::Epoch(b) => self.rule_epoch(b, n, new_mount),
            KeyringBody::AccountKey(b) => {
                let signer = MemberId::from(e.account_id);
                let before = self
                    .current_member(&signer)
                    .ok_or(rule("account-key by a non-member"))?;
                let mut after = before.clone();
                after.key_id = b.key_id;
                after.key_gen = b.key_gen;
                after.chain_len = b.chain_len;
                Ok((
                    Effect::SetMember(after, None),
                    Applied::AccountKey {
                        account_id: e.account_id,
                        key_id: b.key_id,
                        key_gen: b.key_gen,
                        chain_len: b.chain_len,
                    },
                ))
            }
            KeyringBody::Policy(p) => Ok((
                Effect::Policy(p.min_engine.clone()),
                Applied::Policy {
                    min_engine: p.min_engine.clone(),
                },
            )),
            KeyringBody::Checkpoint(c) => {
                if c.seq > e.log_seq {
                    return Err(rule("checkpoint seq is beyond the entry's log anchor"));
                }
                if c.seq == e.log_seq && c.head != e.log_head {
                    return Err(rule("checkpoint head differs from the log anchor"));
                }
                if c.seq == 0 && c.head != HEAD_0 {
                    return Err(rule("checkpoint at seq 0 must have HEAD_0"));
                }
                Ok((
                    Effect::Checkpoint(c.clone()),
                    Applied::Checkpoint(c.clone()),
                ))
            }
        }
    }

    /// Spec 7.5 "The parent's admins are inherited admins of S′ and cannot be removed
    /// there": a removal or change of an **inherited** record only mirrors a change in an
    /// ancestor (server.md S-9.3.2), so it must be signed by an account that is itself an
    /// inherited admin of this space, or its owner, as of entry n-1. A direct admin of this
    /// space alone (who may not be an admin of the parent) cannot remove or demote
    /// inherited members. Deterministic and local, so every client checks it (spec 7.3
    /// "Clients MUST verify the whole keyring"). Implementation note encoding-SEC-4.
    fn check_inherited_signer(
        &self,
        before: &MemberRecord,
        e: &KeyringEntry,
    ) -> Result<(), KeyringError> {
        if !before.inherited {
            return Ok(());
        }
        if e.account_id == self.owner {
            return Ok(());
        }
        let signer = self.current_member(&MemberId::from(e.account_id));
        if signer.is_some_and(|r| r.inherited && r.role.is_admin()) {
            Ok(())
        } else {
            Err(rule(
                "an inherited member is removed or changed only by an inherited admin or the owner (spec 7.5)",
            ))
        }
    }

    /// E-6.4 `MemberAdd` classification by `wraps` (E-17 issue 44; E-2.9 item 6).
    fn rule_member_add(
        &self,
        a: &super::MemberAdd,
        n: u32,
    ) -> Result<(Effect, Applied), KeyringError> {
        let r = &a.record;
        if self.current_member(&r.member).is_some() {
            return Err(rule("already a member"));
        }
        if r.inherited {
            if self.parent.is_none() {
                return Err(rule("inherited members exist only in mounted spaces"));
            }
            if !a.wraps.is_empty() || a.invite_id.is_some() {
                return Err(rule("an inherited add has no wraps and no invite"));
            }
        } else {
            let cur = self
                .current_epoch()
                .ok_or(rule("member add before epoch 0"))?;
            if a.wraps.is_empty() {
                // history-less
                if r.first_epoch != cur + 1 {
                    return Err(rule("a history-less add has first_epoch = next epoch"));
                }
            } else {
                if !a
                    .wraps
                    .iter()
                    .any(|w| w.r#type == WrapType::Sek && w.epoch == cur)
                {
                    return Err(rule(
                        "a with-history add needs the current epoch's sek wrap",
                    ));
                }
                for w in &a.wraps {
                    if w.epoch > cur {
                        return Err(rule("key wrap for a future epoch"));
                    }
                    if w.r#type == WrapType::Bridge
                        && !self
                            .epochs
                            .get(w.epoch as usize)
                            .is_some_and(|m| m.is_break)
                    {
                        return Err(rule("bridge wrap for an epoch without a history break"));
                    }
                }
            }
            if let Some(id) = &a.invite_id {
                let inv = self
                    .invites
                    .get(id)
                    .ok_or(rule("add names an unknown invite"))?
                    .at(n);
                if !inv.is_open() {
                    return Err(rule("add names a cancelled or completed invite"));
                }
                if r.kind != MemberKind::Person {
                    return Err(rule("invitations add persons"));
                }
                if r.role != inv.invite.role {
                    return Err(rule("added role differs from the invite"));
                }
                if a.wraps.is_empty() == inv.invite.with_history {
                    return Err(rule("wraps = [] iff the invite has with_history = false"));
                }
            }
        }
        Ok((
            Effect::SetMember(r.clone(), a.invite_id),
            Applied::MemberAdd {
                record: r.clone(),
                invite_id: a.invite_id,
            },
        ))
    }

    /// E-6.4 epoch rules (E-2.9 items 2-5).
    fn rule_epoch(
        &self,
        b: &EpochBody,
        n: u32,
        new_mount: Option<KemPublicKey>,
    ) -> Result<(Effect, Applied), KeyringError> {
        let expected = match self.epochs.last() {
            None => 0,
            Some(m) => m.epoch.checked_add(1).ok_or(rule("epoch overflow"))?,
        };
        if b.epoch != expected {
            return Err(rule("epoch numbers must be consecutive"));
        }
        // Recipients: exactly the non-inherited members, with their current key (K5).
        let want: Vec<(MemberId, KeyId, u32)> = self
            .members
            .iter()
            .filter_map(|(m, h)| h.last().and_then(|(_, r)| r.as_ref()).map(|r| (m, r)))
            .filter(|(_, r)| !r.inherited)
            .map(|(m, r)| (*m, r.key_id, r.key_gen))
            .collect();
        let got: Vec<(MemberId, KeyId, u32)> = b
            .wraps
            .iter()
            .map(|w| (w.member, w.key_id, w.key_gen))
            .collect();
        if want != got {
            return Err(rule(
                "epoch wraps must cover exactly the non-inherited members with their current keys",
            ));
        }
        let mounted = self.parent.is_some();
        if b.parent_wrap.is_some() != mounted {
            return Err(rule("parent_wrap is non-null iff the space has a parent"));
        }
        let mut bridge_recipients = Vec::new();
        let mut bridge_parent = None;
        if let Some(History::Bridge {
            wraps, parent_wrap, ..
        }) = &b.history
        {
            let want: Vec<(MemberId, KeyId, u32)> = self
                .members
                .iter()
                .filter_map(|(m, h)| h.last().and_then(|(_, r)| r.as_ref()).map(|r| (m, r)))
                .filter(|(_, r)| !r.inherited && r.first_epoch < b.epoch)
                .map(|(m, r)| (*m, r.key_id, r.key_gen))
                .collect();
            let got: Vec<(MemberId, KeyId, u32)> = wraps
                .iter()
                .map(|w| (w.member, w.key_id, w.key_gen))
                .collect();
            if want != got {
                return Err(rule(
                    "bridge wraps must cover exactly the non-inherited pre-break members",
                ));
            }
            if parent_wrap.is_some() != mounted {
                return Err(rule(
                    "bridge parent_wrap is non-null iff the space has a parent",
                ));
            }
            if let Some(p) = parent_wrap {
                let prev = self
                    .epochs
                    .last()
                    .and_then(|m| m.parent_wrap.as_ref())
                    .ok_or(rule("bridge parent_wrap without a previous parent_wrap"))?;
                if prev.mount_public != p.mount_public {
                    return Err(rule(
                        "bridge parent_wrap must target epoch e-1's parent mount key (E-6.4)",
                    ));
                }
                bridge_parent = Some(p.mount_key_id);
            }
            bridge_recipients = wraps.iter().map(|w| w.member).collect();
        }
        let is_break = b.is_break();
        if self.pending == Pending::HistorylessAdd && !is_break {
            return Err(rule(
                "the epoch after a history-less add must be a history break",
            ));
        }
        if (is_break || self.pending == Pending::RemovalRun) && b.mount_public.is_none() {
            return Err(rule(
                "an epoch with a bridge or ending a removal run needs a new mount_public",
            ));
        }
        let mount = match (&b.mount_public, new_mount) {
            (Some(bytes), Some(key)) => Some(MountKey {
                n,
                key: Arc::new(key),
                id: ids::mount_key_id(bytes),
            }),
            _ => None,
        };
        let meta = EpochMeta {
            epoch: b.epoch,
            n,
            is_break,
            parent_wrap: b.parent_wrap.clone(),
        };
        let applied = Applied::Epoch {
            epoch: b.epoch,
            recipients: b.wraps.iter().map(|w| w.member).collect(),
            history_break: is_break,
            bridge_recipients,
            mount_rotated: b.mount_public.is_some(),
            parent_mount_key_id: b.parent_wrap.as_ref().map(|p| p.mount_key_id),
            bridge_parent_mount_key_id: bridge_parent,
        };
        Ok((Effect::Epoch(meta, mount), applied))
    }

    fn commit(&mut self, effect: Effect, n: u32, e: &KeyringEntry) {
        let mut pending = Pending::None;
        match effect {
            Effect::Invite(c) => {
                Arc::make_mut(&mut self.invites).insert(
                    c.invite_id,
                    InviteInfo {
                        invite: c,
                        n,
                        cancelled_n: None,
                        completed_n: None,
                        completed_by: None,
                    },
                );
            }
            Effect::Cancel(id) => {
                if let Some(i) = Arc::make_mut(&mut self.invites).get_mut(&id) {
                    i.cancelled_n = Some(n);
                }
            }
            Effect::SetMember(r, invite) => {
                if let KeyringBody::Member(MemberBody::Add(a)) = &e.body
                    && !a.record.inherited
                    && a.wraps.is_empty()
                {
                    pending = Pending::HistorylessAdd;
                }
                if let Some(id) = invite
                    && let Some(i) = Arc::make_mut(&mut self.invites).get_mut(&id)
                {
                    i.completed_n = Some(n);
                    i.completed_by = Some(r.member);
                }
                if r.kind.is_account() {
                    Arc::make_mut(&mut self.min_chain)
                        .entry(AccountId::from(r.member))
                        .or_default()
                        .push((n, r.chain_len));
                }
                Arc::make_mut(&mut self.members)
                    .entry(r.member)
                    .or_default()
                    .push((n, Some(r)));
            }
            Effect::Remove(m) => {
                pending = Pending::RemovalRun;
                Arc::make_mut(&mut self.members)
                    .entry(m)
                    .or_default()
                    .push((n, None));
            }
            Effect::Epoch(meta, mount) => {
                Arc::make_mut(&mut self.epochs).push(meta);
                if let Some(m) = mount {
                    Arc::make_mut(&mut self.mounts).push(m);
                }
            }
            Effect::Policy(p) => Arc::make_mut(&mut self.policies).push((n, p)),
            Effect::Checkpoint(c) => Arc::make_mut(&mut self.checkpoints).push((n, c)),
        }
        self.pending = pending;
    }

    fn current_member(&self, m: &MemberId) -> Option<&MemberRecord> {
        self.members
            .get(m)
            .and_then(|h| h.last())
            .and_then(|(_, r)| r.as_ref())
    }

    // ---------------------------------------------------------------- identity, position

    /// Whether a removal run or a history-less `MemberAdd` awaits its epoch (E-21.2).
    pub fn pending_epoch(&self) -> bool {
        self.pending != Pending::None
    }

    /// The derived space ID.
    pub fn space_id(&self) -> SpaceId {
        self.space_id
    }

    /// Number of entries.
    pub fn len(&self) -> u32 {
        self.entries.len() as u32
    }

    /// Always false (genesis exists).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Hash of the newest entry.
    pub fn head_hash(&self) -> EntryHash {
        self.entries[self.entries.len() - 1].hash
    }

    /// Hash of entry `n` (panics never; returns the zero hash for an index past the end).
    pub fn hash_at(&self, n: u32) -> EntryHash {
        self.entries
            .get(n as usize)
            .map(|e| e.hash)
            .unwrap_or_default()
    }

    /// `(log_seq, log_head)` of entry `n` (`(0, HEAD_0)` past the end).
    pub fn log_anchor(&self, n: u32) -> (u64, Head) {
        self.entries
            .get(n as usize)
            .map(|e| (e.log_seq, e.log_head))
            .unwrap_or((0, HEAD_0))
    }

    /// Kind of entry `n`.
    pub fn kind_at(&self, n: u32) -> Option<KeyringKind> {
        self.entries.get(n as usize).map(|e| e.kind)
    }

    /// The pin of the newest entry (spec 7.3).
    pub fn pin(&self) -> Pin {
        Pin {
            n: self.len() - 1,
            hash: self.head_hash(),
        }
    }

    /// Whether this keyring extends `pin` (spec 7.3).
    pub fn extends(&self, pin: &Pin) -> Result<(), PinError> {
        pin.check(self.len(), |i| self.entries.get(i as usize).map(|e| e.hash))
    }

    /// The owner account.
    pub fn owner(&self) -> AccountId {
        self.owner
    }

    /// Namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Authenticated content profile, fixed by the space ID.
    pub fn confidentiality(&self) -> Confidentiality {
        self.confidentiality
    }

    /// Minimum suite.
    pub fn min_suite(&self) -> u8 {
        self.min_suite
    }

    /// Parent space.
    pub fn parent(&self) -> Option<SpaceId> {
        self.parent
    }

    // ---------------------------------------------------------------- membership at prefix k

    /// The record of `m` as of prefix `k`.
    pub fn member_at(&self, k: u32, m: &MemberId) -> Option<&MemberRecord> {
        self.members
            .get(m)?
            .iter()
            .rev()
            .find(|(n, _)| *n < k)
            .and_then(|(_, r)| r.as_ref())
    }

    /// The owner-authorized server audience at a verified prefix. This
    /// never turns a nonmember into a signer of the keyring itself.
    pub fn server_access_at(&self, k: u32) -> Option<&MemberRecord> {
        self.member_at(k, &super::SERVER_MEMBER).filter(|m| {
            m.kind == MemberKind::Server
                && self.parent.is_none()
                && self.confidentiality == Confidentiality::Plaintext
        })
    }

    /// Every member as of prefix `k`, ordered by member ID.
    pub fn members_at(&self, k: u32) -> impl Iterator<Item = &MemberRecord> {
        self.members.values().filter_map(move |h| {
            h.iter()
                .rev()
                .find(|(n, _)| *n < k)
                .and_then(|(_, r)| r.as_ref())
        })
    }

    /// Role of `m` as of prefix `k` (direct or inherited; `Owner` for the owner).
    pub fn role_at(&self, k: u32, m: &MemberId) -> Option<Role> {
        self.member_at(k, m).map(|r| r.role)
    }

    /// Checkpointer as of prefix `k` (spec 7.2: admins hold it, or the flag).
    pub fn is_checkpointer_at(&self, k: u32, m: &MemberId) -> bool {
        self.member_at(k, m)
            .is_some_and(|r| r.checkpointer || r.role.is_admin())
    }

    /// `(key_id, key_gen)` the space keys are wrapped to, as of prefix `k`.
    pub fn key_at(&self, k: u32, m: &MemberId) -> Option<(KeyId, u32)> {
        self.member_at(k, m).map(|r| (r.key_id, r.key_gen))
    }

    /// `L(A, k)` (E-6.2): the `chain_len` of the newest genesis record, add, change or
    /// `account-key` entry for `A` among entries `0..k-1`; 0 if none.
    pub fn min_chain_len(&self, a: &AccountId, k: u32) -> u32 {
        self.min_chain
            .get(a)
            .and_then(|h| h.iter().rev().find(|(n, _)| *n < k))
            .map(|(_, c)| *c)
            .unwrap_or(0)
    }

    // ---------------------------------------------------------------- epochs and mount keys

    /// The newest epoch among entries `0..k-1`: `(epoch, entry n)`.
    pub fn epoch_at(&self, k: u32) -> Option<(u32, u32)> {
        self.epochs
            .iter()
            .rev()
            .find(|m| m.n < k)
            .map(|m| (m.epoch, m.n))
    }

    /// The current epoch.
    pub fn current_epoch(&self) -> Option<u32> {
        self.epochs.last().map(|m| m.epoch)
    }

    /// Index of the entry of epoch `e`.
    pub fn epoch_entry(&self, e: u32) -> Option<u32> {
        self.epochs.get(e as usize).map(|m| m.n)
    }

    /// Whether epoch `e` is a history break.
    pub fn is_history_break(&self, e: u32) -> bool {
        self.epochs.get(e as usize).is_some_and(|m| m.is_break)
    }

    /// The mount public key current as of prefix `k` and its ID (E-6.5).
    pub fn mount_public_at(&self, k: u32) -> (&KemPublicKey, MountKeyId) {
        let m = self
            .mounts
            .iter()
            .rev()
            .find(|m| m.n < k)
            .unwrap_or(&self.mounts[0]);
        (m.key.as_ref(), m.id)
    }

    /// Every mount key with the index of the entry that introduced it (genesis first).
    pub fn mount_keys(&self) -> impl Iterator<Item = (u32, &KemPublicKey, MountKeyId)> {
        self.mounts.iter().map(|m| (m.n, m.key.as_ref(), m.id))
    }

    /// The newest `EpochBody.parent_wrap` among entries `0..k-1` (E-6.5).
    pub fn parent_mount_at(&self, k: u32) -> Option<&ParentWrap> {
        self.epochs
            .iter()
            .rev()
            .filter(|m| m.n < k)
            .find_map(|m| m.parent_wrap.as_ref())
    }

    // ---------------------------------------------------------------- invites, policy, checkpoints

    /// An invitation as of prefix `k`.
    pub fn invite_at(&self, k: u32, id: &InviteId) -> Option<InviteInfo> {
        self.invites.get(id).filter(|i| i.n < k).map(|i| i.at(k))
    }

    /// Invitations still open at the current head. Check expiry against the
    /// caller's clock. Borrow the records so a periodic check need not copy wraps.
    pub fn open_invites(&self) -> impl Iterator<Item = &InviteInfo> {
        self.invites.values().filter(|info| info.is_open())
    }

    /// Every invitation as of prefix `k`.
    pub fn invites_at(&self, k: u32) -> impl Iterator<Item = InviteInfo> + '_ {
        self.invites
            .values()
            .filter(move |i| i.n < k)
            .map(move |i| i.at(k))
    }

    /// `V` of E-9.2: `min_engine[engine]` of the newest policy entry with index `< k`, or 1.
    pub fn min_engine_at(&self, k: u32, engine: &str) -> u32 {
        self.policies
            .iter()
            .rev()
            .find(|(n, _)| *n < k)
            .and_then(|(_, p)| p.get(engine).copied())
            .unwrap_or(1)
    }

    /// Complete current policy for a read-modify-write. A policy entry
    /// replaces the map, including engines unknown to the current client.
    pub fn current_policy(&self) -> super::PolicyBody {
        super::PolicyBody {
            min_engine: self
                .policies
                .last()
                .map(|(_, p)| p.clone())
                .unwrap_or_default(),
        }
    }

    /// Every checkpoint entry `(n, body)`.
    pub fn checkpoints(&self) -> impl Iterator<Item = (u32, &CheckpointBody)> {
        self.checkpoints.iter().map(|(n, c)| (*n, c))
    }

    // ---------------------------------------------------------------- batch authority

    /// Spec 6.5 step 3 (and the role part of 6.4 step 2): `1 <= keyring_len <= len`, and the
    /// batch's account is a writer, admin or owner at prefix `keyring_len`.
    pub fn check_batch_author(&self, b: &Batch) -> Result<(), BatchError> {
        if b.keyring_len == 0 || b.keyring_len > self.len() {
            return Err(BatchError::KeyringAhead {
                keyring_len: b.keyring_len,
            });
        }
        let m = MemberId::from(b.account_id);
        match self.member_at(b.keyring_len, &m) {
            Some(r) if r.role.can_write() => Ok(()),
            _ => Err(BatchError::NotWriter),
        }
    }

    /// Check an edit using its verified personal account chain. Explicit
    /// records take precedence, including deliberate read-only grants.
    /// Callers must also check the device signature and device validity.
    pub fn check_batch_author_for(
        &self,
        b: &Batch,
        chain: &AccountState,
    ) -> Result<(), BatchError> {
        match self.check_batch_author(b) {
            Err(BatchError::NotWriter)
                if self
                    .member_at(b.keyring_len, &MemberId::from(b.account_id))
                    .is_none()
                    && self
                        .server_access_at(b.keyring_len)
                        .is_some_and(|m| m.role == Role::Writer)
                    && chain.account_id() == b.account_id
                    && chain.held_server_share_key(&b.device_id) =>
            {
                Ok(())
            }
            other => other,
        }
    }

    // ---------------------------------------------------------------- snapshot

    /// FS-CBOR `[format: 1, len, head_hash, ...]` (E-21).
    pub fn to_snapshot(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(17);
        e.u64(SNAPSHOT_FORMAT);
        e.u64(u64::from(self.len()));
        self.head_hash().encode(&mut e);
        self.space_id.encode(&mut e);
        self.owner.encode(&mut e);
        e.text(&self.namespace);
        e.u64(u64::from(self.min_suite));
        self.parent.encode(&mut e);
        e.u64(match self.pending {
            Pending::None => 0,
            Pending::RemovalRun => 1,
            Pending::HistorylessAdd => 2,
        });
        e.array(self.entries.len());
        for m in self.entries.iter() {
            e.array(4);
            m.hash.encode(&mut e);
            e.u64(m.log_seq);
            m.log_head.encode(&mut e);
            e.u64(m.kind as u64);
        }
        e.array(self.members.len());
        for (id, h) in self.members.iter() {
            e.array(2);
            id.encode(&mut e);
            e.array(h.len());
            for (n, r) in h {
                e.array(2);
                e.u64(u64::from(*n));
                r.encode(&mut e);
            }
        }
        e.array(self.min_chain.len());
        for (a, h) in self.min_chain.iter() {
            e.array(2);
            a.encode(&mut e);
            e.array(h.len());
            for (n, c) in h {
                e.array(2);
                e.u64(u64::from(*n));
                e.u64(u64::from(*c));
            }
        }
        e.array(self.epochs.len());
        for m in self.epochs.iter() {
            e.array(4);
            e.u64(u64::from(m.epoch));
            e.u64(u64::from(m.n));
            e.bool(m.is_break);
            m.parent_wrap.encode(&mut e);
        }
        e.array(self.mounts.len());
        for m in self.mounts.iter() {
            e.array(2);
            e.u64(u64::from(m.n));
            e.bytes(m.key.as_bytes());
        }
        e.array(self.invites.len());
        for i in self.invites.values() {
            e.array(5);
            InviteBody::Create(i.invite.clone()).encode(&mut e);
            e.u64(u64::from(i.n));
            i.cancelled_n.encode(&mut e);
            i.completed_n.encode(&mut e);
            i.completed_by.encode(&mut e);
        }
        e.array(self.policies.len());
        for (n, p) in self.policies.iter() {
            e.array(2);
            e.u64(u64::from(*n));
            super::PolicyBody {
                min_engine: p.clone(),
            }
            .encode(&mut e);
        }
        e.array(self.checkpoints.len());
        for (n, c) in self.checkpoints.iter() {
            e.array(2);
            e.u64(u64::from(*n));
            c.encode(&mut e);
        }
        // Legacy snapshots end with null. Old readers reject any other value.
        match self.confidentiality {
            Confidentiality::E2ee => e.null(),
            Confidentiality::Plaintext => e.text("plaintext"),
        }
        e.into_vec()
    }

    /// Restores a snapshot written by [`to_snapshot`](Self::to_snapshot). Callers check
    /// `len()` and `head_hash()` against their stored rows before trusting it.
    pub fn from_snapshot(b: &[u8]) -> DResult<Self> {
        let mut d = Decoder::new(b);
        d.array_of(17)?;
        if d.u64()? != SNAPSHOT_FORMAT {
            return Err(DecodeError::Invalid("unknown snapshot format"));
        }
        let len = d.u32()?;
        let head: EntryHash = d.decode()?;
        let space_id = d.decode()?;
        let owner = d.decode()?;
        let namespace = d.text()?.to_string();
        let min_suite = d.u8()?;
        let parent = d.decode()?;
        let pending = match d.u64()? {
            0 => Pending::None,
            1 => Pending::RemovalRun,
            2 => Pending::HistorylessAdd,
            _ => return Err(DecodeError::Invalid("snapshot pending")),
        };
        let mut entries = Vec::new();
        for _ in 0..d.array()? {
            d.array_of(4)?;
            let hash = d.decode()?;
            let log_seq = d.u64()?;
            let log_head = d.decode()?;
            let kind =
                KeyringKind::from_u8(d.u8()?).ok_or(DecodeError::Invalid("snapshot kind"))?;
            entries.push(EntryMeta {
                hash,
                log_seq,
                log_head,
                kind,
            });
        }
        let mut members = BTreeMap::new();
        for _ in 0..d.array()? {
            d.array_of(2)?;
            let id: MemberId = d.decode()?;
            let mut h = Vec::new();
            for _ in 0..d.array()? {
                d.array_of(2)?;
                let n = d.u32()?;
                h.push((n, d.decode::<Option<MemberRecord>>()?));
            }
            members.insert(id, h);
        }
        let mut min_chain = BTreeMap::new();
        for _ in 0..d.array()? {
            d.array_of(2)?;
            let a: AccountId = d.decode()?;
            let mut h = Vec::new();
            for _ in 0..d.array()? {
                d.array_of(2)?;
                h.push((d.u32()?, d.u32()?));
            }
            min_chain.insert(a, h);
        }
        let mut epochs = Vec::new();
        for _ in 0..d.array()? {
            d.array_of(4)?;
            epochs.push(EpochMeta {
                epoch: d.u32()?,
                n: d.u32()?,
                is_break: d.bool()?,
                parent_wrap: d.decode()?,
            });
        }
        let mut mounts = Vec::new();
        for _ in 0..d.array()? {
            d.array_of(2)?;
            let n = d.u32()?;
            let bytes = d.bytes()?;
            let key = KemPublicKey::from_bytes(bytes)
                .map_err(|_| DecodeError::Invalid("snapshot mount key"))?;
            mounts.push(MountKey {
                n,
                key: Arc::new(key),
                id: ids::mount_key_id(bytes),
            });
        }
        let mut invites = BTreeMap::new();
        for _ in 0..d.array()? {
            d.array_of(5)?;
            let InviteBody::Create(invite) = InviteBody::decode(&mut d)? else {
                return Err(DecodeError::Invalid("snapshot invite"));
            };
            let info = InviteInfo {
                n: d.u32()?,
                cancelled_n: d.decode()?,
                completed_n: d.decode()?,
                completed_by: d.decode()?,
                invite,
            };
            invites.insert(info.invite.invite_id, info);
        }
        let mut policies = Vec::new();
        for _ in 0..d.array()? {
            d.array_of(2)?;
            let n = d.u32()?;
            policies.push((n, super::PolicyBody::decode(&mut d)?.min_engine));
        }
        let mut checkpoints = Vec::new();
        for _ in 0..d.array()? {
            d.array_of(2)?;
            let n = d.u32()?;
            checkpoints.push((n, CheckpointBody::decode(&mut d)?));
        }
        let confidentiality = if d.peek_null()? {
            d.null()?;
            Confidentiality::E2ee
        } else if d.text()? == "plaintext" {
            Confidentiality::Plaintext
        } else {
            return Err(DecodeError::Invalid("unknown snapshot confidentiality"));
        };
        d.finish()?;
        if entries.is_empty()
            || entries.len() != len as usize
            || entries[entries.len() - 1].hash != head
            || mounts.is_empty()
        {
            return Err(DecodeError::Invalid("inconsistent snapshot"));
        }
        Ok(KeyringState {
            confidentiality,
            space_id,
            owner,
            namespace,
            min_suite,
            parent,
            pending,
            entries: Arc::new(entries),
            members: Arc::new(members),
            min_chain: Arc::new(min_chain),
            epochs: Arc::new(epochs),
            mounts: Arc::new(mounts),
            invites: Arc::new(invites),
            policies: Arc::new(policies),
            checkpoints: Arc::new(checkpoints),
        })
    }
}

/// Why an account-key reference fails (E-6.2, E-2.9 item 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KeyRefError {
    /// `chain_len` exceeds the chain the caller holds (client: fetch first).
    #[error("chain_len {chain_len} exceeds the chain length {have}")]
    ChainTooShort {
        /// Required.
        chain_len: u32,
        /// Held.
        have: u32,
    },
    /// The key does not exist in the chain.
    #[error("unknown account key")]
    UnknownKey,
    /// The generation is not present at prefix `chain_len`.
    #[error("key generation not present at chain_len")]
    UnknownGeneration,
    /// `AccountKeyBody.public` differs from the chain's key.
    #[error("public key differs from the chain")]
    PublicMismatch,
    /// A server-managed key cannot receive an encrypted-space credential.
    #[error("plaintext enrollment key in an encrypted space")]
    PlaintextOnly,
    /// `chain` is not the subject's chain.
    #[error("chain of another account")]
    NotSubject,
}

/// E-6.2 account-key reference: `chain_len <= chain.len()`, generation `key_gen` of `key_id`
/// introduced at an index `< chain_len`, and (for `AccountKeyBody`, `public = Some`)
/// equality with that generation's key. Returns the public key every KEM wrap to this
/// member uses.
pub fn check_key_ref<'a>(
    chain: &'a AccountState,
    subject: &AccountId,
    key_id: &KeyId,
    key_gen: u32,
    chain_len: u32,
    public: Option<&[u8]>,
) -> Result<&'a KemPublicKey, KeyRefError> {
    check_key_ref_for(
        Confidentiality::E2ee,
        chain,
        subject,
        key_id,
        key_gen,
        chain_len,
        public,
    )
}

/// Check an account-key reference using the profile of the signed space.
/// The legacy helper defaults to the more restrictive encrypted profile.
pub fn check_key_ref_for<'a>(
    profile: Confidentiality,
    chain: &'a AccountState,
    subject: &AccountId,
    key_id: &KeyId,
    key_gen: u32,
    chain_len: u32,
    public: Option<&[u8]>,
) -> Result<&'a KemPublicKey, KeyRefError> {
    if chain.account_id() != *subject {
        return Err(KeyRefError::NotSubject);
    }
    if chain_len > chain.len() {
        return Err(KeyRefError::ChainTooShort {
            chain_len,
            have: chain.len(),
        });
    }
    let key = chain.key(key_id).ok_or(KeyRefError::UnknownKey)?;
    if profile == Confidentiality::E2ee && key.plaintext_only() {
        return Err(KeyRefError::PlaintextOnly);
    }
    let g = key
        .generation(key_gen)
        .filter(|g| g.introduced_n < chain_len)
        .ok_or(KeyRefError::UnknownGeneration)?;
    if let Some(p) = public
        && p != g.public.as_bytes()
    {
        return Err(KeyRefError::PublicMismatch);
    }
    Ok(&g.public)
}

/// E-6.4 mounted genesis membership (E-2.9 item 10): `genesis` lists exactly the person and
/// machine members of `parent` at prefix `parent_k`, as inherited copies with
/// `first_epoch = 0` and the same member, kind, role, key_id, key_gen, chain_len,
/// checkpointer, byte_limit and expires; and has the parent's namespace (spec 6.1).
pub fn check_mounted_genesis(
    genesis: &GenesisBody,
    parent: &KeyringState,
    parent_k: u32,
) -> Result<(), &'static str> {
    if genesis.parent != Some(parent.space_id()) {
        return Err("genesis does not name this parent");
    }
    if genesis.confidentiality != parent.confidentiality() {
        return Err("a mounted space must use its parent's confidentiality");
    }
    if genesis.namespace != parent.namespace() {
        return Err("a mounted space has its parent's namespace");
    }
    let expected: Vec<MemberRecord> = parent
        .members_at(parent_k)
        .filter(|r| r.kind.is_account())
        .map(|r| MemberRecord {
            link: None,
            inherited: true,
            first_epoch: 0,
            ..r.clone()
        })
        .collect();
    if genesis.members.len() != expected.len() {
        return Err("genesis members differ from the parent's person and machine members");
    }
    for (g, x) in genesis.members.iter().zip(expected.iter()) {
        if g != x {
            return Err("a genesis member record differs from the parent's record");
        }
    }
    Ok(())
}

/// Client form (E-17 issue 47): accept iff the copy matches the parent at **some** prefix of
/// its verified keyring.
pub fn check_mounted_genesis_any(
    genesis: &GenesisBody,
    parent: &KeyringState,
) -> Result<(), &'static str> {
    let mut last = Err("parent keyring is empty");
    for k in (1..=parent.len()).rev() {
        last = check_mounted_genesis(genesis, parent, k);
        if last.is_ok() {
            return last;
        }
    }
    last
}

#[cfg(test)]
pub(crate) mod tests;
