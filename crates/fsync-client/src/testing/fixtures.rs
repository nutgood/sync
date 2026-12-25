//! Fixtures: an account with its chain, a space with its keyring, and an `Inner` holding
//! them as verified state.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use fsync_crypto::device::DeviceKeys;
use fsync_crypto::kem::{KemKeyPair, KemPublicKey};
use fsync_crypto::secret::{BridgeKey, DedupKey, KeySeed, MasterKey, SpaceEpochKey, SpaceTagKey};
use fsync_crypto::wrap::{KemWrapAd, SymWrapAd, kem_wrap, sym_wrap};
use fsync_proto::chain::state::AccountState;
use fsync_proto::codec::Bytes;
use fsync_proto::codec::Encode;
use fsync_proto::ids::{self, AccountId, DeviceId, HEAD_0, Hash32, MemberId, SpaceId};
use fsync_proto::keyring::state::{AtMinChainLen, KeyringState};
use fsync_proto::keyring::{
    GenesisBody, History, KeyWrap, KeyringBody, KeyringEntry, MemberAdd, MemberBody, MemberKind,
    MemberRecord, MemberWrap, ParentWrap, Role, WrapType,
};

use crate::account::build::{
    EntrySigner, build_create, build_entry, chain_device, enroll_body, key_grant,
};
use crate::api::testing::ScriptedTransport;
use crate::host::Host;
use crate::inner::{Identity, Inner, KeyringView, SpaceCell};
use crate::keyring::build::{
    EpochSecrets, Position, Recipient, Signer, epoch_body, new_space, sign_entry,
};
use crate::store::memory::MemoryStore;
use crate::store::{IdentityRecord, IdentityState, SpaceRecord};
use crate::testing::TestClock;

/// An account: device, primary key, master key and chain entries.
pub(crate) struct AccountFixture {
    pub device: DeviceKeys,
    pub device_id: DeviceId,
    pub primary: KemKeyPair,
    pub master: MasterKey,
    pub entries: Vec<Vec<u8>>,
    pub account_id: AccountId,
    pub others: Vec<DeviceKeys>,
}

impl AccountFixture {
    pub(crate) fn new(label: &str) -> Self {
        let (_, device) = DeviceKeys::generate().unwrap();
        let primary = KemKeyPair::generate().unwrap();
        let master = MasterKey::generate().unwrap();
        let e0 = build_create(
            &device,
            label,
            &primary,
            master.signing_key_pair().public_key().as_bytes(),
            master.kem_key_pair().public_key().as_bytes(),
        )
        .unwrap();
        let account_id = ids::account_id(&e0);
        AccountFixture {
            device_id: DeviceId(device.device_id()),
            device,
            primary,
            master,
            entries: vec![e0.to_cbor()],
            account_id,
            others: Vec::new(),
        }
    }

    pub(crate) fn chain(&self) -> AccountState {
        let (mut st, _) = AccountState::genesis(&self.entries[0]).unwrap();
        for e in &self.entries[1..] {
            st.apply(e).unwrap();
        }
        st
    }

    /// Enrolls another device holding the primary key; returns its index in `others`.
    pub(crate) fn enroll_second_device(&mut self, label: &str) -> usize {
        let st = self.chain();
        let (nid, new) = DeviceKeys::generate().unwrap();
        let nid = DeviceId(nid);
        let g = key_grant(
            &self.account_id,
            &st.primary_key_id(),
            0,
            self.primary.seed().expose_secret(),
            &nid,
            new.kem.public_key(),
        )
        .unwrap();
        let body = enroll_body(chain_device(&new, label), vec![g], "client");
        let e = build_entry(
            &st,
            body,
            &EntrySigner::Device(self.device_id, &self.device.sig),
        )
        .unwrap();
        self.entries.push(e.to_cbor());
        self.others.push(new);
        self.others.len() - 1
    }

    /// Enrolls another device with no key grants (as a server could self-enroll one,
    /// E-5.1); returns its index in `others`.
    pub(crate) fn enroll_keyless_device(&mut self, label: &str) -> usize {
        let st = self.chain();
        let (_, new) = DeviceKeys::generate().unwrap();
        let body = enroll_body(chain_device(&new, label), vec![], "client");
        let e = build_entry(
            &st,
            body,
            &EntrySigner::Device(self.device_id, &self.device.sig),
        )
        .unwrap();
        self.entries.push(e.to_cbor());
        self.others.push(new);
        self.others.len() - 1
    }

    /// Appends a `remove-device` of `others[i]`, signed by the main device.
    pub(crate) fn remove_other(&mut self, i: usize) {
        let st = self.chain();
        let d = DeviceId(self.others[i].device_id());
        let e = build_entry(
            &st,
            crate::account::build::remove_device_body(&d),
            &EntrySigner::Device(self.device_id, &self.device.sig),
        )
        .unwrap();
        self.entries.push(e.to_cbor());
    }

    pub(crate) fn keyring_signer(&self) -> Signer<'_> {
        Signer {
            account_id: self.account_id,
            device_id: self.device_id,
            dsig: &self.device.sig,
        }
    }

    pub(crate) fn primary_recipient(&self) -> Recipient {
        Recipient {
            member: MemberId::from(self.account_id),
            key_id: ids::key_id(self.primary.public_key().as_bytes()),
            key_gen: 0,
            public: self.primary.public_key().clone(),
            link: false,
        }
    }

    /// A copy of the device keys.
    pub(crate) fn device_copy(&self) -> DeviceKeys {
        DeviceKeys::from_seeds(self.device.kem.seed(), self.device.sig.seed())
    }
}

/// A space built by `acct`: entries and keys.
pub(crate) struct SpaceFixture {
    pub space_id: SpaceId,
    pub entries: Vec<KeyringEntry>,
    pub sek0: SpaceEpochKey,
    pub stk: SpaceTagKey,
    pub dk: DedupKey,
    pub seks: Vec<SpaceEpochKey>,
    pub mount_seed: KeySeed,
    pub owner_chain: Arc<AccountState>,
    /// The parent space, if mounted.
    pub parent: Option<SpaceId>,
}

/// An epoch appended by [`SpaceFixture::push_epoch`].
#[derive(Default)]
pub(crate) struct EpochSpec {
    /// Epoch wrap recipients (the non-inherited members).
    pub recipients: Vec<Recipient>,
    /// Rotate the mount key (`mount_public`).
    pub new_mount: bool,
    /// A `HistoryBridge` (with `BK_e` wrapped to these members) instead of a `HistoryWrap`.
    pub bridge: Option<Vec<Recipient>>,
    /// Mounted spaces: the parent mount public key `parent_wrap` names.
    pub parent_mount: Option<Vec<u8>>,
    /// Mounted bridges: the parent mount public key the bridge's `parent_wrap` names.
    pub bridge_parent_mount: Option<Vec<u8>>,
}

/// A `ParentWrap` of `secret` to the parent mount key `mount_public` (E-6.5).
pub(crate) fn parent_wrap(
    space: &SpaceId,
    epoch: u32,
    parent: &SpaceId,
    mount_public: &[u8],
    secret: &[u8; 32],
    bridge: bool,
) -> ParentWrap {
    let mount_key_id = ids::mount_key_id(mount_public);
    let ad = if bridge {
        KemWrapAd::BridgeKeyToParentMount {
            space_id: space.0,
            epoch,
            parent_space_id: parent.0,
            mount_key_id: mount_key_id.0,
        }
    } else {
        KemWrapAd::EpochKeyToParentMount {
            space_id: space.0,
            epoch,
            parent_space_id: parent.0,
            mount_key_id: mount_key_id.0,
        }
    };
    let pk = KemPublicKey::from_bytes(mount_public).unwrap();
    ParentWrap {
        wrapped: Bytes(kem_wrap(&pk, secret, &ad).unwrap()),
        mount_key_id,
        mount_public: Bytes(mount_public.to_vec()),
    }
}

impl SpaceFixture {
    pub(crate) fn new(acct: &AccountFixture) -> Self {
        let chain = acct.chain();
        let ns = new_space(
            fsync_proto::Confidentiality::E2ee,
            "org.example.app",
            &acct.keyring_signer(),
            &acct.primary_recipient(),
            chain.len(),
        )
        .unwrap();
        SpaceFixture {
            space_id: ns.space_id,
            entries: vec![ns.genesis, ns.epoch0],
            sek0: ns.secrets.sek.clone(),
            stk: ns.secrets.stk.clone(),
            dk: ns.secrets.dk.clone(),
            seks: vec![ns.secrets.sek.clone()],
            mount_seed: ns.secrets.mount_seed.clone(),
            owner_chain: Arc::new(chain),
            parent: None,
        }
    }

    /// A space mounted under `parent` by its owner `acct`: the genesis copies the parent's
    /// members as inherited records (C-14.2) and epoch 0 has no member wraps, only a
    /// `ParentWrap` to the parent's current mount key.
    pub(crate) fn child(acct: &AccountFixture, parent: &SpaceFixture) -> Self {
        let KeyringBody::Genesis(pg) = &parent.entries[0].body else {
            panic!("parent genesis")
        };
        let members: Vec<MemberRecord> = pg
            .members
            .iter()
            .map(|r| MemberRecord {
                inherited: true,
                first_epoch: 0,
                link: None,
                ..r.clone()
            })
            .collect();
        Self::child_with_members(acct, parent, members)
    }

    /// As [`Self::child`] with the given genesis members.
    pub(crate) fn child_with_members(
        acct: &AccountFixture,
        parent: &SpaceFixture,
        members: Vec<MemberRecord>,
    ) -> Self {
        let secrets = EpochSecrets {
            sek: SpaceEpochKey::generate().unwrap(),
            stk: SpaceTagKey::generate().unwrap(),
            dk: DedupKey::generate().unwrap(),
            mount_seed: KeySeed::generate().unwrap(),
        };
        let mount = KemKeyPair::from_seed(&secrets.mount_seed);
        let genesis = sign_entry(
            Position {
                space_id: SpaceId::default(),
                n: 0,
                prev: Hash32::default(),
                log_seq: 0,
                log_head: HEAD_0,
            },
            KeyringBody::Genesis(GenesisBody {
                confidentiality: fsync_proto::Confidentiality::E2ee,
                parent: Some(parent.space_id),
                members,
                min_suite: 1,
                namespace: "org.example.app".into(),
                mount_public: Bytes(mount.public_key().as_bytes().to_vec()),
            }),
            &acct.keyring_signer(),
        )
        .unwrap();
        let space_id = ids::space_id(&genesis);
        let mut sp = SpaceFixture {
            space_id,
            entries: vec![genesis],
            sek0: secrets.sek.clone(),
            stk: secrets.stk.clone(),
            dk: secrets.dk.clone(),
            seks: Vec::new(),
            mount_seed: secrets.mount_seed.clone(),
            owner_chain: parent.owner_chain.clone(),
            parent: Some(parent.space_id),
        };
        sp.push_epoch_with(
            acct,
            secrets,
            EpochSpec {
                parent_mount: Some(parent.mount_public()),
                ..EpochSpec::default()
            },
        );
        sp
    }

    /// The current mount public key.
    pub(crate) fn mount_public(&self) -> Vec<u8> {
        KemKeyPair::from_seed(&self.mount_seed)
            .public_key()
            .as_bytes()
            .to_vec()
    }

    /// Appends epoch `len(seks)` as `spec` says; returns the bridge key of a break.
    pub(crate) fn push_epoch(
        &mut self,
        acct: &AccountFixture,
        spec: EpochSpec,
    ) -> Option<BridgeKey> {
        let secrets = EpochSecrets {
            sek: SpaceEpochKey::generate().unwrap(),
            stk: self.stk.clone(),
            dk: self.dk.clone(),
            mount_seed: if spec.new_mount {
                KeySeed::generate().unwrap()
            } else {
                self.mount_seed.clone()
            },
        };
        self.push_epoch_with(acct, secrets, spec)
    }

    fn push_epoch_with(
        &mut self,
        acct: &AccountFixture,
        secrets: EpochSecrets,
        spec: EpochSpec,
    ) -> Option<BridgeKey> {
        let e = self.seks.len() as u32;
        let s = self.space_id;
        let prev = self.seks.last().cloned();
        let mount_public = (spec.new_mount && e > 0).then(|| {
            KemKeyPair::from_seed(&secrets.mount_seed)
                .public_key()
                .as_bytes()
                .to_vec()
        });
        let wrap_prev = if spec.bridge.is_some() {
            None
        } else {
            prev.as_ref()
        };
        let mut body = epoch_body(
            &s,
            e,
            &secrets,
            &spec.recipients,
            wrap_prev,
            mount_public.as_deref(),
        )
        .unwrap();
        let mut bk = None;
        if let Some(to) = &spec.bridge {
            let b = BridgeKey::generate().unwrap();
            let prev = prev.as_ref().expect("a bridge needs a previous epoch");
            let r#box = sym_wrap(
                &b.as_aead_key(),
                prev.expose_secret(),
                &SymWrapAd::Bridge {
                    space_id: s.0,
                    epoch: e,
                },
            )
            .unwrap();
            let mut wraps: Vec<MemberWrap> = to
                .iter()
                .map(|r| MemberWrap {
                    key_id: r.key_id,
                    member: r.member,
                    key_gen: r.key_gen,
                    wrapped: Bytes(
                        kem_wrap(
                            &r.public,
                            b.expose_secret(),
                            &KemWrapAd::BridgeKeyToMember {
                                space_id: s.0,
                                epoch: e,
                                member: r.member.0,
                                key_id: r.key_id.0,
                                key_gen: r.key_gen,
                            },
                        )
                        .unwrap(),
                    ),
                })
                .collect();
            wraps.sort_by_key(|w| w.member);
            let parent_wrap = spec.bridge_parent_mount.as_ref().map(|pk| {
                parent_wrap(
                    &s,
                    e,
                    &self.parent.expect("mounted"),
                    pk,
                    b.expose_secret(),
                    true,
                )
            });
            body.history = Some(History::Bridge {
                r#box,
                wraps,
                parent_wrap,
            });
            bk = Some(b);
        }
        if let Some(pk) = &spec.parent_mount {
            body.parent_wrap = Some(parent_wrap(
                &s,
                e,
                &self.parent.expect("mounted"),
                pk,
                secrets.sek.expose_secret(),
                false,
            ));
        }
        let entry = sign_entry(
            self.position(0, HEAD_0),
            KeyringBody::Epoch(body),
            &acct.keyring_signer(),
        )
        .unwrap();
        self.entries.push(entry);
        self.seks.push(secrets.sek);
        self.mount_seed = secrets.mount_seed;
        bk
    }

    /// Appends a with-history `member` add of `who` (writer): the current SEK and, when
    /// given, the bridge key of break epoch `b.0` as a `bridge` `KeyWrap`.
    pub(crate) fn add_member(
        &mut self,
        signer: &AccountFixture,
        who: &AccountFixture,
        bridge: Option<(u32, &BridgeKey)>,
    ) -> KeyringEntry {
        let record = MemberRecord {
            kind: MemberKind::Person,
            link: None,
            role: Role::Writer,
            key_id: ids::key_id(who.primary.public_key().as_bytes()),
            member: MemberId::from(who.account_id),
            expires: None,
            key_gen: 0,
            chain_len: who.chain().len(),
            inherited: false,
            byte_limit: None,
            first_epoch: 0,
            checkpointer: false,
        };
        let e = (self.seks.len() - 1) as u32;
        let s = self.space_id;
        let ad = |use_bridge: bool, epoch: u32| {
            let w = MemberWrap {
                key_id: record.key_id,
                member: record.member,
                key_gen: 0,
                wrapped: Bytes::default(),
            };
            let u = if use_bridge {
                fsync_proto::keyring::WrapUse::Bridge
            } else {
                fsync_proto::keyring::WrapUse::Epoch
            };
            w.ad(&s, epoch, MemberKind::Person, u)
        };
        let mut wraps = vec![KeyWrap {
            r#type: WrapType::Sek,
            epoch: e,
            wrapped: Bytes(
                kem_wrap(
                    who.primary.public_key(),
                    self.seks[e as usize].expose_secret(),
                    &ad(false, e),
                )
                .unwrap(),
            ),
        }];
        if let Some((be, bk)) = bridge {
            wraps.push(KeyWrap {
                r#type: WrapType::Bridge,
                epoch: be,
                wrapped: Bytes(
                    kem_wrap(who.primary.public_key(), bk.expose_secret(), &ad(true, be)).unwrap(),
                ),
            });
        }
        let entry = sign_entry(
            self.position(0, HEAD_0),
            KeyringBody::Member(MemberBody::Add(MemberAdd {
                wraps,
                record,
                invite_id: None,
            })),
            &signer.keyring_signer(),
        )
        .unwrap();
        self.entries.push(entry.clone());
        entry
    }

    pub(crate) fn raw(&self) -> Vec<Vec<u8>> {
        self.entries.iter().map(|e| e.to_cbor()).collect()
    }

    pub(crate) fn position(&self, log_seq: u64, log_head: fsync_proto::ids::Head) -> Position {
        let last = &self.entries[self.entries.len() - 1];
        Position {
            space_id: self.space_id,
            n: self.entries.len() as u32,
            prev: Hash32(last.hash().0),
            log_seq,
            log_head,
        }
    }

    /// Appends a new epoch with a `HistoryWrap` of the previous SEK.
    pub(crate) fn rotate_epoch(&mut self, acct: &AccountFixture, _bridge: bool) {
        self.rotate_epoch_at(acct, 0, HEAD_0);
    }

    /// As [`Self::rotate_epoch`], anchored at log position `(log_seq, log_head)`.
    pub(crate) fn rotate_epoch_at(
        &mut self,
        acct: &AccountFixture,
        log_seq: u64,
        log_head: fsync_proto::ids::Head,
    ) {
        let e = self.seks.len() as u32;
        let secrets = EpochSecrets {
            sek: SpaceEpochKey::generate().unwrap(),
            stk: self.stk.clone(),
            dk: self.dk.clone(),
            mount_seed: self.mount_seed.clone(),
        };
        let prev = self.seks.last().unwrap().clone();
        let body = epoch_body(
            &self.space_id,
            e,
            &secrets,
            &[acct.primary_recipient()],
            Some(&prev),
            None,
        )
        .unwrap();
        let entry = sign_entry(
            self.position(log_seq, log_head),
            KeyringBody::Epoch(body),
            &acct.keyring_signer(),
        )
        .unwrap();
        self.entries.push(entry);
        self.seks.push(secrets.sek);
    }

    /// Verifies the entries with proto's `KeyringState` (chains from `chains`).
    pub(crate) fn view(&self, chains: &[Arc<AccountState>]) -> KeyringView {
        let cs: Vec<Arc<AccountState>> = chains.to_vec();
        let look =
            AtMinChainLen(move |a: &AccountId| cs.iter().find(|c| c.account_id() == *a).cloned());
        let raw = self.raw();
        let (mut st, _) = KeyringState::genesis(&raw[0], &look).unwrap();
        for r in &raw[1..] {
            st.apply(r, &look).unwrap();
        }
        KeyringView {
            state: st,
            entries: self.entries.iter().cloned().map(Rc::new).collect(),
        }
    }

    /// An `Inner` whose identity is `who` (holding its primary key) and which has this
    /// space verified at keyring level, empty log.
    pub(crate) fn inner_with_view(&self, who: &AccountFixture) -> (Rc<Inner>, Rc<Identity>) {
        self.inner_with_view_t(who, ScriptedTransport::new())
    }

    /// As [`Self::inner_with_view`] over a given scripted transport.
    pub(crate) fn inner_with_view_t(
        &self,
        who: &AccountFixture,
        t: ScriptedTransport,
    ) -> (Rc<Inner>, Rc<Identity>) {
        let inner = test_inner(t);
        install(&inner, who);
        let owner = self.owner_chain.clone();
        inner
            .chains
            .borrow_mut()
            .insert(owner.account_id(), owner.clone());
        let mine = Arc::new(who.chain());
        inner
            .chains
            .borrow_mut()
            .entry(mine.account_id())
            .or_insert(mine);
        let view = self.view(&[owner]);
        let mut rec = SpaceRecord::new("org.example.app".into(), view.state.owner(), None);
        rec.keyring_n = i64::from(view.state.len() - 1);
        rec.keyring_hash = view.state.head_hash();
        let cell = SpaceCell::new(self.space_id, rec);
        *cell.view.borrow_mut() = Some(Rc::new(view));
        inner.spaces.borrow_mut().insert(self.space_id, cell);
        let id = inner.identity().unwrap();
        (inner, id)
    }
}

/// An `Inner` over a memory store, the given transport and a fixed clock, with a minimal
/// discovery document loaded.
pub(crate) fn test_inner(t: ScriptedTransport) -> Rc<Inner> {
    let host = Host::new(t, MemoryStore::new(), TestClock::new(1_700_000_000_000));
    let inner = Inner::new(host, crate::testing::config("t"));
    *inner.api.discovery.borrow_mut() = Some(Rc::new(crate::testing::fake::discovery_doc()));
    inner
}

/// Installs `who` as this device's ready identity holding its primary key.
pub(crate) fn install(inner: &Inner, who: &AccountFixture) {
    let mut akeys = BTreeMap::new();
    akeys.insert(
        (ids::key_id(who.primary.public_key().as_bytes()), 0),
        Rc::new(KemKeyPair::from_seed(who.primary.seed())),
    );
    crate::account::install_identity(
        inner,
        IdentityRecord {
            email: None,
            state: IdentityState::Ready,
            device_id: who.device_id,
            account_id: who.account_id,
        },
        who.device_copy(),
        akeys,
    );
}
