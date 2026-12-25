//! Page storage traits and in-memory implementations (PT-4.1, PT-3.8).

use core::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use crate::seal::PageRef;
use crate::{ChunkId, StoreError};

/// A newly sealed page ready for upload (PT-3.7, PT-3.8, PT-4.3).
#[derive(Clone, Debug)]
pub struct SealedPage {
    /// The page's reference (`chunk_id`, `CK`, nonce prefix).
    pub r#ref: PageRef,
    /// Page level.
    pub level: u8,
    /// The container bytes, whose chunk ID is `r#ref.id`.
    pub ciphertext: Vec<u8>,
    /// The page's edge list (PT-3.8): child chunk IDs for a branch page, the distinct
    /// [`LeafEdges`] IDs in order of first appearance for a leaf page.
    pub edges: Vec<ChunkId>,
    /// `H("fsync edges v1" || edges)` (chunker.md C-14.2).
    pub edges_hash: [u8; 32],
}

/// Hook giving the chunk IDs a leaf entry references (PT-3.8). `fsync-tree` returns
/// each record's document snapshot `manifest_id`.
pub trait LeafEdges {
    /// Appends the IDs referenced by this entry to `out`.
    fn edges(&self, key: &[u8], value: &[u8], out: &mut Vec<ChunkId>);
}

/// Leaves reference nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoEdges;

impl LeafEdges for NoEdges {
    fn edges(&self, _key: &[u8], _value: &[u8], _out: &mut Vec<ChunkId>) {}
}

/// Host-provided page source (PT-4.1). Native `async fn` in trait; futures need not be
/// `Send` (wasm).
#[allow(async_fn_in_trait)]
pub trait PageStore {
    /// The profile of the authenticated space. Legacy stores contain only
    /// E2EE pages. A reader never infers the profile from an untrusted page.
    fn plaintext_scope(&self) -> Option<fsync_chunk::plaintext::Plaintext> {
        None
    }

    /// Fetch ciphertexts of `ids`, all children of (edge targets of) `via`. Returns them in
    /// request order. A missing page is `StoreError::NotFound`.
    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError>;
}

/// Host-provided sink for newly sealed pages (local replica, upload queue, benchmark store).
#[allow(async_fn_in_trait)]
pub trait PageSink {
    /// Store the pages.
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError>;
}

impl<S: PageStore + ?Sized> PageStore for &S {
    fn plaintext_scope(&self) -> Option<fsync_chunk::plaintext::Plaintext> {
        (**self).plaintext_scope()
    }

    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        (**self).get_pages(via, ids).await
    }
}

impl<S: PageStore + ?Sized> PageStore for Rc<S> {
    fn plaintext_scope(&self) -> Option<fsync_chunk::plaintext::Plaintext> {
        (**self).plaintext_scope()
    }

    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        (**self).get_pages(via, ids).await
    }
}

impl<S: PageSink + ?Sized> PageSink for &S {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
        (**self).put_pages(pages).await
    }
}

impl<S: PageSink + ?Sized> PageSink for Rc<S> {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
        (**self).put_pages(pages).await
    }
}

/// In-memory page store (tests, local materialization). Ignores `via`.
#[derive(Debug, Default)]
pub struct MemPageStore {
    pages: RefCell<HashMap<ChunkId, Vec<u8>>>,
}

impl MemPageStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores raw ciphertext under `id` (no check that `id` matches).
    pub fn insert(&self, id: ChunkId, ciphertext: Vec<u8>) {
        self.pages.borrow_mut().insert(id, ciphertext);
    }

    /// Stores sealed pages synchronously.
    pub fn insert_sealed(&self, pages: &[SealedPage]) {
        let mut m = self.pages.borrow_mut();
        for p in pages {
            m.insert(p.r#ref.id, p.ciphertext.clone());
        }
    }

    /// The stored ciphertext of `id`.
    pub fn get(&self, id: &ChunkId) -> Option<Vec<u8>> {
        self.pages.borrow().get(id).cloned()
    }

    /// Removes a page.
    pub fn remove(&self, id: &ChunkId) -> Option<Vec<u8>> {
        self.pages.borrow_mut().remove(id)
    }

    /// Number of stored pages.
    pub fn len(&self) -> usize {
        self.pages.borrow().len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.pages.borrow().is_empty()
    }

    /// All stored IDs.
    pub fn ids(&self) -> Vec<ChunkId> {
        self.pages.borrow().keys().copied().collect()
    }
}

impl PageStore for MemPageStore {
    async fn get_pages(&self, _via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        let m = self.pages.borrow();
        ids.iter()
            .map(|id| m.get(id).cloned().ok_or(StoreError::NotFound(*id)))
            .collect()
    }
}

impl PageSink for MemPageStore {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
        self.insert_sealed(pages);
        Ok(())
    }
}

/// Call, page and byte counters of a [`CountingStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// `get_pages` calls.
    pub calls: u64,
    /// Pages returned.
    pub pages: u64,
    /// Ciphertext bytes returned.
    pub bytes: u64,
}

/// Wraps any store and counts calls, pages and bytes (tests, benchmark; PT-4.1).
#[derive(Debug, Default)]
pub struct CountingStore<S> {
    inner: S,
    calls: Cell<u64>,
    pages: Cell<u64>,
    bytes: Cell<u64>,
}

impl<S> CountingStore<S> {
    /// Wraps `inner`.
    pub fn new(inner: S) -> Self {
        CountingStore {
            inner,
            calls: Cell::new(0),
            pages: Cell::new(0),
            bytes: Cell::new(0),
        }
    }

    /// Counters since creation or the last [`reset`](Self::reset).
    pub fn stats(&self) -> StoreStats {
        StoreStats {
            calls: self.calls.get(),
            pages: self.pages.get(),
            bytes: self.bytes.get(),
        }
    }

    /// Zeroes the counters.
    pub fn reset(&self) {
        self.calls.set(0);
        self.pages.set(0);
        self.bytes.set(0);
    }

    /// The wrapped store.
    pub fn inner(&self) -> &S {
        &self.inner
    }
}

impl<S: PageStore> PageStore for CountingStore<S> {
    fn plaintext_scope(&self) -> Option<fsync_chunk::plaintext::Plaintext> {
        self.inner.plaintext_scope()
    }

    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        self.calls.set(self.calls.get() + 1);
        let r = self.inner.get_pages(via, ids).await?;
        self.pages.set(self.pages.get() + r.len() as u64);
        let b: u64 = r.iter().map(|p| p.len() as u64).sum();
        self.bytes.set(self.bytes.get() + b);
        Ok(r)
    }
}

impl<S: PageSink> PageSink for CountingStore<S> {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
        self.inner.put_pages(pages).await
    }
}
