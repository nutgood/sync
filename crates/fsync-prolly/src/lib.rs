//! Generic, deterministic, content-defined Prolly tree over an async page store
//! (`docs/impl/decisions/prolly-tree.md` PT-3, PT-4, PT-9.1).
//!
//! Sorted byte-string keys map to byte-string values. The shape is a pure function of the
//! entries, the [`Params`] and `K_bound` (PT-3.2, PT-3.3); pages are hashed with `K_state`
//! (PT-3.6) and sealed as spec 5.2 chunks through `fsync-chunk` (PT-3.7). Every page read is verified (PT-3.9).
//! [`Builder`] streams sorted entries into a tree with bounded memory (PT-3.12);
//! [`apply`] updates a tree incrementally and yields exactly the pages a fresh build would
//! (PT-3.11); [`diff`] walks two trees skipping equal subtrees (PT-3.13).
//!
//! Portable: no threads, no I/O, no clock; storage is the host's [`PageStore`] /
//! [`PageSink`] (native `async fn` in traits without `Send`).
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod build;
mod cache;
mod chunker;
mod compact;
mod diff;
mod error;
pub mod page;
mod params;
mod reader;
mod seal;
mod store;
mod update;
mod verify;

#[cfg(test)]
mod tests;

pub use fsync_proto::ids::{ChunkId, ManifestId};

pub use build::Builder;
pub use cache::{DEFAULT_BUDGET_NATIVE, DEFAULT_BUDGET_SMALL, PageCache};
pub use compact::CompactPages;
pub use diff::{Diff, DiffEntry, VerifyStats, diff, verify_stored};
pub use error::{ProllyError, StoreError};
pub use fsync_chunk::SpaceChunking;
pub use page::{BranchEntry, Page};
pub use params::{
    FORMAT_V1, MAX_KEY, MAX_LEVEL, MAX_PAGE_PLAINTEXT, MAX_PARAMS_MAX, MAX_VALUE, PARAMS_V1,
    PageHash, Params, Root, TreeKeys,
};
pub use reader::{Cursor, FETCH_BATCH, Reader};
pub use seal::{NONCE_LEN, PageRef, PageSealer, container_len};
pub use store::{
    CountingStore, LeafEdges, MemPageStore, NoEdges, PageSink, PageStore, SealedPage, StoreStats,
};
pub use update::{Child, Mutations, NewPage, Update, apply, seal};

/// The edge list of a page (PT-3.8) and its `edges_hash` (chunker.md C-14.2): child chunk
/// IDs in entry order for a branch page; for a leaf page, the distinct IDs returned by the
/// `LeafEdges` hook in order of first appearance.
pub fn page_edges(page: &Page, hook: &dyn LeafEdges) -> (Vec<ChunkId>, [u8; 32]) {
    sealed_edges(page, hook)
}

pub(crate) fn sealed_edges(page: &Page, hook: &dyn LeafEdges) -> (Vec<ChunkId>, [u8; 32]) {
    let edges = match page {
        Page::Branch { entries, .. } => entries
            .iter()
            .filter_map(|e| e.child.as_ref().map(|r| r.id))
            .collect(),
        Page::Leaf(es) => {
            let mut all = Vec::new();
            for (k, v) in es {
                hook.edges(k, v, &mut all);
            }
            let mut seen = std::collections::HashSet::with_capacity(all.len());
            all.retain(|id| seen.insert(*id));
            all
        }
    };
    let h = fsync_chunk::edges_hash(&edges).0;
    (edges, h)
}
