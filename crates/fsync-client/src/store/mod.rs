//! Local store schema (client.md C-5): table IDs, key encoders, record types and the
//! typed access layer over the host's [`LocalStore`](crate::host::LocalStore).
//!
//! Every record goes through proto's deterministic codec (encoding.md E-16.1): text keys in
//! canonical order, written by `cbor_record!` and decoded with `MapDecoder::strict`.

pub mod memory;
mod transaction;
pub(crate) use transaction::Background;

use std::rc::{Rc, Weak};

use fsync_proto::codec::{
    Bytes, Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, from_slice,
};
use fsync_proto::ids::{
    AccountId, BatchId, DeviceId, EdgesHash, Head, InviteId, ManifestId, NodeId, SpaceId, VersionId,
};

use crate::host::{BlobKind, BlobWrite, DynStore, StoreError, TableId, WriteBatch};
use crate::inner::Inner;

/// Implements `KEYS`, `Encode` and strict `Decode` for a record whose fields are all
/// required text keys, listed in canonical key order (C-5.2).
macro_rules! cbor_record {
    ($t:ident { $($f:ident : $key:literal),* $(,)? $(; $tail:ident : $tail_key:literal)* }) => {
        impl $t {
            /// Map keys in canonical order.
            #[allow(dead_code)]
            pub const KEYS: &'static [&'static str] = &[$($key),* $(, $tail_key)*];
        }
        impl fsync_proto::codec::Encode for $t {
            fn encode(&self, e: &mut fsync_proto::codec::Encoder) {
                e.map(Self::KEYS.len() $(- usize::from(self.$tail.is_none()))*);
                $(
                    e.text($key);
                    fsync_proto::codec::Encode::encode(&self.$f, e);
                )*
                $(if let Some(value) = &self.$tail {
                    e.text($tail_key);
                    fsync_proto::codec::Encode::encode(value,e);
                })*
            }
        }
        impl fsync_proto::codec::Decode for $t {
            fn decode(
                d: &mut fsync_proto::codec::Decoder<'_>,
            ) -> Result<Self, fsync_proto::codec::DecodeError> {
                let mut m = fsync_proto::codec::MapDecoder::strict(d)?;
                $( let $f = m.req($key)?; )*
                $( let $tail = m.opt($tail_key)?; )*
                m.finish()?;
                Ok($t { $($f),* $(, $tail)* })
            }
        }
    };
}

pub(crate) use cbor_record;

// ------------------------------------------------------------------ tables (C-5.1)

/// Table IDs (C-5.1).
pub mod table {
    use crate::host::TableId;
    /// `meta`.
    pub const META: TableId = TableId(1);
    /// `secrets`.
    pub const SECRETS: TableId = TableId(2);
    /// `chain`.
    pub const CHAIN: TableId = TableId(3);
    /// `chain_pin`.
    pub const CHAIN_PIN: TableId = TableId(4);
    /// `space`.
    pub const SPACE: TableId = TableId(5);
    /// `keyring`.
    pub const KEYRING: TableId = TableId(6);
    /// `log_head`.
    pub const LOG_HEAD: TableId = TableId(7);
    /// `dev_seq`.
    pub const DEV_SEQ: TableId = TableId(8);
    /// `epoch_key`.
    pub const EPOCH_KEY: TableId = TableId(9);
    /// `version`.
    pub const VERSION: TableId = TableId(10);
    /// `version_idx`.
    pub const VERSION_IDX: TableId = TableId(11);
    /// `outbox`.
    pub const OUTBOX: TableId = TableId(12);
    /// `batch_log`.
    pub const BATCH_LOG: TableId = TableId(13);
    /// `invite_secret`.
    pub const INVITE_SECRET: TableId = TableId(14);
    /// `space_name`.
    pub const SPACE_NAME: TableId = TableId(15);
    /// `anchor_check`.
    pub const ANCHOR_CHECK: TableId = TableId(16);
    /// `own_batch`.
    pub const OWN_BATCH: TableId = TableId(17);
    /// `pending_obj`.
    pub const PENDING_OBJ: TableId = TableId(18);
    /// `tree_overlay`.
    pub const TREE_OVERLAY: TableId = TableId(19);
    /// `break_duty`.
    pub const BREAK_DUTY: TableId = TableId(20);
    /// Last verified local document replica by space_id || node_id.
    pub const DOCUMENT: TableId = TableId(24);
    /// Last allocated document peer and exclusive counter by space, node and device.
    pub const DOCUMENT_PEER: TableId = TableId(25);
    /// Recoverable document content for an unsynced edit by space and intent ID.
    pub const DOCUMENT_DRAFT: TableId = TableId(26);
    /// Last sent or accepted LIVE counter by space and device. No payloads.
    pub const LIVE_COUNTER: TableId = TableId(27);
    /// Prior tags and verified historical replicas retained only on this device.
    pub const DOCUMENT_ARCHIVE: TableId = TableId(28);
    /// Device-local offline roots, keyed by space_id || node_id.
    pub const OFFLINE_PIN: TableId = TableId(32);
}

/// Schema version (C-5.4).
pub const SCHEMA_VERSION: u64 = 1;

/// Names in table `meta` (C-5.2).
pub mod meta_key {
    /// `"schema"`.
    pub const SCHEMA: &[u8] = b"schema";
    /// `"instance"`.
    pub const INSTANCE: &[u8] = b"instance";
    /// `"identity"`.
    pub const IDENTITY: &[u8] = b"identity";
    /// Old replica of a removed device. The host must start a clean store before
    /// pairing again so device sequence numbers and pending writes cannot cross over.
    pub const REMOVED: &[u8] = b"device-removed";
    /// `"enrollment"`.
    pub const ENROLLMENT: &[u8] = b"enrollment";
    /// `"next_intent"`.
    pub const NEXT_INTENT: &[u8] = b"next_intent";
    /// Prefix of `"document-rules\0" || space_id[16]`: which document rules
    /// folded the verified tree of a space (C-12.5).
    pub const DOCUMENT_RULES_PREFIX: &[u8] = b"document-rules\0";
    /// `"revoke-duty"`: a device revocation whose steps 2–4 are not all done
    /// (`RevokeDuty`, C-14.4; Implementation note client-21).
    pub const REVOKE_DUTY: &[u8] = b"revoke-duty";
    /// Prefix of `"rotation\0" || space_id[16] || u32be(n)`: an admin epoch rotation owed
    /// after another member's verified `account-key` entry `n` (C-14.4 step 5); value
    /// `uint` = when it is due (local ms).
    pub const ROTATION_PREFIX: &[u8] = b"rotation\0";
    /// Prefix of `"cache\0" || chunk_id[32]`: size of a `Cache` blob (`uint`), so opening
    /// never reads cached blobs to size the LRU (C-5.5, C-10.6).
    pub const CACHE_PREFIX: &[u8] = b"cache\0";
}

/// `meta."rotation\0" || space_id || u32be(n)` (C-14.4 step 5).
pub fn rotation_key(s: &SpaceId, n: u32) -> Vec<u8> {
    cat(&[meta_key::ROTATION_PREFIX, &s.0, &n.to_be_bytes()])
}

/// Parses a [`rotation_key`].
pub fn parse_rotation_key(k: &[u8]) -> Option<(SpaceId, u32)> {
    let r = k.strip_prefix(meta_key::ROTATION_PREFIX)?;
    if r.len() != 20 {
        return None;
    }
    let s = SpaceId::from_bytes(&r[..16])?;
    Some((s, u32::from_be_bytes([r[16], r[17], r[18], r[19]])))
}

/// `meta."cache\0" || chunk_id` (C-10.6).
pub fn cache_size_key(id: &[u8; 32]) -> Vec<u8> {
    cat(&[meta_key::CACHE_PREFIX, id])
}

/// Names in table `secrets` (C-5.2).
pub mod secret_key {
    /// Device key seeds.
    pub const DEVICE: &[u8] = b"device";
    /// FSMK1 text until confirmed.
    pub const MASTER_PENDING: &[u8] = b"master-pending";
    /// A master key replacement that is not finished (`MasterReplacement`).
    pub const MASTER_REPLACEMENT: &[u8] = b"master-replacement";
    /// Session token and key.
    pub const SESSION: &[u8] = b"session";
    /// Sign-up in progress (C-18.1 step 6).
    pub const PENDING_SIGNUP: &[u8] = b"pending-signup";
    /// Prefix of account key private halves: `"akey\0" || key_id || u32be(generation)`.
    pub const AKEY_PREFIX: &[u8] = b"akey\0";
}

/// `account_id[32] || u32be(n)` (table 3).
pub fn chain_key(a: &AccountId, n: u32) -> Vec<u8> {
    cat(&[&a.0, &n.to_be_bytes()])
}

/// `space_id[16] || u32be(n)` (table 6).
pub fn keyring_key(s: &SpaceId, n: u32) -> Vec<u8> {
    cat(&[&s.0, &n.to_be_bytes()])
}

/// `space_id[16] || u64be(seq)` (tables 7, 13).
pub fn seq_key(s: &SpaceId, seq: u64) -> Vec<u8> {
    cat(&[&s.0, &seq.to_be_bytes()])
}

/// `space_id[16] || device_id[16]` (table 8).
pub fn dev_seq_key(s: &SpaceId, d: &DeviceId) -> Vec<u8> {
    cat(&[&s.0, &d.0])
}

/// `space_id[16] || u32be(epoch)` (tables 9, 20).
pub fn epoch_key(s: &SpaceId, e: u32) -> Vec<u8> {
    cat(&[&s.0, &e.to_be_bytes()])
}

/// `space_id || node_id || u64be(seq) || u32be(op_index)` (table 10).
pub fn version_key(s: &SpaceId, node: &NodeId, seq: u64, idx: u32) -> Vec<u8> {
    cat(&[&s.0, &node.0, &seq.to_be_bytes(), &idx.to_be_bytes()])
}

/// `space_id || version_id` (table 11).
pub fn version_idx_key(s: &SpaceId, v: &VersionId) -> Vec<u8> {
    cat(&[&s.0, &v.0])
}

/// Value of table 11: `node_id || u64be(seq) || u32be(op_index)`.
pub fn version_idx_value(node: &NodeId, seq: u64, idx: u32) -> Vec<u8> {
    cat(&[&node.0, &seq.to_be_bytes(), &idx.to_be_bytes()])
}

/// Parses a table 11 value.
pub fn parse_version_idx_value(v: &[u8]) -> Option<(NodeId, u64, u32)> {
    if v.len() != 28 {
        return None;
    }
    let node = NodeId::from_bytes(&v[..16])?;
    let seq = u64::from_be_bytes(v[16..24].try_into().ok()?);
    let idx = u32::from_be_bytes(v[24..28].try_into().ok()?);
    Some((node, seq, idx))
}

/// `space_id || u64be(intent_id)` (table 12).
pub fn outbox_key(s: &SpaceId, intent: u64) -> Vec<u8> {
    cat(&[&s.0, &intent.to_be_bytes()])
}

/// Small display hint for a portable, unsigned `write_conflict` row.
pub(crate) const RECOVERY_PREFIX: &[u8] = b"recovery-reason\0";

pub(crate) fn recovery_key(s: &SpaceId, id: u64) -> Vec<u8> {
    cat(&[RECOVERY_PREFIX, &outbox_key(s, id)])
}

/// A receipt whose log proof has expired, never an active signing slot.
pub(crate) fn archived_signature_key(s: &SpaceId, id: u64) -> Vec<u8> {
    cat(&[b"recovery-signature\0", &outbox_key(s, id)])
}

/// `space_id || invite_id` (table 14).
pub fn invite_secret_key(s: &SpaceId, i: &InviteId) -> Vec<u8> {
    cat(&[&s.0, &i.0])
}

/// `namespace || 0x00 || name` (table 15).
pub fn space_name_key(namespace: &str, name: &str) -> Vec<u8> {
    cat(&[namespace.as_bytes(), &[0], name.as_bytes()])
}

/// `space_id || u64be(log_seq) || u32be(n)` (table 16).
pub fn anchor_check_key(s: &SpaceId, log_seq: u64, n: u32) -> Vec<u8> {
    cat(&[&s.0, &log_seq.to_be_bytes(), &n.to_be_bytes()])
}

/// `space_id || u64be(device_seq)` (table 17).
pub fn own_batch_key(s: &SpaceId, device_seq: u64) -> Vec<u8> {
    cat(&[&s.0, &device_seq.to_be_bytes()])
}

/// `space_id || manifest_id` (table 18).
pub fn pending_obj_key(s: &SpaceId, m: &ManifestId) -> Vec<u8> {
    cat(&[&s.0, &m.0])
}

/// `space_id || tree key` (table 19).
pub fn tree_overlay_key(s: &SpaceId, k: &[u8]) -> Vec<u8> {
    cat(&[&s.0, k])
}

/// `"akey\0" || key_id || u32be(generation)` (table 2).
pub fn akey_name(key_id: &fsync_proto::ids::KeyId, generation: u32) -> Vec<u8> {
    cat(&[
        secret_key::AKEY_PREFIX,
        &key_id.0,
        &generation.to_be_bytes(),
    ])
}

/// The smallest key greater than every key starting with `prefix` (`None` if there is
/// none, i.e. the prefix is all `0xff`).
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut v = prefix.to_vec();
    while let Some(last) = v.pop() {
        if last != 0xff {
            v.push(last + 1);
            return Some(v);
        }
    }
    None
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

// ------------------------------------------------------------------ records (C-5.2)

/// `meta."instance"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceRecord {
    /// `InstanceDocument` JSON bytes.
    pub doc: Bytes,
    /// The origin it was fetched from.
    pub origin: String,
    /// When.
    pub fetched_ms: u64,
}
cbor_record!(InstanceRecord {
    doc: "doc",
    origin: "origin",
    fetched_ms: "fetched_ms"
});

/// `identity.state` (C-5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityState {
    /// Master key ceremony pending (C-6.8).
    Unconfirmed,
    /// A fresh OIDC device enrolled only for server-readable spaces.
    Plaintext,
    /// Ready.
    Ready,
    /// Waiting for approval (C-18.2).
    PendingEnrollment,
}

impl IdentityState {
    fn as_str(self) -> &'static str {
        match self {
            IdentityState::Unconfirmed => "unconfirmed",
            IdentityState::Plaintext => "plaintext",
            IdentityState::Ready => "ready",
            IdentityState::PendingEnrollment => "pending-enrollment",
        }
    }
}

impl Encode for IdentityState {
    fn encode(&self, e: &mut Encoder) {
        e.text(self.as_str());
    }
}

impl Decode for IdentityState {
    fn decode(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        match d.text()? {
            "unconfirmed" => Ok(IdentityState::Unconfirmed),
            "plaintext" => Ok(IdentityState::Plaintext),
            "ready" => Ok(IdentityState::Ready),
            "pending-enrollment" => Ok(IdentityState::PendingEnrollment),
            _ => Err(DecodeError::Invalid("unknown identity state")),
        }
    }
}

/// `meta."identity"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityRecord {
    /// Verified email (from `GET /v1/me`).
    pub email: Option<String>,
    /// State.
    pub state: IdentityState,
    /// This device.
    pub device_id: DeviceId,
    /// The account (zeros while a pending enrollment does not know it yet).
    pub account_id: AccountId,
}
cbor_record!(IdentityRecord {
    email: "email",
    state: "state",
    device_id: "device_id",
    account_id: "account_id",
});

/// `meta."enrollment"` (C-18.2 step 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollmentRecord {
    /// Pairing code from the server.
    pub code: String,
    /// `"own"` or `"primary"`.
    pub want: String,
    /// The account, when the server told us (C-23.5 item 4).
    pub account_id: Option<AccountId>,
    /// Expiry of the request (ms).
    pub expires_ms: u64,
    /// Enrollment ID.
    pub enrollment_id: String,
}
cbor_record!(EnrollmentRecord {
    code: "code",
    want: "want",
    account_id: "account_id",
    expires_ms: "expires_ms",
    enrollment_id: "enrollment_id",
});

/// A row of table `secrets` (C-5.2).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretRecord {
    /// Serialized secret.
    pub data: Bytes,
    /// `"device"`, `"account-key"`, `"master-pending"`, `"master-replacement"`,
    /// `"session"`, `"pending-signup"`.
    pub kind: String,
}
cbor_record!(SecretRecord {
    data: "data",
    kind: "kind"
});

impl core::fmt::Debug for SecretRecord {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SecretRecord({}, <redacted>)", self.kind)
    }
}

impl Drop for SecretRecord {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.data.0);
    }
}

/// Secret `"device"`: the two key seeds (C-6.1).
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceSeeds {
    /// DKem seed.
    pub kem: [u8; 32],
    /// DSig seed.
    pub sig: [u8; 32],
}
cbor_record!(DeviceSeeds {
    kem: "kem",
    sig: "sig"
});

impl Drop for DeviceSeeds {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.kem);
        zeroize::Zeroize::zeroize(&mut self.sig);
    }
}

/// Secret `"session"` (C-7.1 step 6).
#[derive(Clone, PartialEq, Eq)]
pub struct SessionSecret {
    /// Session key.
    pub key: [u8; 32],
    /// Bearer token.
    pub token: String,
    /// Server `Date` minus local clock at the last open (C-7.2).
    pub offset_ms: i64,
    /// Local time the session was opened (for the refresh margin, C-7.3).
    pub opened_ms: u64,
    /// `expires_at` in ms.
    pub expires_ms: u64,
}
cbor_record!(SessionSecret {
    key: "key",
    token: "token",
    offset_ms: "offset_ms",
    opened_ms: "opened_ms",
    expires_ms: "expires_ms",
});

impl Drop for SessionSecret {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.key);
        zeroize::Zeroize::zeroize(&mut self.token);
    }
}

/// Secret `"pending-signup"` (C-18.1 step 6).
#[derive(Clone, PartialEq, Eq)]
pub struct PendingSignup {
    /// Master blob.
    pub blob: Bytes,
    /// Random seed (hex) for the signup request's idempotency key.
    pub idem: String,
    /// Entry 0 bytes.
    pub entry: Bytes,
    /// Device seeds.
    pub device: DeviceSeeds,
    /// FSMK1 text.
    pub master: String,
    /// Primary key seed.
    pub primary: [u8; 32],
}
cbor_record!(PendingSignup {
    blob: "blob",
    idem: "idem",
    entry: "entry",
    device: "device",
    master: "master",
    primary: "primary",
});

impl Drop for PendingSignup {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.master);
        zeroize::Zeroize::zeroize(&mut self.primary);
    }
}

/// Secret `"master-replacement"`: a new master key, stored before its `master-key` entry
/// is sent and kept until the matching master blob is uploaded.
#[derive(Clone, PartialEq, Eq)]
pub struct MasterReplacement {
    /// FSMK1 text of the new key.
    pub master: String,
    /// `master_public` of the key it replaces.
    pub replaces: Bytes,
}
cbor_record!(MasterReplacement {
    master: "master",
    replaces: "replaces",
});

impl Drop for MasterReplacement {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.master);
    }
}

/// `ChainPin` (table 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainPinRecord {
    /// Index of the newest pinned entry.
    pub n: u32,
    /// Its hash.
    pub hash: fsync_proto::ids::EntryHash,
}
cbor_record!(ChainPinRecord {
    n: "n",
    hash: "hash"
});

/// `SpaceRecord.tree_base` (C-12.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeBase {
    /// Log seq of the checkpoint.
    pub seq: u64,
    /// `CheckpointRoot` manifest ID.
    pub cp_id: ManifestId,
    /// Epoch whose key seals the checkpoint.
    pub epoch: u32,
}
cbor_record!(TreeBase {
    seq: "seq",
    cp_id: "cp_id",
    epoch: "epoch"
});

/// `SpaceRecord.last_ckpt` (C-12.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastCheckpoint {
    /// Seq.
    pub seq: u64,
    /// Time.
    pub at_ms: u64,
    /// Keyring index of the checkpoint entry (0 = none yet).
    pub keyring_n: u32,
}
cbor_record!(LastCheckpoint {
    seq: "seq",
    at_ms: "at_ms",
    keyring_n: "keyring_n"
});

/// An `OpPos` as `[seq, idx]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpPosRecord(pub u64, pub u32);

impl Encode for OpPosRecord {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        e.u64(self.0);
        e.u64(u64::from(self.1));
    }
}

impl Decode for OpPosRecord {
    fn decode(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        d.array_of(2)?;
        Ok(OpPosRecord(d.u64()?, d.u32()?))
    }
}

/// A conditional folder share that might still reach the server. The first
/// signed parent batch identifies the whole atomic append at this head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Promotion {
    /// Parent log sequence used to build the request.
    pub base: u64,
    /// The original node, its new space and its replacement mount.
    pub node: NodeId,
    /// New space ID.
    pub child: SpaceId,
    /// Node that now links the parent to the child.
    pub mount: NodeId,
    /// First parent batch, including its device and sequence.
    pub first: BatchId,
    /// Last device sequence in the same atomic request.
    pub through: u64,
}
cbor_record!(Promotion {
    base: "base",
    node: "node",
    child: "child",
    first: "first",
    mount: "mount",
    through: "through"
});

/// `SpaceRecord` (table 5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceRecord {
    /// `wrong_region` override.
    pub api: Option<String>,
    /// Last verified seq (0 = empty).
    pub seq: u64,
    /// Head at `seq`.
    pub head: Head,
    /// CBOR `TamperReport`; non-null = faulted.
    pub fault: Option<Bytes>,
    /// Owner.
    pub owner: AccountId,
    /// Parent space.
    pub parent: Option<SpaceId>,
    /// Lowest seq whose head is known.
    pub base_seq: u64,
    /// Followed.
    pub followed: bool,
    /// Last verified keyring index; -1 = nothing verified.
    pub keyring_n: i64,
    /// Newest verified checkpoint.
    pub last_ckpt: Option<LastCheckpoint>,
    /// Namespace.
    pub namespace: String,
    /// Base checkpoint of the verified tree; null = initial tree.
    pub tree_base: Option<TreeBase>,
    /// Last op applied to the verified tree.
    pub tree_last: Option<OpPosRecord>,
    /// Last `device_seq` this device signed here.
    pub device_seq: u64,
    /// Checkpoints this client objected to.
    pub objections: Vec<u32>,
    /// Hash of entry `keyring_n` (zeros when none).
    pub keyring_hash: fsync_proto::ids::EntryHash,
    /// Documents with `doc` payloads since their last snapshot (PT-9.2 `StateParts`;
    /// client.md "Implementation note client-2").
    pub pending_docs: Vec<NodeId>,
    /// Possible shares at the current parent head. A later verified
    /// record settles all of them, including timeouts and cancellations.
    pub pending_promotion: Option<Vec<Promotion>>,
}
cbor_record!(SpaceRecord {
    api: "api",
    seq: "seq",
    head: "head",
    fault: "fault",
    owner: "owner",
    parent: "parent",
    base_seq: "base_seq",
    followed: "followed",
    keyring_n: "keyring_n",
    last_ckpt: "last_ckpt",
    namespace: "namespace",
    tree_base: "tree_base",
    tree_last: "tree_last",
    device_seq: "device_seq",
    objections: "objections",
    keyring_hash: "keyring_hash",
    pending_docs: "pending_docs",
    ; pending_promotion: "pending_promotion"
});

impl SpaceRecord {
    /// A record for a space nothing of which is verified yet.
    pub fn new(namespace: String, owner: AccountId, parent: Option<SpaceId>) -> Self {
        SpaceRecord {
            api: None,
            seq: 0,
            head: fsync_proto::ids::HEAD_0,
            fault: None,
            owner,
            parent,
            base_seq: 0,
            followed: true,
            keyring_n: -1,
            last_ckpt: None,
            namespace,
            tree_base: None,
            tree_last: None,
            device_seq: 0,
            objections: Vec::new(),
            keyring_hash: fsync_proto::ids::EntryHash::default(),
            pending_docs: Vec::new(),
            pending_promotion: None,
        }
    }

    /// The decoded fault, if faulted.
    pub fn fault_report(&self) -> Option<crate::error::TamperReport> {
        self.fault.as_ref().and_then(|b| from_slice(b).ok())
    }
}

/// `VersionRecord.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionKindRec {
    /// `content`.
    Content,
    /// `tombstone`.
    Tombstone,
    /// `moved`.
    Moved,
}

impl Encode for VersionKindRec {
    fn encode(&self, e: &mut Encoder) {
        e.text(match self {
            VersionKindRec::Content => "content",
            VersionKindRec::Tombstone => "tombstone",
            VersionKindRec::Moved => "moved",
        });
    }
}

impl Decode for VersionKindRec {
    fn decode(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        match d.text()? {
            "content" => Ok(VersionKindRec::Content),
            "tombstone" => Ok(VersionKindRec::Tombstone),
            "moved" => Ok(VersionKindRec::Moved),
            _ => Err(DecodeError::Invalid("unknown version kind")),
        }
    }
}

/// `VersionRecord` (table 10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionRecord {
    /// Plaintext file key (the local replica is trusted).
    pub fk: Option<[u8; 32]>,
    /// Log seq (`u64::MAX` while local).
    pub seq: u64,
    /// Kind.
    pub kind: VersionKindRec,
    /// File name.
    pub name: String,
    /// Plaintext size.
    pub size: u64,
    /// Author account.
    pub author: AccountId,
    /// Author device.
    pub device: DeviceId,
    /// Node.
    pub node_id: NodeId,
    /// Parents.
    pub parents: Vec<VersionId>,
    /// Destination space of a `moved` version.
    pub moved_to: Option<SpaceId>,
    /// Modification time.
    pub mtime_ms: u64,
    /// Edges hash.
    pub edges_hash: Option<EdgesHash>,
    /// Media type.
    pub media_type: String,
    /// Version ID.
    pub version_id: VersionId,
    /// Manifest.
    pub manifest_id: Option<ManifestId>,
}
cbor_record!(VersionRecord {
    fk: "fk",
    seq: "seq",
    kind: "kind",
    name: "name",
    size: "size",
    author: "author",
    device: "device",
    node_id: "node_id",
    parents: "parents",
    moved_to: "moved_to",
    mtime_ms: "mtime_ms",
    edges_hash: "edges_hash",
    media_type: "media_type",
    version_id: "version_id",
    manifest_id: "manifest_id",
});

/// `OwnBatch` (table 17).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnBatch {
    /// `Batch::id()`.
    pub batch_id: BatchId,
    /// The intent.
    pub intent_id: u64,
}
cbor_record!(OwnBatch {
    batch_id: "batch_id",
    intent_id: "intent_id"
});

/// `"space-create\0" || space_id` in table `meta`: a `POST /v1/spaces` that has not
/// definitively succeeded or failed (C-17.3; Implementation note client-6).
pub fn space_create_key(s: &SpaceId) -> Vec<u8> {
    cat(&[SPACE_CREATE_PREFIX, &s.0])
}

/// A separate marker keeps the ordinary pending-create wire format compatible.
pub fn home_create_key(s: &SpaceId) -> Vec<u8> {
    cat(&[b"home-create\0", &s.0])
}

/// Prefix of [`space_create_key`].
pub const SPACE_CREATE_PREFIX: &[u8] = b"space-create\0";

/// A space creation in progress (Implementation note client-6): the exact request body,
/// its idempotency key and the root name to set once it is created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCreate {
    /// `SpaceCreate` body.
    pub body: Bytes,
    /// `Idempotency-Key`.
    pub idem: String,
    /// Root name (C-11.4).
    pub name: String,
}
cbor_record!(PendingCreate {
    body: "body",
    idem: "idem",
    name: "name"
});

/// `BreakDuty` (table 20, C-5.3 item 5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BreakDuty {
    /// `"rewrap"` or `"checkpoint"`.
    pub state: String,
    /// Outbox intents of the rewrap ops.
    pub intents: Vec<u64>,
    /// The epoch entry's `log_seq`.
    pub anchor_seq: u64,
}
cbor_record!(BreakDuty {
    state: "state",
    intents: "intents",
    anchor_seq: "anchor_seq"
});

/// `meta."revoke-duty"` (C-14.4, Implementation note client-21): written before the first
/// `remove-device` entry; deleted once steps 1–4 have completed for every device and every
/// space of the account, so an interrupted revocation is resumed (`periodic`, `flush`, the
/// next revocation) instead of leaving spaces wrapped to a key the removed device holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevokeDuty {
    /// Devices being removed.
    pub devices: Vec<DeviceId>,
    /// A new master blob is owed once the primary generation is above `primary_gen`.
    pub put_blob: bool,
    /// The primary generation when the duty was written.
    pub primary_gen: u32,
}
cbor_record!(RevokeDuty {
    devices: "devices",
    put_blob: "put_blob",
    primary_gen: "primary_gen"
});

/// One plaintext op of an intent (C-16.1).
#[derive(Clone, PartialEq, Eq)]
pub struct PlainOp {
    /// Version/rewrap file key.
    pub fk: Option<[u8; 32]>,
    /// Payload body encoding; for version/rewrap with a zero `fk_wrap` placeholder that is
    /// replaced at signing (C-9.5 step 2).
    pub body: Bytes,
    /// Op kind name (`"tree"`, `"meta"`, ...).
    pub kind: String,
    /// Plain fields encoding (final).
    pub plain: Bytes,
    /// Node (null: space-wide, `node_tag = 0^32`).
    pub node_id: Option<NodeId>,
}
cbor_record!(PlainOp {
    fk: "fk",
    body: "body",
    kind: "kind",
    plain: "plain",
    node_id: "node_id"
});

impl core::fmt::Debug for PlainOp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PlainOp")
            .field("kind", &self.kind)
            .field("node_id", &self.node_id)
            .field("fk", &self.fk.map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl Drop for PlainOp {
    fn drop(&mut self) {
        if let Some(fk) = self.fk.as_mut() {
            zeroize::Zeroize::zeroize(fk);
        }
    }
}

/// The signed form of an intent (C-9.5 step 6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedBatch {
    /// Encoded batch.
    pub bytes: Bytes,
    /// Epoch of every op.
    pub epoch: u32,
    /// `device_seq`.
    pub device_seq: u64,
    /// `keyring_len`.
    pub keyring_len: u32,
    /// Conditional commit. The signed batch must follow this exact position.
    /// The route and its precondition survive restart and capability changes.
    pub commit_after: Option<u64>,
    /// Additional local receipts in this conditional batch, in operation
    /// order. Their rows stay separate for cancellation and recovery.
    pub commit_members: Option<Vec<u64>>,
}
cbor_record!(SignedBatch {
    bytes: "bytes",
    epoch: "epoch",
    device_seq: "device_seq",
    keyring_len: "keyring_len";
    commit_after: "commit_after";
    commit_members: "commit_members"
});

/// Intent state (C-16.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntentState {
    /// Waiting.
    Queued,
    /// Uploading objects.
    Uploading,
    /// Uploads done, not signed.
    Ready,
    /// Signed and sent (outcome possibly unknown).
    Sent,
    /// Blocked (C-16.4).
    Blocked,
}

impl IntentState {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            IntentState::Queued => "queued",
            IntentState::Uploading => "uploading",
            IntentState::Ready => "ready",
            IntentState::Sent => "sent",
            IntentState::Blocked => "blocked",
        }
    }
}

impl Encode for IntentState {
    fn encode(&self, e: &mut Encoder) {
        e.text(self.as_str());
    }
}

impl Decode for IntentState {
    fn decode(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        match d.text()? {
            "queued" => Ok(IntentState::Queued),
            "uploading" => Ok(IntentState::Uploading),
            "ready" => Ok(IntentState::Ready),
            "sent" => Ok(IntentState::Sent),
            "blocked" => Ok(IntentState::Blocked),
            _ => Err(DecodeError::Invalid("unknown intent state")),
        }
    }
}

/// A replaceable derived object bound to one source version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Derivative {
    /// Opaque index of the file in this space.
    pub tag: fsync_proto::ids::NodeTag,
    /// Application attachment slot (0 or 1).
    pub slot: u32,
    /// Source version for reference accounting.
    pub version: VersionId,
}
cbor_record!(Derivative {
    tag: "tag",
    slot: "slot",
    version: "version",
});

/// `Intent` (table 12, C-16.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    /// ID from `meta."next_intent"`.
    pub id: u64,
    /// Ops.
    pub ops: Vec<PlainOp>,
    /// UI label.
    pub label: String,
    /// State.
    pub state: IntentState,
    /// Signed form.
    pub signed: Option<SignedBatch>,
    /// Error code when blocked.
    pub blocked: Option<String>,
    /// Upload jobs that must finish first.
    pub uploads: Vec<ManifestId>,
    /// Send attempts.
    pub attempts: u64,
    /// Creation time.
    pub created_ms: u64,
    /// Ciphertext bytes still to upload.
    pub pending_bytes: u64,
    /// An explicit trash decision. Never sign for another head or deliver
    /// through the ordinary append route, including after a local restart.
    pub discard_base_head: Option<Head>,
    /// A replaceable cache upload, never an independent application event.
    pub derivative: Option<Derivative>,
}
cbor_record!(Intent {
    id: "id",
    ops: "ops",
    label: "label",
    state: "state",
    signed: "signed",
    blocked: "blocked",
    uploads: "uploads",
    attempts: "attempts",
    created_ms: "created_ms",
    pending_bytes: "pending_bytes";
    discard_base_head: "discard_base_head";
    derivative: "derivative_binding"
});

/// A version retained by an explicit pin or its parent folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinFile {
    pub node: NodeId,
    pub size: u64,
    pub chunks: Vec<JobChunk>,
    pub version: VersionId,
}
cbor_record!(PinFile {
    node: "node",
    size: "size",
    chunks: "chunks",
    version: "version"
});

/// A verified document image retained in table 24. Drafts stay in the outbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PinDocument {
    pub node: NodeId,
    pub size: u64,
    pub state: fsync_proto::ids::Hash32,
}
cbor_record!(PinDocument {
    node: "node",
    size: "size",
    state: "state"
});

/// A complete device-local offline copy (table 32). A new value replaces
/// the old one only after all its objects have been verified and persisted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PinRecord {
    pub seq: u64,
    pub base: Option<ManifestId>,
    pub files: Vec<PinFile>,
    pub pages: Vec<JobChunk>,
    pub folders: Vec<NodeId>,
    pub pending: bool,
    pub skipped: u32,
    pub documents: Vec<PinDocument>,
}
cbor_record!(PinRecord {
    seq: "seq",
    base: "base",
    files: "files",
    pages: "pages",
    folders: "folders",
    pending: "pending",
    skipped: "skipped",
    documents: "documents"
});

/// `(chunk_id, ciphertext length)` of an upload job or pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobChunk(pub fsync_proto::ids::ChunkId, pub u64);

impl Encode for JobChunk {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        self.0.encode(e);
        e.u64(self.1);
    }
}

impl Decode for JobChunk {
    fn decode(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        d.array_of(2)?;
        Ok(JobChunk(d.decode()?, d.u64()?))
    }
}

/// `UploadJob` (table 18, C-16.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadJob {
    /// Edge list of the root manifest.
    pub edges: Vec<fsync_proto::ids::ChunkId>,
    /// Chunks in upload order.
    pub chunks: Vec<JobChunk>,
    /// Locality tag.
    pub locality: [u8; 32],
    /// Leading chunks known staged or held.
    pub uploaded: u64,
    /// Edges registered.
    pub edges_done: bool,
    /// `edges_hash`.
    pub edges_hash: EdgesHash,
    /// Root manifest.
    pub manifest_id: ManifestId,
}
cbor_record!(UploadJob {
    edges: "edges",
    chunks: "chunks",
    locality: "locality",
    uploaded: "uploaded",
    edges_done: "edges_done",
    edges_hash: "edges_hash",
    manifest_id: "manifest_id",
});

/// The `version_id` carried by an op's plain fields (version, rewrap, tombstone, moved).
pub(crate) fn plain_version_id(op: &PlainOp) -> Option<VersionId> {
    let kind = crate::log::build::parse_kind(&op.kind)?;
    fsync_proto::op::OpPlain::from_plain_bytes(kind, &op.plain)
        .ok()?
        .version_id()
}

/// Value of table 19: `[value / null]`.
pub fn encode_overlay_value(v: Option<&[u8]>) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(1);
    match v {
        Some(b) => e.bytes(b),
        None => e.null(),
    }
    e.into_vec()
}

/// Decodes a table 19 value.
pub fn decode_overlay_value(b: &[u8]) -> Result<Option<Vec<u8>>, DecodeError> {
    let mut d = Decoder::new(b);
    d.array_of(1)?;
    let v = if d.peek_null()? {
        d.null()?;
        None
    } else {
        Some(d.bytes()?.to_vec())
    };
    d.finish()?;
    Ok(v)
}

/// Encodes a `u64` table value (`next_intent`, `schema`): CBOR uint.
pub fn encode_uint(v: u64) -> Vec<u8> {
    v.to_cbor()
}

// ------------------------------------------------------------------ typed access

/// Typed access to the host store.
#[derive(Clone)]
pub(crate) struct Db {
    pub(crate) store: Rc<dyn DynStore>,
    active: Rc<transaction::Scope>,
    /// Owner of the disposable cache, which makes room when storage is full.
    owner: Weak<Inner>,
}

fn corrupt(what: &str, e: DecodeError) -> StoreError {
    StoreError::Corrupt(format!("{what}: {e}"))
}

impl Db {
    pub(crate) fn new(store: Rc<dyn DynStore>, owner: Weak<Inner>) -> Self {
        Db {
            store,
            active: Rc::default(),
            owner,
        }
    }

    /// The client, if it still has disposable data to give up.
    fn reclaimable(&self) -> Option<Rc<Inner>> {
        self.owner
            .upgrade()
            .filter(|inner| crate::objects::cache::reclaimable(inner))
    }

    pub(crate) async fn get(&self, t: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.store.get(t, key).await
    }

    /// Decodes a record.
    pub(crate) async fn get_rec<T: Decode>(
        &self,
        t: TableId,
        key: &[u8],
    ) -> Result<Option<T>, StoreError> {
        match self.store.get(t, key).await? {
            None => Ok(None),
            Some(b) => from_slice::<T>(&b)
                .map(Some)
                .map_err(|e| corrupt("record", e)),
        }
    }

    /// Every row whose key starts with `prefix`.
    pub(crate) async fn scan_prefix(
        &self,
        t: TableId,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let end = prefix_end(prefix);
        self.store.scan(t, prefix, end.as_deref(), usize::MAX).await
    }

    /// Rows `start <= k < end`, at most `limit`.
    pub(crate) async fn scan(
        &self,
        t: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        self.store.scan(t, start, end, limit).await
    }

    pub(crate) async fn commit(&self, b: WriteBatch) -> Result<(), StoreError> {
        if b.is_empty() {
            return Ok(());
        }
        // One write to the caller: a disconnect waits for the second attempt
        // too, and nothing is published in memory unless it succeeds.
        let _write = self.active.writing();
        let Some(inner) = self.reclaimable() else {
            return self.store.commit(b).await;
        };
        let bytes = b.bytes();
        match self.store.commit(b.clone()).await {
            Err(StoreError::QuotaExceeded)
                if Box::pin(crate::objects::cache::reclaim(&inner, bytes)).await =>
            {
                self.store.commit(b).await
            }
            result => result,
        }
    }

    /// As [`Self::commit`], for the cache itself while it holds its own lock.
    pub(crate) async fn commit_once(&self, b: WriteBatch) -> Result<(), StoreError> {
        if b.is_empty() {
            return Ok(());
        }
        let _write = self.active.writing();
        self.store.commit(b).await
    }

    pub(crate) async fn blob_put(
        &self,
        k: BlobKind,
        id: &[u8; 32],
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        match self.store.blob_put(k, id, bytes).await {
            // Pins make room themselves, outside the lock they hold here.
            Err(StoreError::QuotaExceeded)
                if matches!(k, BlobKind::Pending | BlobKind::Page)
                    && let Some(inner) = self.reclaimable()
                    && Box::pin(crate::objects::cache::reclaim(&inner, bytes.len() as u64))
                        .await =>
            {
                self.store.blob_put(k, id, bytes).await
            }
            result => result,
        }
    }

    pub(crate) async fn commit_blobs(
        &self,
        kind: BlobKind,
        blobs: &[BlobWrite<'_>],
        batch: WriteBatch,
    ) -> Result<(), StoreError> {
        match blobs {
            [] => self.commit(batch).await,
            [blob] if batch.is_empty() => self.store.blob_put(kind, blob.id, blob.bytes).await,
            _ => {
                let _write = self.active.writing();
                self.store.commit_blobs(kind, blobs, batch).await
            }
        }
    }

    pub(crate) async fn replace_cache(
        &self,
        evict: &[[u8; 32]],
        blobs: &[BlobWrite<'_>],
        batch: WriteBatch,
    ) -> Result<bool, StoreError> {
        let _write = self.active.writing();
        self.store.replace_cache(evict, blobs, batch).await
    }

    pub(crate) async fn blob_get(
        &self,
        k: BlobKind,
        id: &[u8; 32],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.store.blob_get(k, id).await
    }

    pub(crate) async fn blob_delete(&self, k: BlobKind, id: &[u8; 32]) -> Result<(), StoreError> {
        self.store.blob_delete(k, id).await
    }

    pub(crate) async fn blob_delete_many(
        &self,
        k: BlobKind,
        ids: &[[u8; 32]],
    ) -> Result<(), StoreError> {
        for group in ids.chunks(256) {
            self.store.blob_delete_many(k, group).await?;
        }
        Ok(())
    }

    pub(crate) async fn blob_list(&self, k: BlobKind) -> Result<Vec<[u8; 32]>, StoreError> {
        self.store.blob_list(k).await
    }

    /// Reads a secret record.
    pub(crate) async fn secret(&self, name: &[u8]) -> Result<Option<SecretRecord>, StoreError> {
        self.get_rec(table::SECRETS, name).await
    }

    /// Opening checks (C-5.4): writes `schema = 1` into a fresh store, fails with
    /// `Corrupt` on an unknown higher version.
    pub(crate) async fn check_schema(&self) -> Result<(), StoreError> {
        match self.get(table::META, meta_key::SCHEMA).await? {
            None => {
                let mut b = WriteBatch::default();
                b.put(table::META, meta_key::SCHEMA, encode_uint(SCHEMA_VERSION));
                self.commit(b).await
            }
            Some(v) => {
                let s: u64 = from_slice(&v).map_err(|e| corrupt("schema", e))?;
                if s == SCHEMA_VERSION {
                    Ok(())
                } else {
                    Err(StoreError::Corrupt(format!(
                        "unsupported local store schema {s} (this build reads {SCHEMA_VERSION})"
                    )))
                }
            }
        }
    }

    /// Hold the client's intent_lock until commit. Allocates intent IDs `meta."next_intent"`: returns the next ID and the write that
    /// advances it (committed with the intent, C-10.1 step 6).
    pub(crate) async fn next_intent(&self, count: u64) -> Result<(u64, WriteBatch), StoreError> {
        let cur: u64 = match self.get(table::META, meta_key::NEXT_INTENT).await? {
            Some(v) => from_slice(&v).map_err(|e| corrupt("next_intent", e))?,
            None => 1,
        };
        let mut b = WriteBatch::default();
        b.put(
            table::META,
            meta_key::NEXT_INTENT,
            encode_uint(
                cur.checked_add(count)
                    .ok_or_else(|| StoreError::Corrupt("outbox ID exhausted".into()))?,
            ),
        );
        Ok((cur, b))
    }
}

/// Helper: a `Put` of an encoded record.
pub(crate) fn put_rec<T: Encode>(b: &mut WriteBatch, t: TableId, key: impl Into<Vec<u8>>, v: &T) {
    b.put(t, key, v.to_cbor());
}

/// Helper: a secret row.
pub(crate) fn put_secret(b: &mut WriteBatch, name: &[u8], kind: &str, data: Vec<u8>) {
    let rec = SecretRecord {
        data: Bytes(data),
        kind: kind.to_string(),
    };
    put_rec(b, table::SECRETS, name, &rec);
}

/// Helper: decodes a CBOR map with a strict decoder (used for nested optional maps).
#[allow(dead_code)]
pub(crate) fn decode_strict_map<'a, T>(
    d: &mut Decoder<'a>,
    f: impl FnOnce(&mut MapDecoder<'a, '_>) -> Result<T, DecodeError>,
) -> Result<T, DecodeError> {
    let mut m = MapDecoder::strict(d)?;
    let v = f(&mut m)?;
    m.finish()?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_proto::codec::keys_canonical;
    use fsync_proto::ids::{ChunkId, EntryHash, KeyId};

    /// client.md C-5.2 / encoding.md E-16.1: every record's keys are in canonical order.
    #[test]
    fn record_keys_canonical() {
        for keys in [
            InstanceRecord::KEYS,
            IdentityRecord::KEYS,
            EnrollmentRecord::KEYS,
            SecretRecord::KEYS,
            DeviceSeeds::KEYS,
            SessionSecret::KEYS,
            PendingSignup::KEYS,
            MasterReplacement::KEYS,
            ChainPinRecord::KEYS,
            TreeBase::KEYS,
            LastCheckpoint::KEYS,
            SpaceRecord::KEYS,
            VersionRecord::KEYS,
            OwnBatch::KEYS,
            BreakDuty::KEYS,
            PendingCreate::KEYS,
            PlainOp::KEYS,
            SignedBatch::KEYS,
            Intent::KEYS,
            UploadJob::KEYS,
            PinFile::KEYS,
            PinDocument::KEYS,
            PinRecord::KEYS,
        ] {
            assert!(keys_canonical(keys), "{keys:?}");
        }
    }

    fn roundtrip<T: Encode + Decode + PartialEq + core::fmt::Debug>(v: &T) {
        let b = v.to_cbor();
        let back: T = from_slice(&b).unwrap();
        assert_eq!(&back, v);
        // Non-canonical variants are rejected: a trailing byte.
        let mut t = b.clone();
        t.push(0);
        assert!(from_slice::<T>(&t).is_err());
        // Truncation is rejected.
        assert!(from_slice::<T>(&b[..b.len() - 1]).is_err());
    }

    /// client.md C-5.2: every record round-trips and rejects truncated input.
    #[test]
    fn records_roundtrip() {
        roundtrip(&PinRecord {
            seq: 7,
            files: vec![PinFile {
                node: NodeId([1; 16]),
                size: 31,
                chunks: vec![JobChunk(ChunkId([2; 32]), 1024)],
                version: VersionId([3; 32]),
            }],
            ..PinRecord::default()
        });
        let mut sr = SpaceRecord::new("org.example.app".into(), AccountId([1; 32]), None);
        roundtrip(&sr);
        sr.tree_base = Some(TreeBase {
            seq: 5,
            cp_id: ManifestId([2; 32]),
            epoch: 1,
        });
        sr.tree_last = Some(OpPosRecord(9, 2));
        sr.last_ckpt = Some(LastCheckpoint {
            seq: 4,
            at_ms: 99,
            keyring_n: 7,
        });
        sr.objections = vec![3, 4];
        sr.api = Some("https://eu.example".into());
        sr.pending_docs = vec![NodeId([9; 16])];
        sr.keyring_n = 12;
        sr.keyring_hash = EntryHash([4; 32]);
        roundtrip(&sr);
        roundtrip(&VersionRecord {
            fk: Some([1; 32]),
            seq: u64::MAX,
            kind: VersionKindRec::Content,
            name: "a".into(),
            size: 3,
            author: AccountId([2; 32]),
            device: DeviceId([3; 16]),
            node_id: NodeId([4; 16]),
            parents: vec![VersionId([5; 32])],
            moved_to: None,
            mtime_ms: 6,
            edges_hash: Some(EdgesHash([7; 32])),
            media_type: "text/plain".into(),
            version_id: VersionId([8; 32]),
            manifest_id: Some(ManifestId([9; 32])),
        });
        roundtrip(&OwnBatch {
            batch_id: BatchId([1; 32]),
            intent_id: 4,
        });
        roundtrip(&BreakDuty {
            state: "rewrap".into(),
            intents: vec![1, 2],
            anchor_seq: 9,
        });
        roundtrip(&Intent {
            id: 1,
            ops: vec![PlainOp {
                fk: None,
                body: Bytes(vec![1]),
                kind: "meta".into(),
                plain: Bytes(vec![]),
                node_id: Some(NodeId([0; 16])),
            }],
            label: "x".into(),
            state: IntentState::Sent,
            signed: Some(SignedBatch {
                bytes: Bytes(vec![1, 2]),
                epoch: 0,
                device_seq: 1,
                keyring_len: 2,
                commit_after: Some(1),
                commit_members: Some(vec![8, 9]),
            }),
            blocked: None,
            uploads: vec![ManifestId([1; 32])],
            attempts: 0,
            created_ms: 1,
            pending_bytes: 0,
            discard_base_head: Some(Head([8; 32])),
            derivative: None,
        });
        roundtrip(&UploadJob {
            edges: vec![ChunkId([1; 32])],
            chunks: vec![JobChunk(ChunkId([1; 32]), 100)],
            locality: [3; 32],
            uploaded: 0,
            edges_done: false,
            edges_hash: EdgesHash([2; 32]),
            manifest_id: ManifestId([4; 32]),
        });
        roundtrip(&IdentityRecord {
            email: Some("a@b.c".into()),
            state: IdentityState::PendingEnrollment,
            device_id: DeviceId([1; 16]),
            account_id: AccountId([2; 32]),
        });
        roundtrip(&EnrollmentRecord {
            code: "123".into(),
            want: "own".into(),
            account_id: None,
            expires_ms: 4,
            enrollment_id: "e".into(),
        });
        roundtrip(&ChainPinRecord {
            n: 3,
            hash: EntryHash([1; 32]),
        });
        roundtrip(&InstanceRecord {
            doc: Bytes(b"{}".to_vec()),
            origin: "https://x".into(),
            fetched_ms: 1,
        });
    }

    #[test]
    fn overlay_value_roundtrip() {
        for v in [None, Some(&b"abc"[..]), Some(&b""[..])] {
            let b = encode_overlay_value(v);
            assert_eq!(decode_overlay_value(&b).unwrap().as_deref(), v);
        }
        assert!(decode_overlay_value(&[0x81]).is_err());
        assert!(decode_overlay_value(&[0x82, 0xf6, 0xf6]).is_err());
    }

    /// client.md C-5.1: integers in keys are big-endian so byte order is numeric order.
    #[test]
    fn keys_sort_numerically() {
        let s = SpaceId([1; 16]);
        assert!(seq_key(&s, 255) < seq_key(&s, 256));
        assert!(keyring_key(&s, 1) < keyring_key(&s, 0x100));
        assert!(outbox_key(&s, 9) < outbox_key(&s, 10));
        let a = AccountId([2; 32]);
        assert!(chain_key(&a, 1) < chain_key(&a, 2));
        assert_eq!(akey_name(&KeyId([1; 32]), 2).len(), 5 + 32 + 4);
        let v = version_idx_value(&NodeId([3; 16]), 7, 9);
        assert_eq!(parse_version_idx_value(&v), Some((NodeId([3; 16]), 7, 9)));
        assert_eq!(parse_version_idx_value(&v[..27]), None);
    }

    #[test]
    fn prefix_end_cases() {
        assert_eq!(prefix_end(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(prefix_end(&[1, 0xff]), Some(vec![2]));
        assert_eq!(prefix_end(&[0xff, 0xff]), None);
        assert_eq!(prefix_end(&[]), None);
    }
}
