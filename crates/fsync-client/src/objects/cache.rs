//! The chunk cache (client.md C-10.6, C-5.5): `Cache` blobs hold verified ciphertext (never
//! plaintext), so a hit still decrypts and checks tags. Evicted least recently used beyond
//! `SyncPolicy::cache_limit_bytes`; the access order is kept in memory only (after a restart
//! the order is the store's `blob_list` order); sizes are kept in `meta` rows.

use std::collections::{BTreeMap, HashMap};

use crate::error::Error;
use crate::host::{BlobKind, StoreError, WriteBatch};
use crate::inner::Inner;
use crate::store::{cache_size_key, encode_uint, meta_key, table};

/// LRU bookkeeping of `Cache` blobs.
#[derive(Default, Debug)]
pub(crate) struct Lru {
    tick: u64,
    order: BTreeMap<u64, [u8; 32]>,
    index: HashMap<[u8; 32], (u64, u64)>,
    total: u64,
}

impl Lru {
    /// Marks `id` (of `size` bytes) as most recently used.
    pub(crate) fn touch(&mut self, id: [u8; 32], size: u64) {
        self.remove(&id);
        self.tick += 1;
        self.order.insert(self.tick, id);
        self.index.insert(id, (self.tick, size));
        self.total += size;
    }

    /// Whether `id` is tracked with `size` bytes.
    pub(crate) fn has(&self, id: &[u8; 32], size: u64) -> bool {
        self.index.get(id).is_some_and(|(_, s)| *s == size)
    }

    /// Forgets `id`.
    pub(crate) fn remove(&mut self, id: &[u8; 32]) {
        if let Some((t, size)) = self.index.remove(id) {
            self.order.remove(&t);
            self.total -= size;
        }
    }

    /// Pops the least recently used entries until the total is at most `limit`.
    pub(crate) fn over(&mut self, limit: u64) -> Vec<[u8; 32]> {
        let mut out = Vec::new();
        while self.total > limit {
            let Some((&t, &id)) = self.order.iter().next() else {
                break;
            };
            self.order.remove(&t);
            if let Some((_, size)) = self.index.remove(&id) {
                self.total -= size;
            }
            out.push(id);
        }
        out
    }

    /// Bytes tracked.
    #[cfg(test)]
    pub(crate) fn total(&self) -> u64 {
        self.total
    }
}

pub(super) use put_optional as put_verified_read;

/// Verified downloads and acknowledged uploads can be fetched again if the cache is full.
pub(crate) async fn put_optional(inner: &Inner, id: &[u8; 32], bytes: &[u8]) -> Result<(), Error> {
    let size = bytes.len() as u64;
    if size > inner.config.policy.cache_limit_bytes || inner.pins.contains(id) {
        return Ok(());
    }
    match put(inner, id, bytes).await {
        Err(Error::Store(StoreError::QuotaExceeded)) => {}
        result => return result,
    }
    // Free at least one container's worth if available, then retry at most once.
    let limit = inner.cache_lru.borrow().total.saturating_sub(size);
    match evict_to(inner, limit).await {
        Err(Error::Store(StoreError::QuotaExceeded)) => return Ok(()),
        result => result?,
    }
    match put(inner, id, bytes).await {
        Err(Error::Store(StoreError::QuotaExceeded)) => Ok(()),
        result => result,
    }
}

/// Stores verified ciphertext as a `Cache` blob and evicts beyond the limit (C-10.6). Its
/// size is recorded in `meta."cache\0" || id` (after the blob, C-2.4 rule), so opening
/// never reads cached blobs to size the LRU (Implementation note client-21).
pub(crate) async fn put(inner: &Inner, id: &[u8; 32], bytes: &[u8]) -> Result<(), Error> {
    inner.db.blob_put(BlobKind::Cache, id, bytes).await?;
    let size = bytes.len() as u64;
    if !inner.cache_lru.borrow().has(id, size) {
        let mut b = WriteBatch::default();
        b.put(table::META, cache_size_key(id), encode_uint(size));
        if let Err(err) = inner.db.commit(b).await {
            // A failed size row would leave the blob outside the LRU.
            if err == StoreError::QuotaExceeded {
                inner.db.blob_delete(BlobKind::Cache, id).await?;
                inner.cache_lru.borrow_mut().remove(id);
            }
            return Err(err.into());
        }
    }
    inner.cache_lru.borrow_mut().touch(*id, size);
    evict(inner).await
}

/// A `Cache` blob, marked as used.
pub(crate) async fn get(inner: &Inner, id: &[u8; 32]) -> Result<Option<Vec<u8>>, Error> {
    // Explicit offline copies are independent of the ordinary cache and
    // remain available even when the latter has a zero-byte budget.
    if inner.pins.contains(id)
        && let Some(bytes) = inner.db.blob_get(BlobKind::Pinned, id).await?
    {
        return Ok(Some(bytes));
    }
    // load() reconciles this index against the complete cache at startup.
    // Missing IDs cannot be cache hits. Pending and pinned containers are
    // tracked separately and are still consulted by the read path.
    if !inner.cache_lru.borrow().index.contains_key(id) {
        return Ok(None);
    }
    let v = inner.db.blob_get(BlobKind::Cache, id).await?;
    if let Some(b) = &v {
        inner.cache_lru.borrow_mut().touch(*id, b.len() as u64);
    }
    Ok(v)
}

/// Deletes the least recently used `Cache` blobs beyond `cache_limit_bytes`.
pub(crate) async fn evict(inner: &Inner) -> Result<(), Error> {
    evict_to(inner, inner.config.policy.cache_limit_bytes).await
}

async fn evict_to(inner: &Inner, limit: u64) -> Result<(), Error> {
    let victims = inner.cache_lru.borrow_mut().over(limit);
    if victims.is_empty() {
        return Ok(());
    }
    for id in &victims {
        inner.db.blob_delete(BlobKind::Cache, id).await?;
    }
    let mut b = WriteBatch::default();
    for id in &victims {
        b.delete(table::META, cache_size_key(id));
    }
    inner.db.commit(b).await?;
    Ok(())
}

/// At open (C-5.5): the existing `Cache` blobs in `blob_list` order, sized from their
/// `meta` rows (a blob without one, e.g. written before a crash, is read once and gets
/// its row; a row without a blob is dropped), then eviction.
pub(crate) async fn load(inner: &Inner) -> Result<(), Error> {
    let mut sizes: HashMap<[u8; 32], u64> = HashMap::new();
    let mut stale = Vec::new();
    for (k, v) in inner
        .db
        .scan_prefix(table::META, meta_key::CACHE_PREFIX)
        .await?
    {
        let id: Option<[u8; 32]> = k
            .get(meta_key::CACHE_PREFIX.len()..)
            .and_then(|x| x.try_into().ok());
        match (id, fsync_proto::from_slice::<u64>(&v)) {
            (Some(id), Ok(n)) => {
                sizes.insert(id, n);
            }
            _ => stale.push(k),
        }
    }
    let mut b = WriteBatch::default();
    let listed = inner.db.blob_list(BlobKind::Cache).await?;
    for id in &listed {
        let size = match sizes.remove(id) {
            Some(n) => n,
            None => match inner.db.blob_get(BlobKind::Cache, id).await? {
                Some(x) => {
                    let n = x.len() as u64;
                    b.put(table::META, cache_size_key(id), encode_uint(n));
                    n
                }
                None => continue,
            },
        };
        inner.cache_lru.borrow_mut().touch(*id, size);
    }
    for id in sizes.keys() {
        b.delete(table::META, cache_size_key(id));
    }
    for k in stale {
        b.delete(table::META, k);
    }
    inner.db.commit(b).await?;
    evict(inner).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// client.md C-10.6: least recently used first, touching refreshes, totals tracked.
    #[test]
    fn lru_order() {
        let mut l = Lru::default();
        l.touch([1; 32], 10);
        l.touch([2; 32], 10);
        l.touch([3; 32], 10);
        l.touch([1; 32], 10); // refreshed
        assert_eq!(l.total(), 30);
        assert_eq!(l.over(15), vec![[2; 32], [3; 32]]);
        assert_eq!(l.total(), 10);
        l.remove(&[1; 32]);
        assert_eq!(l.total(), 0);
        assert!(l.over(0).is_empty());
    }
}
