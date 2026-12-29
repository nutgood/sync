//! `MemoryStore` (client.md C-2.4): `BTreeMap` + `HashMap` behind `RefCell`. Used by unit
//! tests, the wasm smoke test and hosts without persistence.

use core::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use crate::host::{BlobKind, LocalStore, StoreError, TableId, WriteBatch, WriteOp};

#[derive(Default)]
struct State {
    kv: BTreeMap<(u8, Vec<u8>), Vec<u8>>,
    blobs: HashMap<(BlobKind, [u8; 32]), Vec<u8>>,
    fail_next_commit: bool,
}

/// An in-memory [`LocalStore`]. Clones share the same data (so a test can reopen a
/// `Sync` over the same "disk").
#[derive(Clone, Default)]
pub struct MemoryStore {
    state: Rc<RefCell<State>>,
}

impl core::fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = self.state.borrow();
        f.debug_struct("MemoryStore")
            .field("rows", &s.kv.len())
            .field("blobs", &s.blobs.len())
            .finish()
    }
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the next `commit` fail with `Io` without applying anything (tests of the
    /// "all or nothing" rule, C-5.3).
    pub fn fail_next_commit(&self) {
        self.state.borrow_mut().fail_next_commit = true;
    }

    /// Bytes held in every blob area.
    #[cfg(test)]
    pub(crate) fn blob_bytes(&self) -> u64 {
        let state = self.state.borrow();
        state.blobs.values().map(|b| b.len() as u64).sum()
    }

    /// Number of KV rows in `table`.
    pub fn row_count(&self, table: TableId) -> usize {
        self.state
            .borrow()
            .kv
            .keys()
            .filter(|(t, _)| *t == table.0)
            .count()
    }
}

impl LocalStore for MemoryStore {
    async fn get(&self, table: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .state
            .borrow()
            .kv
            .get(&(table.0, key.to_vec()))
            .cloned())
    }

    async fn scan(
        &self,
        table: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let s = self.state.borrow();
        let lo = (table.0, start.to_vec());
        let mut out = Vec::new();
        for ((t, k), v) in s.kv.range(lo..) {
            if *t != table.0 {
                break;
            }
            if let Some(e) = end
                && k.as_slice() >= e
            {
                break;
            }
            if out.len() >= limit {
                break;
            }
            out.push((k.clone(), v.clone()));
        }
        Ok(out)
    }

    async fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        let mut s = self.state.borrow_mut();
        if s.fail_next_commit {
            s.fail_next_commit = false;
            return Err(StoreError::Io("injected failure".into()));
        }
        // Apply to a copy of the touched state first is unnecessary: every op below is
        // infallible, so applying in order is atomic.
        for op in batch.ops {
            match op {
                WriteOp::Put { table, key, value } => {
                    s.kv.insert((table.0, key), value);
                }
                WriteOp::Delete { table, key } => {
                    s.kv.remove(&(table.0, key));
                }
                WriteOp::DeleteRange { table, start, end } => {
                    if start >= end {
                        continue;
                    }
                    let keys: Vec<(u8, Vec<u8>)> =
                        s.kv.range((table.0, start)..(table.0, end))
                            .map(|(k, _)| k.clone())
                            .collect();
                    for k in keys {
                        s.kv.remove(&k);
                    }
                }
            }
        }
        Ok(())
    }

    async fn blob_put(
        &self,
        kind: BlobKind,
        id: &[u8; 32],
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        self.state
            .borrow_mut()
            .blobs
            .insert((kind, *id), bytes.to_vec());
        Ok(())
    }

    async fn blob_get(&self, kind: BlobKind, id: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.state.borrow().blobs.get(&(kind, *id)).cloned())
    }

    async fn blob_delete(&self, kind: BlobKind, id: &[u8; 32]) -> Result<(), StoreError> {
        self.state.borrow_mut().blobs.remove(&(kind, *id));
        Ok(())
    }

    async fn blob_list(&self, kind: BlobKind) -> Result<Vec<[u8; 32]>, StoreError> {
        let mut v: Vec<[u8; 32]> = self
            .state
            .borrow()
            .blobs
            .keys()
            .filter(|(k, _)| *k == kind)
            .map(|(_, id)| *id)
            .collect();
        v.sort();
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pollster::block_on;

    const T1: TableId = TableId(1);
    const T2: TableId = TableId(2);

    /// client.md C-2.4: ordered scans with `[start, end)` bounds and limits, per table.
    #[test]
    fn scan_ranges() {
        block_on(async {
            let s = MemoryStore::new();
            let mut b = WriteBatch::default();
            for i in 0u8..10 {
                b.put(T1, vec![i], vec![i]);
                b.put(T2, vec![i], vec![100 + i]);
            }
            s.commit(b).await.unwrap();
            let r = s.scan(T1, &[3], Some(&[6]), usize::MAX).await.unwrap();
            assert_eq!(
                r.iter().map(|(k, _)| k[0]).collect::<Vec<_>>(),
                vec![3, 4, 5]
            );
            let r = s.scan(T1, &[8], None, usize::MAX).await.unwrap();
            assert_eq!(r.len(), 2);
            let r = s.scan(T2, &[], None, 4).await.unwrap();
            assert_eq!(r.len(), 4);
            assert_eq!(r[0].1, vec![100]);
        });
    }

    /// client.md C-2.4: ops apply in order; `DeleteRange` is half-open.
    #[test]
    fn commit_order_and_delete_range() {
        block_on(async {
            let s = MemoryStore::new();
            let mut b = WriteBatch::default();
            b.put(T1, vec![1], vec![1]);
            b.delete(T1, vec![1]);
            b.put(T1, vec![2], vec![2]);
            b.put(T1, vec![3], vec![3]);
            b.put(T1, vec![4], vec![4]);
            s.commit(b).await.unwrap();
            assert_eq!(s.get(T1, &[1]).await.unwrap(), None);
            let mut b = WriteBatch::default();
            b.delete_range(T1, vec![2], vec![4]);
            s.commit(b).await.unwrap();
            assert_eq!(s.get(T1, &[2]).await.unwrap(), None);
            assert_eq!(s.get(T1, &[3]).await.unwrap(), None);
            assert_eq!(s.get(T1, &[4]).await.unwrap(), Some(vec![4]));
            // Empty and inverted ranges delete nothing.
            let mut b = WriteBatch::default();
            b.delete_range(T1, vec![9], vec![1]);
            s.commit(b).await.unwrap();
            assert_eq!(s.row_count(T1), 1);
        });
    }

    /// client.md C-5.3: a failed commit applies nothing.
    #[test]
    fn failed_commit_is_atomic() {
        block_on(async {
            let s = MemoryStore::new();
            s.fail_next_commit();
            let mut b = WriteBatch::default();
            b.put(T1, vec![1], vec![1]);
            b.put(T1, vec![2], vec![2]);
            assert!(s.commit(b).await.is_err());
            assert_eq!(s.row_count(T1), 0);
        });
    }

    #[test]
    fn blobs() {
        block_on(async {
            let s = MemoryStore::new();
            s.blob_put(BlobKind::Pending, &[1; 32], b"a").await.unwrap();
            s.blob_put(BlobKind::Cache, &[1; 32], b"b").await.unwrap();
            assert_eq!(
                s.blob_get(BlobKind::Pending, &[1; 32]).await.unwrap(),
                Some(b"a".to_vec())
            );
            assert_eq!(s.blob_list(BlobKind::Cache).await.unwrap(), vec![[1; 32]]);
            s.blob_delete(BlobKind::Pending, &[1; 32]).await.unwrap();
            s.blob_delete(BlobKind::Pending, &[1; 32]).await.unwrap();
            assert_eq!(s.blob_get(BlobKind::Pending, &[1; 32]).await.unwrap(), None);
        });
    }
}
