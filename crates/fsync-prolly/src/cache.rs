//! Decoded, verified page cache (PT-4.2).

use std::collections::HashMap;
use std::rc::Rc;

use lru::LruCache;

use crate::ChunkId;
use crate::params::PageHash;
use crate::verify::VerifiedPage;

/// Suggested budget for native hosts (PT-4.2).
pub const DEFAULT_BUDGET_NATIVE: usize = 64 << 20;
/// Suggested budget for wasm and mobile hosts (PT-4.2).
pub const DEFAULT_BUDGET_SMALL: usize = 16 << 20;

/// Verified pages keyed by `ChunkId`, each with the hash it was verified against. LRU by
/// decoded byte size within a host-chosen budget; pages of the root level and the level
/// below it are pinned (never evicted). Holds plaintext: hosts that persist pages store
/// ciphertext instead (PT-4.2).
pub struct PageCache {
    lru: LruCache<ChunkId, Rc<VerifiedPage>>,
    pinned: HashMap<ChunkId, Rc<VerifiedPage>>,
    bytes: usize,
    budget: usize,
}

impl core::fmt::Debug for PageCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageCache")
            .field("pages", &self.lru.len())
            .field("pinned", &self.pinned.len())
            .field("bytes", &self.bytes)
            .field("budget", &self.budget)
            .finish()
    }
}

impl PageCache {
    /// A cache holding at most `budget_bytes` of unpinned decoded pages.
    pub fn new(budget_bytes: usize) -> Self {
        PageCache {
            lru: LruCache::unbounded(),
            pinned: HashMap::new(),
            bytes: 0,
            budget: budget_bytes,
        }
    }

    /// Drops every page, pinned ones included.
    pub fn clear(&mut self) {
        self.lru.clear();
        self.pinned.clear();
        self.bytes = 0;
    }

    /// Unpinned plus pinned pages held.
    pub fn len(&self) -> usize {
        self.lru.len() + self.pinned.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Decoded bytes of unpinned pages.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// A hit only if the cached page was verified against the same hash (PT-4.2).
    pub(crate) fn get(&mut self, id: &ChunkId, hash: &PageHash) -> Option<Rc<VerifiedPage>> {
        if let Some(p) = self.pinned.get(id) {
            return (p.hash == *hash).then(|| p.clone());
        }
        match self.lru.get(id) {
            Some(p) if p.hash == *hash => Some(p.clone()),
            _ => None,
        }
    }

    pub(crate) fn insert(&mut self, page: Rc<VerifiedPage>, pin: bool) {
        let id = page.id;
        if pin {
            if let Some(old) = self.lru.pop(&id) {
                self.bytes -= old.mem;
            }
            self.pinned.insert(id, page);
            return;
        }
        if self.pinned.contains_key(&id) {
            return;
        }
        let mem = page.mem;
        if let Some(old) = self.lru.put(id, page) {
            self.bytes -= old.mem;
        }
        self.bytes += mem;
        while self.bytes > self.budget {
            match self.lru.pop_lru() {
                Some((_, p)) => self.bytes -= p.mem,
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Page;

    fn vp(id: u8, mem: usize) -> Rc<VerifiedPage> {
        Rc::new(VerifiedPage {
            id: ChunkId([id; 32]),
            hash: PageHash([id; 32]),
            page: Page::Leaf(vec![]),
            count: 0,
            last_cuts: false,
            mem,
        })
    }

    /// PT-4.2: LRU by byte budget; pinned pages never evicted; hash must match.
    #[test]
    fn lru_budget_pin_and_hash() {
        let mut c = PageCache::new(250);
        c.insert(vp(1, 100), false);
        c.insert(vp(2, 100), false);
        c.insert(vp(9, 1000), true);
        assert!(c.get(&ChunkId([1; 32]), &PageHash([1; 32])).is_some()); // 1 is now MRU
        c.insert(vp(3, 100), false); // evicts 2
        assert!(c.get(&ChunkId([2; 32]), &PageHash([2; 32])).is_none());
        assert!(c.get(&ChunkId([1; 32]), &PageHash([1; 32])).is_some());
        assert!(c.get(&ChunkId([3; 32]), &PageHash([3; 32])).is_some());
        assert!(c.get(&ChunkId([9; 32]), &PageHash([9; 32])).is_some());
        assert_eq!(c.bytes(), 200);
        // Different expected hash: miss.
        assert!(c.get(&ChunkId([1; 32]), &PageHash([7; 32])).is_none());
        assert!(c.get(&ChunkId([9; 32]), &PageHash([7; 32])).is_none());
        // Pinned survive pressure.
        for i in 10..20 {
            c.insert(vp(i, 100), false);
        }
        assert!(c.get(&ChunkId([9; 32]), &PageHash([9; 32])).is_some());
        assert!(c.bytes() <= 250);
        c.clear();
        assert!(c.is_empty());
        assert_eq!(c.bytes(), 0);
    }
}
