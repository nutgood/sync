//! The chunk cache (client.md C-10.6, C-5.5): `Cache` blobs hold verified ciphertext (never
//! plaintext), so a hit still decrypts and checks tags. Evicted least recently used beyond
//! `SyncPolicy::cache_limit_bytes`; the access order is kept in memory only (after a restart
//! the order is the store's `blob_list` order); sizes are kept in `meta` rows.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::{Rc, Weak};

use futures::lock::Mutex;

use crate::error::Error;
use crate::host::{BlobKind, BlobWrite, StoreError, WriteBatch};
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

    /// Plan one bounded replacement without publishing an eviction before
    /// the store commits. Repeated and refreshed IDs count only once.
    fn replacements(&self, group: &[BlobWrite<'_>], limit: u64) -> Vec<[u8; 32]> {
        let bytes: u64 = group.iter().map(|b| b.bytes.len() as u64).sum();
        if self.total.saturating_add(bytes) <= limit {
            return Vec::new();
        }
        let mut total = self.total;
        let mut keep = HashSet::with_capacity(group.len());
        for blob in group {
            if keep.insert(*blob.id) {
                if let Some((_, previous)) = self.index.get(blob.id) {
                    total -= previous;
                }
                total = total.saturating_add(blob.bytes.len() as u64);
            }
        }
        let mut victims = Vec::new();
        for id in self.order.values() {
            if total <= limit {
                break;
            }
            if !keep.contains(id) {
                total -= self.index[id].1;
                victims.push(*id);
                if victims.len() == 256 {
                    break;
                }
            }
        }
        // Very large eviction sets and groups bigger than the entire
        // budget still use the normal chunked eviction path.
        if total > limit {
            victims.clear();
        }
        victims
    }

    /// Forgets `id`.
    pub(crate) fn remove(&mut self, id: &[u8; 32]) {
        if let Some((t, size)) = self.index.remove(id) {
            self.order.remove(&t);
            self.total -= size;
        }
    }

    /// Plan the oldest entries to evict. Keep them tracked until the store
    /// confirms deletion, since a caller can cancel at either await.
    fn over(&self, limit: u64) -> Vec<[u8; 32]> {
        let mut total = self.total;
        let mut out = Vec::new();
        for id in self.order.values() {
            if total <= limit {
                break;
            }
            total -= self.index[id].1;
            out.push(*id);
        }
        out
    }

    /// Bytes tracked.
    pub(crate) fn total(&self) -> u64 {
        self.total
    }
}

pub(super) use put_optional as put_verified_read;

/// Verified downloads and acknowledged uploads can be fetched again if the cache is full.
pub(crate) async fn put_optional(inner: &Inner, id: &[u8; 32], bytes: &[u8]) -> Result<(), Error> {
    put_optional_group(inner, &[BlobWrite { id, bytes }]).await
}

/// Commit verified blobs and their size rows in groups. Reads and
/// acknowledged uploads remain usable when there is no cache space.
pub(super) async fn put_optional_group(
    inner: &Inner,
    group: &[BlobWrite<'_>],
) -> Result<(), Error> {
    let eligible: Vec<_> = group
        .iter()
        .copied()
        .filter(|b| {
            b.bytes.len() as u64 <= inner.config.policy.cache_limit_bytes
                && !inner.pins.contains(b.id)
        })
        .collect();
    if eligible.is_empty() {
        return Ok(());
    }
    match put_group(inner, &eligible).await {
        Err(Error::Store(StoreError::QuotaExceeded)) => {}
        result => return result,
    }
    // Free one group's worth if available and retry once.
    let size = eligible.iter().map(|b| b.bytes.len() as u64).sum();
    let limit = inner.cache_lru.borrow().total.saturating_sub(size);
    match evict_to(inner, limit).await {
        Err(Error::Store(StoreError::QuotaExceeded)) => return Ok(()),
        result => result?,
    }
    match put_group(inner, &eligible).await {
        Err(Error::Store(StoreError::QuotaExceeded)) => Ok(()),
        result => result,
    }
}

/// Store a verified container even if it will be evicted immediately.
pub(crate) async fn put(inner: &Inner, id: &[u8; 32], bytes: &[u8]) -> Result<(), Error> {
    put_group(inner, &[BlobWrite { id, bytes }]).await
}

// A stream of small downloads can otherwise pay for two strict store
// commits per file, each blocking the next read. While one commit is in
// flight, let the next writer combine the waiters in a single transaction.
// Keep the uncontended path free of copies, timers and extra yields.
#[derive(Default)]
pub(crate) struct Writes {
    active: Mutex<()>,
    waiting: RefCell<Vec<Weak<Small>>>,
    updates: Mutex<()>,
}

struct Small {
    id: [u8; 32],
    bytes: Vec<u8>,
    saved: Cell<bool>,
}

impl Writes {
    // Limit extra copies by bytes as well as count. A selection of tiny
    // manifests should not fall back to a separate fsync per file once
    // there are more than sixteen readers.
    fn enqueue(&self, blob: &BlobWrite<'_>) -> Option<Rc<Small>> {
        let mut waiting = self.waiting.borrow_mut();
        let mut bytes = blob.bytes.len();
        waiting.retain(|entry| {
            let Some(entry) = entry.upgrade() else {
                return false;
            };
            bytes += entry.bytes.len();
            true
        });
        if waiting.len() >= 32 || bytes > 4 << 20 {
            return None;
        }
        let request = Rc::new(Small {
            id: *blob.id,
            bytes: blob.bytes.to_vec(),
            saved: Cell::new(false),
        });
        waiting.push(Rc::downgrade(&request));
        Some(request)
    }
}

async fn put_group(inner: &Inner, group: &[BlobWrite<'_>]) -> Result<(), Error> {
    let [blob] = group else {
        return commit(inner, group).await;
    };
    if blob.bytes.len() > 256 * 1024 {
        return commit(inner, group).await;
    }
    let writes = &inner.cache_writes;
    if let Some(_active) = writes.active.try_lock() {
        return commit(inner, group).await;
    }
    let Some(request) = writes.enqueue(blob) else {
        return commit(inner, group).await;
    };
    let _active = writes.active.lock().await;
    if request.saved.get() {
        return Ok(());
    }
    // Always include our own write. A previous leader can have drained
    // the queue and then been cancelled, or failed to commit its group.
    let waiting: Vec<_> = writes
        .waiting
        .take()
        .into_iter()
        .filter_map(|r| r.upgrade())
        .collect();
    let mut seen = HashSet::from([*blob.id]);
    let mut merged = vec![*blob];
    for next in &waiting {
        if seen.insert(next.id) {
            merged.push(BlobWrite {
                id: &next.id,
                bytes: &next.bytes,
            });
        }
    }
    commit(inner, &merged).await?;
    for next in waiting {
        next.saved.set(true);
    }
    Ok(())
}

async fn commit(inner: &Inner, group: &[BlobWrite<'_>]) -> Result<(), Error> {
    let _update = inner.cache_writes.updates.lock().await;
    let limit = inner.config.policy.cache_limit_bytes;
    // Never expose size rows ahead of durable data. A host that supports
    // both in one transaction can save a disk flush per group.
    let mut batch = WriteBatch::default();
    for blob in group {
        let size = blob.bytes.len() as u64;
        if !inner.cache_lru.borrow().has(blob.id, size) {
            batch.put(table::META, cache_size_key(blob.id), encode_uint(size));
        }
    }
    let victims = inner.cache_lru.borrow().replacements(group, limit);
    let replaced = if victims.is_empty() {
        false
    } else {
        let mut combined = batch.clone();
        for id in &victims {
            combined.delete(table::META, cache_size_key(id));
        }
        inner.db.replace_cache(&victims, group, combined).await?
    };
    if replaced {
        let mut lru = inner.cache_lru.borrow_mut();
        for id in &victims {
            lru.remove(id);
        }
    } else if let Err(err) = inner.db.commit_blobs(BlobKind::Cache, group, batch).await {
        if err == StoreError::QuotaExceeded {
            // A host may have written a prefix. Only remove untracked
            // blobs, leaving previously cached copies available.
            let new: Vec<_> = group
                .iter()
                .filter(|b| !inner.cache_lru.borrow().index.contains_key(b.id))
                .map(|b| *b.id)
                .collect();
            inner.db.blob_delete_many(BlobKind::Cache, &new).await?;
        }
        return Err(err.into());
    }
    for blob in group {
        inner
            .cache_lru
            .borrow_mut()
            .touch(*blob.id, blob.bytes.len() as u64);
    }
    evict_locked(inner, limit).await
}

/// A `Cache` blob, marked as used.
pub(crate) async fn get(inner: &Inner, id: &[u8; 32]) -> Result<Option<Vec<u8>>, Error> {
    // Explicit offline copies are independent of the ordinary cache and
    // remain available even when the latter has a zero-byte budget.
    if inner.pins.has_blob(id)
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
    // A replacement can finish while the store is completing this read.
    // Never reinsert a key whose durable copy has just been evicted.
    if let Some(b) = &v
        && inner.cache_lru.borrow().index.contains_key(id)
    {
        inner.cache_lru.borrow_mut().touch(*id, b.len() as u64);
    }
    Ok(v)
}

fn matches(id: &[u8; 32], bytes: &[u8]) -> bool {
    fsync_chunk::chunk_id(bytes).0 == *id
}

/// As [`get`], but only if the bytes still match their ID. Discards damaged
/// copies, so the caller can fetch the container again. For small metadata.
/// Data chunks are hashed when they are opened, and repaired only on failure.
pub(crate) async fn get_intact(inner: &Inner, id: &[u8; 32]) -> Result<Option<Vec<u8>>, Error> {
    match get(inner, id).await? {
        Some(bytes) if !matches(id, &bytes) => {
            discard_damaged(inner, id).await?;
            Ok(get(inner, id).await?.filter(|b| matches(id, b)))
        }
        found => Ok(found),
    }
}

/// Delete the pinned and cached copies of `id` that no longer match it. Look
/// at the stored bytes again under each area's lock: another reader may have
/// replaced them already. Pending uploads can be the only copy of a write
/// and are never touched.
pub(crate) async fn discard_damaged(inner: &Inner, id: &[u8; 32]) -> Result<(), Error> {
    crate::pins::discard_damaged(inner, id).await?;
    let _update = inner.cache_writes.updates.lock().await;
    let Some(bytes) = inner.db.blob_get(BlobKind::Cache, id).await? else {
        return Ok(());
    };
    if matches(id, &bytes) {
        return Ok(());
    }
    // As for an eviction, stop tracking it only after the store is done.
    inner.db.blob_delete(BlobKind::Cache, id).await?;
    let mut batch = WriteBatch::default();
    batch.delete(table::META, cache_size_key(id));
    inner.db.commit(batch).await?;
    inner.cache_lru.borrow_mut().remove(id);
    Ok(())
}

/// Deletes the least recently used `Cache` blobs beyond `cache_limit_bytes`.
pub(crate) async fn evict(inner: &Inner) -> Result<(), Error> {
    evict_to(inner, inner.config.policy.cache_limit_bytes).await
}

pub(super) async fn evict_to(inner: &Inner, limit: u64) -> Result<(), Error> {
    let _update = inner.cache_writes.updates.lock().await;
    evict_locked(inner, limit).await
}

async fn evict_locked(inner: &Inner, limit: u64) -> Result<(), Error> {
    let victims = inner.cache_lru.borrow().over(limit);
    if victims.is_empty() {
        return Ok(());
    }
    inner.db.blob_delete_many(BlobKind::Cache, &victims).await?;
    let mut b = WriteBatch::default();
    for id in &victims {
        b.delete(table::META, cache_size_key(id));
    }
    inner.db.commit(b).await?;
    let mut lru = inner.cache_lru.borrow_mut();
    for id in &victims {
        lru.remove(id);
    }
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

    #[test]
    fn small_cache_waiters_share_a_byte_and_count_budget() {
        let writes = Writes::default();
        let data = vec![1; 256 << 10];
        let add = |n| {
            writes.enqueue(&BlobWrite {
                id: &[1; 32],
                bytes: &data[..n],
            })
        };
        let mut large: Vec<_> = (0..16).map(|_| add(data.len()).unwrap()).collect();
        assert!(add(1).is_none());
        large.pop();
        let small: Vec<_> = (0..17).map(|_| add(1024).unwrap()).collect();
        assert!(add(1).is_none());
        drop((small, large));
        let burst: Vec<_> = (0..24).map(|_| add(64_100).unwrap()).collect();
        assert_eq!(writes.waiting.borrow().len(), burst.len());
    }

    #[test]
    fn replacement_excludes_refreshes_and_is_side_effect_free() {
        let mut lru = Lru::default();
        for i in 1..=4 {
            lru.touch([i; 32], 10);
        }
        let refresh = BlobWrite {
            id: &[1; 32],
            bytes: &[0; 10],
        };
        let new = BlobWrite {
            id: &[5; 32],
            bytes: &[0; 18],
        };
        assert_eq!(
            lru.replacements(&[new, refresh, new], 40),
            [[2; 32], [3; 32]]
        );
        assert!(lru.replacements(&[refresh, refresh], 40).is_empty());
        assert!(lru.replacements(&[new], 10).is_empty());
        assert_eq!(lru.total(), 40);
        assert_eq!(lru.over(20), [[1; 32], [2; 32]]);
    }

    #[test]
    fn an_oversized_eviction_set_uses_the_chunked_fallback() {
        let mut lru = Lru::default();
        for i in 0u8..=255 {
            lru.touch([i; 32], 1);
        }
        let new = BlobWrite {
            id: &[11; 32],
            bytes: &[0; 257],
        };
        lru.touch([11; 32], 257);
        assert_eq!(lru.replacements(&[new], 257).len(), 255);
        let mut more = [0; 32];
        more[1] = 1;
        lru.touch(more, 1);
        assert_eq!(lru.replacements(&[new], 257).len(), 256);
        more[1] = 2;
        lru.touch(more, 1);
        assert!(lru.replacements(&[new], 257).is_empty());
    }

    #[test]
    fn cancelled_eviction_retries_the_same_blobs() {
        use crate::host::LocalStore;
        use crate::testing::{CountingStore, TestClock, config};
        let store = CountingStore::default();
        let host = crate::Host::new(
            crate::api::testing::ScriptedTransport::new(),
            store.clone(),
            TestClock::new(1),
        );
        let inner = Inner::new(host, config("cache"));
        pollster::block_on(async {
            put(&inner, &[8; 32], &[0; 20]).await.unwrap();
            store.stall_cache_delete.set(true);
            {
                let mut evict = std::pin::pin!(evict_to(&inner, 0));
                assert!(futures::poll!(&mut evict).is_pending());
            }
            assert_eq!(inner.cache_lru.borrow().total(), 20);
            store.stall_cache_delete.set(false);
            evict_to(&inner, 0).await.unwrap();
            assert!(store.blob_list(BlobKind::Cache).await.unwrap().is_empty());
            assert_eq!(inner.cache_lru.borrow().total(), 0);
        });
    }

    /// client.md C-10.6: least recently used first, touching refreshes, totals tracked.
    #[test]
    fn lru_order() {
        let mut l = Lru::default();
        l.touch([1; 32], 10);
        l.touch([2; 32], 10);
        l.touch([3; 32], 10);
        l.touch([1; 32], 10); // refreshed
        assert_eq!(l.total(), 30);
        let victims = l.over(15);
        assert_eq!(victims, vec![[2; 32], [3; 32]]);
        assert_eq!(l.total(), 30);
        for id in victims {
            l.remove(&id);
        }
        assert_eq!(l.total(), 10);
        l.remove(&[1; 32]);
        assert_eq!(l.total(), 0);
        assert!(l.over(0).is_empty());
    }
}
