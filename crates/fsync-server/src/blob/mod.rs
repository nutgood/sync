//! The blob store (spec 3.1 "Put, ranged get and delete of immutable objects",
//! server.md S-6) and the chunk stripe locks (S-2.3).

#[cfg(not(target_arch = "wasm32"))]
pub mod fs;
#[cfg(not(target_arch = "wasm32"))]
pub mod s3;
#[cfg(not(target_arch = "wasm32"))]
pub use s3::{S3Auth, S3Config};

use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;
use tokio::sync::{Mutex, MutexGuard};

#[cfg(not(target_arch = "wasm32"))]
pub use fs::FsBlobStore;

/// A boxed `Send` future (server.md S-6.1).
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Key of a blob. M1: the chunk id (no packs, `min_pack_bytes = 0`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlobKey(pub [u8; 32]);

impl BlobKey {
    /// Lowercase hex of the key.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("object store configuration: {0}")]
    Config(&'static str),
    #[error("object storage unavailable during {0}")]
    Unavailable(&'static str),
    #[error("not found")]
    NotFound,
    #[error("range out of bounds")]
    Range,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Immutable-object store (S-6.1).
pub trait BlobStore: Send + Sync + 'static {
    /// A shared object store publishes unique generations through metadata.
    /// File stores use their existing single-writer content-addressed layout.
    fn shared(&self) -> bool {
        false
    }

    /// Check that the backend is still attached to the expected installation.
    fn check(&self) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async { Ok(()) })
    }

    /// Store immutable bytes. Idempotent: if the key exists with the same length, Ok.
    fn put(&self, key: BlobKey, data: Bytes) -> BoxFut<'_, Result<(), BlobError>>;

    /// A file upload may prepare private temporary data while the cleanup
    /// record commits. Never install a new object until `ready` succeeds.
    /// Stores without a separate prepare step wait before doing any work.
    fn put_after<'a>(
        &'a self,
        key: BlobKey,
        data: Bytes,
        ready: BoxFut<'a, Result<(), BlobError>>,
    ) -> BoxFut<'a, Result<(), BlobError>> {
        Box::pin(async move {
            ready.await?;
            self.put(key, data).await
        })
    }

    /// Bytes `[offset, offset+len)`. A range beyond the object is `BlobError::Range`.
    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>>;
    /// Length of the object, `None` if absent.
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>>;
    /// Idempotent: deleting a missing key is Ok.
    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>>;

    /// None selects individual deletes with bounded concurrency.
    fn bulk_delete(&self) -> Option<&dyn BulkDelete> {
        None
    }
}

/// Optional bulk deletion of immutable generations. Return only confirmed
/// successes, in any order. The caller retains everything else for retry.
pub trait BulkDelete: Send + Sync {
    fn delete_many(&self, keys: Vec<BlobKey>) -> BoxFut<'_, Vec<BlobKey>>;
}

/// Two 12-chunk uploads with independent uniform IDs have about a 43%
/// chance of sharing a lock with 256 stripes. 14 bits keep that below
/// 1% at a fixed memory cost.
pub const STRIPES: usize = 1 << 14;

/// Local file locks (server.md S-2.3). Held across upload and publication
/// or deletion and acknowledgement so cleanup cannot race a replacement.
pub struct ChunkLocks {
    stripes: std::sync::OnceLock<Box<[Mutex<()>]>>,
}

impl Default for ChunkLocks {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkLocks {
    pub fn new() -> Self {
        ChunkLocks {
            stripes: std::sync::OnceLock::new(),
        }
    }

    fn stripes(&self) -> &[Mutex<()>] {
        // Shared object storage never needs the local lock array.
        self.stripes
            .get_or_init(|| (0..STRIPES).map(|_| Mutex::new(())).collect())
    }

    /// Stripe index of a chunk.
    pub fn stripe(chunk_id: &[u8; 32]) -> usize {
        usize::from(u16::from_le_bytes([chunk_id[0], chunk_id[1]])) % STRIPES
    }

    /// Locks the stripe of `chunk_id`.
    pub async fn lock(&self, chunk_id: &[u8; 32]) -> MutexGuard<'_, ()> {
        self.stripes()[Self::stripe(chunk_id)].lock().await
    }

    /// Locks the stripes of several chunks in ascending stripe order (deadlock-free);
    /// each stripe once.
    pub async fn lock_many(&self, chunk_ids: &[[u8; 32]]) -> Vec<MutexGuard<'_, ()>> {
        let mut idx: Vec<usize> = chunk_ids.iter().map(Self::stripe).collect();
        idx.sort_unstable();
        idx.dedup();
        let mut guards = Vec::with_capacity(idx.len());
        for i in idx {
            guards.push(self.stripes()[i].lock().await);
        }
        guards
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    /// Distinct prefixes can progress independently even with the same first byte.
    #[tokio::test]
    async fn stripe_locks_exclude_only_matching_stripes() {
        let locks = Arc::new(ChunkLocks::new());
        let mut a = [0u8; 32];
        a[0] = 7;
        let mut b = [9u8; 32];
        b[0] = 7;
        b[1] = 64;
        let mut c = a;
        c[1] = 1;
        assert_eq!(ChunkLocks::stripe(&a), 7);
        assert_eq!(ChunkLocks::stripe(&b), ChunkLocks::stripe(&a));
        assert_ne!(ChunkLocks::stripe(&c), ChunkLocks::stripe(&a));
        let g = locks.lock(&a).await;
        // Different stripe: immediately available.
        let _gc = tokio::time::timeout(Duration::from_millis(100), locks.lock(&c))
            .await
            .expect("other stripe free");
        // Same stripe: blocked until `g` is dropped.
        let l2 = Arc::clone(&locks);
        let t = tokio::spawn(async move {
            let _g = l2.lock(&b).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!t.is_finished());
        drop(g);
        tokio::time::timeout(Duration::from_secs(5), t)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn lock_many_dedups_and_orders() {
        let locks = ChunkLocks::new();
        let mut ids = vec![[3u8; 32], [1u8; 32], [3u8; 32]];
        ids[2][2] = 5;
        let g = locks.lock_many(&ids).await;
        assert_eq!(g.len(), 2);
    }
}
