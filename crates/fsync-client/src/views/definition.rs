//! Application-supplied projections and their deterministic sort keys (spec 9.1).
use fsync_proto::codec::{Decode, DecodeError, Decoder, Encode, Encoder, Result as CodecResult};
use fsync_tree::{MAX_FIELD, MAX_NAME, NodeRecord, ROOT, kind};

use crate::{Error, ManifestId, MetaValue, NodeId, NodeInfo, NodeKind, VersionId};

pub(super) const MAX_PARTS: usize = 16;

/// A component of a view key. Ordering is by variant, then by value. Text uses
/// UTF-8 byte order without locale-dependent case conversion or normalization.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ViewValue {
    /// The projected field is absent.
    Missing,
    /// A boolean field.
    Bool(bool),
    /// A signed number, for example a millisecond timestamp or a rating.
    Int(i64),
    /// A text field.
    Text(String),
    /// A byte string. Lists can be indexed via their canonical CBOR bytes.
    Bytes(Vec<u8>),
}

impl From<&str> for ViewValue {
    fn from(s: &str) -> Self {
        Self::Text(s.into())
    }
}

impl Encode for ViewValue {
    fn encode(&self, e: &mut Encoder) {
        match self {
            Self::Missing => e.null(),
            Self::Bool(v) => e.bool(*v),
            Self::Int(v) => e.i64(*v),
            Self::Text(v) => e.text(v),
            Self::Bytes(v) => e.bytes(v),
        }
    }
}

impl Decode for ViewValue {
    fn decode(d: &mut Decoder<'_>) -> CodecResult<Self> {
        Ok(match d.peek_major()? {
            0 | 1 => Self::Int(d.i64()?),
            2 => Self::Bytes(d.bytes()?.to_vec()),
            3 => Self::Text(d.text()?.to_owned()),
            7 if d.peek_null()? => {
                d.null()?;
                Self::Missing
            }
            7 => Self::Bool(d.bool()?),
            _ => return Err(DecodeError::Invalid("view value")),
        })
    }
}

/// A deterministic selector over a live node. Folder contents stay within the space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewField {
    /// Original name, byte for byte.
    Name,
    /// Last filename extension, ASCII lower case, without the dot.
    Extension,
    /// One of `folder`, `file`, `document`, `mount`, `other`.
    Kind,
    /// Active version's MIME type as declared by its writer.
    MediaType,
    /// Active version's MIME major type in ASCII lower case.
    MediaFamily,
    /// Active version's plaintext byte count. Values above i64::MAX saturate.
    Size,
    /// Active version's mtime in milliseconds.
    Modified,
    /// Parent ID as 16 bytes.
    Parent,
    /// More than one current head.
    Conflict,
    /// A metadata field. Lists are keyed by their canonical CBOR bytes.
    Meta(String),
}

impl ViewField {
    fn encode_source(&self, e: &mut Encoder) {
        match self {
            Self::Name => e.u64(0),
            Self::Extension => e.u64(1),
            Self::Kind => e.u64(2),
            Self::MediaType => e.u64(3),
            Self::MediaFamily => e.u64(4),
            Self::Size => e.u64(5),
            Self::Modified => e.u64(6),
            Self::Parent => e.u64(7),
            Self::Conflict => e.u64(8),
            Self::Meta(name) => e.text(name),
        }
    }

    fn value(&self, n: &NodeInfo) -> ViewValue {
        use ViewValue as V;
        match self {
            Self::Name => V::Text(n.name.clone()),
            Self::Extension => n
                .name
                .rsplit_once('.')
                .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
                .map_or(V::Missing, |(_, ext)| V::Text(ext.to_ascii_lowercase())),
            Self::Kind => match n.kind {
                NodeKind::Folder => "folder",
                NodeKind::File => "file",
                NodeKind::Document => "document",
                NodeKind::Mount => "mount",
                NodeKind::Other(_) => "other",
            }
            .into(),
            Self::MediaType => n.media_type.clone().map_or(V::Missing, V::Text),
            Self::MediaFamily => n
                .media_type
                .as_deref()
                .and_then(|s| s.split_once('/'))
                .map_or(V::Missing, |(major, _)| V::Text(major.to_ascii_lowercase())),
            Self::Size => n
                .size
                .map_or(V::Missing, |s| V::Int(i64::try_from(s).unwrap_or(i64::MAX))),
            Self::Modified => n.mtime_ms.map_or(V::Missing, V::Int),
            Self::Parent => n.parent.map_or(V::Missing, |id| V::Bytes(id.0.to_vec())),
            Self::Conflict => V::Bool(n.conflict),
            Self::Meta(name) => match n.meta.get(name) {
                Some(MetaValue::Bool(b)) => V::Bool(*b),
                Some(MetaValue::Int(i)) => V::Int(*i),
                Some(MetaValue::Text(s)) => V::Text(s.clone()),
                Some(MetaValue::Bytes(v)) => V::Bytes(v.clone()),
                Some(v @ MetaValue::List(_)) => V::Bytes(v.to_bytes()),
                None => V::Missing,
            },
        }
    }
}

/// An app-defined pure function. Return `None` to exclude the node. Its result
/// must depend only on the supplied node, never on I/O, time or randomness.
pub type ViewProjection = fn(&NodeInfo) -> Option<Vec<ViewValue>>;

#[derive(Clone, Debug)]
enum Program {
    Columns(Vec<ViewField>, Vec<(ViewField, ViewValue)>),
    Custom(&'static [u8], ViewProjection),
}

/// An application definition of an ordered index. Bump the version on every
/// change to the projection or filter. Only its identity travels to other clients.
#[derive(Clone, Debug)]
pub struct ViewDef {
    name: String,
    version: u32,
    fields: usize,
    program: Program,
}

impl ViewDef {
    /// Use each field in order as one tuple component.
    pub fn new(name: impl Into<String>, version: u32, fields: Vec<ViewField>) -> Self {
        Self {
            name: name.into(),
            version,
            fields: fields.len(),
            program: Program::Columns(fields, vec![]),
        }
    }

    /// Include only nodes where all the supplied equalities hold.
    pub fn filtered(
        name: impl Into<String>,
        version: u32,
        fields: Vec<ViewField>,
        filters: Vec<(ViewField, ViewValue)>,
    ) -> Self {
        Self {
            name: name.into(),
            version,
            fields: fields.len(),
            program: Program::Columns(fields, filters),
        }
    }

    /// Register a pure Rust projection with a fixed tuple width. `source` must
    /// cover all projection and filter logic, including any helper functions.
    /// Embed those bytes with `include_bytes!` or an equivalent build-time step.
    pub fn custom(
        name: impl Into<String>,
        version: u32,
        fields: usize,
        source: &'static [u8],
        project: ViewProjection,
    ) -> Self {
        Self {
            name: name.into(),
            version,
            fields,
            program: Program::Custom(source, project),
        }
    }

    /// The application name, local until the encrypted publication.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Application-defined schema version.
    pub fn version(&self) -> u32 {
        self.version
    }

    pub(super) fn fields(&self) -> usize {
        self.fields
    }

    /// Domain-separated BLAKE3 of the source (spec 9.1). Column projections
    /// hash a canonical CBOR expression, independent of the host and its locale.
    pub fn code_hash(&self) -> [u8; 32] {
        use fsync_crypto::ids::view_code_hash;
        match &self.program {
            Program::Custom(source, _) => view_code_hash(source),
            Program::Columns(fields, filters) => {
                let mut e = Encoder::new();
                e.array(3);
                e.u64(1);
                e.array(fields.len());
                for f in fields {
                    f.encode_source(&mut e);
                }
                e.array(filters.len());
                for (f, v) in filters {
                    e.array(2);
                    f.encode_source(&mut e);
                    v.encode(&mut e);
                }
                view_code_hash(&e.into_vec())
            }
        }
    }

    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.name.trim().is_empty()
            || self.name.len() > MAX_FIELD
            || self.name.contains('\0')
            || !(1..=MAX_PARTS).contains(&self.fields)
        {
            return Err(Error::InvalidArgument(
                "A view needs a name of up to 255 bytes and 1–16 key fields.".into(),
            ));
        }
        match &self.program {
            Program::Columns(cols, filters) => {
                if cols.iter().chain(filters.iter().map(|p| &p.0)).any(|f| matches!(f,
                    ViewField::Meta(name) if name.is_empty() || name.len() > MAX_FIELD || name.contains('\0')))
                {
                    return Err(Error::InvalidArgument("Invalid view metadata name.".into()));
                }
            }
            Program::Custom([], _) => return Err(Error::InvalidArgument("A custom view needs its source.".into())),
            _ => {}
        }
        Ok(())
    }

    /// Project one already-visible node. The caller checks the ancestor chain.
    pub(super) fn row(&self, id: NodeId, r: NodeRecord) -> Result<Option<ViewRow>, Error> {
        if id == ROOT || r.deleted || r.moved_to.is_some() {
            return Ok(None);
        }
        let manifest = r.winner().and_then(|h| h.manifest_id).map(ManifestId);
        let kind = r.kind;
        let n = NodeInfo::new(id, r);
        let key = match &self.program {
            Program::Columns(fields, filters) => {
                if filters.iter().any(|(f, v)| f.value(&n) != *v) {
                    return Ok(None);
                }
                fields.iter().map(|c| c.value(&n)).collect()
            }
            Program::Custom(_, project) => {
                let Some(key) = project(&n) else {
                    return Ok(None);
                };
                key
            }
        };
        if key.len() != self.fields {
            return Err(Error::InvalidArgument(
                "View function returned a key of the wrong width.".into(),
            ));
        }
        Ok(Some(ViewRow {
            id,
            key,
            name: n.name,
            kind,
            parent: n
                .parent
                .ok_or_else(|| Error::Protocol("view node has no parent".into()))?,
            size: n.size,
            modified_ms: n.mtime_ms,
            media_type: n.media_type,
            version: n.version,
            manifest,
        }))
    }
}

/// The encrypted projection contains just the key and fields needed to display a
/// result. Use `Space::node_by_id` to read a result through the normal file API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewRow {
    /// Selected field values, excluding the implicit ID tie-breaker.
    pub key: Vec<ViewValue>,
    /// Stable node ID. No mount traversal.
    pub id: NodeId,
    /// Parent within the same space.
    pub parent: NodeId,
    /// Display name.
    pub name: String,
    /// Numeric protocol kind. See [`Self::node_kind`].
    pub kind: u64,
    /// Plaintext length if present.
    pub size: Option<u64>,
    /// Last modification time in milliseconds if present.
    pub modified_ms: Option<i64>,
    /// Declared type, if known.
    pub media_type: Option<String>,
    /// Current head when published.
    pub version: Option<VersionId>,
    /// Active object at that version. Its retention is independent of this index.
    pub manifest: Option<ManifestId>,
}

impl ViewRow {
    /// The protocol kind as a client enum.
    pub fn node_kind(&self) -> NodeKind {
        crate::tree::node_kind(self.kind)
    }

    pub(super) fn entry_key(&self) -> Result<Vec<u8>, Error> {
        let mut key = encode_key(&self.key)?;
        key.extend_from_slice(&self.id.0);
        Ok(key)
    }
}

impl Encode for ViewRow {
    fn encode(&self, e: &mut Encoder) {
        e.array(10);
        self.key.encode(e);
        self.id.encode(e);
        self.parent.encode(e);
        e.text(&self.name);
        e.u64(self.kind);
        self.size.encode(e);
        self.modified_ms.encode(e);
        self.media_type.encode(e);
        self.version.encode(e);
        self.manifest.encode(e);
    }
}

impl Decode for ViewRow {
    fn decode(d: &mut Decoder<'_>) -> CodecResult<Self> {
        d.array_of(10)?;
        let width = d.array()?;
        if !(1..=MAX_PARTS).contains(&width) {
            return Err(DecodeError::Invalid("view key width"));
        }
        let mut key = Vec::with_capacity(width);
        for _ in 0..width {
            key.push(d.decode()?);
        }
        let row = Self {
            key,
            id: d.decode()?,
            parent: d.decode()?,
            name: d.decode()?,
            kind: d.u64()?,
            size: d.decode()?,
            modified_ms: d.decode()?,
            media_type: d.decode()?,
            version: d.decode()?,
            manifest: d.decode()?,
        };
        if row.id == ROOT
            || row.name.len() > MAX_NAME
            || !fsync_tree::keys::valid_name(&row.name)
            || (row.kind == kind::FOLDER && row.manifest.is_some())
        {
            return Err(DecodeError::Invalid("view row"));
        }
        Ok(row)
    }
}

// Type tags match ViewValue::Ord. A NUL followed by 0xff encodes a literal
// NUL, while two NULs terminate a variable-length part. Consequently the byte
// ordering of complete tuples, and their prefixes, matches the logical order.
pub(super) fn encode_key(values: &[ViewValue]) -> Result<Vec<u8>, Error> {
    let mut k = Vec::new();
    let too_large = || Error::InvalidArgument("This view key is longer than 2,032 bytes.".into());
    for v in values {
        match v {
            ViewValue::Missing => k.push(1),
            ViewValue::Bool(b) => k.extend_from_slice(&[2, u8::from(*b)]),
            ViewValue::Int(i) => {
                k.push(3);
                k.extend_from_slice(&((*i as u64) ^ (1 << 63)).to_be_bytes());
            }
            ViewValue::Text(_) | ViewValue::Bytes(_) => {
                let (tag, value) = match v {
                    ViewValue::Text(s) => (4, s.as_bytes()),
                    ViewValue::Bytes(b) => (5, b.as_slice()),
                    _ => unreachable!(),
                };
                if value.len() > fsync_prolly::MAX_KEY {
                    return Err(too_large());
                }
                k.push(tag);
                for &b in value {
                    k.push(b);
                    if b == 0 {
                        k.push(0xff);
                    }
                }
                k.extend_from_slice(&[0, 0]);
            }
        }
        if k.len() + 16 > fsync_prolly::MAX_KEY {
            return Err(too_large());
        }
    }
    Ok(k)
}
