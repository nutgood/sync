//! Client-side builders for the spaces/keyring/log/invite/realtime integration tests:
//! keyring entries, batches and ops built only from the public proto/crypto APIs, and a
//! small model of one space's keyring and log as a client tracks them.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};

use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::wrap::SYM_WRAP_LEN;
use fsync_proto::codec::{Bytes as CBytes, Encode};
use fsync_proto::ids::{
    self, AccountId, DeviceId, EdgesHash, HEAD_0, Hash32, Head, InviteId, ManifestId, MemberId,
    NodeTag, SpaceId, VersionId,
};
use fsync_proto::invite::Acceptance;
use fsync_proto::keyring::{
    CheckpointBody, EpochBody, GenesisBody, History, InviteBody, InviteCreate, KeyWrap,
    KeyringBody, KeyringEntry, MemberAdd, MemberBody, MemberKind, MemberRecord, MemberWrap,
    ParentWrap, Role, WrapType,
};
use fsync_proto::log::{Batch, log_head};
use fsync_proto::op::{
    MovedPlain, ObjectionPlain, OpEnvelope, OpPlain, TombstonePlain, VersionPlain,
};

use crate::common::{Acct, fake_kem_wrap};

pub const NS: &str = "org.example.drive";

pub fn sym(fill: u8) -> [u8; SYM_WRAP_LEN] {
    let mut v = [fill; SYM_WRAP_LEN];
    v[0] = 1;
    v
}

pub fn kem_public() -> CBytes {
    CBytes(
        KemKeyPair::generate()
            .unwrap()
            .public_key()
            .as_bytes()
            .to_vec(),
    )
}

/// The member record of `a` (primary key, generation 0, its current chain length).
pub fn record(a: &Acct, role: Role, inherited: bool) -> MemberRecord {
    let machine = a.master.is_none() && a.email.is_empty();
    MemberRecord {
        kind: if machine {
            MemberKind::Machine
        } else {
            MemberKind::Person
        },
        link: None,
        role,
        key_id: a.primary_key_id(),
        member: MemberId(a.id),
        expires: if machine { Some(4_000_000_000) } else { None },
        key_gen: 0,
        chain_len: a.len,
        inherited,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: role.is_admin(),
    }
}

pub fn wrap_of(r: &MemberRecord) -> MemberWrap {
    MemberWrap {
        key_id: r.key_id,
        member: r.member,
        key_gen: r.key_gen,
        wrapped: fake_kem_wrap(),
    }
}

pub fn parent_wrap(mount_public: &CBytes) -> ParentWrap {
    ParentWrap {
        wrapped: fake_kem_wrap(),
        mount_key_id: ids::mount_key_id(mount_public),
        mount_public: mount_public.clone(),
    }
}

/// A space as a client tracks it.
#[derive(Clone, Debug)]
pub struct Sp {
    pub id: [u8; 16],
    pub entries: Vec<Vec<u8>>,
    pub hash: [u8; 32],
    pub seq: u64,
    pub head: [u8; 32],
    pub epoch: Option<u32>,
    pub members: BTreeMap<MemberId, MemberRecord>,
    pub parent: Option<[u8; 16]>,
    pub mount_public: CBytes,
    pub parent_mount: Option<CBytes>,
    pub devseq: HashMap<[u8; 16], u64>,
    pub ns: String,
}

impl Sp {
    pub fn len(&self) -> u32 {
        self.entries.len() as u32
    }

    pub fn hex(&self) -> String {
        hex::encode(self.id)
    }

    /// A root space owned by `owner` with `others` as genesis members.
    pub fn genesis(owner: &Acct, others: &[(&Acct, Role)]) -> (Sp, Vec<u8>) {
        Self::genesis_in(owner, others, NS)
    }

    pub fn genesis_in(owner: &Acct, others: &[(&Acct, Role)], ns: &str) -> (Sp, Vec<u8>) {
        let mut members = vec![record(owner, Role::Owner, false)];
        for (a, r) in others {
            members.push(record(a, *r, false));
        }
        members.sort_by_key(|m| m.member);
        let mount = kem_public();
        let g = GenesisBody {
            confidentiality: fsync_proto::Confidentiality::E2ee,
            parent: None,
            members: members.clone(),
            min_suite: 1,
            namespace: ns.into(),
            mount_public: mount.clone(),
        };
        let bytes = sign_entry(
            KeyringEntry {
                n: 0,
                sig: CBytes::default(),
                body: KeyringBody::Genesis(g),
                prev: Hash32::default(),
                suite: 1,
                log_seq: 0,
                log_head: HEAD_0,
                space_id: SpaceId::default(),
                device_id: DeviceId(owner.dev.id),
                account_id: AccountId(owner.id),
            },
            owner,
        );
        let id = ids::space_id_of_bytes(&bytes).0;
        let sp = Sp {
            id,
            hash: ids::keyring_entry_hash(&bytes).0,
            entries: vec![bytes.clone()],
            seq: 0,
            head: HEAD_0.0,
            epoch: None,
            members: members.into_iter().map(|m| (m.member, m)).collect(),
            parent: None,
            mount_public: mount,
            parent_mount: None,
            devseq: HashMap::new(),
            ns: ns.into(),
        };
        (sp, bytes)
    }

    /// The mounted child genesis under `self`, signed by `signer` (an admin of `self`).
    pub fn child_genesis(&self, owner: &Acct, signer: &Acct) -> (Sp, Vec<u8>) {
        let members: Vec<MemberRecord> = self
            .members
            .values()
            .filter(|m| m.kind != MemberKind::Link)
            .map(|m| MemberRecord {
                link: None,
                inherited: true,
                first_epoch: 0,
                ..m.clone()
            })
            .collect();
        let mount = kem_public();
        let g = GenesisBody {
            confidentiality: fsync_proto::Confidentiality::E2ee,
            parent: Some(SpaceId(self.id)),
            members: members.clone(),
            min_suite: 1,
            namespace: self.ns.clone(),
            mount_public: mount.clone(),
        };
        let _ = owner;
        let bytes = sign_entry(
            KeyringEntry {
                n: 0,
                sig: CBytes::default(),
                body: KeyringBody::Genesis(g),
                prev: Hash32::default(),
                suite: 1,
                log_seq: 0,
                log_head: HEAD_0,
                space_id: SpaceId::default(),
                device_id: DeviceId(signer.dev.id),
                account_id: AccountId(signer.id),
            },
            signer,
        );
        let id = ids::space_id_of_bytes(&bytes).0;
        let sp = Sp {
            id,
            hash: ids::keyring_entry_hash(&bytes).0,
            entries: vec![bytes.clone()],
            seq: 0,
            head: HEAD_0.0,
            epoch: None,
            members: members.into_iter().map(|m| (m.member, m)).collect(),
            parent: Some(self.id),
            mount_public: mount,
            parent_mount: Some(self.mount_public.clone()),
            devseq: HashMap::new(),
            ns: self.ns.clone(),
        };
        (sp, bytes)
    }

    /// Builds (and records) the next entry with `body`, signed by `signer`.
    pub fn entry(&mut self, body: KeyringBody, signer: &Acct) -> Vec<u8> {
        let e = self.unsigned(body, signer);
        let b = sign_entry(e, signer);
        self.accept_entry(&b);
        b
    }

    /// The next entry without recording it.
    pub fn peek_entry(&self, body: KeyringBody, signer: &Acct) -> Vec<u8> {
        sign_entry(self.unsigned(body, signer), signer)
    }

    fn unsigned(&self, body: KeyringBody, signer: &Acct) -> KeyringEntry {
        KeyringEntry {
            n: self.len(),
            sig: CBytes::default(),
            body,
            prev: Hash32(self.hash),
            suite: 1,
            log_seq: self.seq,
            log_head: Head(self.head),
            space_id: SpaceId(self.id),
            device_id: DeviceId(signer.dev.id),
            account_id: AccountId(signer.id),
        }
    }

    pub fn accept_entry(&mut self, b: &[u8]) {
        self.hash = ids::keyring_entry_hash(b).0;
        self.entries.push(b.to_vec());
    }

    /// An epoch body for the next epoch wrapping every non-inherited member.
    pub fn epoch_body(&self, mount_rotate: bool) -> EpochBody {
        let e = self.epoch.map_or(0, |e| e + 1);
        let wraps: Vec<MemberWrap> = self
            .members
            .values()
            .filter(|m| !m.inherited)
            .map(wrap_of)
            .collect();
        EpochBody {
            epoch: e,
            wraps,
            dk_wrap: sym(0xd0),
            history: (e > 0).then(|| History::Wrap { r#box: sym(0x11) }),
            stk_wrap: sym(0x50),
            mount_wrap: sym(0x30),
            parent_wrap: self.parent_mount.as_ref().map(parent_wrap),
            mount_public: mount_rotate.then(kem_public),
        }
    }

    /// The next epoch entry (and records the epoch).
    pub fn epoch(&mut self, signer: &Acct, mount_rotate: bool) -> Vec<u8> {
        let b = self.epoch_body(mount_rotate);
        if let Some(m) = &b.mount_public {
            self.mount_public = m.clone();
        }
        self.epoch = Some(b.epoch);
        self.entry(KeyringBody::Epoch(b), signer)
    }

    /// A with-history member add of `r` (records it).
    pub fn add_member(
        &mut self,
        r: MemberRecord,
        signer: &Acct,
        invite: Option<[u8; 16]>,
    ) -> Vec<u8> {
        let wraps = if r.inherited {
            vec![]
        } else {
            vec![KeyWrap {
                r#type: WrapType::Sek,
                epoch: self.epoch.unwrap_or(0),
                wrapped: fake_kem_wrap(),
            }]
        };
        self.members.insert(r.member, r.clone());
        self.entry(
            KeyringBody::Member(MemberBody::Add(MemberAdd {
                wraps,
                record: r,
                invite_id: invite.map(InviteId),
            })),
            signer,
        )
    }

    pub fn remove_member(&mut self, m: MemberId, signer: &Acct) -> Vec<u8> {
        self.members.remove(&m);
        self.entry(
            KeyringBody::Member(MemberBody::Remove { member: m }),
            signer,
        )
    }

    pub fn change_member(&mut self, r: MemberRecord, signer: &Acct) -> Vec<u8> {
        self.members.insert(r.member, r.clone());
        self.entry(
            KeyringBody::Member(MemberBody::Change { record: r }),
            signer,
        )
    }

    pub fn invite(
        &mut self,
        id: [u8; 16],
        email: &str,
        role: Role,
        expires_s: u64,
        signer: &Acct,
    ) -> Vec<u8> {
        self.entry(
            KeyringBody::Invite(InviteBody::Create(InviteCreate {
                role,
                email: email.into(),
                secret: None,
                expires: expires_s,
                invite_id: InviteId(id),
                with_history: true,
            })),
            signer,
        )
    }

    pub fn cancel_invite(&mut self, id: [u8; 16], signer: &Acct) -> Vec<u8> {
        self.entry(
            KeyringBody::Invite(InviteBody::Cancel {
                invite_id: InviteId(id),
            }),
            signer,
        )
    }

    pub fn checkpoint(
        &mut self,
        seq: u64,
        head: [u8; 32],
        manifest: [u8; 32],
        edges: [u8; 32],
        signer: &Acct,
    ) -> Vec<u8> {
        self.entry(
            KeyringBody::Checkpoint(CheckpointBody {
                seq,
                head: Head(head),
                edges_hash: EdgesHash(edges),
                state_hash: Hash32([7; 32]),
                manifest_id: ManifestId(manifest),
            }),
            signer,
        )
    }

    /// A signed batch of `ops` by `a`'s first device, seen at the current head, signed
    /// against the current keyring (records nothing).
    pub fn batch_with(
        &self,
        a: &Acct,
        device_seq: u64,
        keyring_len: u32,
        seen: (u64, [u8; 32]),
        ops: Vec<OpEnvelope>,
    ) -> Vec<u8> {
        let mut b = Batch {
            ops,
            sig: CBytes::default(),
            root: Hash32::default(),
            suite: 1,
            seen_seq: seen.0,
            space_id: SpaceId(self.id),
            device_id: DeviceId(a.dev.id),
            seen_head: Head(seen.1),
            account_id: AccountId(a.id),
            device_seq,
            keyring_len,
        };
        b.set_root();
        b.sign(&a.dev.sig).unwrap();
        b.to_cbor()
    }

    /// The next batch of `a` with `ops` (records the device sequence; not the head).
    pub fn batch(&mut self, a: &Acct, ops: Vec<OpEnvelope>) -> Vec<u8> {
        let ds = self.devseq.entry(a.dev.id).or_insert(0);
        *ds += 1;
        let ds = *ds;
        self.batch_with(a, ds, self.len(), (self.seq, self.head), ops)
    }

    /// Records a committed batch.
    pub fn committed(&mut self, bytes: &[u8]) {
        self.seq += 1;
        self.head = log_head(&Head(self.head), bytes).0;
    }

    pub fn cur_epoch(&self) -> u32 {
        self.epoch.unwrap_or(0)
    }
}

pub fn sign_entry(mut e: KeyringEntry, signer: &Acct) -> Vec<u8> {
    e.sign(&signer.dev.sig).unwrap();
    e.to_cbor()
}

/// A `KeyringAppend` body.
pub fn keyring_append(
    entries: Vec<Vec<u8>>,
    batches: Vec<Vec<u8>>,
    expect: Vec<([u8; 16], [u8; 32])>,
    lease_id: Option<&str>,
) -> Vec<u8> {
    use fsync_proto::codec::Encoder;
    let n = 1
        + usize::from(!expect.is_empty())
        + usize::from(!batches.is_empty())
        + usize::from(lease_id.is_some());
    let mut e = Encoder::new();
    e.map(n);
    if !expect.is_empty() {
        e.text("expect");
        let mut ex = expect.clone();
        ex.sort();
        e.map(ex.len());
        for (s, h) in ex {
            e.bytes(&s);
            e.bytes(&h);
        }
    }
    if !batches.is_empty() {
        e.text("batches");
        e.array(batches.len());
        for b in &batches {
            e.raw(b);
        }
    }
    e.text("entries");
    e.array(entries.len());
    for x in &entries {
        e.raw(x);
    }
    if let Some(l) = lease_id {
        e.text("lease_id");
        e.text(l);
    }
    e.into_vec()
}

/// `SpaceCreate = [genesis, epoch0]`.
pub fn space_create(g: &[u8], e0: &[u8]) -> Vec<u8> {
    let mut out = vec![0x82];
    out.extend_from_slice(g);
    out.extend_from_slice(e0);
    out
}

pub fn op(plain: OpPlain, node_tag: [u8; 32], epoch: u32) -> OpEnvelope {
    OpEnvelope {
        ct: CBytes(vec![0x42; 256]),
        epoch,
        nonce: [9; 24],
        plain,
        suite: 1,
        version: 1,
        node_tag: NodeTag(node_tag),
    }
}

pub fn tree_op(node: u8, epoch: u32) -> OpEnvelope {
    op(OpPlain::Tree, [node; 32], epoch)
}

pub fn big_tree_op(node: u8, epoch: u32, ct_len: usize) -> OpEnvelope {
    let mut o = tree_op(node, epoch);
    o.ct = CBytes(vec![0x42; ct_len]);
    o
}

pub fn version_op(
    node: u8,
    manifest: [u8; 32],
    edges: [u8; 32],
    parents: Vec<[u8; 32]>,
    epoch: u32,
) -> OpEnvelope {
    let nt = NodeTag([node; 32]);
    let mut ps: Vec<VersionId> = parents.into_iter().map(VersionId).collect();
    ps.sort();
    let vid = ids::version_id(&nt, &manifest, &ps);
    op(
        OpPlain::Version(VersionPlain {
            parents: ps,
            edges_hash: EdgesHash(edges),
            version_id: vid,
            manifest_id: ManifestId(manifest),
        }),
        nt.0,
        epoch,
    )
}

pub fn version_id_of(o: &OpEnvelope) -> [u8; 32] {
    o.plain.version_id().unwrap().0
}

pub fn tombstone_op(node: u8, parents: Vec<[u8; 32]>, epoch: u32) -> OpEnvelope {
    let nt = NodeTag([node; 32]);
    let mut ps: Vec<VersionId> = parents.into_iter().map(VersionId).collect();
    ps.sort();
    let vid = ids::version_id(&nt, &ids::TOMBSTONE_MARKER, &ps);
    op(
        OpPlain::Tombstone(TombstonePlain {
            parents: ps,
            version_id: vid,
        }),
        nt.0,
        epoch,
    )
}

/// A `moved` op of `node` (spec 7.5: the parent's side of a promotion).
pub fn moved_op(node: u8, parents: Vec<[u8; 32]>, epoch: u32) -> OpEnvelope {
    let nt = NodeTag([node; 32]);
    let mut ps: Vec<VersionId> = parents.into_iter().map(VersionId).collect();
    ps.sort();
    let vid = ids::version_id(&nt, &ids::MOVED_MARKER, &ps);
    op(
        OpPlain::Moved(MovedPlain {
            parents: ps,
            version_id: vid,
        }),
        nt.0,
        epoch,
    )
}

pub fn objection_op(n: u32, epoch: u32) -> OpEnvelope {
    op(
        OpPlain::Objection(ObjectionPlain { checkpoint_n: n }),
        [0; 32],
        epoch,
    )
}

/// A signed acceptance of `invite` by `a`.
pub fn acceptance(a: &Acct, space: [u8; 16], invite: [u8; 16]) -> Vec<u8> {
    let mut acc = Acceptance {
        mac: None,
        sig: CBytes::default(),
        suite: 1,
        space_id: SpaceId(space),
        device_id: DeviceId(a.dev.id),
        invite_id: InviteId(invite),
        account_id: AccountId(a.id),
        account_key_id: a.primary_key_id(),
    };
    acc.sign(&a.dev.sig).unwrap();
    acc.to_cbor()
}

/// Splits a CBOR sequence of `KeyringEntry` / `LogRecord` items.
pub fn split_seq(mut b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let mut d = fsync_proto::codec::Decoder::new(b);
        let item = d.raw().unwrap();
        out.push(item.to_vec());
        b = &b[item.len()..];
    }
    out
}
