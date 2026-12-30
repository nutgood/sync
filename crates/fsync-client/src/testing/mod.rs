//! Test support: a virtual clock, ID tokens, fixtures and an in-memory fake server
//! implementing the protocol over the [`Transport`](crate::host::Transport) trait.

pub(crate) mod fake;
pub(crate) mod fixtures;
pub(crate) mod flows;
mod reset;
pub(crate) mod smoke;

use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::rc::Rc;

use crate::host::{Clock, HostError, IdTokenSource};

/// A virtual clock: `sleep_ms` advances time and yields once.
#[derive(Clone)]
pub(crate) struct TestClock {
    pub now: Rc<Cell<u64>>,
}

impl TestClock {
    pub(crate) fn new(start_ms: u64) -> Self {
        TestClock {
            now: Rc::new(Cell::new(start_ms)),
        }
    }

    pub(crate) fn advance(&self, ms: u64) {
        self.now.set(self.now.get() + ms);
    }
}

struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Yields to the executor once.
pub(crate) async fn yield_now() {
    YieldOnce(false).await
}

impl Clock for TestClock {
    fn now_unix_ms(&self) -> u64 {
        self.now.get()
    }

    async fn sleep_ms(&self, ms: u64) {
        self.advance(ms);
        yield_now().await;
    }
}

/// ID tokens `idtok:<email>`, understood by the fake server.
#[derive(Clone)]
pub(crate) struct TestIdTokens {
    pub email: String,
    pub fresh_calls: Rc<Cell<u32>>,
}

impl TestIdTokens {
    pub(crate) fn new(email: &str) -> Self {
        TestIdTokens {
            email: email.to_string(),
            fresh_calls: Rc::new(Cell::new(0)),
        }
    }
}

impl IdTokenSource for TestIdTokens {
    async fn id_token(&self, fresh: bool) -> Result<String, HostError> {
        if fresh {
            self.fresh_calls.set(self.fresh_calls.get() + 1);
        }
        Ok(format!("idtok:{}", self.email))
    }
}

/// Default test config against the fake server.
pub(crate) fn config(label: &str) -> crate::SyncConfig {
    let mut c = crate::SyncConfig::new(fake::ORIGIN, "org.example.app", "client.example", label);
    c.allow_http = false;
    c.policy.use_realtime = false;
    c
}

type Blob = (crate::host::BlobKind, [u8; 32]);

/// A [`MemoryStore`](crate::store::memory::MemoryStore) that counts `OUTBOX` and
/// `PENDING_OBJ` scans and `Cache` blob reads (cost regressions, PORT-2/3/4).
#[derive(Clone, Default)]
pub(crate) struct CountingStore {
    pub yield_intent_read: bool,
    /// Pause once after fetching a version's location, before reading its row.
    pub yield_version_index: Rc<Cell<bool>>,
    /// Model a durable IndexedDB commit whose completion callback is delayed.
    pub delay_log_reply: Rc<Cell<bool>>,
    pub delay_outbox_reply: Rc<Cell<bool>>,
    /// As above, for a commit that rewrites the tree without a new record.
    pub delay_tree_reply: Rc<Cell<bool>>,
    pub outbox_waiting: Rc<Cell<bool>>,
    pub log_waiting: Rc<Cell<bool>>,
    pub inner: crate::store::memory::MemoryStore,
    pub outbox_scans: Rc<Cell<u32>>,
    pub pending_scans: Rc<Cell<u32>>,
    pub version_scans: Rc<Cell<u32>>,
    pub pending_updates: Rc<std::cell::RefCell<Vec<usize>>>,
    pub pending_groups: Rc<std::cell::RefCell<Vec<usize>>>,
    pub fail_pending_group: Rc<Cell<Option<usize>>>,
    pub cache_gets: Rc<Cell<u32>>,
    pub cache_groups: Rc<std::cell::RefCell<Vec<usize>>>,
    pub stall_cache: Rc<Cell<bool>>,
    pub stall_cache_delete: Rc<Cell<bool>>,
    pub commit_quota: Rc<Cell<bool>>,
    /// Bytes that all blobs together may use. Deletions always succeed.
    pub capacity: Rc<Cell<Option<u64>>>,
    /// Blobs whose sectors have gone bad. Deleting one clears it.
    pub unreadable: Rc<std::cell::RefCell<std::collections::HashSet<Blob>>>,
    /// Simulate a store committing a prefix of a grouped cache write.
    pub cache_full_at: Rc<Cell<Option<[u8; 32]>>>,
    pub cache_put_error: Rc<std::cell::RefCell<Option<crate::host::StoreError>>>,
}

impl CountingStore {
    fn over(&self, more: u64) -> bool {
        self.capacity
            .get()
            .is_some_and(|limit| self.inner.blob_bytes() + more > limit)
    }
}

impl crate::host::LocalStore for CountingStore {
    async fn get(
        &self,
        table: crate::host::TableId,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, crate::host::StoreError> {
        let result = self.inner.get(table, key).await;
        if table == crate::store::table::VERSION_IDX && self.yield_version_index.replace(false) {
            yield_now().await;
        }
        if self.yield_intent_read
            && table == crate::store::table::META
            && key == crate::store::meta_key::NEXT_INTENT
        {
            yield_now().await;
        }
        result
    }

    async fn scan(
        &self,
        table: crate::host::TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, crate::host::StoreError> {
        if table == crate::store::table::OUTBOX {
            self.outbox_scans.set(self.outbox_scans.get() + 1);
        }
        if table == crate::store::table::PENDING_OBJ {
            self.pending_scans.set(self.pending_scans.get() + 1);
        }
        if table == crate::store::table::VERSION {
            self.version_scans.set(self.version_scans.get() + 1);
        }
        self.inner.scan(table, start, end, limit).await
    }

    async fn commit(&self, batch: crate::host::WriteBatch) -> Result<(), crate::host::StoreError> {
        let grows = batch
            .ops
            .iter()
            .any(|op| matches!(op, crate::WriteOp::Put { .. }));
        if self.commit_quota.get() || grows && self.over(batch.bytes()) {
            return Err(crate::host::StoreError::QuotaExceeded);
        }
        let jobs = batch
            .ops
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    crate::WriteOp::Put {
                        table: crate::store::table::PENDING_OBJ,
                        ..
                    }
                )
            })
            .count();
        if jobs != 0 {
            self.pending_updates.borrow_mut().push(jobs);
        }
        let delay = self.delay_log_reply.get() && batch.ops.iter().any(|op| {
            matches!(op, crate::WriteOp::Put { table, .. } if *table == crate::store::table::LOG_HEAD)
        });
        let delay_outbox = self.delay_outbox_reply.get() && batch.ops.iter().any(|op| {
            matches!(op, crate::WriteOp::Put { table, .. } | crate::WriteOp::Delete { table, .. } if *table == crate::store::table::OUTBOX)
        });
        let delay_tree = self.delay_tree_reply.get() && batch.ops.iter().any(|op| {
            matches!(op, crate::WriteOp::DeleteRange { table, .. } if *table == crate::store::table::TREE_OVERLAY)
                || matches!(op, crate::WriteOp::Delete { table, key } | crate::WriteOp::Put { table, key, .. } if *table == crate::store::table::META
                    && key.starts_with(crate::store::meta_key::DOCUMENT_RULES_PREFIX))
        });
        self.inner.commit(batch).await?;
        while delay_tree && self.delay_tree_reply.get() {
            yield_now().await;
        }
        if delay_outbox {
            self.outbox_waiting.set(true);
            while self.delay_outbox_reply.get() {
                yield_now().await;
            }
            self.outbox_waiting.set(false);
        }
        if delay {
            self.log_waiting.set(true);
            while self.delay_log_reply.get() {
                yield_now().await;
            }
            self.log_waiting.set(false);
        }
        Ok(())
    }

    async fn blob_put(
        &self,
        kind: crate::host::BlobKind,
        id: &[u8; 32],
        bytes: &[u8],
    ) -> Result<(), crate::host::StoreError> {
        if kind == crate::host::BlobKind::Cache {
            if self.cache_full_at.get() == Some(*id) {
                return Err(crate::host::StoreError::QuotaExceeded);
            }
            if let Some(err) = self.cache_put_error.borrow().clone() {
                return Err(err);
            }
        }
        // Real hosts keep an existing blob, whatever its bytes are.
        if self.inner.blob_get(kind, id).await?.is_some() {
            return Ok(());
        }
        if self.over(bytes.len() as u64) {
            return Err(crate::host::StoreError::QuotaExceeded);
        }
        self.inner.blob_put(kind, id, bytes).await
    }

    async fn commit_blobs(
        &self,
        kind: crate::host::BlobKind,
        blobs: &[crate::host::BlobWrite<'_>],
        batch: crate::host::WriteBatch,
    ) -> Result<(), crate::host::StoreError> {
        if kind == crate::host::BlobKind::Cache {
            self.cache_groups.borrow_mut().push(blobs.len());
            if self.stall_cache.get() {
                futures::future::pending::<()>().await;
            }
        }
        if kind == crate::host::BlobKind::Pending {
            let mut groups = self.pending_groups.borrow_mut();
            groups.push(blobs.len());
            if self.fail_pending_group.get() == Some(groups.len()) {
                return Err(crate::host::StoreError::QuotaExceeded);
            }
        }
        for blob in blobs {
            self.blob_put(kind, blob.id, blob.bytes).await?;
        }
        if !batch.is_empty() {
            self.commit(batch).await?;
        }
        Ok(())
    }

    async fn blob_get(
        &self,
        kind: crate::host::BlobKind,
        id: &[u8; 32],
    ) -> Result<Option<Vec<u8>>, crate::host::StoreError> {
        if kind == crate::host::BlobKind::Cache {
            self.cache_gets.set(self.cache_gets.get() + 1);
        }
        if self.unreadable.borrow().contains(&(kind, *id)) {
            return Err(crate::host::StoreError::Io("bad sector".into()));
        }
        self.inner.blob_get(kind, id).await
    }

    async fn blob_delete(
        &self,
        kind: crate::host::BlobKind,
        id: &[u8; 32],
    ) -> Result<(), crate::host::StoreError> {
        if kind == crate::host::BlobKind::Cache && self.stall_cache_delete.get() {
            std::future::pending::<()>().await;
        }
        self.unreadable.borrow_mut().remove(&(kind, *id));
        self.inner.blob_delete(kind, id).await
    }

    async fn blob_list(
        &self,
        kind: crate::host::BlobKind,
    ) -> Result<Vec<[u8; 32]>, crate::host::StoreError> {
        self.inner.blob_list(kind).await
    }
}
