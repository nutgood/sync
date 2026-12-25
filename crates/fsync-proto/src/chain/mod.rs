//! Account chain entries and bodies (encoding.md E-5; API "The chain entry").

use fsync_crypto::sig::{SigKeyPair, Signature};
use fsync_crypto::wrap::KemWrapAd;
use fsync_crypto::{CryptoError, ctx};

use crate::codec::{
    Bytes, Decode, Decoder, Encode, Encoder, MapDecoder, Result, ensure, from_slice,
    sorted_unique_by,
};
use crate::ids::{self, AccountId, DeviceId, EntryHash, Hash32, KeyId};
use crate::macros::cbor_map;

pub mod state;

/// Maximum label length in bytes (`tstr .size (0..128)`).
pub const MAX_LABEL: usize = 128;

/// Reserved client and non-primary account key for opt-in, server-readable
/// spaces. This signer issues grants only to authenticated devices of the
/// same account. It has no session credentials and cannot sign as the owner.
pub const PLAINTEXT_ISSUER: &str = "org.fsync.plaintext.enrollment.v1";

fn check_label(l: &str) -> Result<()> {
    ensure(l.len() <= MAX_LABEL, "label longer than 128 bytes")
}

/// Suite-rule helper (E-2.8): the leading byte of `b` is `suite`.
pub(crate) fn suite_byte_ok(b: &[u8], suite: u8) -> bool {
    b.first() == Some(&suite)
}

pub(crate) fn check_suite_bytes<'x>(
    suite: u8,
    items: impl IntoIterator<Item = &'x [u8]>,
) -> Result<()> {
    for b in items {
        ensure(suite_byte_ok(b, suite), "suite byte mismatch (E-2.8)")?;
    }
    Ok(())
}

/// Who signed a chain entry (E-5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Signer {
    /// A device of the account.
    Device(DeviceId),
    /// The account's master signing key.
    Master,
}

impl Encode for Signer {
    fn encode(&self, e: &mut Encoder) {
        match self {
            Signer::Device(d) => d.encode(e),
            Signer::Master => e.text("master"),
        }
    }
}

impl Decode for Signer {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        if d.peek_major()? == 3 {
            ensure(d.text()? == "master", "signer text must be \"master\"")?;
            Ok(Signer::Master)
        } else {
            DeviceId::decode(d).map(Signer::Device)
        }
    }
}

/// `ChainKind` (E-5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ChainKind {
    /// `create` (entry 0 only).
    Create,
    /// `enroll-device`.
    EnrollDevice,
    /// `add-key`.
    AddKey,
    /// `grant-key`.
    GrantKey,
    /// `rotate-key`.
    RotateKey,
    /// `remove-device`.
    RemoveDevice,
    /// `register-machine`.
    RegisterMachine,
    /// `revoke-machine`.
    RevokeMachine,
    /// `master-key`.
    MasterKey,
}

impl ChainKind {
    /// Every kind.
    pub const ALL: [ChainKind; 9] = [
        ChainKind::Create,
        ChainKind::EnrollDevice,
        ChainKind::AddKey,
        ChainKind::GrantKey,
        ChainKind::RotateKey,
        ChainKind::RemoveDevice,
        ChainKind::RegisterMachine,
        ChainKind::RevokeMachine,
        ChainKind::MasterKey,
    ];

    /// The wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            ChainKind::Create => "create",
            ChainKind::EnrollDevice => "enroll-device",
            ChainKind::AddKey => "add-key",
            ChainKind::GrantKey => "grant-key",
            ChainKind::RotateKey => "rotate-key",
            ChainKind::RemoveDevice => "remove-device",
            ChainKind::RegisterMachine => "register-machine",
            ChainKind::RevokeMachine => "revoke-machine",
            ChainKind::MasterKey => "master-key",
        }
    }

    /// Parses a wire string.
    pub fn parse(s: &str) -> Option<ChainKind> {
        ChainKind::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// Public halves of a device's keys (E-5.2). `device_id` is recomputed on decode (L1, E-4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceKeys {
    /// Display label, at most 128 bytes.
    pub label: String,
    /// `ids::device_id(dsig_public, dkem_public)`.
    pub device_id: DeviceId,
    /// Hybrid KEM public key.
    pub dkem_public: Bytes,
    /// Composite signature public key.
    pub dsig_public: Bytes,
}

fn validate_device_keys(v: &DeviceKeys) -> Result<()> {
    check_label(&v.label)?;
    ensure(
        v.device_id == ids::device_id(&v.dsig_public, &v.dkem_public),
        "device_id is not derived from the device keys (E-4)",
    )
}

cbor_map!(DeviceKeys {
    label: "label",
    device_id: "device_id",
    dkem_public: "dkem_public",
    dsig_public: "dsig_public",
} validate = validate_device_keys);

/// The primary account key of a `create` entry, generation 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrimaryKey {
    /// `ids::key_id(public)` (recomputed, L1).
    pub key_id: KeyId,
    /// KEM public key.
    pub public: Bytes,
}

fn validate_primary(v: &PrimaryKey) -> Result<()> {
    ensure(
        v.key_id == ids::key_id(&v.public),
        "key_id is not derived from public (E-4)",
    )
}

cbor_map!(PrimaryKey { key_id: "key_id", public: "public" } validate = validate_primary);

/// `create` body (entry 0 only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateBody {
    /// The first device; it signs entry 0.
    pub device: DeviceKeys,
    /// The primary account key, generation 0.
    pub primary: PrimaryKey,
    /// Owner of a machine account (spec 4.2, 7.9).
    pub machine_owner: Option<AccountId>,
    /// Master signing public key; null iff machine account.
    pub master_public: Option<Bytes>,
    /// Master KEM public key (E-5.4); null iff machine account.
    pub master_kem_public: Option<Bytes>,
}

fn validate_create(v: &CreateBody) -> Result<()> {
    let machine = v.machine_owner.is_some();
    ensure(
        v.master_public.is_none() == machine && v.master_kem_public.is_none() == machine,
        "master keys must be null iff machine_owner is non-null (E-5.2)",
    )
}

cbor_map!(CreateBody {
    device: "device",
    primary: "primary",
    machine_owner: "machine_owner",
    master_public: "master_public",
    master_kem_public: "master_kem_public",
} validate = validate_create);

/// One account key wrapped to a newly enrolled device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyGrant {
    /// Account key.
    pub key_id: KeyId,
    /// MUST be the key's current generation (L2).
    pub generation: u32,
    /// KEM wrap of the key's 32-byte seed (`AccountKeyToDevice`).
    pub wrapped_private: Bytes,
}

cbor_map!(KeyGrant {
    key_id: "key_id",
    generation: "generation",
    wrapped_private: "wrapped_private",
});

impl KeyGrant {
    /// The wrap's associated data (E-5.3).
    pub fn ad(&self, account: &AccountId, device: &DeviceId) -> KemWrapAd {
        KemWrapAd::AccountKeyToDevice {
            account_id: account.0,
            key_id: self.key_id.0,
            generation: self.generation,
            device_id: device.0,
        }
    }
}

/// `enroll-device` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollDeviceBody {
    /// The new device.
    pub device: DeviceKeys,
    /// Keys granted to it; sorted by `key_id`, unique; may be empty.
    pub grants: Vec<KeyGrant>,
    /// OAuth client ID of the application.
    pub client_id: String,
}

fn validate_enroll(v: &EnrollDeviceBody) -> Result<()> {
    ensure(
        sorted_unique_by(&v.grants, |g| g.key_id),
        "grants not sorted by key_id or duplicated",
    )
}

cbor_map!(EnrollDeviceBody {
    device: "device",
    grants: "grants",
    client_id: "client_id",
} validate = validate_enroll);

/// One holder of a new or rotated account key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderGrant {
    /// Holder device.
    pub device_id: DeviceId,
    /// KEM wrap of the seed (`AccountKeyToDevice`).
    pub wrapped_private: Bytes,
}

cbor_map!(HolderGrant {
    device_id: "device_id",
    wrapped_private: "wrapped_private",
});

impl HolderGrant {
    /// The wrap's associated data (E-5.3).
    pub fn ad(&self, account: &AccountId, key: &KeyId, generation: u32) -> KemWrapAd {
        KemWrapAd::AccountKeyToDevice {
            account_id: account.0,
            key_id: key.0,
            generation,
            device_id: self.device_id.0,
        }
    }
}

/// `add-key` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddKeyBody {
    /// Label, at most 128 bytes.
    pub label: String,
    /// First holders; sorted by `device_id`, unique, non-empty.
    pub grants: Vec<HolderGrant>,
    /// `ids::key_id(public)` (recomputed, L1).
    pub key_id: KeyId,
    /// Generation-0 public key.
    pub public: Bytes,
    /// Whether the key is also wrapped to the primary key.
    pub recoverable: bool,
    /// Non-null iff `recoverable` (`AccountKeyToPrimary`).
    pub wrapped_to_primary: Option<Bytes>,
}

fn validate_add_key(v: &AddKeyBody) -> Result<()> {
    check_label(&v.label)?;
    ensure(!v.grants.is_empty(), "add-key needs at least one holder")?;
    ensure(
        sorted_unique_by(&v.grants, |g| g.device_id),
        "grants not sorted by device_id or duplicated",
    )?;
    ensure(
        v.key_id == ids::key_id(&v.public),
        "key_id is not derived from public (E-4)",
    )?;
    ensure(
        v.recoverable == v.wrapped_to_primary.is_some(),
        "wrapped_to_primary must be non-null iff recoverable",
    )
}

cbor_map!(AddKeyBody {
    label: "label",
    grants: "grants",
    key_id: "key_id",
    public: "public",
    recoverable: "recoverable",
    wrapped_to_primary: "wrapped_to_primary",
} validate = validate_add_key);

/// `grant-key` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantKeyBody {
    /// Account key.
    pub key_id: KeyId,
    /// Recipient device.
    pub device_id: DeviceId,
    /// Current generation (L2).
    pub generation: u32,
    /// KEM wrap of the seed (`AccountKeyToDevice`).
    pub wrapped_private: Bytes,
}

cbor_map!(GrantKeyBody {
    key_id: "key_id",
    device_id: "device_id",
    generation: "generation",
    wrapped_private: "wrapped_private",
});

impl GrantKeyBody {
    /// The wrap's associated data (E-5.3).
    pub fn ad(&self, account: &AccountId) -> KemWrapAd {
        KemWrapAd::AccountKeyToDevice {
            account_id: account.0,
            key_id: self.key_id.0,
            generation: self.generation,
            device_id: self.device_id.0,
        }
    }
}

/// A recoverable key re-wrapped to the new primary public key (E-17 issue 16).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryWrap {
    /// The recoverable key.
    pub key_id: KeyId,
    /// KEM wrap to the new primary key (`AccountKeyToPrimary`).
    pub wrapped: Bytes,
    /// That key's current generation.
    pub generation: u32,
}

cbor_map!(RecoveryWrap {
    key_id: "key_id",
    wrapped: "wrapped",
    generation: "generation",
});

/// `rotate-key` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotateKeyBody {
    /// Every remaining holder; sorted by `device_id`, unique, non-empty.
    pub grants: Vec<HolderGrant>,
    /// The key (stable ID).
    pub key_id: KeyId,
    /// New public key of this generation.
    pub public: Bytes,
    /// Non-empty only for primary rotations; sorted by `key_id`, unique.
    pub rewraps: Vec<RecoveryWrap>,
    /// Previous generation + 1.
    pub generation: u32,
    /// Non-null iff this (non-primary) key is recoverable.
    pub wrapped_to_primary: Option<Bytes>,
}

fn validate_rotate(v: &RotateKeyBody) -> Result<()> {
    ensure(!v.grants.is_empty(), "rotate-key needs at least one holder")?;
    ensure(
        sorted_unique_by(&v.grants, |g| g.device_id),
        "grants not sorted by device_id or duplicated",
    )?;
    ensure(
        sorted_unique_by(&v.rewraps, |r| r.key_id),
        "rewraps not sorted by key_id or duplicated",
    )?;
    ensure(v.generation >= 1, "rotated generation must be >= 1")
}

cbor_map!(RotateKeyBody {
    grants: "grants",
    key_id: "key_id",
    public: "public",
    rewraps: "rewraps",
    generation: "generation",
    wrapped_to_primary: "wrapped_to_primary",
} validate = validate_rotate);

/// `remove-device` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveDeviceBody {
    /// Device to remove.
    pub device_id: DeviceId,
}

cbor_map!(RemoveDeviceBody {
    device_id: "device_id"
});

/// `register-machine` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterMachineBody {
    /// Label, at most 128 bytes.
    pub label: String,
    /// Machine account.
    pub account_id: AccountId,
}

fn validate_register(v: &RegisterMachineBody) -> Result<()> {
    check_label(&v.label)
}

cbor_map!(RegisterMachineBody {
    label: "label",
    account_id: "account_id",
} validate = validate_register);

/// `revoke-machine` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokeMachineBody {
    /// Machine account.
    pub account_id: AccountId,
}

cbor_map!(RevokeMachineBody {
    account_id: "account_id"
});

/// `master-key` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MasterKeyBody {
    /// New master signing public key.
    pub master_public: Bytes,
    /// New master KEM public key; MUST be non-null (L1).
    pub master_kem_public: Option<Bytes>,
}

fn validate_master(v: &MasterKeyBody) -> Result<()> {
    ensure(
        v.master_kem_public.is_some(),
        "master_kem_public must be non-null (E-5.2)",
    )
}

cbor_map!(MasterKeyBody {
    master_public: "master_public",
    master_kem_public: "master_kem_public",
} validate = validate_master);

/// A decoded chain body; the kind is implied (E-16.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainBody {
    /// `create`.
    Create(CreateBody),
    /// `enroll-device`.
    EnrollDevice(EnrollDeviceBody),
    /// `add-key`.
    AddKey(AddKeyBody),
    /// `grant-key`.
    GrantKey(GrantKeyBody),
    /// `rotate-key`.
    RotateKey(RotateKeyBody),
    /// `remove-device`.
    RemoveDevice(RemoveDeviceBody),
    /// `register-machine`.
    RegisterMachine(RegisterMachineBody),
    /// `revoke-machine`.
    RevokeMachine(RevokeMachineBody),
    /// `master-key`.
    MasterKey(MasterKeyBody),
}

impl ChainBody {
    /// The entry kind.
    pub fn chain_kind(&self) -> ChainKind {
        match self {
            ChainBody::Create(_) => ChainKind::Create,
            ChainBody::EnrollDevice(_) => ChainKind::EnrollDevice,
            ChainBody::AddKey(_) => ChainKind::AddKey,
            ChainBody::GrantKey(_) => ChainKind::GrantKey,
            ChainBody::RotateKey(_) => ChainKind::RotateKey,
            ChainBody::RemoveDevice(_) => ChainKind::RemoveDevice,
            ChainBody::RegisterMachine(_) => ChainKind::RegisterMachine,
            ChainBody::RevokeMachine(_) => ChainKind::RevokeMachine,
            ChainBody::MasterKey(_) => ChainKind::MasterKey,
        }
    }

    /// The wire `kind` string.
    pub fn kind(&self) -> &'static str {
        self.chain_kind().as_str()
    }

    /// `cbor(body)`, the bytes embedded in `ChainEntry.body`.
    pub fn to_body_bytes(&self) -> Vec<u8> {
        match self {
            ChainBody::Create(b) => b.to_cbor(),
            ChainBody::EnrollDevice(b) => b.to_cbor(),
            ChainBody::AddKey(b) => b.to_cbor(),
            ChainBody::GrantKey(b) => b.to_cbor(),
            ChainBody::RotateKey(b) => b.to_cbor(),
            ChainBody::RemoveDevice(b) => b.to_cbor(),
            ChainBody::RegisterMachine(b) => b.to_cbor(),
            ChainBody::RevokeMachine(b) => b.to_cbor(),
            ChainBody::MasterKey(b) => b.to_cbor(),
        }
    }

    /// Decodes `body` bytes as the body of `kind` (embedded item, exactly one).
    pub fn from_body_bytes(kind: ChainKind, b: &[u8]) -> Result<ChainBody> {
        Ok(match kind {
            ChainKind::Create => ChainBody::Create(from_slice(b)?),
            ChainKind::EnrollDevice => ChainBody::EnrollDevice(from_slice(b)?),
            ChainKind::AddKey => ChainBody::AddKey(from_slice(b)?),
            ChainKind::GrantKey => ChainBody::GrantKey(from_slice(b)?),
            ChainKind::RotateKey => ChainBody::RotateKey(from_slice(b)?),
            ChainKind::RemoveDevice => ChainBody::RemoveDevice(from_slice(b)?),
            ChainKind::RegisterMachine => ChainBody::RegisterMachine(from_slice(b)?),
            ChainKind::RevokeMachine => ChainBody::RevokeMachine(from_slice(b)?),
            ChainKind::MasterKey => ChainBody::MasterKey(from_slice(b)?),
        })
    }

    /// Every signature-suite-prefixed byte string in the body (keys and wraps), for the
    /// suite rule (E-2.8).
    pub fn suite_prefixed(&self) -> Vec<&[u8]> {
        let mut v: Vec<&[u8]> = Vec::new();
        match self {
            ChainBody::Create(b) => {
                v.push(&b.device.dkem_public);
                v.push(&b.device.dsig_public);
                v.push(&b.primary.public);
                if let Some(x) = &b.master_public {
                    v.push(x);
                }
                if let Some(x) = &b.master_kem_public {
                    v.push(x);
                }
            }
            ChainBody::EnrollDevice(b) => {
                v.push(&b.device.dkem_public);
                v.push(&b.device.dsig_public);
                v.extend(b.grants.iter().map(|g| g.wrapped_private.as_slice()));
            }
            ChainBody::AddKey(b) => {
                v.push(&b.public);
                v.extend(b.grants.iter().map(|g| g.wrapped_private.as_slice()));
                if let Some(x) = &b.wrapped_to_primary {
                    v.push(x);
                }
            }
            ChainBody::GrantKey(b) => v.push(&b.wrapped_private),
            ChainBody::RotateKey(b) => {
                v.push(&b.public);
                v.extend(b.grants.iter().map(|g| g.wrapped_private.as_slice()));
                v.extend(b.rewraps.iter().map(|r| r.wrapped.as_slice()));
                if let Some(x) = &b.wrapped_to_primary {
                    v.push(x);
                }
            }
            ChainBody::MasterKey(b) => {
                v.push(&b.master_public);
                if let Some(x) = &b.master_kem_public {
                    v.push(x);
                }
            }
            ChainBody::RemoveDevice(_)
            | ChainBody::RegisterMachine(_)
            | ChainBody::RevokeMachine(_) => {}
        }
        v
    }
}

/// One account chain entry (E-5.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainEntry {
    /// Index; 0 creates the account.
    pub n: u32,
    /// Composite signature over `ctx("fsync chain v1") || cbor(entry \ {sig})`.
    pub sig: Bytes,
    /// Body of the entry's kind.
    pub body: ChainBody,
    /// `chain_entry_hash(entry n-1)`; all zero in entry 0.
    pub prev: Hash32,
    /// Suite (1 in v1).
    pub suite: u8,
    /// Signer.
    pub signer: Signer,
    /// All zero in entry 0; the account ID otherwise.
    pub account_id: AccountId,
}

impl ChainEntry {
    /// Signing context (E-3.2).
    pub const SIG_CTX: &'static str = ctx::CHAIN_SIG;

    /// Map keys in canonical order.
    pub const KEYS: &'static [&'static str] = &[
        "n",
        "sig",
        "body",
        "kind",
        "prev",
        "suite",
        "signer",
        "account_id",
    ];

    fn encode_fields(&self, e: &mut Encoder, with_sig: bool) {
        e.map(if with_sig { 8 } else { 7 });
        e.text("n");
        e.u64(u64::from(self.n));
        if with_sig {
            e.text("sig");
            self.sig.encode(e);
        }
        e.text("body");
        e.bytes(&self.body.to_body_bytes());
        e.text("kind");
        e.text(self.body.kind());
        e.text("prev");
        self.prev.encode(e);
        e.text("suite");
        e.u64(u64::from(self.suite));
        e.text("signer");
        self.signer.encode(e);
        e.text("account_id");
        self.account_id.encode(e);
    }

    /// `cbor(entry \ {sig})` (E-3.2).
    pub fn signed_body(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_fields(&mut e, false);
        e.into_vec()
    }

    /// Signs with `key` and stores the signature (E-3.2).
    pub fn sign(&mut self, key: &SigKeyPair) -> core::result::Result<(), CryptoError> {
        let sig = key.sign(Self::SIG_CTX, &[&self.signed_body()])?;
        self.sig = Bytes(sig.as_bytes().to_vec());
        Ok(())
    }

    /// Deterministic signature for test vectors only (crypto `sign_deterministic`).
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn sign_deterministic(&mut self, key: &SigKeyPair) {
        let sig = key.sign_deterministic(Self::SIG_CTX, &[&self.signed_body()]);
        self.sig = Bytes(sig.as_bytes().to_vec());
    }

    /// `ctx || signed_body` for vectors only; never pass it to crypto (E-3.2).
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn signing_input(&self) -> Vec<u8> {
        [Self::SIG_CTX.as_bytes(), &self.signed_body()].concat()
    }

    /// `chain_entry_hash` (E-3.3), over the full canonical encoding.
    pub fn hash(&self) -> EntryHash {
        ids::chain_entry_hash(&self.to_cbor())
    }

    /// The entry kind.
    pub fn kind(&self) -> ChainKind {
        self.body.chain_kind()
    }

    /// The parsed signature (strict profile, crypto.md C-7.5).
    pub fn signature(&self) -> core::result::Result<Signature, CryptoError> {
        Signature::from_bytes(&self.sig)
    }

    /// For entry 0: the account ID it defines (E-4).
    pub fn derived_account_id(&self) -> AccountId {
        ids::account_id(self)
    }
}

impl Encode for ChainEntry {
    fn encode(&self, e: &mut Encoder) {
        self.encode_fields(e, true);
    }
}

impl Decode for ChainEntry {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let n: u32 = m.req("n")?;
        let sig: Bytes = m.req("sig")?;
        let body_bytes: Bytes = m.req("body")?;
        let kind: String = m.req("kind")?;
        let prev: Hash32 = m.req("prev")?;
        let suite: u8 = m.req("suite")?;
        let signer: Signer = m.req("signer")?;
        let account_id: AccountId = m.req("account_id")?;
        m.finish()?;
        let kind = ChainKind::parse(&kind).ok_or(crate::codec::DecodeError::Invalid(
            "unknown chain entry kind",
        ))?;
        let body = ChainBody::from_body_bytes(kind, &body_bytes)?;
        // L1 (E-5.1)
        ensure(
            (kind == ChainKind::Create) == (n == 0),
            "kind create iff n = 0",
        )?;
        if let ChainBody::Create(c) = &body {
            ensure(account_id.is_zero(), "entry 0 account_id must be zero")?;
            ensure(prev.is_zero(), "entry 0 prev must be zero")?;
            ensure(
                signer == Signer::Device(c.device.device_id),
                "entry 0 must be signed by the device it creates",
            )?;
        } else {
            ensure(
                !account_id.is_zero(),
                "account_id must be set after entry 0",
            )?;
        }
        // Suite rule (E-2.8): equality with every suite byte inside.
        ensure(suite_byte_ok(&sig, suite), "suite byte mismatch (E-2.8)")?;
        check_suite_bytes(suite, body.suite_prefixed())?;
        Ok(ChainEntry {
            n,
            sig,
            body,
            prev,
            suite,
            signer,
            account_id,
        })
    }
}

/// `AccountKeyToPrimary` for a recoverable key wrapped to the primary at generation `pg`.
pub fn primary_wrap_ad(
    account: &AccountId,
    key: &KeyId,
    generation: u32,
    primary_gen: u32,
) -> KemWrapAd {
    KemWrapAd::AccountKeyToPrimary {
        account_id: account.0,
        key_id: key.0,
        generation,
        primary_generation: primary_gen,
    }
}

/// `AccountKeyToMaster` for the master blob (E-5.4).
pub fn master_wrap_ad(account: &AccountId, primary_key: &KeyId, generation: u32) -> KemWrapAd {
    KemWrapAd::AccountKeyToMaster {
        account_id: account.0,
        key_id: primary_key.0,
        generation,
    }
}

#[cfg(test)]
mod tests;
