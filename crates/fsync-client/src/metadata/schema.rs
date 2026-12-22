//! Definitions are supplied by the application. A different field type,
//! list shape or required flag changes the deterministic fingerprint.
use std::collections::BTreeMap;
use std::fmt;

use fsync_crypto::hash::hash;
use fsync_proto::codec::Encoder;
use fsync_tree::{MAX_FIELD, MAX_META_VALUE};

use crate::{Error, MetaValue, objects};

// Mirrors the raw MetaValue decoder. A field must round trip on all clients.
const MAX_LIST_DEPTH: usize = 16;

/// The five metadata shapes understood by the portable client. Lists are
/// homogeneous and can be nested up to 16 levels deep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetaType {
    /// A boolean.
    Bool,
    /// A signed 64-bit integer.
    Int,
    /// UTF-8 text.
    Text,
    /// A binary string.
    Bytes,
    /// Zero or more values of the indicated type.
    List(Box<MetaType>),
}

impl MetaType {
    /// `MetaType::Text.list()` declares a list of text values.
    pub fn list(self) -> Self {
        Self::List(Box::new(self))
    }

    fn shape(&self) -> (usize, u64) {
        let mut depth = 0;
        let mut kind = self;
        while let Self::List(item) = kind {
            kind = item;
            depth += 1;
        }
        (
            depth,
            match kind {
                Self::Bool => 0,
                Self::Int => 1,
                Self::Text => 2,
                Self::Bytes => 3,
                Self::List(_) => unreachable!(),
            },
        )
    }

    pub(super) fn mismatch(&self, value: &MetaValue, path: &mut String) -> Option<Diagnostic> {
        match (self, value) {
            (Self::Bool, MetaValue::Bool(_))
            | (Self::Int, MetaValue::Int(_))
            | (Self::Text, MetaValue::Text(_))
            | (Self::Bytes, MetaValue::Bytes(_)) => None,
            (Self::List(kind), MetaValue::List(items)) => {
                use std::fmt::Write;
                let root = path.len();
                for (i, item) in items.iter().enumerate() {
                    let _ = write!(path, "[{i}]");
                    if let Some(issue) = kind.mismatch(item, path) {
                        return Some(issue);
                    }
                    path.truncate(root);
                }
                None
            }
            _ => Some(Diagnostic::WrongType {
                path: path.clone(),
                expected: self.clone(),
                found: match value {
                    MetaValue::Bool(_) => "boolean",
                    MetaValue::Int(_) => "integer",
                    MetaValue::Text(_) => "text",
                    MetaValue::Bytes(_) => "bytes",
                    MetaValue::List(_) => "list",
                },
            }),
        }
    }
}

impl fmt::Display for MetaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool => f.write_str("boolean"),
            Self::Int => f.write_str("integer"),
            Self::Text => f.write_str("text"),
            Self::Bytes => f.write_str("bytes"),
            Self::List(item) => write!(f, "list of {item}"),
        }
    }
}

/// A declaration in a [MetaSchema].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// Expected shape, including a list's element type.
    pub kind: MetaType,
    /// Whether a value must be present after an edit.
    pub required: bool,
}

/// Application-owned definition. Order of declarations has no significance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaSchema {
    name: String,
    version: u32,
    fields: BTreeMap<String, Field>,
    duplicate: bool,
}

impl MetaSchema {
    /// Begin a named schema. Bump its nonzero version whenever a field changes.
    pub fn new(name: impl Into<String>, version: u32) -> Self {
        Self {
            name: name.into(),
            version,
            fields: BTreeMap::new(),
            duplicate: false,
        }
    }

    /// Declare a required field.
    pub fn required(self, name: impl Into<String>, kind: MetaType) -> Self {
        self.field(name.into(), kind, true)
    }

    /// Declare a field that can be absent or removed.
    pub fn optional(self, name: impl Into<String>, kind: MetaType) -> Self {
        self.field(name.into(), kind, false)
    }

    fn field(mut self, name: String, kind: MetaType, required: bool) -> Self {
        self.duplicate |= self.fields.insert(name, Field { kind, required }).is_some();
        self
    }

    /// Stable application name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Schema revision supplied by the application.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// All declarations in UTF-8 byte order.
    pub fn fields(&self) -> &BTreeMap<String, Field> {
        &self.fields
    }

    /// Domain-separated hash of the canonical declarations, independent of
    /// the schema name, version, process, host locale and declaration order.
    pub fn code_hash(&self) -> [u8; 32] {
        let mut e = Encoder::new();
        e.array(self.fields.len());
        for (name, field) in &self.fields {
            let (depth, tag) = field.kind.shape();
            e.array(4);
            e.text(name);
            e.bool(field.required);
            e.u64(depth as u64);
            e.u64(tag);
        }
        hash(fsync_crypto::ctx::METADATA_SCHEMA_FIELDS, &[&e.into_vec()])
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        if self.name.trim().is_empty()
            || self.name.contains('\0')
            || self.name.len() > MAX_FIELD
            || self.version == 0
            || self.fields.is_empty()
            || self.duplicate
        {
            return Err(Error::InvalidArgument(
                "Choose a schema name, a nonzero version and unique fields.".into(),
            ));
        }
        for (name, field) in &self.fields {
            objects::check_field(name)?;
            if name.contains('\0') || field.kind.shape().0 > MAX_LIST_DEPTH {
                return Err(Error::InvalidArgument(
                    "A field cannot contain NUL or exceed 16 nested list levels.".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn encode(&self, name: &str, value: MetaValue) -> Result<Vec<u8>, Error> {
        let field = self.fields.get(name).ok_or_else(|| unknown(name))?;
        if let Some(issue) = field.kind.mismatch(&value, &mut name.to_owned()) {
            return Err(issue.invalid());
        }
        let bytes = value.to_bytes();
        if bytes.len() > MAX_META_VALUE {
            return Err(Error::InvalidArgument(format!(
                "Field {name} exceeds the encoded size limit."
            )));
        }
        Ok(bytes)
    }
}

pub(super) fn unknown(name: &str) -> Error {
    Error::InvalidArgument(format!("Field {name} is absent from the metadata schema."))
}

/// A problem with the declared fields of an existing raw record. Messages
/// include field names and list positions but never the offending values.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Diagnostic {
    /// A mandatory field is absent.
    #[error("Required field {0} is missing.")]
    Missing(String),
    /// A field's stored bytes are outside the portable CBOR value subset.
    #[error("Field {0} has an unsupported encoding.")]
    InvalidEncoding(String),
    /// First failing position of this field, using zero-based list indexes.
    #[error("Expected {expected} for '{path}', received {found}.")]
    WrongType {
        /// Field name and optional list indexes.
        path: String,
        /// Expected shape at the failing position.
        expected: MetaType,
        /// Actual outer type at that position.
        found: &'static str,
    },
    /// The newest written revision differs from this application's definition.
    #[error("Expected schema v{expected}, found v{found}.")]
    Version {
        /// Locally selected revision.
        expected: u32,
        /// Highest revision observed on the node.
        found: u32,
    },
    /// Two builds use the same identity for different declarations.
    #[error("Schema v{0} has different fields. Increase the version before migrating.")]
    Conflict(u32),
    /// A marker is malformed or ambiguous.
    #[error("The metadata schema marker is invalid.")]
    InvalidMarker,
    /// Concurrent edits used different versions. Review the values and apply
    /// a validated patch using the highest observed version.
    #[error("Multiple schema versions edited this node. Review the fields before saving.")]
    MixedVersions,
}

impl Diagnostic {
    pub(super) fn invalid(self) -> Error {
        Error::InvalidArgument(self.to_string())
    }
}
