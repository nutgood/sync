//! Op envelope (E-7), `plain` fields (E-8), payloads inside `ct` and padding (E-9).

use fsync_crypto::secret::{AeadKey, SpaceTagKey};
use fsync_crypto::wrap::{SYM_WRAP_LEN, SymWrapAd};
use fsync_crypto::{CryptoError, aead, ctx};

use crate::codec::{
    Bytes, Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, Raw, Result, ensure,
    from_slice, sorted_unique_by,
};
use crate::ids::{
    self, EdgesHash, Hash32, MOVED_MARKER, ManifestId, NodeId, NodeTag, SpaceId, TOMBSTONE_MARKER,
    VersionId,
};
use crate::macros::cbor_map;

/// Engine name of every non-doc payload (E-9.2).
pub const TREE_ENGINE: &str = "fsync-tree";
/// Highest supported reducer version. Version 2 adds file-bound preview
/// indexes and permanent deletion receipts. Spaces start at version 1.
pub const TREE_ENGINE_VERSION: u32 = 2;
/// Engine name of every doc payload (E-9.2).
pub const DOC_ENGINE: &str = "loro";
/// Envelope format version.
pub const ENVELOPE_VERSION: u8 = 1;
/// Padding granularity of op and live ciphertexts (E-9.4).
pub const PAD_BLOCK: usize = 256;
/// AEAD tag length.
const TAG: usize = 16;

/// A 73-byte symmetric wrap of a file key (E-9.3).
pub type FkWrap = [u8; SYM_WRAP_LEN];

/// `OpKind` (E-7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum OpKind {
    /// 1.
    Version = 1,
    /// 2.
    Rewrap = 2,
    /// 3.
    Meta = 3,
    /// 4.
    Tree = 4,
    /// 5.
    Doc = 5,
    /// 6.
    View = 6,
    /// 7.
    Mount = 7,
    /// 8.
    Moved = 8,
    /// 9.
    Tombstone = 9,
    /// 10.
    Snapshot = 10,
    /// 11.
    Objection = 11,
}

impl OpKind {
    /// Every kind.
    pub const ALL: [OpKind; 11] = [
        OpKind::Version,
        OpKind::Rewrap,
        OpKind::Meta,
        OpKind::Tree,
        OpKind::Doc,
        OpKind::View,
        OpKind::Mount,
        OpKind::Moved,
        OpKind::Tombstone,
        OpKind::Snapshot,
        OpKind::Objection,
    ];

    /// From the wire value.
    pub fn from_u8(v: u8) -> Option<OpKind> {
        OpKind::ALL.into_iter().find(|k| *k as u8 == v)
    }

    /// Node-tag rule of E-8.1: `Some(true)` = the node's tag (non-zero), `Some(false)` =
    /// zero, `None` = either (snapshot).
    pub fn node_scoped(self) -> Option<bool> {
        match self {
            OpKind::View | OpKind::Objection => Some(false),
            OpKind::Snapshot => None,
            _ => Some(true),
        }
    }
}

impl Encode for OpKind {
    fn encode(&self, e: &mut Encoder) {
        e.u64(*self as u64);
    }
}

impl Decode for OpKind {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        OpKind::from_u8(d.u8()?).ok_or(DecodeError::Invalid("unknown op kind"))
    }
}

fn check_parents(p: &[VersionId]) -> Result<()> {
    ensure(
        sorted_unique_by(p, |x| *x),
        "parents not sorted ascending or duplicated",
    )
}

/// `plain` of kind `version` (E-8.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionPlain {
    /// Superseded version IDs, sorted ascending, unique.
    pub parents: Vec<VersionId>,
    /// `edges_hash` of the manifest.
    pub edges_hash: EdgesHash,
    /// E-8.2.
    pub version_id: VersionId,
    /// The object's manifest.
    pub manifest_id: ManifestId,
}

fn validate_version_plain(v: &VersionPlain) -> Result<()> {
    check_parents(&v.parents)
}

cbor_map!(VersionPlain {
    parents: "parents",
    edges_hash: "edges_hash",
    version_id: "version_id",
    manifest_id: "manifest_id",
} validate = validate_version_plain);

/// `plain` of kind `rewrap`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewrapPlain {
    /// The re-wrapped version.
    pub version_id: VersionId,
}

cbor_map!(RewrapPlain {
    version_id: "version_id"
});

/// `plain` of kind `tombstone`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TombstonePlain {
    /// At least one head; sorted, unique.
    pub parents: Vec<VersionId>,
    /// E-8.2 with `TOMBSTONE_MARKER`.
    pub version_id: VersionId,
}

fn validate_tombstone_plain(v: &TombstonePlain) -> Result<()> {
    ensure(!v.parents.is_empty(), "a tombstone names at least one head")?;
    check_parents(&v.parents)
}

cbor_map!(TombstonePlain {
    parents: "parents",
    version_id: "version_id",
} validate = validate_tombstone_plain);

/// `plain` of kind `moved`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedPlain {
    /// Sorted, unique; empty for a node without versions (E-17 issue 32).
    pub parents: Vec<VersionId>,
    /// E-8.2 with `MOVED_MARKER`.
    pub version_id: VersionId,
}

fn validate_moved_plain(v: &MovedPlain) -> Result<()> {
    check_parents(&v.parents)
}

cbor_map!(MovedPlain {
    parents: "parents",
    version_id: "version_id",
} validate = validate_moved_plain);

/// `plain` of kind `mount`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountPlain {
    /// The mounted child space.
    pub child_space: SpaceId,
}

cbor_map!(MountPlain {
    child_space: "child_space"
});

/// `plain` of kind `view`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewPlain {
    /// `MAC(STK, ...)` of the view name (spec 9.3).
    pub name_tag: Hash32,
    /// Of the view root manifest.
    pub edges_hash: EdgesHash,
    /// View root manifest.
    pub manifest_id: ManifestId,
}

cbor_map!(ViewPlain {
    name_tag: "name_tag",
    edges_hash: "edges_hash",
    manifest_id: "manifest_id",
});

/// `plain` of kind `snapshot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotPlain {
    /// Of the snapshot manifest.
    pub edges_hash: EdgesHash,
    /// Snapshot manifest.
    pub manifest_id: ManifestId,
}

cbor_map!(SnapshotPlain {
    edges_hash: "edges_hash",
    manifest_id: "manifest_id",
});

/// `plain` of kind `objection`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectionPlain {
    /// Keyring index of the disputed checkpoint.
    pub checkpoint_n: u32,
}

cbor_map!(ObjectionPlain {
    checkpoint_n: "checkpoint_n"
});

/// The `plain` field of an op; determines its kind (E-8.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpPlain {
    /// Kind 1.
    Version(VersionPlain),
    /// Kind 2.
    Rewrap(RewrapPlain),
    /// Kind 3 (`h''`).
    Meta,
    /// Kind 4 (`h''`).
    Tree,
    /// Kind 5 (`h''`).
    Doc,
    /// Kind 6.
    View(ViewPlain),
    /// Kind 7.
    Mount(MountPlain),
    /// Kind 8.
    Moved(MovedPlain),
    /// Kind 9.
    Tombstone(TombstonePlain),
    /// Kind 10.
    Snapshot(SnapshotPlain),
    /// Kind 11.
    Objection(ObjectionPlain),
}

impl OpPlain {
    /// The op kind.
    pub fn kind(&self) -> OpKind {
        match self {
            OpPlain::Version(_) => OpKind::Version,
            OpPlain::Rewrap(_) => OpKind::Rewrap,
            OpPlain::Meta => OpKind::Meta,
            OpPlain::Tree => OpKind::Tree,
            OpPlain::Doc => OpKind::Doc,
            OpPlain::View(_) => OpKind::View,
            OpPlain::Mount(_) => OpKind::Mount,
            OpPlain::Moved(_) => OpKind::Moved,
            OpPlain::Tombstone(_) => OpKind::Tombstone,
            OpPlain::Snapshot(_) => OpKind::Snapshot,
            OpPlain::Objection(_) => OpKind::Objection,
        }
    }

    /// The bytes carried in `OpEnvelope.plain` (`h''` for meta/tree/doc).
    pub fn to_plain_bytes(&self) -> Vec<u8> {
        match self {
            OpPlain::Version(p) => p.to_cbor(),
            OpPlain::Rewrap(p) => p.to_cbor(),
            OpPlain::Meta | OpPlain::Tree | OpPlain::Doc => Vec::new(),
            OpPlain::View(p) => p.to_cbor(),
            OpPlain::Mount(p) => p.to_cbor(),
            OpPlain::Moved(p) => p.to_cbor(),
            OpPlain::Tombstone(p) => p.to_cbor(),
            OpPlain::Snapshot(p) => p.to_cbor(),
            OpPlain::Objection(p) => p.to_cbor(),
        }
    }

    /// Decodes `plain` bytes as the plain of `kind` (E-8.1, L1).
    pub fn from_plain_bytes(kind: OpKind, b: &[u8]) -> Result<OpPlain> {
        Ok(match kind {
            OpKind::Version => OpPlain::Version(from_slice(b)?),
            OpKind::Rewrap => OpPlain::Rewrap(from_slice(b)?),
            OpKind::Meta | OpKind::Tree | OpKind::Doc => {
                ensure(
                    b.is_empty(),
                    "plain must be empty for meta, tree and doc ops",
                )?;
                match kind {
                    OpKind::Meta => OpPlain::Meta,
                    OpKind::Tree => OpPlain::Tree,
                    _ => OpPlain::Doc,
                }
            }
            OpKind::View => OpPlain::View(from_slice(b)?),
            OpKind::Mount => OpPlain::Mount(from_slice(b)?),
            OpKind::Moved => OpPlain::Moved(from_slice(b)?),
            OpKind::Tombstone => OpPlain::Tombstone(from_slice(b)?),
            OpKind::Snapshot => OpPlain::Snapshot(from_slice(b)?),
            OpKind::Objection => OpPlain::Objection(from_slice(b)?),
        })
    }

    /// The `version_id` this plain must carry, recomputed (E-8.2), if the kind has one.
    pub fn expected_version_id(&self, node_tag: &NodeTag) -> Option<VersionId> {
        match self {
            OpPlain::Version(p) => Some(ids::version_id(node_tag, &p.manifest_id.0, &p.parents)),
            OpPlain::Tombstone(p) => Some(ids::version_id(node_tag, &TOMBSTONE_MARKER, &p.parents)),
            OpPlain::Moved(p) => Some(ids::version_id(node_tag, &MOVED_MARKER, &p.parents)),
            _ => None,
        }
    }

    /// The carried `version_id` (version, rewrap, tombstone, moved).
    pub fn version_id(&self) -> Option<VersionId> {
        match self {
            OpPlain::Version(p) => Some(p.version_id),
            OpPlain::Rewrap(p) => Some(p.version_id),
            OpPlain::Tombstone(p) => Some(p.version_id),
            OpPlain::Moved(p) => Some(p.version_id),
            _ => None,
        }
    }
}

/// An op envelope (E-7, spec 6.2). `kind` is `plain.kind()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpEnvelope {
    /// `XChaCha20-Poly1305(K_op, nonce, AD, padded plaintext)`.
    pub ct: Bytes,
    /// Epoch whose `K_op` encrypts `ct`.
    pub epoch: u32,
    /// Random nonce.
    pub nonce: [u8; 24],
    /// Server-visible fields.
    pub plain: OpPlain,
    /// Suite.
    pub suite: u8,
    /// Envelope format version (1).
    pub version: u8,
    /// `MAC(STK, node_id)`; zero for space-wide ops.
    pub node_tag: NodeTag,
}

impl OpEnvelope {
    /// Map keys in canonical order.
    pub const KEYS: &'static [&'static str] = &[
        "ct", "kind", "epoch", "nonce", "plain", "suite", "version", "node_tag",
    ];

    /// The op kind.
    pub fn kind(&self) -> OpKind {
        self.plain.kind()
    }

    fn encode_fields(&self, e: &mut Encoder, with_ct: bool) {
        e.map(if with_ct { 8 } else { 7 });
        if with_ct {
            e.text("ct");
            self.ct.encode(e);
        }
        e.text("kind");
        self.kind().encode(e);
        e.text("epoch");
        e.u64(u64::from(self.epoch));
        e.text("nonce");
        e.bytes(&self.nonce);
        e.text("plain");
        e.bytes(&self.plain.to_plain_bytes());
        e.text("suite");
        e.u64(u64::from(self.suite));
        e.text("version");
        e.u64(u64::from(self.version));
        e.text("node_tag");
        self.node_tag.encode(e);
    }

    /// `AD = ctx("fsync op v1") || space_id || cbor(envelope \ {ct})` (E-7).
    pub fn ad(&self, space: &SpaceId) -> Vec<u8> {
        let mut e = Encoder::new();
        e.raw(ctx::OP_AD.as_bytes());
        e.raw(&space.0);
        self.encode_fields(&mut e, false);
        e.into_vec()
    }
}

impl Encode for OpEnvelope {
    fn encode(&self, e: &mut Encoder) {
        self.encode_fields(e, true);
    }
}

impl Decode for OpEnvelope {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let ct: Bytes = m.req("ct")?;
        let kind: OpKind = m.req("kind")?;
        let epoch: u32 = m.req("epoch")?;
        let nonce: [u8; 24] = m.req("nonce")?;
        let plain_bytes: Bytes = m.req("plain")?;
        let suite: u8 = m.req("suite")?;
        let version: u8 = m.req("version")?;
        let node_tag: NodeTag = m.req("node_tag")?;
        m.finish()?;
        // L1 (E-7, E-8, E-9.4)
        ensure(version == ENVELOPE_VERSION, "envelope version must be 1")?;
        ensure(
            !ct.is_empty() && ct.len().is_multiple_of(PAD_BLOCK),
            "len(ct) must be a positive multiple of 256 (E-9.4)",
        )?;
        let plain = OpPlain::from_plain_bytes(kind, &plain_bytes)?;
        match kind.node_scoped() {
            Some(true) => ensure(!node_tag.is_zero(), "node-scoped op with a zero node_tag")?,
            Some(false) => ensure(node_tag.is_zero(), "space-wide op needs a zero node_tag")?,
            None => {}
        }
        if let Some(v) = plain.expected_version_id(&node_tag) {
            ensure(
                plain.version_id() == Some(v),
                "version_id does not recompute (E-8.2)",
            )?;
        }
        Ok(OpEnvelope {
            ct,
            epoch,
            nonce,
            plain,
            suite,
            version,
            node_tag,
        })
    }
}

// ---------------------------------------------------------------- payloads (E-9)

/// Payload header (E-9.2), the first CBOR item of the plaintext.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadHeader {
    /// The document's node ID for doc and document-snapshot payloads; null otherwise.
    pub doc_id: Option<NodeId>,
    /// Engine name.
    pub engine: String,
    /// MUST equal the envelope kind.
    pub payload_type: OpKind,
    /// Engine version.
    pub engine_version: u32,
}

cbor_map!(PayloadHeader {
    doc_id: "doc_id",
    engine: "engine",
    payload_type: "payload_type",
    engine_version: "engine_version",
});

impl PayloadHeader {
    /// The header of a non-doc payload of `kind` (`fsync-tree`, version 1).
    pub fn tree(kind: OpKind) -> Self {
        PayloadHeader {
            doc_id: None,
            engine: TREE_ENGINE.to_string(),
            payload_type: kind,
            engine_version: 1,
        }
    }

    /// E-9.2 engine version rule: takes effect iff `engine_version <= v`.
    pub fn takes_effect(&self, v: u32) -> bool {
        self.engine_version <= v
    }
}

/// `version` payload body (spec 8.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionBody {
    /// Node name at this version.
    pub name: String,
    /// Plaintext size.
    pub size: u64,
    /// Milliseconds since the Unix epoch.
    pub mtime: i64,
    /// FK under `K_fk(node_id)` of the op's epoch.
    pub fk_wrap: FkWrap,
    /// The node.
    pub node_id: NodeId,
    /// Media type, `""` if unknown.
    pub media_type: String,
}

cbor_map!(VersionBody {
    name: "name",
    size: "size",
    mtime: "mtime",
    fk_wrap: "fk_wrap",
    node_id: "node_id",
    media_type: "media_type",
});

/// `rewrap` payload body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewrapBody {
    /// FK under the rewrap op's epoch.
    pub fk_wrap: FkWrap,
    /// The node.
    pub node_id: NodeId,
    /// MUST equal `plain.version_id`.
    pub version_id: VersionId,
}

cbor_map!(RewrapBody {
    fk_wrap: "fk_wrap",
    node_id: "node_id",
    version_id: "version_id",
});

/// `tombstone` payload body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TombstoneBody {
    /// The node.
    pub node_id: NodeId,
}

cbor_map!(TombstoneBody { node_id: "node_id" });

/// `moved` payload body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedBody {
    /// The node.
    pub node_id: NodeId,
    /// Destination space.
    pub dest_space: SpaceId,
}

cbor_map!(MovedBody {
    node_id: "node_id",
    dest_space: "dest_space",
});

/// `mount` payload body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountBody {
    /// Name of the mount node.
    pub name: String,
    /// Parent of the mount node.
    pub parent: NodeId,
    /// Fresh node ID of the mount node.
    pub node_id: NodeId,
    /// MUST equal `MountPlain.child_space`.
    pub child_space: SpaceId,
}

cbor_map!(MountBody {
    name: "name",
    parent: "parent",
    node_id: "node_id",
    child_space: "child_space",
});

/// `objection` payload body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectionBody {
    /// Free text.
    pub reason: String,
    /// Keyring index of the disputed checkpoint.
    pub checkpoint_n: u32,
}

cbor_map!(ObjectionBody {
    reason: "reason",
    checkpoint_n: "checkpoint_n",
});

/// `view` payload body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewBody {
    /// Log position.
    pub seq: u64,
    /// View name.
    pub name: String,
    /// View version.
    pub version: u32,
    /// `H(VIEW_CODE, source)`.
    pub code_hash: Hash32,
}

cbor_map!(ViewBody {
    seq: "seq",
    name: "name",
    version: "version",
    code_hash: "code_hash",
});

/// `snapshot` payload body (E-17 issue 40).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotBody {
    /// Log position whose state it holds.
    pub seq: u64,
    /// Document state hash, or the tree `state_hash` for a whole-space snapshot.
    pub state: Hash32,
    /// FK wrap with `version_id := SnapshotPlain.manifest_id`.
    pub fk_wrap: FkWrap,
    /// The document node; all zero for a whole-space snapshot.
    pub node_id: NodeId,
}

cbor_map!(SnapshotBody {
    seq: "seq",
    state: "state",
    fk_wrap: "fk_wrap",
    node_id: "node_id",
});

/// A payload body, selected by kind (E-9.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PayloadBody {
    /// Kind 1.
    Version(VersionBody),
    /// Kind 2.
    Rewrap(RewrapBody),
    /// Kind 3: one CBOR item (prolly-tree.md PT-6.2).
    Meta(Raw),
    /// Kind 4: one CBOR item (prolly-tree.md PT-6.1).
    Tree(Raw),
    /// Kind 5: one Loro 1.x binary update.
    Doc(Bytes),
    /// Kind 6.
    View(ViewBody),
    /// Kind 7.
    Mount(MountBody),
    /// Kind 8.
    Moved(MovedBody),
    /// Kind 9.
    Tombstone(TombstoneBody),
    /// Kind 10.
    Snapshot(SnapshotBody),
    /// Kind 11.
    Objection(ObjectionBody),
}

impl PayloadBody {
    /// The kind.
    pub fn kind(&self) -> OpKind {
        match self {
            PayloadBody::Version(_) => OpKind::Version,
            PayloadBody::Rewrap(_) => OpKind::Rewrap,
            PayloadBody::Meta(_) => OpKind::Meta,
            PayloadBody::Tree(_) => OpKind::Tree,
            PayloadBody::Doc(_) => OpKind::Doc,
            PayloadBody::View(_) => OpKind::View,
            PayloadBody::Mount(_) => OpKind::Mount,
            PayloadBody::Moved(_) => OpKind::Moved,
            PayloadBody::Tombstone(_) => OpKind::Tombstone,
            PayloadBody::Snapshot(_) => OpKind::Snapshot,
            PayloadBody::Objection(_) => OpKind::Objection,
        }
    }

    /// Decodes one body item of `kind`.
    pub fn decode_kind(kind: OpKind, d: &mut Decoder<'_>) -> Result<PayloadBody> {
        Ok(match kind {
            OpKind::Version => PayloadBody::Version(d.decode()?),
            OpKind::Rewrap => PayloadBody::Rewrap(d.decode()?),
            OpKind::Meta => PayloadBody::Meta(d.decode()?),
            OpKind::Tree => PayloadBody::Tree(d.decode()?),
            OpKind::Doc => PayloadBody::Doc(d.decode()?),
            OpKind::View => PayloadBody::View(d.decode()?),
            OpKind::Mount => PayloadBody::Mount(d.decode()?),
            OpKind::Moved => PayloadBody::Moved(d.decode()?),
            OpKind::Tombstone => PayloadBody::Tombstone(d.decode()?),
            OpKind::Snapshot => PayloadBody::Snapshot(d.decode()?),
            OpKind::Objection => PayloadBody::Objection(d.decode()?),
        })
    }

    /// The body's `node_id`, where present (E-9.3 node-tag check). A whole-space snapshot
    /// returns its all-zero ID.
    pub fn node_id(&self) -> Option<NodeId> {
        match self {
            PayloadBody::Version(b) => Some(b.node_id),
            PayloadBody::Rewrap(b) => Some(b.node_id),
            PayloadBody::Mount(b) => Some(b.node_id),
            PayloadBody::Moved(b) => Some(b.node_id),
            PayloadBody::Tombstone(b) => Some(b.node_id),
            PayloadBody::Snapshot(b) => Some(b.node_id),
            _ => None,
        }
    }
}

impl Encode for PayloadBody {
    fn encode(&self, e: &mut Encoder) {
        match self {
            PayloadBody::Version(b) => b.encode(e),
            PayloadBody::Rewrap(b) => b.encode(e),
            PayloadBody::Meta(b) | PayloadBody::Tree(b) => b.encode(e),
            PayloadBody::Doc(b) => b.encode(e),
            PayloadBody::View(b) => b.encode(e),
            PayloadBody::Mount(b) => b.encode(e),
            PayloadBody::Moved(b) => b.encode(e),
            PayloadBody::Tombstone(b) => b.encode(e),
            PayloadBody::Snapshot(b) => b.encode(e),
            PayloadBody::Objection(b) => b.encode(e),
        }
    }
}

/// Minimal zero padding `p` so that `u + p + 16` is a positive multiple of 256 (E-9.4).
pub fn padding_for(u: usize) -> usize {
    let total = (u + TAG).div_ceil(PAD_BLOCK).max(1) * PAD_BLOCK;
    total - TAG - u
}

/// `cbor(header) || cbor(body) || 0x00 * p`, minimal padding (E-9.4).
pub fn pad_payload(header: &PayloadHeader, body: &PayloadBody) -> Vec<u8> {
    let mut e = Encoder::new();
    header.encode(&mut e);
    body.encode(&mut e);
    let mut v = e.into_vec();
    let p = padding_for(v.len());
    v.resize(v.len() + p, 0);
    v
}

/// The unpadded payload `cbor(header) || cbor(body)` (as carried by `LiveOp.payload`).
pub fn payload_bytes(header: &PayloadHeader, body: &PayloadBody) -> Vec<u8> {
    let mut e = Encoder::new();
    header.encode(&mut e);
    body.encode(&mut e);
    e.into_vec()
}

/// E-9.2 header rules for an op of `kind`: `payload_type = kind`; `engine` is
/// `fsync-tree` for every non-doc kind and `loro` for doc payloads; `doc_id` is non-null exactly for doc payloads
/// and document snapshots and then equals the body's `node_id`.
pub fn check_header(header: &PayloadHeader, body: &PayloadBody, kind: OpKind) -> Result<()> {
    ensure(
        header.payload_type == kind,
        "payload_type differs from the envelope kind",
    )?;
    ensure(
        body.kind() == kind,
        "body kind differs from the envelope kind",
    )?;
    match body {
        PayloadBody::Doc(_) => {
            ensure(header.engine == DOC_ENGINE, "doc payloads use loro")?;
            ensure(header.doc_id.is_some(), "doc payloads name their document")?;
        }
        PayloadBody::Snapshot(s) => {
            ensure(
                header.engine == TREE_ENGINE,
                "non-doc payloads use fsync-tree",
            )?;
            // A promoted document can itself be the zero-ID root. A null
            // doc_id distinguishes a space-wide snapshot from that document.
            if header.doc_id.is_none() {
                ensure(
                    s.node_id.is_zero(),
                    "whole-space snapshot must have zero node ID",
                )?;
            } else {
                ensure(
                    header.doc_id == Some(s.node_id),
                    "document snapshot doc_id must equal node_id",
                )?;
            }
        }
        _ => {
            ensure(
                header.engine == TREE_ENGINE,
                "non-doc payloads use fsync-tree",
            )?;
            ensure(
                header.doc_id.is_none(),
                "doc_id is null for non-doc payloads",
            )?;
        }
    }
    Ok(())
}

/// Removes padding (E-9.4 reader rule): exactly one header item, exactly one body item of
/// `kind`, then only `0x00` bytes (minimal padding not required). Also applies the E-9.2
/// header rules ([`check_header`]).
pub fn unpad_payload(plaintext: &[u8], kind: OpKind) -> Result<(PayloadHeader, PayloadBody)> {
    let mut d = Decoder::new(plaintext);
    let header: PayloadHeader = d.decode()?;
    let body = PayloadBody::decode_kind(kind, &mut d)?;
    let rest = &plaintext[d.position()..];
    ensure(rest.iter().all(|&b| b == 0), "non-zero padding")?;
    check_header(&header, &body, kind)?;
    Ok((header, body))
}

/// Every envelope field except `ct` and `nonce`; `kind` is `plain.kind()` (E-16.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvelopeFields {
    /// Epoch.
    pub epoch: u32,
    /// Plain.
    pub plain: OpPlain,
    /// Suite.
    pub suite: u8,
    /// Envelope version (1).
    pub version: u8,
    /// Node tag.
    pub node_tag: NodeTag,
}

/// Why sealing failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
    /// The platform RNG failed.
    #[error("rng: {0}")]
    Rng(CryptoError),
    /// `header.payload_type` (or the body kind) differs from `plain.kind()`.
    #[error("payload kind differs from the envelope kind")]
    KindMismatch,
}

/// Why opening failed. Both are L3: the op is rejected and has no effect (E-2.8).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    /// AEAD failure.
    #[error("aead: {0}")]
    Aead(CryptoError),
    /// Payload decoding or an E-9.2/E-9.3 consistency rule.
    #[error("payload: {0}")]
    Payload(DecodeError),
}

/// Payload encoding for one verified space epoch. A batch signature covers
/// the complete envelope in both cases. Never infer this choice from `ct`.
pub enum PayloadCodec {
    /// The original authenticated-encryption format (E-16.3).
    E2ee(AeadKey),
    /// A signed, server-readable payload.
    Plaintext,
}

// Occupies the original tag budget so batch sizing and limits are identical.
const CLEAR_PREFIX: &[u8; TAG] = b"fsync-plain-op-1";

impl PayloadCodec {
    /// Build an envelope for inclusion in a signed batch.
    pub fn encode(
        &self,
        space: &SpaceId,
        fields: EnvelopeFields,
        header: &PayloadHeader,
        body: &PayloadBody,
    ) -> core::result::Result<OpEnvelope, SealError> {
        match self {
            Self::E2ee(key) => seal_op(key, space, fields, header, body),
            Self::Plaintext => {
                let kind = fields.plain.kind();
                if header.payload_type != kind || body.kind() != kind {
                    return Err(SealError::KindMismatch);
                }
                let mut bytes = CLEAR_PREFIX.to_vec();
                bytes.extend(pad_payload(header, body));
                Ok(OpEnvelope {
                    ct: Bytes(bytes),
                    epoch: fields.epoch,
                    nonce: [0; 24],
                    plain: fields.plain,
                    suite: fields.suite,
                    version: fields.version,
                    node_tag: fields.node_tag,
                })
            }
        }
    }

    /// Decode an envelope **after** verifying its signed batch and space.
    pub fn decode(
        &self,
        space: &SpaceId,
        env: &OpEnvelope,
    ) -> core::result::Result<(PayloadHeader, PayloadBody), OpenError> {
        match self {
            Self::E2ee(key) => open_op(key, space, env),
            Self::Plaintext => decode_plaintext_op(env),
        }
    }
}

/// Read server-visible application data. This parses the representation only.
/// The caller must authenticate the batch and its plaintext space first.
pub fn decode_plaintext_op(
    env: &OpEnvelope,
) -> core::result::Result<(PayloadHeader, PayloadBody), OpenError> {
    let invalid = || OpenError::Payload(DecodeError::Invalid("invalid plaintext envelope"));
    if env.nonce != [0; 24] || !env.ct.len().is_multiple_of(PAD_BLOCK) {
        return Err(invalid());
    }
    let bytes = env.ct.strip_prefix(CLEAR_PREFIX).ok_or_else(invalid)?;
    let (header, body) = decode_payload(bytes, env)?;
    if bytes != pad_payload(&header, &body) {
        return Err(invalid());
    }
    Ok((header, body))
}

fn seal_with(
    k_op: &AeadKey,
    space: &SpaceId,
    fields: EnvelopeFields,
    header: &PayloadHeader,
    body: &PayloadBody,
    nonce: [u8; 24],
) -> core::result::Result<OpEnvelope, SealError> {
    let kind = fields.plain.kind();
    if header.payload_type != kind || body.kind() != kind {
        return Err(SealError::KindMismatch);
    }
    let mut env = OpEnvelope {
        ct: Bytes::default(),
        epoch: fields.epoch,
        nonce,
        plain: fields.plain,
        suite: fields.suite,
        version: fields.version,
        node_tag: fields.node_tag,
    };
    let padded = pad_payload(header, body);
    env.ct = Bytes(aead::seal(k_op, &nonce, &env.ad(space), &padded));
    Ok(env)
}

/// Builds an op (E-16.3): random nonce, minimal padding, AEAD under `k_op` with
/// [`OpEnvelope::ad`].
pub fn seal_op(
    k_op: &AeadKey,
    space: &SpaceId,
    fields: EnvelopeFields,
    header: &PayloadHeader,
    body: &PayloadBody,
) -> core::result::Result<OpEnvelope, SealError> {
    let nonce = aead::random_nonce().map_err(SealError::Rng)?;
    seal_with(k_op, space, fields, header, body, nonce)
}

/// [`seal_op`] with a fixed nonce, for test vectors only.
#[cfg(any(test, feature = "test-vectors"))]
pub fn seal_op_with_nonce(
    k_op: &AeadKey,
    space: &SpaceId,
    fields: EnvelopeFields,
    header: &PayloadHeader,
    body: &PayloadBody,
    nonce: [u8; 24],
) -> core::result::Result<OpEnvelope, SealError> {
    seal_with(k_op, space, fields, header, body, nonce)
}

/// Opens an op (E-16.3): AEAD with [`OpEnvelope::ad`], [`unpad_payload`], and the E-9.3
/// rules that need only the envelope (`RewrapBody.version_id = plain.version_id`,
/// `MountBody.child_space = plain.child_space`, `ObjectionBody.checkpoint_n =
/// plain.checkpoint_n`). The engine version rule and the
/// `node_tag` / `fk_wrap` checks need the keyring and STK and stay with the caller
/// (see [`check_node_tag`]).
pub fn open_op(
    k_op: &AeadKey,
    space: &SpaceId,
    env: &OpEnvelope,
) -> core::result::Result<(PayloadHeader, PayloadBody), OpenError> {
    let pt = aead::open(k_op, &env.nonce, &env.ad(space), &env.ct).map_err(OpenError::Aead)?;
    decode_payload(&pt, env)
}

fn decode_payload(
    bytes: &[u8],
    env: &OpEnvelope,
) -> core::result::Result<(PayloadHeader, PayloadBody), OpenError> {
    let (h, b) = unpad_payload(bytes, env.kind()).map_err(OpenError::Payload)?;
    let bad = |m| OpenError::Payload(DecodeError::Invalid(m));
    match (&b, &env.plain) {
        (PayloadBody::Rewrap(r), OpPlain::Rewrap(p)) if r.version_id != p.version_id => {
            return Err(bad("rewrap version_id differs from plain"));
        }
        (PayloadBody::Mount(m), OpPlain::Mount(p)) if m.child_space != p.child_space => {
            return Err(bad("mount child_space differs from plain"));
        }
        // Implementation note proto-2 (encoding.md).
        (PayloadBody::Objection(o), OpPlain::Objection(p)) if o.checkpoint_n != p.checkpoint_n => {
            return Err(bad("objection checkpoint_n differs from plain"));
        }
        _ => {}
    }
    Ok((h, b))
}

/// E-9.3 node-tag rule (L3): where the body has a `node_id`,
/// `node_tag = MAC(STK, NODE_TAG, node_id)`; a whole-space snapshot (zero `node_id`)
/// requires a zero `node_tag`. Bodies without a `node_id` (meta, tree, doc, view, objection)
/// pass here (a doc payload is checked against `header.doc_id`); their node is named inside
/// the engine payload (prolly-tree.md PT-7.1 rule 3).
pub fn check_node_tag(
    env: &OpEnvelope,
    header: &PayloadHeader,
    body: &PayloadBody,
    stk: &SpaceTagKey,
) -> bool {
    match body {
        PayloadBody::Snapshot(_) if header.doc_id.is_none() => env.node_tag.is_zero(),
        PayloadBody::Doc(_) => header
            .doc_id
            .is_some_and(|d| env.node_tag.0 == stk.node_tag(&d.0)),
        _ => match body.node_id() {
            Some(n) => env.node_tag.0 == stk.node_tag(&n.0),
            None => true,
        },
    }
}

/// `SymWrapAd::FileKey` for an `FkWrap` (E-9.3; `version` := `manifest_id` for snapshots).
pub fn file_key_ad(space: &SpaceId, epoch: u32, version: &VersionId) -> SymWrapAd {
    SymWrapAd::FileKey {
        space_id: space.0,
        epoch,
        version_id: version.0,
    }
}

#[cfg(test)]
pub(crate) mod tests;
