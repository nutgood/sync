//! Tree-at-scale benchmarks (spec 16 "Tree at scale"; `docs/impl/decisions/prolly-tree.md`
//! PT-11).
//!
//! - [`datagen`]: the deterministic generator and the Drive / Music shapes (PT-11.2, PT-11.3).
//! - [`build`]: the parallel bulk build (PT-3.12, PT-11.4).
//! - [`store`]: the on-disk segment page store (PT-11.5).
//! - [`dataset`]: building a dataset directory and opening it as a tree (M1).
//! - [`work`]: the read and write workloads R1-R3, W1, W2, M6, M7 (PT-11.6).
//! - [`commit`]: the server commit path and client verification, W3 and W4 (PT-11.6).
//! - [`stats`], [`results`], [`report`]: measurements, JSON lines and `benchmarks.md`
//!   (PT-11.7, PT-11.8).
//!
//! Not portable (architecture.md): native threads, files and the server library.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod build;
pub mod commit;
pub mod datagen;
pub mod dataset;
pub mod report;
pub mod results;
pub mod stats;
pub mod store;
pub mod vectors;
pub mod work;

/// Benchmark errors.
#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    /// I/O failure.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Prolly tree failure.
    #[error("prolly: {0}")]
    Prolly(#[from] fsync_prolly::ProllyError),
    /// Tree failure.
    #[error("tree: {0}")]
    Tree(#[from] fsync_tree::TreeError),
    /// JSON failure.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// A dataset file is malformed.
    #[error("corrupt dataset: {0}")]
    Corrupt(&'static str),
    /// Bad arguments or state.
    #[error("{0}")]
    Usage(String),
    /// A measurement found a result that contradicts the design (e.g. roots differ).
    #[error("check failed: {0}")]
    Check(String),
    /// Server or protocol failure in the commit benchmark.
    #[error("server: {0}")]
    Server(String),
}

impl From<fsync_prolly::StoreError> for BenchError {
    fn from(e: fsync_prolly::StoreError) -> Self {
        BenchError::Prolly(e.into())
    }
}
