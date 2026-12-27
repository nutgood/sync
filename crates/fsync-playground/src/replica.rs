//! Observe commits to the actual SDK store. Keys and values here can contain
//! credentials, so only count records and report byte lengths.
use crate::trace::Trace;
use fsync_client::{BlobKind, LocalStore, MemoryStore, StoreError, TableId, WriteBatch, WriteOp};
use serde_json::{Value, json};

pub struct Replica {
    pub label: String,
    pub db: MemoryStore,
    pub trace: Trace,
}

fn name(t: TableId) -> String {
    use fsync_client::store::table::*;
    macro_rules! tables {
        ($($id:ident),+) => {match t {
            $($id=>stringify!($id).to_ascii_lowercase(),)+
            _=>format!("table_{}",t.0)
        }}
    }
    tables!(
        META,
        SECRETS,
        CHAIN,
        CHAIN_PIN,
        SPACE,
        KEYRING,
        LOG_HEAD,
        DEV_SEQ,
        EPOCH_KEY,
        VERSION,
        VERSION_IDX,
        OUTBOX,
        BATCH_LOG,
        INVITE_SECRET,
        SPACE_NAME,
        ANCHOR_CHECK,
        OWN_BATCH,
        PENDING_OBJ,
        TREE_OVERLAY,
        BREAK_DUTY,
        DOCUMENT,
        DOCUMENT_PEER,
        DOCUMENT_DRAFT,
        LIVE_COUNTER,
        DOCUMENT_ARCHIVE,
        OFFLINE_PIN
    )
}

pub async fn snapshot(store: &MemoryStore) -> Result<Value, StoreError> {
    let mut out = json!({});
    for id in 1..=u8::MAX {
        let table = TableId(id);
        let count = store.row_count(table);
        if count != 0 {
            out[name(table)] = json!(count);
        }
    }
    for kind in [
        BlobKind::Cache,
        BlobKind::Pending,
        BlobKind::Pinned,
        BlobKind::Page,
    ] {
        out[format!("{kind:?} blobs")] = json!(store.blob_list(kind).await?.len());
    }
    Ok(out)
}

impl LocalStore for Replica {
    async fn get(&self, table: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.db.get(table, key).await
    }
    async fn scan(
        &self,
        table: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        self.db.scan(table, start, end, limit).await
    }
    async fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        let ops: Vec<_> = batch
            .ops
            .iter()
            .map(|o| match o {
                WriteOp::Put { table, value, .. } => {
                    json!({"op":"put","table":name(*table),"bytes":value.len()})
                }
                WriteOp::Delete { table, .. } => json!({"op":"delete","table":name(*table)}),
                WriteOp::DeleteRange { table, .. } => json!({"op":"range","table":name(*table)}),
            })
            .collect();
        let result = self.db.commit(batch).await;
        if !ops.is_empty() {
            self.trace.record(
                "local",
                json!({"device":self.label,"ok":result.is_ok(),"ops":ops}),
            );
        }
        result
    }
    async fn blob_get(&self, kind: BlobKind, id: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
        self.db.blob_get(kind, id).await
    }
    async fn blob_put(
        &self,
        kind: BlobKind,
        id: &[u8; 32],
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        self.db.blob_put(kind, id, bytes).await?;
        self.trace.record("local",json!({"device":self.label,"ok":true,"ops":[{"op":"put","table":format!("{kind:?} blobs"),"bytes":bytes.len()}]}));
        Ok(())
    }
    async fn blob_delete(&self, kind: BlobKind, id: &[u8; 32]) -> Result<(), StoreError> {
        self.db.blob_delete(kind, id).await?;
        self.trace.record("local",json!({"device":self.label,"ok":true,"ops":[{"op":"delete","table":format!("{kind:?} blobs")}]}));
        Ok(())
    }
    async fn blob_list(&self, kind: BlobKind) -> Result<Vec<[u8; 32]>, StoreError> {
        self.db.blob_list(kind).await
    }
}
