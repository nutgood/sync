//! Errors (chunker.md C-16). No variant carries secret material.

/// Failure to seal or open a chunk container, or to write an object.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ChunkError {
    /// A chunk or container payload must have at least one byte (C-8.1, C-9).
    #[error("empty chunk")]
    Empty,
    /// A chunk longer than `MAX_CHUNK`, a container longer than `max_chunk_bytes`, or an
    /// object whose edge list would exceed `MAX_EDGES` (C-13.2).
    #[error("too large")]
    TooLarge,
    /// The container header is not `(0x01, 0x01)` (C-8.8).
    #[error("bad container header")]
    BadHeader,
    /// The container length is not a valid container shape (C-8.7).
    #[error("bad container shape")]
    BadShape,
    /// A length (container, response or frame prefix) differs from the expected one (C-8.8,
    /// C-9.4, C-10.2).
    #[error("length mismatch")]
    LengthMismatch,
    /// The tag of a STREAM segment did not verify (C-8.8, spec 5.2).
    #[error("authentication failed in segment {segment}")]
    Auth {
        /// Index of the failing segment.
        segment: u32,
    },
    /// A padding byte of the frame is not zero (C-8.8).
    #[error("non-zero padding")]
    NonZeroPadding,
    /// `chunk_id(container)` differs from the expected ID (C-9.4, C-16.3).
    #[error("chunk id mismatch")]
    IdMismatch,
    /// A segment range that is not `first <= last < nseg` (C-10.1).
    #[error("invalid segment range")]
    BadRange,
    /// A manifest error raised while writing an object.
    #[error("manifest: {0}")]
    Manifest(#[from] ManifestError),
}

/// Failure to encode, decode, validate, seal or open a manifest (C-11.5, C-12, C-13).
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// The body is not well-formed CBOR (truncated, wrong type, bad UTF-8, ...).
    #[error("malformed CBOR")]
    Cbor,
    /// The body is not deterministic CBOR (non-shortest head, trailing bytes, ...; C-11.5
    /// step 1).
    #[error("non-canonical CBOR")]
    NonCanonical,
    /// Wrong `format`, content tag, array length or fixed-size field (C-11.5 step 2).
    #[error("bad manifest format")]
    Format,
    /// A count, length or `media_type` outside its bounds (C-11.5 steps 4-6).
    #[error("manifest limits exceeded")]
    Limits,
    /// `size` differs from the sum of the parts (C-11.5 steps 3-5).
    #[error("size mismatch")]
    SizeMismatch,
    /// An inline body longer than `INLINE_MAX` (C-11.5 step 3).
    #[error("inline data too large")]
    InlineTooLarge,
    /// Sub-manifests do not match the root's `subs` (count, refs per sub; C-11.5 step 5).
    #[error("bad sub-manifest structure")]
    SubStructure,
    /// A body or container larger than the 4 MiB manifest limit (C-13.1).
    #[error("manifest too large")]
    TooLarge,
    /// The container failed to open (C-8.8).
    #[error("container: {0}")]
    Container(Box<ChunkError>),
    /// `chunk_id(container)` differs from the expected manifest or sub-manifest ID (C-12.5).
    #[error("manifest id mismatch")]
    IdMismatch,
}

impl From<ChunkError> for ManifestError {
    fn from(e: ChunkError) -> Self {
        match e {
            ChunkError::Manifest(m) => m,
            ChunkError::IdMismatch => ManifestError::IdMismatch,
            other => ManifestError::Container(Box::new(other)),
        }
    }
}
