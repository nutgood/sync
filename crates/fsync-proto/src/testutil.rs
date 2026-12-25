#![allow(dead_code)]
//! Test fixtures: deterministic keys, signed account chains and keyrings.

use std::collections::BTreeMap;
use std::sync::Arc;

use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::KeySeed;
use fsync_crypto::sig::{SigKeyPair, SigPublicKey};
use fsync_crypto::wrap::{KEM_WRAP_LEN, SYM_WRAP_LEN};

use crate::chain::state::{AccountState, ChainApplied, ChainError};
use crate::chain::{ChainBody, ChainEntry, CreateBody, DeviceKeys, PrimaryKey, Signer};
use crate::codec::{Bytes, Encode};
use crate::ids::{self, AccountId, DeviceId, HEAD_0, Hash32, KeyId, MemberId, SpaceId};
use crate::keyring::state::{
    AppliedEntry, AtMinChainLen, CurrentDevices, KeyringError, KeyringState, SignerError,
    SignerLookup,
};
use crate::keyring::{
    EpochBody, GenesisBody, History, KeyringBody, KeyringEntry, MemberKind, MemberRecord,
    MemberWrap, ParentWrap, Role,
};

pub fn seed(b: u8) -> KeySeed {
    KeySeed::from_bytes([b; 32])
}

/// A KEM wrap placeholder of the right length (state machines never open wraps).
pub fn fake_kem_wrap() -> Bytes {
    let mut v = vec![0x5a; KEM_WRAP_LEN];
    v[0] = 1;
    Bytes(v)
}

pub fn fake_sym_wrap(fill: u8) -> [u8; SYM_WRAP_LEN] {
    let mut v = [fill; SYM_WRAP_LEN];
    v[0] = 1;
    v
}

pub fn kem_public(seed_byte: u8) -> Bytes {
    Bytes(
        KemKeyPair::from_seed(&seed(seed_byte))
            .public_key()
            .as_bytes()
            .to_vec(),
    )
}

/// A device with deterministic keys.
pub struct Dev {
    pub sig: SigKeyPair,
    pub kem: KemKeyPair,
    pub id: DeviceId,
}

impl Dev {
    pub fn new(s: u8) -> Dev {
        let sig = SigKeyPair::from_seed(&seed(s));
        let kem = KemKeyPair::from_seed(&seed(s.wrapping_add(0x80)));
        let id = ids::device_id(sig.public_key().as_bytes(), kem.public_key().as_bytes());
        Dev { sig, kem, id }
    }

    pub fn keys(&self, label: &str) -> DeviceKeys {
        DeviceKeys {
            label: label.to_string(),
            device_id: self.id,
            dkem_public: Bytes(self.kem.public_key().as_bytes().to_vec()),
            dsig_public: Bytes(self.sig.public_key().as_bytes().to_vec()),
        }
    }
}

/// An account with its chain.
pub struct Account {
    pub id: AccountId,
    pub state: AccountState,
    pub entries: Vec<Vec<u8>>,
    pub dev: Dev,
    pub primary: KemKeyPair,
    pub master: Option<SigKeyPair>,
}

pub fn create_body(
    dev: &Dev,
    primary: &KemKeyPair,
    master: Option<&SigKeyPair>,
    machine_owner: Option<AccountId>,
) -> CreateBody {
    let pp = primary.public_key().as_bytes().to_vec();
    CreateBody {
        device: dev.keys("first"),
        primary: PrimaryKey {
            key_id: ids::key_id(&pp),
            public: Bytes(pp),
        },
        machine_owner,
        master_public: master.map(|m| Bytes(m.public_key().as_bytes().to_vec())),
        master_kem_public: master.map(|_| kem_public(0xee)),
    }
}

pub fn entry0(body: CreateBody, dev: &Dev) -> ChainEntry {
    let mut e = ChainEntry {
        n: 0,
        sig: Bytes::default(),
        signer: Signer::Device(body.device.device_id),
        body: ChainBody::Create(body),
        prev: Hash32::default(),
        suite: 1,
        account_id: AccountId::default(),
    };
    e.sign_deterministic(&dev.sig);
    e
}

impl Account {
    /// A person account (with a master key) whose first device has seed `s`.
    pub fn person(s: u8) -> Account {
        Account::build(s, false)
    }

    /// A machine account owned by `owner`.
    pub fn machine(s: u8, owner: AccountId) -> Account {
        let dev = Dev::new(s);
        let primary = KemKeyPair::from_seed(&seed(s.wrapping_add(0x40)));
        let e = entry0(create_body(&dev, &primary, None, Some(owner)), &dev);
        let b = e.to_cbor();
        let (state, _) = AccountState::genesis(&b).expect("machine genesis");
        Account {
            id: state.account_id(),
            state,
            entries: vec![b],
            dev,
            primary,
            master: None,
        }
    }

    fn build(s: u8, _machine: bool) -> Account {
        let dev = Dev::new(s);
        let primary = KemKeyPair::from_seed(&seed(s.wrapping_add(0x40)));
        let master = SigKeyPair::from_seed(&seed(s.wrapping_add(0x20)));
        let e = entry0(create_body(&dev, &primary, Some(&master), None), &dev);
        let b = e.to_cbor();
        let (state, _) = AccountState::genesis(&b).expect("genesis");
        Account {
            id: state.account_id(),
            state,
            entries: vec![b],
            dev,
            primary,
            master: Some(master),
        }
    }

    pub fn primary_key_id(&self) -> KeyId {
        self.state.primary_key_id()
    }

    /// Builds the next entry with `body`, signed by `signer` with `key`.
    pub fn next_entry(&self, body: ChainBody, signer: Signer, key: &SigKeyPair) -> ChainEntry {
        let mut e = ChainEntry {
            n: self.state.len(),
            sig: Bytes::default(),
            body,
            prev: self.state.head_hash().into(),
            suite: 1,
            signer,
            account_id: self.id,
        };
        e.sign_deterministic(key);
        e
    }

    /// Appends an entry signed by the first device.
    pub fn append(&mut self, body: ChainBody) -> Result<ChainApplied, ChainError> {
        let e = self.next_entry(body, Signer::Device(self.dev.id), &self.dev.sig);
        self.apply_entry(&e)
    }

    pub fn apply_entry(&mut self, e: &ChainEntry) -> Result<ChainApplied, ChainError> {
        let b = e.to_cbor();
        let r = self.state.apply(&b)?;
        self.entries.push(b);
        Ok(r)
    }

    /// The member record of this account.
    pub fn record(&self, role: Role, inherited: bool) -> MemberRecord {
        MemberRecord {
            kind: if self.state.machine_owner().is_some() {
                MemberKind::Machine
            } else {
                MemberKind::Person
            },
            link: None,
            role,
            key_id: self.primary_key_id(),
            member: MemberId::from(self.id),
            expires: if self.state.machine_owner().is_some() {
                Some(4_000_000_000)
            } else {
                None
            },
            key_gen: 0,
            chain_len: self.state.len(),
            inherited,
            byte_limit: None,
            first_epoch: 0,
            checkpointer: role.is_admin(),
        }
    }

    pub fn arc(&self) -> Arc<AccountState> {
        Arc::new(self.state.clone())
    }
}

/// Chains by account, for `SignerLookup`.
#[derive(Default)]
pub struct Chains(pub BTreeMap<AccountId, Arc<AccountState>>);

impl Chains {
    pub fn of(accounts: &[&Account]) -> Chains {
        Chains(accounts.iter().map(|a| (a.id, a.arc())).collect())
    }

    pub fn add(&mut self, a: &Account) {
        self.0.insert(a.id, a.arc());
    }
}

impl SignerLookup for Chains {
    fn signer_key(
        &self,
        account: &AccountId,
        device: &DeviceId,
        min_chain_len: u32,
    ) -> Result<SigPublicKey, SignerError> {
        let f = |a: &AccountId| self.0.get(a).cloned();
        AtMinChainLen(f).signer_key(account, device, min_chain_len)
    }

    fn check_key_held(
        &self,
        account: &AccountId,
        device: &DeviceId,
        key_id: &KeyId,
        key_gen: u32,
        min_chain_len: u32,
    ) -> Result<(), SignerError> {
        let f = |a: &AccountId| self.0.get(a).cloned();
        AtMinChainLen(f).check_key_held(account, device, key_id, key_gen, min_chain_len)
    }
}

/// The server policy over the same chains.
pub struct ServerChains<'a>(pub &'a Chains);

impl SignerLookup for ServerChains<'_> {
    fn signer_key(
        &self,
        account: &AccountId,
        device: &DeviceId,
        min_chain_len: u32,
    ) -> Result<SigPublicKey, SignerError> {
        let f = |a: &AccountId| self.0.0.get(a).cloned();
        CurrentDevices(f).signer_key(account, device, min_chain_len)
    }

    fn check_key_held(
        &self,
        account: &AccountId,
        device: &DeviceId,
        key_id: &KeyId,
        key_gen: u32,
        min_chain_len: u32,
    ) -> Result<(), SignerError> {
        let f = |a: &AccountId| self.0.0.get(a).cloned();
        CurrentDevices(f).check_key_held(account, device, key_id, key_gen, min_chain_len)
    }
}

pub fn mw(r: &MemberRecord) -> MemberWrap {
    MemberWrap {
        key_id: r.key_id,
        member: r.member,
        key_gen: r.key_gen,
        wrapped: fake_kem_wrap(),
    }
}

pub fn parent_wrap(mount_public: &Bytes) -> ParentWrap {
    ParentWrap {
        wrapped: fake_kem_wrap(),
        mount_key_id: ids::mount_key_id(mount_public),
        mount_public: mount_public.clone(),
    }
}

pub fn epoch_body(
    epoch: u32,
    wraps: Vec<MemberWrap>,
    history: Option<History>,
    parent_wrap: Option<ParentWrap>,
    mount_public: Option<Bytes>,
) -> EpochBody {
    EpochBody {
        epoch,
        wraps,
        dk_wrap: fake_sym_wrap(0xd0),
        history,
        stk_wrap: fake_sym_wrap(0x50),
        mount_wrap: fake_sym_wrap(0x30),
        parent_wrap,
        mount_public,
    }
}

pub fn history_wrap() -> History {
    History::Wrap {
        r#box: fake_sym_wrap(0x11),
    }
}

pub fn history_bridge(wraps: Vec<MemberWrap>, parent_wrap: Option<ParentWrap>) -> History {
    History::Bridge {
        r#box: fake_sym_wrap(0x22),
        wraps,
        parent_wrap,
    }
}

/// A keyring under construction with its verified state.
pub struct Space {
    pub state: KeyringState,
    pub entries: Vec<Vec<u8>>,
    pub log_seq: u64,
    pub log_head: crate::ids::Head,
}

pub fn genesis_entry(g: GenesisBody, signer: &Account) -> KeyringEntry {
    let mut e = KeyringEntry {
        n: 0,
        sig: Bytes::default(),
        body: KeyringBody::Genesis(g),
        prev: Hash32::default(),
        suite: 1,
        log_seq: 0,
        log_head: HEAD_0,
        space_id: SpaceId::default(),
        device_id: signer.dev.id,
        account_id: signer.id,
    };
    e.sign_deterministic(&signer.dev.sig);
    e
}

pub fn genesis_body(
    members: Vec<MemberRecord>,
    parent: Option<SpaceId>,
    mount_seed: u8,
) -> GenesisBody {
    let mut members = members;
    members.sort_by_key(|m| m.member);
    GenesisBody {
        confidentiality: crate::Confidentiality::E2ee,
        parent,
        members,
        min_suite: 1,
        namespace: "org.example.drive".to_string(),
        mount_public: kem_public(mount_seed),
    }
}

impl Space {
    pub fn create(
        g: GenesisBody,
        signer: &Account,
        s: &dyn SignerLookup,
    ) -> Result<Space, KeyringError> {
        let e = genesis_entry(g, signer);
        let b = e.to_cbor();
        let (state, _) = KeyringState::genesis(&b, s)?;
        Ok(Space {
            state,
            entries: vec![b],
            log_seq: 0,
            log_head: HEAD_0,
        })
    }

    pub fn next_entry(&self, body: KeyringBody, signer: &Account) -> KeyringEntry {
        let mut e = KeyringEntry {
            n: self.state.len(),
            sig: Bytes::default(),
            body,
            prev: self.state.head_hash().into(),
            suite: 1,
            log_seq: self.log_seq,
            log_head: self.log_head,
            space_id: self.state.space_id(),
            device_id: signer.dev.id,
            account_id: signer.id,
        };
        e.sign_deterministic(&signer.dev.sig);
        e
    }

    pub fn apply_entry(
        &mut self,
        e: &KeyringEntry,
        s: &dyn SignerLookup,
    ) -> Result<AppliedEntry, KeyringError> {
        let b = e.to_cbor();
        let r = self.state.apply(&b, s)?;
        self.entries.push(b);
        Ok(r)
    }

    pub fn apply(
        &mut self,
        body: KeyringBody,
        signer: &Account,
        s: &dyn SignerLookup,
    ) -> Result<AppliedEntry, KeyringError> {
        let e = self.next_entry(body, signer);
        self.apply_entry(&e, s)
    }

    /// Checks `apply` fails with `want` and leaves the state unchanged.
    pub fn expect_err(
        &mut self,
        body: KeyringBody,
        signer: &Account,
        s: &dyn SignerLookup,
    ) -> KeyringError {
        let before = (
            self.state.len(),
            self.state.head_hash(),
            self.state.pending_epoch(),
        );
        let e = self.next_entry(body, signer);
        let r = self.state.apply(&e.to_cbor(), s);
        let after = (
            self.state.len(),
            self.state.head_hash(),
            self.state.pending_epoch(),
        );
        assert_eq!(before, after, "state changed on error");
        r.expect_err("expected an error")
    }
}
