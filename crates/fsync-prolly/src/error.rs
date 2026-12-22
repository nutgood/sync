//! Errors (prolly-tree.md PT-9.1).

use fsync_proto::ids::ChunkId;

/// Errors of the Prolly tree.
///
/// A page that fails any PT-3.9 check is always [`ProllyError::Integrity`], never "key absent".
#[derive(Debug, thiserror::Error)]
pub enum ProllyError {
    /// The page store failed.
    #[error("store: {0}")]
    Store(#[from] StoreError),
    /// A page read from the store failed a PT-3.9 check (decryption, chunk ID, strict
    /// decoding, hash, level, key order or bounds, counts, local canonicality).
    #[error("page {0:?} failed integrity check: {1}")]
    Integrity(ChunkId, &'static str),
    /// An authenticated compact envelope requires a newer reader.
    #[error("unsupported compact page version {0}, update Drive to read this checkpoint")]
    UnsupportedCompactVersion(u8),
    /// `Builder::push` keys not strictly increasing (PT-3.12).
    #[error("key out of order")]
    KeyOrder,
    /// Key longer than 2048 bytes (PT-3.1).
    #[error("key too large")]
    KeyTooLarge,
    /// Value longer than 65536 bytes (PT-3.1).
    #[error("value too large")]
    ValueTooLarge,
    /// Empty key (PT-3.1: keys are 1..=2048 bytes). Implementation note prolly-1.
    #[error("empty key")]
    EmptyKey,
    /// Bytes given to [`crate::page::decode`] are not a valid page (PT-3.5). Pages read
    /// through a [`crate::Reader`] report [`ProllyError::Integrity`] instead.
    #[error("malformed page: {0}")]
    Malformed(&'static str),
    /// A page to encode breaks PT-3.5 / PT-3.15 (level, shape or size limit).
    #[error("invalid page: {0}")]
    InvalidPage(&'static str),
    /// [`crate::Params`] out of range (PT-3.4, PT-3.15).
    #[error("invalid parameters: {0}")]
    InvalidParams(&'static str),
    /// A page has no storage reference (hash-only build or update) and cannot be read or
    /// encoded with its `PageRefs`.
    #[error("page has no storage reference (hash-only)")]
    Unsealed,
    /// Sealing a page failed.
    #[error("seal: {0}")]
    Seal(&'static str),
}

/// Errors of a [`crate::PageStore`] or [`crate::PageSink`] (PT-4.1).
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The store does not have this page.
    #[error("page not found: {0:?}")]
    NotFound(ChunkId),
    /// Network or storage failure.
    #[error("transport: {0}")]
    Transport(String),
    /// Preserve a host's typed error through a read or write. In particular,
    /// retry timing and local durability failures must survive a page fault.
    #[error("page backend: {0}")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}
