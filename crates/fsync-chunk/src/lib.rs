//! Sync keyed content-defined chunker and content format (`docs/impl/decisions/chunker.md`).
//!
//! Keyed CDC (spec 5.1; chunker.md C-3..C-7): two Toeplitz hashes of the last 64 bytes,
//! AES-256, cut on 20 zero bits, 256 KiB minimum, 4 MiB maximum. Chunk containers (spec 5.2;
//! C-8, C-9), segment-range reads (spec 10.3; C-10), manifests, sub-manifests, inline
//! objects and edge lists (spec 5.3; C-11..C-14), a streaming object writer and read
//! planning (C-15, C-16). Pure Rust, single-threaded, no I/O; builds for
//! `wasm32-unknown-unknown`.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod chunker;
pub mod consts;
pub mod container;
mod data;
mod edges;
mod error;
mod keys;
mod manifest;
mod read;
mod writer;

#[cfg(test)]
mod testvectors;

pub use chunker::{Chunker, chunk_lengths};
pub use data::{
    ChunkRef, SealedChunk, chunk_id, open_data_chunk, open_data_chunk_unsized, open_data_segments,
    seal_data_chunk,
};
pub use edges::{edge_list, edges_hash};
pub use error::{ChunkError, ManifestError};
pub use fsync_proto::ids::{ChunkId, EdgesHash, ManifestId};
pub use keys::{BoundaryScanner, SpaceChunking};
pub use manifest::{Content, Manifest, SubManifest, SubRef, validate};
pub use read::{ReadSpan, plan_range};
#[cfg(any(target_arch = "wasm32", test))]
pub use writer::parallel::{ScanPipeline, SealResult, StartSeal};
pub use writer::{FinishedObject, ObjectWriter, WriteProgress};
