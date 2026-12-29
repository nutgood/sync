//! `chain::AccountState`: the incremental account-chain verifier shared by server and client
//! (encoding.md E-21.1; spec 4.2; API "The chain entry", "Who may sign").

use std::collections::BTreeMap;
use std::sync::Arc;

use fsync_crypto::kem::KemPublicKey;
use fsync_crypto::sig::{SigPublicKey, Signature};
use fsync_crypto::suite::Suite;
use fsync_crypto::wrap::KemWrapAd;

use super::{ChainBody, ChainEntry, ChainKind, Signer};
use crate::codec::{Bytes, DecodeError, Decoder, Encode, Encoder, Result as DResult, from_slice};
use crate::ids::{self, AccountId, DeviceId, EntryHash, KeyId};
use crate::pin::{Pin, PinError};

/// Snapshot format version (E-21 "Snapshot-encodable").
const SNAPSHOT_FORMAT: u64 = 1;

/// A device as recorded in the chain.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    /// Derived device ID.
    pub device_id: DeviceId,
    /// `DKem` public key.
    pub dkem_public: KemPublicKey,
    /// `DSig` public key.
    pub dsig_public: SigPublicKey,
    /// Label.
    pub label: String,
    /// OAuth client ID (`None` for the device of `create`).
    pub client_id: Option<String>,
    /// Index of the entry that introduced it.
    pub enrolled_n: u32,
    /// Index of the `remove-device` entry, if removed.
    pub removed_n: Option<u32>,
}

/// One generation of an account key.
#[derive(Clone, Debug)]
pub struct KeyGeneration {
    /// Generation number (0 = introduced by `create`/`add-key`).
    pub generation: u32,
    /// Public key of this generation.
    pub public: KemPublicKey,
    /// Index of the entry that introduced this generation.
    pub introduced_n: u32,
    /// Holder devices of this generation and the index of the entry that granted it.
    pub holders: BTreeMap<DeviceId, u32>,
    /// The wrapped seed per holder (absent for the creating device of the primary key).
    pub wraps: BTreeMap<DeviceId, Bytes>,
    /// For a recoverable key: the wrap to the primary key and the primary generation `pg`.
    pub wrapped_to_primary: Option<(Bytes, u32)>,
}

/// An account key with all its generations.
#[derive(Clone, Debug)]
pub struct KeyInfo {
    /// Stable key ID (hash of the generation-0 public key).
    pub key_id: KeyId,
    /// Label (`"primary"` for the primary key).
    pub label: String,
    /// Recoverable through the primary key.
    pub recoverable: bool,
    /// The primary key.
    pub primary: bool,
    /// Generations, ascending.
    pub generations: Vec<KeyGeneration>,
}

impl KeyInfo {
    /// Only a separate, non-primary, non-recovery key can be used for the
    /// server-readable sign-in profile. Never select it for an encrypted space.
    pub fn plaintext_only(&self) -> bool {
        !self.primary && !self.recoverable && self.label == super::PLAINTEXT_ISSUER
    }

    /// The current (newest) generation.
    pub fn current(&self) -> &KeyGeneration {
        // Invariant: every key has at least generation 0.
        &self.generations[self.generations.len() - 1]
    }

    /// The generation numbered `g`.
    pub fn generation(&self, g: u32) -> Option<&KeyGeneration> {
        self.generations.iter().find(|x| x.generation == g)
    }
}

/// A machine account registered in this (owner's) chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineInfo {
    /// Label.
    pub label: String,
    /// Index of the `register-machine` entry.
    pub registered_n: u32,
    /// Index of the `revoke-machine` entry.
    pub revoked_n: Option<u32>,
}

#[derive(Clone, Debug)]
struct MasterKeys {
    public: SigPublicKey,
    kem_public: KemPublicKey,
}

/// Per-entry summary kept for prefix queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntrySummary {
    /// Entry hash.
    pub hash: EntryHash,
    /// Kind.
    pub kind: ChainKind,
    /// Signer.
    pub signer: Signer,
    /// For `create` / `enroll-device`: the device the entry introduced.
    pub enrolled: Option<DeviceId>,
    /// Whether the entry was an `enroll-device` signed by the new device with no grants.
    pub self_enrollment: bool,
}

/// Result of applying one entry.
#[derive(Clone, Debug)]
pub struct ChainApplied {
    /// Index.
    pub n: u32,
    /// `chain_entry_hash`.
    pub hash: EntryHash,
    /// Kind.
    pub kind: ChainKind,
    /// Signer.
    pub signer: Signer,
    /// The account.
    pub account_id: AccountId,
    /// The decoded body.
    pub body: ChainBody,
    /// Whether this was a self-enrollment (`enroll-device`, signer = new device, no grants).
    pub self_enrollment: bool,
}

/// Why an entry was rejected (E-21.1).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ChainError {
    /// L1 → `invalid_request` / client `NonCanonical`.
    #[error("malformed chain entry: {0}")]
    Malformed(DecodeError),
    /// `n` or `prev` mismatch → `chain_conflict` / client `ChainFork`.
    #[error("entry does not extend the chain (expected n = {expected_n})")]
    Stale {
        /// The index the next entry must have.
        expected_n: u32,
    },
    /// Signer may not sign this kind, removed device, or bad signature → `unauthorized`.
    #[error("signer not authorized or signature invalid")]
    Unauthorized,
    /// Unsupported suite → `invalid_request` (chains have no minimum suite).
    #[error("unsupported suite")]
    Suite,
    /// Another L2 rule.
    #[error("chain rule violated: {0}")]
    Rule(&'static str),
}

impl From<DecodeError> for ChainError {
    fn from(e: DecodeError) -> Self {
        ChainError::Malformed(e)
    }
}

fn malformed(msg: &'static str) -> ChainError {
    ChainError::Malformed(DecodeError::Invalid(msg))
}

fn parse_kem(b: &[u8]) -> Result<KemPublicKey, ChainError> {
    KemPublicKey::from_bytes(b).map_err(|_| malformed("invalid KEM public key"))
}

fn parse_sig(b: &[u8]) -> Result<SigPublicKey, ChainError> {
    SigPublicKey::from_bytes(b).map_err(|_| malformed("invalid signature public key"))
}

fn check_kem_wrap_len(b: &[u8]) -> Result<(), ChainError> {
    if b.len() == fsync_crypto::wrap::KEM_WRAP_LEN {
        Ok(())
    } else {
        Err(malformed("KEM wrap has the wrong length"))
    }
}

/// The verified state of one account chain (E-21.1). Cloneable; queries are at the current
/// length unless they take a prefix.
#[derive(Clone, Debug)]
pub struct AccountState {
    account_id: AccountId,
    entries: Vec<EntrySummary>,
    devices: BTreeMap<DeviceId, Arc<DeviceInfo>>,
    keys: BTreeMap<KeyId, Arc<KeyInfo>>,
    primary: KeyId,
    master: Option<Arc<MasterKeys>>,
    machine_owner: Option<AccountId>,
    machines: BTreeMap<AccountId, MachineInfo>,
}

/// Mutation computed by validation and applied infallibly (atomic `apply`).
enum Effect {
    Enroll(Arc<DeviceInfo>, Vec<(KeyId, u32, Bytes)>),
    AddKey(Arc<KeyInfo>),
    Grant {
        key: KeyId,
        device: DeviceId,
        wrapped: Bytes,
    },
    Rotate {
        key: KeyId,
        generation: KeyGeneration,
        rewraps: Vec<(KeyId, Bytes)>,
    },
    Remove(DeviceId),
    Register(AccountId, String),
    Revoke(AccountId),
    Master(Arc<MasterKeys>),
}

impl AccountState {
    /// Verifies entry 0 and returns the new state; `account_id` is derived from the bytes
    /// (E-4).
    pub fn genesis(entry0: &[u8]) -> Result<(AccountState, ChainApplied), ChainError> {
        let e: ChainEntry = from_slice(entry0)?;
        let ChainBody::Create(c) = &e.body else {
            return Err(ChainError::Stale { expected_n: 0 });
        };
        Suite::from_id(e.suite).map_err(|_| ChainError::Suite)?;
        let dkem = parse_kem(&c.device.dkem_public)?;
        let dsig = parse_sig(&c.device.dsig_public)?;
        let primary_pub = parse_kem(&c.primary.public)?;
        let master = match (&c.master_public, &c.master_kem_public) {
            (Some(p), Some(k)) => Some(Arc::new(MasterKeys {
                public: parse_sig(p)?,
                kem_public: parse_kem(k)?,
            })),
            _ => None,
        };
        let sig = Signature::from_bytes(&e.sig).map_err(|_| ChainError::Unauthorized)?;
        dsig.verify(ChainEntry::SIG_CTX, &[&e.signed_body()], &sig)
            .map_err(|_| ChainError::Unauthorized)?;
        let account_id = ids::account_id_of_bytes(entry0);
        let hash = ids::chain_entry_hash(entry0);
        let device_id = c.device.device_id;
        let device = DeviceInfo {
            device_id,
            dkem_public: dkem,
            dsig_public: dsig,
            label: c.device.label.clone(),
            client_id: None,
            enrolled_n: 0,
            removed_n: None,
        };
        let mut holders = BTreeMap::new();
        holders.insert(device_id, 0);
        let key = KeyInfo {
            key_id: c.primary.key_id,
            label: "primary".to_string(),
            recoverable: false,
            primary: true,
            generations: vec![KeyGeneration {
                generation: 0,
                public: primary_pub,
                introduced_n: 0,
                holders,
                wraps: BTreeMap::new(),
                wrapped_to_primary: None,
            }],
        };
        let mut devices = BTreeMap::new();
        devices.insert(device_id, Arc::new(device));
        let mut keys = BTreeMap::new();
        keys.insert(c.primary.key_id, Arc::new(key));
        let st = AccountState {
            account_id,
            entries: vec![EntrySummary {
                hash,
                kind: ChainKind::Create,
                signer: e.signer,
                enrolled: Some(device_id),
                self_enrollment: false,
            }],
            devices,
            keys,
            primary: c.primary.key_id,
            master,
            machine_owner: c.machine_owner,
            machines: BTreeMap::new(),
        };
        let applied = ChainApplied {
            n: 0,
            hash,
            kind: ChainKind::Create,
            signer: e.signer,
            account_id,
            self_enrollment: false,
            body: e.body,
        };
        Ok((st, applied))
    }

    /// Verifies and applies entry `n = len` (E-21.1). Atomic: on `Err` the state is
    /// unchanged.
    pub fn apply(&mut self, entry: &[u8]) -> Result<ChainApplied, ChainError> {
        // L1
        let e: ChainEntry = from_slice(entry)?;
        if e.n == 0 {
            // A second `create` (L1 forces kind create at n = 0).
            return Err(ChainError::Stale {
                expected_n: self.len(),
            });
        }
        if e.account_id != self.account_id {
            return Err(malformed("account_id does not match the chain"));
        }
        // Parse every key in the body (L1, lengths checked by crypto, E-2.6).
        let parsed = self.parse_body_keys(&e.body)?;
        // Position
        if e.n != self.len() || e.prev.0 != self.head_hash().0 {
            return Err(ChainError::Stale {
                expected_n: self.len(),
            });
        }
        Suite::from_id(e.suite).map_err(|_| ChainError::Suite)?;
        // Signer key and who may sign (API table)
        let n = e.n;
        let (key, self_enroll) = self.signer_key(&e, &parsed)?;
        self.who_may_sign(&e, self_enroll)?;
        // Signature
        let sig = Signature::from_bytes(&e.sig).map_err(|_| ChainError::Unauthorized)?;
        key.verify(ChainEntry::SIG_CTX, &[&e.signed_body()], &sig)
            .map_err(|_| ChainError::Unauthorized)?;
        // L2 rules, computing the effect
        let effect = self.rules(&e, n, parsed)?;
        let hash = ids::chain_entry_hash(entry);
        let enrolled = match &e.body {
            ChainBody::EnrollDevice(b) => Some(b.device.device_id),
            _ => None,
        };
        // Commit (infallible)
        self.commit(effect, n);
        self.entries.push(EntrySummary {
            hash,
            kind: e.kind(),
            signer: e.signer,
            enrolled,
            self_enrollment: self_enroll,
        });
        Ok(ChainApplied {
            n,
            hash,
            kind: e.kind(),
            signer: e.signer,
            account_id: self.account_id,
            self_enrollment: self_enroll,
            body: e.body,
        })
    }

    fn parse_body_keys(&self, body: &ChainBody) -> Result<ParsedKeys, ChainError> {
        let mut p = ParsedKeys::default();
        match body {
            ChainBody::Create(_) => {}
            ChainBody::EnrollDevice(b) => {
                p.dkem = Some(parse_kem(&b.device.dkem_public)?);
                p.dsig = Some(parse_sig(&b.device.dsig_public)?);
                for g in &b.grants {
                    check_kem_wrap_len(&g.wrapped_private)?;
                }
            }
            ChainBody::AddKey(b) => {
                p.kem = Some(parse_kem(&b.public)?);
                for g in &b.grants {
                    check_kem_wrap_len(&g.wrapped_private)?;
                }
                if let Some(w) = &b.wrapped_to_primary {
                    check_kem_wrap_len(w)?;
                }
            }
            ChainBody::GrantKey(b) => check_kem_wrap_len(&b.wrapped_private)?,
            ChainBody::RotateKey(b) => {
                p.kem = Some(parse_kem(&b.public)?);
                for g in &b.grants {
                    check_kem_wrap_len(&g.wrapped_private)?;
                }
                for r in &b.rewraps {
                    check_kem_wrap_len(&r.wrapped)?;
                }
                if let Some(w) = &b.wrapped_to_primary {
                    check_kem_wrap_len(w)?;
                }
            }
            ChainBody::MasterKey(b) => {
                p.dsig = Some(parse_sig(&b.master_public)?);
                if let Some(k) = &b.master_kem_public {
                    p.kem = Some(parse_kem(k)?);
                }
            }
            ChainBody::RemoveDevice(_)
            | ChainBody::RegisterMachine(_)
            | ChainBody::RevokeMachine(_) => {}
        }
        Ok(p)
    }

    /// The key that must have signed `e`, and whether `e` is a self-enrollment (E-5.1).
    fn signer_key(
        &self,
        e: &ChainEntry,
        parsed: &ParsedKeys,
    ) -> Result<(SigPublicKey, bool), ChainError> {
        match e.signer {
            Signer::Master => {
                if !matches!(e.kind(), ChainKind::EnrollDevice | ChainKind::MasterKey) {
                    return Err(ChainError::Unauthorized);
                }
                let m = self.master.as_ref().ok_or(ChainError::Unauthorized)?;
                Ok((m.public.clone(), false))
            }
            Signer::Device(d) => {
                if let ChainBody::EnrollDevice(b) = &e.body
                    && b.device.device_id == d
                {
                    // Self-enrollment: the keys in the body itself (E-5.1).
                    if !b.grants.is_empty() {
                        return Err(ChainError::Unauthorized);
                    }
                    if self.devices.contains_key(&d) {
                        return Err(ChainError::Rule("device already enrolled"));
                    }
                    let k = parsed.dsig.clone().ok_or(ChainError::Unauthorized)?;
                    return Ok((k, true));
                }
                let info = self.devices.get(&d).ok_or(ChainError::Unauthorized)?;
                if info.removed_n.is_some() {
                    return Err(ChainError::Unauthorized);
                }
                Ok((info.dsig_public.clone(), false))
            }
        }
    }

    /// The API "Who may sign" table and spec 4.2 "Authority".
    fn who_may_sign(&self, e: &ChainEntry, self_enroll: bool) -> Result<(), ChainError> {
        let dev = match e.signer {
            Signer::Device(d) => Some(d),
            Signer::Master => None,
        };
        let primary_holder = dev.is_some_and(|d| self.is_primary_holder(&d));
        let ok = match &e.body {
            ChainBody::Create(_) => false,
            ChainBody::EnrollDevice(b) => match dev {
                None => true, // master
                Some(_) if self_enroll => true,
                // An existing device approves: it must hold the primary key (spec 4.2
                // "Holders of the primary key also add ... any device") and every granted
                // key (API table). Implementation note encoding-1.
                Some(d) => primary_holder && b.grants.iter().all(|g| self.holds_key(&d, &g.key_id)),
            },
            ChainBody::AddKey(_) => dev.is_some(),
            ChainBody::GrantKey(b) => dev.is_some_and(|d| self.holds_key(&d, &b.key_id)),
            ChainBody::RotateKey(b) => dev.is_some_and(|d| self.holds_key(&d, &b.key_id)),
            ChainBody::RemoveDevice(b) => primary_holder || dev == Some(b.device_id),
            ChainBody::RegisterMachine(_) | ChainBody::RevokeMachine(_) => primary_holder,
            ChainBody::MasterKey(_) => dev.is_none() || primary_holder,
        };
        if ok {
            Ok(())
        } else {
            Err(ChainError::Unauthorized)
        }
    }

    fn rules(&self, e: &ChainEntry, n: u32, parsed: ParsedKeys) -> Result<Effect, ChainError> {
        match &e.body {
            ChainBody::Create(_) => Err(ChainError::Rule("create only at n = 0")),
            ChainBody::EnrollDevice(b) => {
                let d = b.device.device_id;
                if self.devices.contains_key(&d) {
                    return Err(ChainError::Rule("device already enrolled"));
                }
                let mut grants = Vec::with_capacity(b.grants.len());
                for g in &b.grants {
                    let k = self
                        .keys
                        .get(&g.key_id)
                        .ok_or(ChainError::Rule("grant of an unknown key"))?;
                    if k.current().generation != g.generation {
                        return Err(ChainError::Rule("grant is not of the current generation"));
                    }
                    grants.push((g.key_id, g.generation, g.wrapped_private.clone()));
                }
                let (Some(dkem), Some(dsig)) = (parsed.dkem, parsed.dsig) else {
                    return Err(malformed("missing device keys"));
                };
                Ok(Effect::Enroll(
                    Arc::new(DeviceInfo {
                        device_id: d,
                        dkem_public: dkem,
                        dsig_public: dsig,
                        label: b.device.label.clone(),
                        client_id: Some(b.client_id.clone()),
                        enrolled_n: n,
                        removed_n: None,
                    }),
                    grants,
                ))
            }
            ChainBody::AddKey(b) => {
                if self.keys.contains_key(&b.key_id) {
                    return Err(ChainError::Rule("key already exists"));
                }
                let mut holders = BTreeMap::new();
                let mut wraps = BTreeMap::new();
                for g in &b.grants {
                    if !self.device_current(&g.device_id) {
                        return Err(ChainError::Rule("grant to a device that is not current"));
                    }
                    holders.insert(g.device_id, n);
                    wraps.insert(g.device_id, g.wrapped_private.clone());
                }
                let pg = self.primary_info().current().generation;
                let public = parsed.kem.ok_or(malformed("missing public key"))?;
                Ok(Effect::AddKey(Arc::new(KeyInfo {
                    key_id: b.key_id,
                    label: b.label.clone(),
                    recoverable: b.recoverable,
                    primary: false,
                    generations: vec![KeyGeneration {
                        generation: 0,
                        public,
                        introduced_n: n,
                        holders,
                        wraps,
                        wrapped_to_primary: b.wrapped_to_primary.clone().map(|w| (w, pg)),
                    }],
                })))
            }
            ChainBody::GrantKey(b) => {
                let k = self
                    .keys
                    .get(&b.key_id)
                    .ok_or(ChainError::Rule("grant of an unknown key"))?;
                if k.current().generation != b.generation {
                    return Err(ChainError::Rule("grant is not of the current generation"));
                }
                if !self.device_current(&b.device_id) {
                    return Err(ChainError::Rule("grant to a device that is not current"));
                }
                if k.current().holders.contains_key(&b.device_id) {
                    return Err(ChainError::Rule("device already holds the key"));
                }
                Ok(Effect::Grant {
                    key: b.key_id,
                    device: b.device_id,
                    wrapped: b.wrapped_private.clone(),
                })
            }
            ChainBody::RotateKey(b) => {
                let k = self
                    .keys
                    .get(&b.key_id)
                    .ok_or(ChainError::Rule("rotation of an unknown key"))?;
                let cur = k.current().generation;
                if b.generation
                    != cur
                        .checked_add(1)
                        .ok_or(ChainError::Rule("generation overflow"))?
                {
                    return Err(ChainError::Rule("generation must be previous + 1"));
                }
                let mut holders = BTreeMap::new();
                let mut wraps = BTreeMap::new();
                for g in &b.grants {
                    if !self.device_current(&g.device_id) {
                        return Err(ChainError::Rule("grant to a device that is not current"));
                    }
                    holders.insert(g.device_id, n);
                    wraps.insert(g.device_id, g.wrapped_private.clone());
                }
                let mut rewraps = Vec::new();
                let wrapped_to_primary;
                if k.primary {
                    if b.wrapped_to_primary.is_some() {
                        return Err(ChainError::Rule(
                            "the primary key has no wrapped_to_primary",
                        ));
                    }
                    // exactly one rewrap per recoverable key, at its current generation
                    let expected: Vec<(KeyId, u32)> = self
                        .keys
                        .values()
                        .filter(|x| x.recoverable && !x.primary)
                        .map(|x| (x.key_id, x.current().generation))
                        .collect();
                    let got: Vec<(KeyId, u32)> =
                        b.rewraps.iter().map(|r| (r.key_id, r.generation)).collect();
                    if expected != got {
                        return Err(ChainError::Rule(
                            "rewraps must cover exactly the recoverable keys at their current generation",
                        ));
                    }
                    rewraps = b
                        .rewraps
                        .iter()
                        .map(|r| (r.key_id, r.wrapped.clone()))
                        .collect();
                    wrapped_to_primary = None;
                } else {
                    if !b.rewraps.is_empty() {
                        return Err(ChainError::Rule("rewraps only in a primary rotation"));
                    }
                    if b.wrapped_to_primary.is_some() != k.recoverable {
                        return Err(ChainError::Rule(
                            "wrapped_to_primary must be non-null iff the key is recoverable",
                        ));
                    }
                    let pg = self.primary_info().current().generation;
                    wrapped_to_primary = b.wrapped_to_primary.clone().map(|w| (w, pg));
                }
                let public = parsed.kem.ok_or(malformed("missing public key"))?;
                Ok(Effect::Rotate {
                    key: b.key_id,
                    generation: KeyGeneration {
                        generation: b.generation,
                        public,
                        introduced_n: n,
                        holders,
                        wraps,
                        wrapped_to_primary,
                    },
                    rewraps,
                })
            }
            ChainBody::RemoveDevice(b) => {
                if !self.device_current(&b.device_id) {
                    return Err(ChainError::Rule("device is not current"));
                }
                Ok(Effect::Remove(b.device_id))
            }
            ChainBody::RegisterMachine(b) => {
                if b.account_id == self.account_id {
                    return Err(ChainError::Rule("an account cannot register itself"));
                }
                if self.machine_registered(&b.account_id) {
                    return Err(ChainError::Rule("machine already registered"));
                }
                Ok(Effect::Register(b.account_id, b.label.clone()))
            }
            ChainBody::RevokeMachine(b) => {
                if !self.machine_registered(&b.account_id) {
                    return Err(ChainError::Rule("machine is not registered"));
                }
                Ok(Effect::Revoke(b.account_id))
            }
            ChainBody::MasterKey(_) => {
                if self.machine_owner.is_some() {
                    return Err(ChainError::Rule("machine accounts have no master key"));
                }
                let (Some(public), Some(kem_public)) = (parsed.dsig, parsed.kem) else {
                    return Err(malformed("missing master keys"));
                };
                Ok(Effect::Master(Arc::new(MasterKeys { public, kem_public })))
            }
        }
    }

    fn commit(&mut self, effect: Effect, n: u32) {
        match effect {
            Effect::Enroll(dev, grants) => {
                let d = dev.device_id;
                self.devices.insert(d, dev);
                for (k, _g, w) in grants {
                    if let Some(info) = self.keys.get_mut(&k) {
                        let info = Arc::make_mut(info);
                        if let Some(cur) = info.generations.last_mut() {
                            cur.holders.insert(d, n);
                            cur.wraps.insert(d, w);
                        }
                    }
                }
            }
            Effect::AddKey(k) => {
                self.keys.insert(k.key_id, k);
            }
            Effect::Grant {
                key,
                device,
                wrapped,
            } => {
                if let Some(info) = self.keys.get_mut(&key) {
                    let info = Arc::make_mut(info);
                    if let Some(cur) = info.generations.last_mut() {
                        cur.holders.insert(device, n);
                        cur.wraps.insert(device, wrapped);
                    }
                }
            }
            Effect::Rotate {
                key,
                generation,
                rewraps,
            } => {
                let new_pg = generation.generation;
                if let Some(info) = self.keys.get_mut(&key) {
                    Arc::make_mut(info).generations.push(generation);
                }
                for (k, w) in rewraps {
                    if let Some(info) = self.keys.get_mut(&k) {
                        let info = Arc::make_mut(info);
                        if let Some(cur) = info.generations.last_mut() {
                            cur.wrapped_to_primary = Some((w, new_pg));
                        }
                    }
                }
            }
            Effect::Remove(d) => {
                if let Some(dev) = self.devices.get_mut(&d) {
                    Arc::make_mut(dev).removed_n = Some(n);
                }
            }
            Effect::Register(m, label) => {
                self.machines.insert(
                    m,
                    MachineInfo {
                        label,
                        registered_n: n,
                        revoked_n: None,
                    },
                );
            }
            Effect::Revoke(m) => {
                if let Some(x) = self.machines.get_mut(&m) {
                    x.revoked_n = Some(n);
                }
            }
            Effect::Master(m) => self.master = Some(m),
        }
    }

    // ---------------------------------------------------------------- identity

    /// The account ID (E-4).
    pub fn account_id(&self) -> AccountId {
        self.account_id
    }

    /// Number of entries.
    pub fn len(&self) -> u32 {
        self.entries.len() as u32
    }

    /// Always false: a state has at least entry 0.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Hash of the newest entry.
    pub fn head_hash(&self) -> EntryHash {
        self.entries[self.entries.len() - 1].hash
    }

    /// Hash of entry `n`.
    pub fn hash_at(&self, n: u32) -> Option<EntryHash> {
        self.entries.get(n as usize).map(|e| e.hash)
    }

    /// Summary of entry `n`.
    pub fn entry(&self, n: u32) -> Option<&EntrySummary> {
        self.entries.get(n as usize)
    }

    /// The device introduced by entry `n` (`create` or `enroll-device`).
    pub fn enrolled_by(&self, n: u32) -> Option<DeviceId> {
        self.entry(n).and_then(|e| e.enrolled)
    }

    /// The pin of the newest entry (spec 4.2).
    pub fn pin(&self) -> Pin {
        Pin {
            n: self.len() - 1,
            hash: self.head_hash(),
        }
    }

    /// Whether this chain extends `pin` (spec 4.2: reject a shorter or diverging chain).
    pub fn extends(&self, pin: &Pin) -> Result<(), PinError> {
        pin.check(self.len(), |i| self.hash_at(i))
    }

    /// `Some(owner)` iff this is a machine account.
    pub fn machine_owner(&self) -> Option<AccountId> {
        self.machine_owner
    }

    /// Current master signing public key (`None` for machine accounts).
    pub fn master_public(&self) -> Option<&SigPublicKey> {
        self.master.as_ref().map(|m| &m.public)
    }

    /// Current master KEM public key (`None` for machine accounts).
    pub fn master_kem_public(&self) -> Option<&KemPublicKey> {
        self.master.as_ref().map(|m| &m.kem_public)
    }

    // ---------------------------------------------------------------- devices

    /// A device ever enrolled.
    pub fn device(&self, d: &DeviceId) -> Option<&DeviceInfo> {
        self.devices.get(d).map(|x| x.as_ref())
    }

    /// Enrolled and not removed (the server's rule, spec 6.4 step 1).
    pub fn device_current(&self, d: &DeviceId) -> bool {
        self.devices.get(d).is_some_and(|x| x.removed_n.is_none())
    }

    /// Enrolled, and not removed before chain index `min_chain_len` (client.md C-6.7,
    /// spec 6.5 step 2): `removed_n` is `None` or `>= min_chain_len`. This says nothing
    /// about key holding: a self-enrolled device is valid here, so verifiers of keyring
    /// entries and batches also need [`device_held_key`](Self::device_held_key) (see
    /// `keyring::state::SignerLookup`).
    pub fn device_valid(&self, d: &DeviceId, min_chain_len: u32) -> bool {
        self.devices
            .get(d)
            .is_some_and(|x| x.removed_n.is_none_or(|r| r >= min_chain_len))
    }

    /// Every device ever enrolled.
    pub fn devices(&self) -> impl Iterator<Item = &DeviceInfo> {
        self.devices.values().map(|x| x.as_ref())
    }

    // ---------------------------------------------------------------- account keys

    /// An account key.
    pub fn key(&self, k: &KeyId) -> Option<&KeyInfo> {
        self.keys.get(k).map(|x| x.as_ref())
    }

    /// Whether this is the dedicated, sessionless plaintext enrollment signer.
    pub fn plaintext_issuer(&self, id: &DeviceId) -> bool {
        self.device(id)
            .is_some_and(|d| d.client_id.as_deref() == Some(super::PLAINTEXT_ISSUER))
    }

    /// Every account key.
    pub fn keys(&self) -> impl Iterator<Item = &KeyInfo> {
        self.keys.values().map(|x| x.as_ref())
    }

    /// Whether the key exists.
    pub fn key_exists(&self, k: &KeyId) -> bool {
        self.keys.contains_key(k)
    }

    /// The current generation of a key.
    pub fn current_generation(&self, k: &KeyId) -> Option<&KeyGeneration> {
        self.key(k).map(|x| x.current())
    }

    /// The generation current as of chain prefix `len` (entries `0..len-1`): the newest
    /// generation with `introduced_n < len`.
    pub fn generation_at(&self, k: &KeyId, len: u32) -> Option<&KeyGeneration> {
        self.key(k)?
            .generations
            .iter()
            .rev()
            .find(|g| g.introduced_n < len)
    }

    /// Whether `d` is a current device holding the current generation of `k`.
    pub fn holds_key(&self, d: &DeviceId, k: &KeyId) -> bool {
        self.device_current(d)
            && self
                .key(k)
                .is_some_and(|x| x.current().holders.contains_key(d))
    }

    /// A primary holder may read a recoverable app key (section 4.2).
    /// This is *not* a holder grant. In particular it cannot authorize a
    /// signature, checkpoint, device grant or key rotation.
    pub fn reads_via_primary(&self, device: &DeviceId, key: &KeyId) -> bool {
        self.key(key).is_some_and(|k| {
            !k.primary
                && k.recoverable
                && self.is_primary_holder(device)
                && !k.current().holders.contains_key(device)
        })
    }

    /// Whether `d` was ever granted generation `min_gen` or a later generation of `k`, in
    /// this (append-only) chain. The time-tolerant form of [`holds_key`](Self::holds_key)
    /// that verifiers use with the keyring's `key_gen` (spec 4.2 "Authority": a device
    /// holding only another key affects nothing outside it; API "Authorization"; keyring
    /// implementation note encoding-SEC-1).
    pub fn device_held_key(&self, d: &DeviceId, k: &KeyId, min_gen: u32) -> bool {
        self.key(k).is_some_and(|x| {
            x.generations
                .iter()
                .any(|g| g.generation >= min_gen && g.holders.contains_key(d))
        })
    }

    /// A signed-in, enrolled human device. An unapproved device, the
    /// sessionless enrollment authority and machines cannot use a server share.
    pub fn server_share_holder(&self, device: &DeviceId) -> bool {
        self.machine_owner().is_none()
            && !self.plaintext_issuer(device)
            && (self.is_primary_holder(device)
                || self
                    .keys()
                    .any(|k| k.plaintext_only() && self.holds_key(device, &k.key_id)))
    }

    /// Historical counterpart for replay of signed edits. Device validity
    /// at the log prefix is checked separately, as for a direct member.
    pub fn held_server_share_key(&self, device: &DeviceId) -> bool {
        self.machine_owner().is_none()
            && !self.plaintext_issuer(device)
            && (self.device_held_key(device, &self.primary, 0)
                || self
                    .keys()
                    .any(|k| k.plaintext_only() && self.device_held_key(device, &k.key_id, 0)))
    }

    /// The primary key's ID.
    pub fn primary_key_id(&self) -> KeyId {
        self.primary
    }

    fn primary_info(&self) -> &KeyInfo {
        // Invariant: the primary key exists from entry 0 on.
        self.keys
            .get(&self.primary)
            .map(|x| x.as_ref())
            .expect("primary key present")
    }

    /// Whether `d` holds the primary key at its current generation.
    pub fn is_primary_holder(&self, d: &DeviceId) -> bool {
        self.holds_key(d, &self.primary)
    }

    /// Every wrapped key seed addressed to `d`, with its AD, for unwrapping with the
    /// device's `DKem` (C-6.3).
    pub fn grants_to(&self, d: &DeviceId) -> impl Iterator<Item = (KeyId, u32, &[u8], KemWrapAd)> {
        let account = self.account_id;
        let d = *d;
        self.keys.values().flat_map(move |k| {
            k.generations.iter().filter_map(move |g| {
                g.wraps.get(&d).map(|w| {
                    (
                        k.key_id,
                        g.generation,
                        w.as_slice(),
                        KemWrapAd::AccountKeyToDevice {
                            account_id: account.0,
                            key_id: k.key_id.0,
                            generation: g.generation,
                            device_id: d.0,
                        },
                    )
                })
            })
        })
    }

    // ---------------------------------------------------------------- machines

    /// Registered in this chain and not revoked.
    pub fn machine_registered(&self, m: &AccountId) -> bool {
        self.machines.get(m).is_some_and(|x| x.revoked_n.is_none())
    }

    /// Machine registrations.
    pub fn machines(&self) -> impl Iterator<Item = (&AccountId, &MachineInfo)> {
        self.machines.iter()
    }

    // ---------------------------------------------------------------- snapshot

    /// FS-CBOR `[format: 1, len, head_hash, ...]` (E-21).
    pub fn to_snapshot(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(10);
        e.u64(SNAPSHOT_FORMAT);
        e.u64(u64::from(self.len()));
        self.head_hash().encode(&mut e);
        self.account_id.encode(&mut e);
        self.primary.encode(&mut e);
        self.machine_owner.encode(&mut e);
        match &self.master {
            None => e.null(),
            Some(m) => {
                e.array(2);
                e.bytes(m.public.as_bytes());
                e.bytes(m.kem_public.as_bytes());
            }
        }
        e.array(self.entries.len());
        for s in &self.entries {
            e.array(5);
            s.hash.encode(&mut e);
            e.text(s.kind.as_str());
            s.signer.encode(&mut e);
            s.enrolled.encode(&mut e);
            e.bool(s.self_enrollment);
        }
        e.array(self.devices.len());
        for d in self.devices.values() {
            e.array(7);
            d.device_id.encode(&mut e);
            e.bytes(d.dkem_public.as_bytes());
            e.bytes(d.dsig_public.as_bytes());
            e.text(&d.label);
            d.client_id.encode(&mut e);
            e.u64(u64::from(d.enrolled_n));
            d.removed_n.encode(&mut e);
        }
        e.array(self.keys.len());
        for k in self.keys.values() {
            e.array(5);
            k.key_id.encode(&mut e);
            e.text(&k.label);
            e.bool(k.recoverable);
            e.bool(k.primary);
            e.array(k.generations.len());
            for g in &k.generations {
                e.array(6);
                e.u64(u64::from(g.generation));
                e.bytes(g.public.as_bytes());
                e.u64(u64::from(g.introduced_n));
                e.array(g.holders.len());
                for (d, gn) in &g.holders {
                    e.array(3);
                    d.encode(&mut e);
                    e.u64(u64::from(*gn));
                    g.wraps.get(d).encode(&mut e);
                }
                match &g.wrapped_to_primary {
                    None => e.null(),
                    Some((w, pg)) => {
                        e.array(2);
                        w.encode(&mut e);
                        e.u64(u64::from(*pg));
                    }
                }
                e.null(); // reserved
            }
        }
        e.array(self.machines.len());
        for (m, x) in &self.machines {
            e.array(4);
            m.encode(&mut e);
            e.text(&x.label);
            e.u64(u64::from(x.registered_n));
            x.revoked_n.encode(&mut e);
        }
        e.into_vec()
    }

    /// Restores a snapshot written by [`to_snapshot`](Self::to_snapshot). Callers check
    /// `len()` and `head_hash()` against their stored rows before trusting it.
    pub fn from_snapshot(b: &[u8]) -> DResult<Self> {
        let bad = |_| DecodeError::Invalid("snapshot key does not parse");
        let mut d = Decoder::new(b);
        d.array_of(10)?;
        if d.u64()? != SNAPSHOT_FORMAT {
            return Err(DecodeError::Invalid("unknown snapshot format"));
        }
        let len = d.u32()?;
        let head: EntryHash = d.decode()?;
        let account_id: AccountId = d.decode()?;
        let primary: KeyId = d.decode()?;
        let machine_owner: Option<AccountId> = d.decode()?;
        let master = if d.peek_null()? {
            d.null()?;
            None
        } else {
            d.array_of(2)?;
            let p = SigPublicKey::from_bytes(d.bytes()?).map_err(bad)?;
            let k = KemPublicKey::from_bytes(d.bytes()?).map_err(bad)?;
            Some(Arc::new(MasterKeys {
                public: p,
                kem_public: k,
            }))
        };
        let n = d.array()?;
        let mut entries = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            d.array_of(5)?;
            let hash = d.decode()?;
            let kind = ChainKind::parse(d.text()?).ok_or(DecodeError::Invalid("snapshot kind"))?;
            let signer = d.decode()?;
            let enrolled = d.decode()?;
            let self_enrollment = d.bool()?;
            entries.push(EntrySummary {
                hash,
                kind,
                signer,
                enrolled,
                self_enrollment,
            });
        }
        let n = d.array()?;
        let mut devices = BTreeMap::new();
        for _ in 0..n {
            d.array_of(7)?;
            let device_id: DeviceId = d.decode()?;
            let dkem_public = KemPublicKey::from_bytes(d.bytes()?).map_err(bad)?;
            let dsig_public = SigPublicKey::from_bytes(d.bytes()?).map_err(bad)?;
            let label = d.text()?.to_string();
            let client_id = d.decode()?;
            let enrolled_n = d.u32()?;
            let removed_n = d.decode()?;
            devices.insert(
                device_id,
                Arc::new(DeviceInfo {
                    device_id,
                    dkem_public,
                    dsig_public,
                    label,
                    client_id,
                    enrolled_n,
                    removed_n,
                }),
            );
        }
        let n = d.array()?;
        let mut keys = BTreeMap::new();
        for _ in 0..n {
            d.array_of(5)?;
            let key_id: KeyId = d.decode()?;
            let label = d.text()?.to_string();
            let recoverable = d.bool()?;
            let is_primary = d.bool()?;
            let gn = d.array()?;
            let mut generations = Vec::new();
            for _ in 0..gn {
                d.array_of(6)?;
                let generation = d.u32()?;
                let public = KemPublicKey::from_bytes(d.bytes()?).map_err(bad)?;
                let introduced_n = d.u32()?;
                let hn = d.array()?;
                let mut holders = BTreeMap::new();
                let mut wraps = BTreeMap::new();
                for _ in 0..hn {
                    d.array_of(3)?;
                    let dev: DeviceId = d.decode()?;
                    holders.insert(dev, d.u32()?);
                    if let Some(w) = d.decode::<Option<Bytes>>()? {
                        wraps.insert(dev, w);
                    }
                }
                let wrapped_to_primary = if d.peek_null()? {
                    d.null()?;
                    None
                } else {
                    d.array_of(2)?;
                    Some((d.decode::<Bytes>()?, d.u32()?))
                };
                d.null()?;
                generations.push(KeyGeneration {
                    generation,
                    public,
                    introduced_n,
                    holders,
                    wraps,
                    wrapped_to_primary,
                });
            }
            if generations.is_empty() {
                return Err(DecodeError::Invalid("snapshot key without generations"));
            }
            keys.insert(
                key_id,
                Arc::new(KeyInfo {
                    key_id,
                    label,
                    recoverable,
                    primary: is_primary,
                    generations,
                }),
            );
        }
        let n = d.array()?;
        let mut machines = BTreeMap::new();
        for _ in 0..n {
            d.array_of(4)?;
            let m: AccountId = d.decode()?;
            let label = d.text()?.to_string();
            let registered_n = d.u32()?;
            let revoked_n = d.decode()?;
            machines.insert(
                m,
                MachineInfo {
                    label,
                    registered_n,
                    revoked_n,
                },
            );
        }
        d.finish()?;
        if entries.is_empty()
            || entries.len() != len as usize
            || entries[entries.len() - 1].hash != head
            || !keys.contains_key(&primary)
        {
            return Err(DecodeError::Invalid("inconsistent snapshot"));
        }
        Ok(AccountState {
            account_id,
            entries,
            devices,
            keys,
            primary,
            master,
            machine_owner,
            machines,
        })
    }
}

#[derive(Default)]
struct ParsedKeys {
    dkem: Option<KemPublicKey>,
    dsig: Option<SigPublicKey>,
    kem: Option<KemPublicKey>,
}

#[cfg(test)]
mod tests;
