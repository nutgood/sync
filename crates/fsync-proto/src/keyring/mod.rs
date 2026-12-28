//! Keyring entries and bodies (encoding.md E-6; spec 7.3).

use std::collections::BTreeMap;

use fsync_crypto::kem::KemPublicKey;
use fsync_crypto::sig::SigKeyPair;
use fsync_crypto::wrap::{KemWrapAd, SYM_WRAP_LEN, SymWrapAd};
use fsync_crypto::{CryptoError, ctx};
use serde::{Deserialize, Serialize};

use crate::chain::{check_suite_bytes, suite_byte_ok};
use crate::codec::{
    Bytes, Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, Result, encode_map_sorted,
    ensure, from_slice, sorted_unique_by,
};
use crate::ids::{
    self, AccountId, DeviceId, EdgesHash, EntryHash, HEAD_0, Hash32, Head, InviteId, KeyId,
    ManifestId, MemberId, MountKeyId, SpaceId,
};
use crate::macros::cbor_map;

pub mod state;

/// A 73-byte symmetric wrap (crypto.md C-12.3, E-3.4).
pub type SymWrap = [u8; SYM_WRAP_LEN];

/// Membership role (`role / "owner"`, E-6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// `reader`.
    Reader,
    /// `writer`.
    Writer,
    /// `admin`.
    Admin,
    /// `owner` (genesis only, exactly once).
    Owner,
}

impl Role {
    /// The wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Reader => "reader",
            Role::Writer => "writer",
            Role::Admin => "admin",
            Role::Owner => "owner",
        }
    }

    /// Parses a wire string.
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "reader" => Some(Role::Reader),
            "writer" => Some(Role::Writer),
            "admin" => Some(Role::Admin),
            "owner" => Some(Role::Owner),
            _ => None,
        }
    }

    /// Admin or owner (may sign keyring entries, spec 7.3).
    pub fn is_admin(self) -> bool {
        matches!(self, Role::Admin | Role::Owner)
    }

    /// Writer, admin or owner (may append batches, spec 6.4).
    pub fn can_write(self) -> bool {
        !matches!(self, Role::Reader)
    }
}

impl Encode for Role {
    fn encode(&self, e: &mut Encoder) {
        e.text(self.as_str());
    }
}

impl Decode for Role {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        Role::parse(d.text()?).ok_or(DecodeError::Invalid("unknown role"))
    }
}

/// Kind of member (E-6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberKind {
    /// A person account.
    Person,
    /// A machine account.
    Machine,
    /// A share link.
    Link,
    /// Enrolled people on this server. Only for an imported plaintext root.
    Server,
}

/// A reserved, non-account subject. Each grant has its own fresh KEM key.
/// It has no signing key, login, bearer token or entry on an account chain.
pub const SERVER_MEMBER: MemberId = MemberId([0; 32]);

impl MemberKind {
    /// Only accounts have a chain, can sign entries and inherit membership.
    pub fn is_account(self) -> bool {
        matches!(self, Self::Person | Self::Machine)
    }

    /// The wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            MemberKind::Person => "person",
            MemberKind::Machine => "machine",
            MemberKind::Link => "link",
            MemberKind::Server => "server",
        }
    }
}

impl Encode for MemberKind {
    fn encode(&self, e: &mut Encoder) {
        e.text(self.as_str());
    }
}

impl Decode for MemberKind {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        match d.text()? {
            "person" => Ok(MemberKind::Person),
            "machine" => Ok(MemberKind::Machine),
            "link" => Ok(MemberKind::Link),
            "server" => Ok(MemberKind::Server),
            _ => Err(DecodeError::Invalid("unknown member kind")),
        }
    }
}

/// `KeyWrap.type` (E-6.3). Ordered `Sek < Bridge`, the canonical order of their encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WrapType {
    /// `"sek"`: `SEK_epoch`.
    Sek,
    /// `"bridge"`: the bridge key of history-break `epoch`.
    Bridge,
}

impl Encode for WrapType {
    fn encode(&self, e: &mut Encoder) {
        e.text(match self {
            WrapType::Sek => "sek",
            WrapType::Bridge => "bridge",
        });
    }
}

impl Decode for WrapType {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        match d.text()? {
            "sek" => Ok(WrapType::Sek),
            "bridge" => Ok(WrapType::Bridge),
            _ => Err(DecodeError::Invalid("unknown wrap type")),
        }
    }
}

/// Which secret a `MemberWrap` or `ParentWrap` carries (E-16.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapUse {
    /// `SEK_e` (`EpochBody`).
    Epoch,
    /// `BK_e` (`HistoryBridge`).
    Bridge,
}

/// Keys of a link member (E-6.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkKeys {
    /// Link KEM public key.
    pub kem_public: Bytes,
    /// Link signing public key; non-null iff a write link.
    pub sig_public: Option<Bytes>,
    /// `fsync_crypto::link::bearer_hash(bearer)`.
    pub bearer_hash: Hash32,
}

cbor_map!(LinkKeys {
    kem_public: "kem_public",
    sig_public: "sig_public",
    bearer_hash: "bearer_hash",
});

/// The state of one member (E-6.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberRecord {
    /// Kind.
    pub kind: MemberKind,
    /// Non-null iff `kind = link`.
    pub link: Option<LinkKeys>,
    /// Role (`owner` only in genesis).
    pub role: Role,
    /// Account key the space keys are wrapped to (`= member` for links).
    pub key_id: KeyId,
    /// Member ID (E-4).
    pub member: MemberId,
    /// Expiry (seconds); MUST be non-null for machines.
    pub expires: Option<u64>,
    /// Generation of `key_id` (0 for links).
    pub key_gen: u32,
    /// Account chain length the signer verified (0 for links).
    pub chain_len: u32,
    /// Copied from a parent space.
    pub inherited: bool,
    /// Per-writer byte limit; null = none.
    pub byte_limit: Option<u64>,
    /// First epoch this member can read.
    pub first_epoch: u32,
    /// Holds the checkpoint role.
    pub checkpointer: bool,
}

fn validate_record(r: &MemberRecord) -> Result<()> {
    ensure(
        r.role != Role::Reader || !r.checkpointer,
        "only writers and admins may sign checkpoints",
    )?;
    ensure(
        (r.kind == MemberKind::Link) == r.link.is_some(),
        "link keys present iff kind = link",
    )?;
    ensure(
        (r.kind == MemberKind::Server) == (r.member == SERVER_MEMBER),
        "the server audience has a reserved subject",
    )?;
    if r.kind == MemberKind::Server {
        ensure(
            matches!(r.role, Role::Reader | Role::Writer)
                && !r.inherited
                && !r.checkpointer
                && !r.key_id.is_zero()
                && r.key_gen == 0
                && r.chain_len == 0
                && r.expires.is_none()
                && r.byte_limit.is_none()
                && r.first_epoch == 0,
            "server access is a direct reader or writer with history",
        )?;
    }
    if r.role.is_admin() {
        ensure(
            r.kind == MemberKind::Person,
            "admins and the owner must be persons",
        )?;
        ensure(
            r.checkpointer,
            "admins and the owner hold the checkpoint role",
        )?;
    }
    if r.kind == MemberKind::Machine {
        ensure(
            matches!(r.role, Role::Reader | Role::Writer),
            "machines are readers or writers",
        )?;
        ensure(r.expires.is_some(), "machines need an expiry")?;
    }
    if let Some(l) = &r.link {
        ensure(
            r.member == ids::link_id(&l.kem_public),
            "link member must be link_id(kem_public)",
        )?;
        ensure(
            r.key_id.0 == r.member.0,
            "link key_id must equal the member",
        )?;
        ensure(
            r.key_gen == 0 && r.chain_len == 0,
            "link key_gen and chain_len are 0",
        )?;
        ensure(!r.inherited, "links are never inherited (E-17 issue 42)")?;
    }
    if r.inherited {
        ensure(
            r.first_epoch == 0,
            "inherited members have first_epoch 0 (E-17 issue 37)",
        )?;
    }
    Ok(())
}

cbor_map!(MemberRecord {
    kind: "kind",
    link: "link",
    role: "role",
    key_id: "key_id",
    member: "member",
    expires: "expires",
    key_gen: "key_gen",
    chain_len: "chain_len",
    inherited: "inherited",
    byte_limit: "byte_limit",
    first_epoch: "first_epoch",
    checkpointer: "checkpointer",
} validate = validate_record);

impl MemberRecord {
    /// A dedicated non-account recipient for an owner-approved import.
    pub fn server(key_id: KeyId, role: Role) -> Self {
        Self {
            kind: MemberKind::Server,
            member: SERVER_MEMBER,
            role,
            key_id,
            link: None,
            key_gen: 0,
            chain_len: 0,
            first_epoch: 0,
            expires: None,
            inherited: false,
            checkpointer: false,
            byte_limit: None,
        }
    }

    fn suite_prefixed(&self) -> Vec<&[u8]> {
        match &self.link {
            None => Vec::new(),
            Some(l) => {
                let mut v: Vec<&[u8]> = vec![&l.kem_public];
                if let Some(s) = &l.sig_public {
                    v.push(s);
                }
                v
            }
        }
    }
}

/// A KEM wrap of a 32-byte secret to a member's account key or link key (E-6.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberWrap {
    /// Recipient account key (`= member` for links).
    pub key_id: KeyId,
    /// Recipient member.
    pub member: MemberId,
    /// Key generation.
    pub key_gen: u32,
    /// The KEM wrap.
    pub wrapped: Bytes,
}

cbor_map!(MemberWrap {
    key_id: "key_id",
    member: "member",
    key_gen: "key_gen",
    wrapped: "wrapped",
});

impl MemberWrap {
    /// AD of an `EpochBody.wraps` / `HistoryBridge.wraps` element (E-6.5).
    pub fn ad(&self, space: &SpaceId, epoch: u32, kind: MemberKind, used: WrapUse) -> KemWrapAd {
        match (kind, used) {
            (MemberKind::Link, WrapUse::Epoch) => KemWrapAd::EpochKeyToLink {
                space_id: space.0,
                epoch,
                link_id: self.member.0,
            },
            (MemberKind::Link, WrapUse::Bridge) => KemWrapAd::BridgeKeyToLink {
                space_id: space.0,
                epoch,
                link_id: self.member.0,
            },
            (_, WrapUse::Epoch) => KemWrapAd::EpochKeyToMember {
                space_id: space.0,
                epoch,
                member: self.member.0,
                key_id: self.key_id.0,
                key_gen: self.key_gen,
            },
            (_, WrapUse::Bridge) => KemWrapAd::BridgeKeyToMember {
                space_id: space.0,
                epoch,
                member: self.member.0,
                key_id: self.key_id.0,
                key_gen: self.key_gen,
            },
        }
    }

    /// AD of an `InviteCreate.secret` element (`InviteMacKeyToAdmin`, E-11.1).
    pub fn invite_ad(&self, space: &SpaceId, invite: &InviteId) -> KemWrapAd {
        KemWrapAd::InviteMacKeyToAdmin {
            space_id: space.0,
            invite_id: invite.0,
            member: self.member.0,
            key_id: self.key_id.0,
            key_gen: self.key_gen,
        }
    }
}

/// Namespace syntax (E-6.6, spec 14.3): lowercase ASCII, 1..=253 bytes, at least two labels,
/// each 1..=63 of `[a-z0-9-]` not starting or ending with `-`.
pub fn namespace_valid(ns: &str) -> bool {
    if ns.is_empty() || ns.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = ns.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

/// How a space's content is stored. Selected by its signed genesis, never
/// negotiated from a listing, object header or server preference at read time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidentiality {
    /// Existing protocol profile. Only authorized clients can read the content.
    #[default]
    E2ee,
    /// Server-readable content with the same writer signatures and log rules.
    Plaintext,
}

impl Confidentiality {
    /// Canonical configuration and API spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::E2ee => "e2ee",
            Self::Plaintext => "plaintext",
        }
    }
}

/// `genesis` body (kind 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenesisBody {
    /// Immutable for the lifetime of the space.
    pub confidentiality: Confidentiality,
    /// Parent space if mounted.
    pub parent: Option<SpaceId>,
    /// Initial members, sorted by member, unique; exactly one owner.
    pub members: Vec<MemberRecord>,
    /// Minimum suite of the space.
    pub min_suite: u8,
    /// Namespace (E-6.6).
    pub namespace: String,
    /// Mount KEM public key.
    pub mount_public: Bytes,
}

fn validate_genesis(g: &GenesisBody) -> Result<()> {
    ensure(!g.members.is_empty(), "genesis needs members")?;
    ensure(
        g.members.iter().all(|r| r.kind != MemberKind::Server),
        "server access requires a separate owner grant",
    )?;
    ensure(
        sorted_unique_by(&g.members, |m| m.member),
        "genesis members not sorted by member or duplicated",
    )?;
    ensure(
        g.members.iter().filter(|m| m.role == Role::Owner).count() == 1,
        "genesis needs exactly one owner",
    )?;
    let mounted = g.parent.is_some();
    ensure(
        g.members.iter().all(|m| m.inherited == mounted),
        "genesis members are inherited iff the space has a parent (E-6.4)",
    )?;
    ensure(namespace_valid(&g.namespace), "invalid namespace (E-6.6)")
}

impl Encode for GenesisBody {
    fn encode(&self, e: &mut Encoder) {
        // The five-field profile is byte-for-byte identical to the original.
        // Its strict parser rejects the additional field before using any data.
        let extended = self.confidentiality == Confidentiality::Plaintext;
        e.map(Self::KEYS.len() - usize::from(!extended));
        e.text("parent");
        self.parent.encode(e);
        e.text("members");
        self.members.encode(e);
        e.text("min_suite");
        self.min_suite.encode(e);
        e.text("namespace");
        self.namespace.encode(e);
        e.text("mount_public");
        self.mount_public.encode(e);
        if extended {
            e.text("confidentiality");
            e.text(self.confidentiality.as_str());
        }
    }
}

impl Decode for GenesisBody {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let body = Self {
            parent: m.req("parent")?,
            members: m.req("members")?,
            min_suite: m.req("min_suite")?,
            namespace: m.req("namespace")?,
            mount_public: m.req("mount_public")?,
            confidentiality: match m.opt::<String>("confidentiality")?.as_deref() {
                None => Confidentiality::E2ee,
                Some("plaintext") => Confidentiality::Plaintext,
                Some(_) => return Err(DecodeError::Invalid("unsupported space confidentiality")),
            },
        };
        m.finish()?;
        validate_genesis(&body)?;
        Ok(body)
    }
}

impl GenesisBody {
    /// All recognized map keys, in FS-CBOR order.
    pub const KEYS: &'static [&'static str] = &[
        "parent",
        "members",
        "min_suite",
        "namespace",
        "mount_public",
        "confidentiality",
    ];

    /// The owner's record.
    pub fn owner(&self) -> Option<&MemberRecord> {
        self.members.iter().find(|m| m.role == Role::Owner)
    }
}

/// `invite` create body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteCreate {
    /// Role granted (never `owner`).
    pub role: Role,
    /// Invited address, 3..=254 bytes.
    pub email: String,
    /// `K_inv` wrapped to every admin (self-delivered links), sorted by member.
    pub secret: Option<Vec<MemberWrap>>,
    /// Expiry (seconds).
    pub expires: u64,
    /// Invitation ID.
    pub invite_id: InviteId,
    /// With history.
    pub with_history: bool,
}

/// `invite` body (kind 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InviteBody {
    /// `op: "create"`.
    Create(InviteCreate),
    /// `op: "cancel"`.
    Cancel {
        /// The invitation.
        invite_id: InviteId,
    },
}

impl InviteCreate {
    /// Keys in canonical order.
    pub const KEYS: &'static [&'static str] = &[
        "op",
        "role",
        "email",
        "secret",
        "expires",
        "invite_id",
        "with_history",
    ];
}

impl Encode for InviteBody {
    fn encode(&self, e: &mut Encoder) {
        match self {
            InviteBody::Create(c) => {
                e.map(7);
                e.text("op");
                e.text("create");
                e.text("role");
                c.role.encode(e);
                e.text("email");
                e.text(&c.email);
                e.text("secret");
                c.secret.encode(e);
                e.text("expires");
                e.u64(c.expires);
                e.text("invite_id");
                c.invite_id.encode(e);
                e.text("with_history");
                e.bool(c.with_history);
            }
            InviteBody::Cancel { invite_id } => {
                e.map(2);
                e.text("op");
                e.text("cancel");
                e.text("invite_id");
                invite_id.encode(e);
            }
        }
    }
}

impl Decode for InviteBody {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let op: String = m.req("op")?;
        match op.as_str() {
            "create" => {
                let role: Role = m.req("role")?;
                let email: String = m.req("email")?;
                let secret: Option<Vec<MemberWrap>> = m.req("secret")?;
                let expires: u64 = m.req("expires")?;
                let invite_id: InviteId = m.req("invite_id")?;
                let with_history: bool = m.req("with_history")?;
                m.finish()?;
                ensure(role != Role::Owner, "invites cannot grant owner")?;
                ensure(
                    (3..=254).contains(&email.len()),
                    "invite email must be 3..254 bytes",
                )?;
                if let Some(s) = &secret {
                    ensure(!s.is_empty(), "invite secret list must be non-empty")?;
                    ensure(
                        sorted_unique_by(s, |w| w.member),
                        "invite secret not sorted by member or duplicated",
                    )?;
                }
                Ok(InviteBody::Create(InviteCreate {
                    role,
                    email,
                    secret,
                    expires,
                    invite_id,
                    with_history,
                }))
            }
            "cancel" => {
                let invite_id = m.req("invite_id")?;
                m.finish()?;
                Ok(InviteBody::Cancel { invite_id })
            }
            _ => Err(DecodeError::Invalid("unknown invite op")),
        }
    }
}

/// One key wrapped to a member added with history (E-6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyWrap {
    /// `sek` or `bridge`.
    pub r#type: WrapType,
    /// Epoch of the SEK, or the break epoch of the bridge key.
    pub epoch: u32,
    /// KEM wrap (`EpochKeyTo*` / `BridgeKeyTo*`).
    pub wrapped: Bytes,
}

cbor_map!(KeyWrap {
    r#type: "type",
    epoch: "epoch",
    wrapped: "wrapped",
});

impl KeyWrap {
    /// AD of this wrap for the added member `record` (E-6.5).
    pub fn ad(&self, space: &SpaceId, record: &MemberRecord) -> KemWrapAd {
        let mw = MemberWrap {
            key_id: record.key_id,
            member: record.member,
            key_gen: record.key_gen,
            wrapped: Bytes::default(),
        };
        let used = match self.r#type {
            WrapType::Sek => WrapUse::Epoch,
            WrapType::Bridge => WrapUse::Bridge,
        };
        mw.ad(space, self.epoch, record.kind, used)
    }
}

/// `member` add (E-6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberAdd {
    /// With history: SEK of the current epoch and bridge keys; `[]` = history-less.
    pub wraps: Vec<KeyWrap>,
    /// The new member's record.
    pub record: MemberRecord,
    /// The invitation this completes.
    pub invite_id: Option<InviteId>,
}

/// `member` body (kind 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberBody {
    /// `op: "add"`.
    Add(MemberAdd),
    /// `op: "remove"`.
    Remove {
        /// The removed member.
        member: MemberId,
    },
    /// `op: "change"`: full replacement of an existing member's record.
    Change {
        /// The new record.
        record: MemberRecord,
    },
}

impl Encode for MemberBody {
    fn encode(&self, e: &mut Encoder) {
        match self {
            MemberBody::Add(a) => {
                e.map(4);
                e.text("op");
                e.text("add");
                e.text("wraps");
                a.wraps.encode(e);
                e.text("record");
                a.record.encode(e);
                e.text("invite_id");
                a.invite_id.encode(e);
            }
            MemberBody::Remove { member } => {
                e.map(2);
                e.text("op");
                e.text("remove");
                e.text("member");
                member.encode(e);
            }
            MemberBody::Change { record } => {
                e.map(2);
                e.text("op");
                e.text("change");
                e.text("record");
                record.encode(e);
            }
        }
    }
}

impl Decode for MemberBody {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let op: String = m.req("op")?;
        let v = match op.as_str() {
            "add" => {
                let wraps: Vec<KeyWrap> = m.req("wraps")?;
                let record: MemberRecord = m.req("record")?;
                let invite_id = m.req("invite_id")?;
                ensure(
                    sorted_unique_by(&wraps, |w| (w.epoch, w.r#type)),
                    "key wraps not sorted by (epoch, type) or duplicated",
                )?;
                ensure(record.role != Role::Owner, "owner only in genesis")?;
                MemberBody::Add(MemberAdd {
                    wraps,
                    record,
                    invite_id,
                })
            }
            "remove" => MemberBody::Remove {
                member: m.req("member")?,
            },
            "change" => MemberBody::Change {
                record: m.req("record")?,
            },
            _ => return Err(DecodeError::Invalid("unknown member op")),
        };
        m.finish()?;
        Ok(v)
    }
}

/// A secret KEM-wrapped to a parent mount key (E-6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParentWrap {
    /// The wrap (`EpochKeyToParentMount` / `BridgeKeyToParentMount`).
    pub wrapped: Bytes,
    /// `ids::mount_key_id(mount_public)` (L1).
    pub mount_key_id: MountKeyId,
    /// The parent mount public key wrapped to.
    pub mount_public: Bytes,
}

fn validate_parent_wrap(p: &ParentWrap) -> Result<()> {
    ensure(
        p.mount_key_id == ids::mount_key_id(&p.mount_public),
        "mount_key_id is not derived from mount_public (E-2.9 item 8)",
    )
}

cbor_map!(ParentWrap {
    wrapped: "wrapped",
    mount_key_id: "mount_key_id",
    mount_public: "mount_public",
} validate = validate_parent_wrap);

impl ParentWrap {
    /// AD of the wrap (E-6.5).
    pub fn ad(&self, space: &SpaceId, epoch: u32, parent: &SpaceId, used: WrapUse) -> KemWrapAd {
        match used {
            WrapUse::Epoch => KemWrapAd::EpochKeyToParentMount {
                space_id: space.0,
                epoch,
                parent_space_id: parent.0,
                mount_key_id: self.mount_key_id.0,
            },
            WrapUse::Bridge => KemWrapAd::BridgeKeyToParentMount {
                space_id: space.0,
                epoch,
                parent_space_id: parent.0,
                mount_key_id: self.mount_key_id.0,
            },
        }
    }

    /// The parsed parent mount public key.
    pub fn mount_key(&self) -> core::result::Result<KemPublicKey, CryptoError> {
        KemPublicKey::from_bytes(&self.mount_public)
    }
}

/// History of an epoch entry (E-6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum History {
    /// `SEK_{e-1}` under `K_hist(SEK_e)`.
    Wrap {
        /// The symmetric wrap.
        r#box: SymWrap,
    },
    /// History break: `SEK_{e-1}` under a random bridge key.
    Bridge {
        /// The symmetric wrap under `BK_e`.
        r#box: SymWrap,
        /// `BK_e` to each non-inherited pre-break member; sorted, possibly empty.
        wraps: Vec<MemberWrap>,
        /// `BK_e` to epoch `e-1`'s parent mount key; non-null iff mounted.
        parent_wrap: Option<ParentWrap>,
    },
}

impl History {
    /// Whether this is a history break.
    pub fn is_bridge(&self) -> bool {
        matches!(self, History::Bridge { .. })
    }
}

impl Encode for History {
    fn encode(&self, e: &mut Encoder) {
        match self {
            History::Wrap { r#box } => {
                e.map(2);
                e.text("box");
                e.bytes(r#box);
                e.text("type");
                e.text("wrap");
            }
            History::Bridge {
                r#box,
                wraps,
                parent_wrap,
            } => {
                e.map(4);
                e.text("box");
                e.bytes(r#box);
                e.text("type");
                e.text("bridge");
                e.text("wraps");
                wraps.encode(e);
                e.text("parent_wrap");
                parent_wrap.encode(e);
            }
        }
    }
}

impl Decode for History {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let r#box: SymWrap = m.req("box")?;
        let t: String = m.req("type")?;
        let v = match t.as_str() {
            "wrap" => History::Wrap { r#box },
            "bridge" => {
                let wraps: Vec<MemberWrap> = m.req("wraps")?;
                let parent_wrap = m.req("parent_wrap")?;
                ensure(
                    sorted_unique_by(&wraps, |w| w.member),
                    "bridge wraps not sorted by member or duplicated",
                )?;
                History::Bridge {
                    r#box,
                    wraps,
                    parent_wrap,
                }
            }
            _ => return Err(DecodeError::Invalid("unknown history type")),
        };
        m.finish()?;
        Ok(v)
    }
}

/// `epoch` body (kind 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpochBody {
    /// Previous + 1; 0 in the first epoch entry.
    pub epoch: u32,
    /// `SEK_e` to every non-inherited member; sorted, possibly empty.
    pub wraps: Vec<MemberWrap>,
    /// DK under `K_meta(SEK_e)`.
    pub dk_wrap: SymWrap,
    /// Null iff epoch 0.
    pub history: Option<History>,
    /// STK under `K_meta(SEK_e)`.
    pub stk_wrap: SymWrap,
    /// Mount seed under `K_meta(SEK_e)`.
    pub mount_wrap: SymWrap,
    /// `SEK_e` to the parent mount key; non-null iff mounted.
    pub parent_wrap: Option<ParentWrap>,
    /// New mount public key, or null = unchanged.
    pub mount_public: Option<Bytes>,
}

fn validate_epoch(b: &EpochBody) -> Result<()> {
    ensure(
        sorted_unique_by(&b.wraps, |w| w.member),
        "epoch wraps not sorted by member or duplicated",
    )?;
    ensure(
        (b.epoch == 0) == b.history.is_none(),
        "history is null iff epoch = 0",
    )
}

cbor_map!(EpochBody {
    epoch: "epoch",
    wraps: "wraps",
    dk_wrap: "dk_wrap",
    history: "history",
    stk_wrap: "stk_wrap",
    mount_wrap: "mount_wrap",
    parent_wrap: "parent_wrap",
    mount_public: "mount_public",
} validate = validate_epoch);

impl EpochBody {
    /// AD of `stk_wrap` (0x12).
    pub fn stk_ad(&self, s: &SpaceId) -> SymWrapAd {
        SymWrapAd::MetaStk {
            space_id: s.0,
            epoch: self.epoch,
        }
    }

    /// AD of `dk_wrap` (0x13).
    pub fn dk_ad(&self, s: &SpaceId) -> SymWrapAd {
        SymWrapAd::MetaDk {
            space_id: s.0,
            epoch: self.epoch,
        }
    }

    /// AD of `mount_wrap` (0x14).
    pub fn mount_ad(&self, s: &SpaceId) -> SymWrapAd {
        SymWrapAd::MetaMountSeed {
            space_id: s.0,
            epoch: self.epoch,
        }
    }

    /// AD of the history box: `History` (0x15) for a `HistoryWrap`, `Bridge` (0x16) for a
    /// `HistoryBridge`.
    pub fn history_ad(&self, s: &SpaceId) -> SymWrapAd {
        match &self.history {
            Some(History::Bridge { .. }) => SymWrapAd::Bridge {
                space_id: s.0,
                epoch: self.epoch,
            },
            _ => SymWrapAd::History {
                space_id: s.0,
                epoch: self.epoch,
            },
        }
    }

    /// Whether the epoch is a history break.
    pub fn is_break(&self) -> bool {
        self.history.as_ref().is_some_and(History::is_bridge)
    }
}

/// `account-key` body (kind 5), signed by the member it concerns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountKeyBody {
    /// Account key ID.
    pub key_id: KeyId,
    /// Public key of `(key_id, key_gen)`; MUST equal the chain's (E-6.2).
    pub public: Bytes,
    /// Generation.
    pub key_gen: u32,
    /// Minimum account-chain length from now on.
    pub chain_len: u32,
}

cbor_map!(AccountKeyBody {
    key_id: "key_id",
    public: "public",
    key_gen: "key_gen",
    chain_len: "chain_len",
});

/// `policy` body (kind 6): engine name → minimum `engine_version`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PolicyBody {
    /// Replaces the previous policy entirely.
    pub min_engine: BTreeMap<String, u32>,
}

impl PolicyBody {
    /// Keys in canonical order.
    pub const KEYS: &'static [&'static str] = &["min_engine"];
}

impl Encode for PolicyBody {
    fn encode(&self, e: &mut Encoder) {
        e.map(1);
        e.text("min_engine");
        encode_map_sorted(
            e,
            self.min_engine
                .iter()
                .map(|(k, v)| (k.to_cbor(), v.to_cbor())),
        );
    }
}

impl Decode for PolicyBody {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let min_engine = m.req_with("min_engine", |d| {
            let mut out = BTreeMap::new();
            let mut it = d.map_entries()?;
            while let Some(r) = it.next_typed::<String, u32>() {
                let (k, v) = r?;
                out.insert(k, v);
            }
            Ok(out)
        })?;
        m.finish()?;
        Ok(PolicyBody { min_engine })
    }
}

/// `checkpoint` body (kind 7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointBody {
    /// Log position.
    pub seq: u64,
    /// Head at `seq`.
    pub head: Head,
    /// `edges_hash` of the root manifest (E-17 issue 11).
    pub edges_hash: EdgesHash,
    /// Tree root hash (spec 6.7).
    pub state_hash: Hash32,
    /// Root of the space's tree at `seq`.
    pub manifest_id: ManifestId,
}

cbor_map!(CheckpointBody {
    seq: "seq",
    head: "head",
    edges_hash: "edges_hash",
    state_hash: "state_hash",
    manifest_id: "manifest_id",
});

/// `KeyringKind` (E-6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum KeyringKind {
    /// 1.
    Genesis = 1,
    /// 2.
    Invite = 2,
    /// 3.
    Member = 3,
    /// 4.
    Epoch = 4,
    /// 5 (`account-key`).
    AccountKey = 5,
    /// 6.
    Policy = 6,
    /// 7.
    Checkpoint = 7,
}

impl KeyringKind {
    /// From the wire value.
    pub fn from_u8(v: u8) -> Option<KeyringKind> {
        Some(match v {
            1 => KeyringKind::Genesis,
            2 => KeyringKind::Invite,
            3 => KeyringKind::Member,
            4 => KeyringKind::Epoch,
            5 => KeyringKind::AccountKey,
            6 => KeyringKind::Policy,
            7 => KeyringKind::Checkpoint,
            _ => return None,
        })
    }
}

/// A decoded keyring body (E-6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // a few hundred bytes; keyring bodies are not hot
pub enum KeyringBody {
    /// Kind 1.
    Genesis(GenesisBody),
    /// Kind 2.
    Invite(InviteBody),
    /// Kind 3.
    Member(MemberBody),
    /// Kind 4.
    Epoch(EpochBody),
    /// Kind 5.
    AccountKey(AccountKeyBody),
    /// Kind 6.
    Policy(PolicyBody),
    /// Kind 7.
    Checkpoint(CheckpointBody),
}

impl KeyringBody {
    /// The kind.
    pub fn kind(&self) -> KeyringKind {
        match self {
            KeyringBody::Genesis(_) => KeyringKind::Genesis,
            KeyringBody::Invite(_) => KeyringKind::Invite,
            KeyringBody::Member(_) => KeyringKind::Member,
            KeyringBody::Epoch(_) => KeyringKind::Epoch,
            KeyringBody::AccountKey(_) => KeyringKind::AccountKey,
            KeyringBody::Policy(_) => KeyringKind::Policy,
            KeyringBody::Checkpoint(_) => KeyringKind::Checkpoint,
        }
    }

    /// `cbor(body)`.
    pub fn to_body_bytes(&self) -> Vec<u8> {
        match self {
            KeyringBody::Genesis(b) => b.to_cbor(),
            KeyringBody::Invite(b) => b.to_cbor(),
            KeyringBody::Member(b) => b.to_cbor(),
            KeyringBody::Epoch(b) => b.to_cbor(),
            KeyringBody::AccountKey(b) => b.to_cbor(),
            KeyringBody::Policy(b) => b.to_cbor(),
            KeyringBody::Checkpoint(b) => b.to_cbor(),
        }
    }

    /// Decodes `body` bytes as the body of `kind`.
    pub fn from_body_bytes(kind: KeyringKind, b: &[u8]) -> Result<KeyringBody> {
        Ok(match kind {
            KeyringKind::Genesis => KeyringBody::Genesis(from_slice(b)?),
            KeyringKind::Invite => KeyringBody::Invite(from_slice(b)?),
            KeyringKind::Member => KeyringBody::Member(from_slice(b)?),
            KeyringKind::Epoch => KeyringBody::Epoch(from_slice(b)?),
            KeyringKind::AccountKey => KeyringBody::AccountKey(from_slice(b)?),
            KeyringKind::Policy => KeyringBody::Policy(from_slice(b)?),
            KeyringKind::Checkpoint => KeyringBody::Checkpoint(from_slice(b)?),
        })
    }

    /// Every suite-prefixed byte string in the body (keys, KEM wraps, symmetric wraps), for
    /// the suite rule (E-2.8).
    pub fn suite_prefixed(&self) -> Vec<&[u8]> {
        let mut v: Vec<&[u8]> = Vec::new();
        fn pw<'x>(v: &mut Vec<&'x [u8]>, p: &'x ParentWrap) {
            v.push(&p.wrapped);
            v.push(&p.mount_public);
        }
        match self {
            KeyringBody::Genesis(g) => {
                v.push(&g.mount_public);
                for m in &g.members {
                    v.extend(m.suite_prefixed());
                }
            }
            KeyringBody::Invite(InviteBody::Create(c)) => {
                if let Some(s) = &c.secret {
                    v.extend(s.iter().map(|w| w.wrapped.as_slice()));
                }
            }
            KeyringBody::Invite(InviteBody::Cancel { .. }) => {}
            KeyringBody::Member(MemberBody::Add(a)) => {
                v.extend(a.wraps.iter().map(|w| w.wrapped.as_slice()));
                v.extend(a.record.suite_prefixed());
            }
            KeyringBody::Member(MemberBody::Change { record }) => {
                v.extend(record.suite_prefixed());
            }
            KeyringBody::Member(MemberBody::Remove { .. }) => {}
            KeyringBody::Epoch(b) => {
                v.extend(b.wraps.iter().map(|w| w.wrapped.as_slice()));
                v.push(&b.dk_wrap);
                v.push(&b.stk_wrap);
                v.push(&b.mount_wrap);
                match &b.history {
                    None => {}
                    Some(History::Wrap { r#box }) => v.push(r#box),
                    Some(History::Bridge {
                        r#box,
                        wraps,
                        parent_wrap,
                    }) => {
                        v.push(r#box);
                        v.extend(wraps.iter().map(|w| w.wrapped.as_slice()));
                        if let Some(p) = parent_wrap {
                            pw(&mut v, p);
                        }
                    }
                }
                if let Some(p) = &b.parent_wrap {
                    pw(&mut v, p);
                }
                if let Some(m) = &b.mount_public {
                    v.push(m);
                }
            }
            KeyringBody::AccountKey(b) => v.push(&b.public),
            KeyringBody::Policy(_) | KeyringBody::Checkpoint(_) => {}
        }
        v
    }
}

/// One keyring entry (E-6.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyringEntry {
    /// Index; genesis is 0.
    pub n: u32,
    /// Composite DSig over `ctx("fsync keyring v1") || cbor(entry \ {sig})`.
    pub sig: Bytes,
    /// Body of the entry's kind.
    pub body: KeyringBody,
    /// `keyring_entry_hash(entry n-1)`; all zero for genesis.
    pub prev: Hash32,
    /// Suite.
    pub suite: u8,
    /// Log position the signer had verified; 0 = empty log.
    pub log_seq: u64,
    /// Head at `log_seq`; `HEAD_0` when `log_seq = 0`.
    pub log_head: Head,
    /// All zero in genesis; the derived space ID otherwise.
    pub space_id: SpaceId,
    /// Signing device.
    pub device_id: DeviceId,
    /// Signing account.
    pub account_id: AccountId,
}

impl KeyringEntry {
    /// Signing context (E-3.2).
    pub const SIG_CTX: &'static str = ctx::KEYRING_SIG;

    /// Map keys in canonical order.
    pub const KEYS: &'static [&'static str] = &[
        "n",
        "sig",
        "body",
        "kind",
        "prev",
        "suite",
        "log_seq",
        "log_head",
        "space_id",
        "device_id",
        "account_id",
    ];

    fn encode_fields(&self, e: &mut Encoder, with_sig: bool) {
        e.map(if with_sig { 11 } else { 10 });
        e.text("n");
        e.u64(u64::from(self.n));
        if with_sig {
            e.text("sig");
            self.sig.encode(e);
        }
        e.text("body");
        e.bytes(&self.body.to_body_bytes());
        e.text("kind");
        e.u64(self.body.kind() as u64);
        e.text("prev");
        self.prev.encode(e);
        e.text("suite");
        e.u64(u64::from(self.suite));
        e.text("log_seq");
        e.u64(self.log_seq);
        e.text("log_head");
        self.log_head.encode(e);
        e.text("space_id");
        self.space_id.encode(e);
        e.text("device_id");
        self.device_id.encode(e);
        e.text("account_id");
        self.account_id.encode(e);
    }

    /// `cbor(entry \ {sig})` (E-3.2).
    pub fn signed_body(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_fields(&mut e, false);
        e.into_vec()
    }

    /// Signs with `key` and stores the signature.
    pub fn sign(&mut self, key: &SigKeyPair) -> core::result::Result<(), CryptoError> {
        let sig = key.sign(Self::SIG_CTX, &[&self.signed_body()])?;
        self.sig = Bytes(sig.as_bytes().to_vec());
        Ok(())
    }

    /// Deterministic signature for test vectors only.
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

    /// `keyring_entry_hash` (E-3.3).
    pub fn hash(&self) -> EntryHash {
        ids::keyring_entry_hash(&self.to_cbor())
    }

    /// The kind.
    pub fn kind(&self) -> KeyringKind {
        self.body.kind()
    }
}

impl Encode for KeyringEntry {
    fn encode(&self, e: &mut Encoder) {
        self.encode_fields(e, true);
    }
}

impl Decode for KeyringEntry {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let n: u32 = m.req("n")?;
        let sig: Bytes = m.req("sig")?;
        let body_bytes: Bytes = m.req("body")?;
        let kind: u8 = m.req("kind")?;
        let prev: Hash32 = m.req("prev")?;
        let suite: u8 = m.req("suite")?;
        let log_seq: u64 = m.req("log_seq")?;
        let log_head: Head = m.req("log_head")?;
        let space_id: SpaceId = m.req("space_id")?;
        let device_id: DeviceId = m.req("device_id")?;
        let account_id: AccountId = m.req("account_id")?;
        m.finish()?;
        let kind =
            KeyringKind::from_u8(kind).ok_or(DecodeError::Invalid("unknown keyring kind"))?;
        let body = KeyringBody::from_body_bytes(kind, &body_bytes)?;
        // L1 (E-6.1)
        ensure(
            (kind == KeyringKind::Genesis) == (n == 0),
            "kind genesis iff n = 0",
        )?;
        if n == 0 {
            ensure(prev.is_zero(), "genesis prev must be zero")?;
            ensure(
                space_id.is_zero(),
                "genesis space_id must be zero (E-17 issue 1)",
            )?;
            ensure(
                log_seq == 0 && log_head == HEAD_0,
                "genesis anchor must be (0, HEAD_0)",
            )?;
        } else {
            ensure(!space_id.is_zero(), "space_id must be set after genesis")?;
        }
        if log_seq == 0 {
            ensure(
                log_head == HEAD_0,
                "log_head must be HEAD_0 when log_seq = 0",
            )?;
        }
        ensure(suite_byte_ok(&sig, suite), "suite byte mismatch (E-2.8)")?;
        check_suite_bytes(suite, body.suite_prefixed())?;
        Ok(KeyringEntry {
            n,
            sig,
            body,
            prev,
            suite,
            log_seq,
            log_head,
            space_id,
            device_id,
            account_id,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
