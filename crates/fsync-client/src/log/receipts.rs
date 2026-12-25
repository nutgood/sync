//! Settle an outbox entry in the same commit as the verified position
//! covering it, whether that position came from replay or a checkpoint.

use fsync_proto::codec::Encode;
use fsync_proto::ids::{ChunkId, SpaceId};

use crate::error::Error;
use crate::events::Event;
use crate::host::WriteBatch;
use crate::inner::Inner;
use crate::store::{
    Intent, IntentState, UploadJob, outbox_key, own_batch_key, pending_obj_key, put_rec, table,
    version_idx_key, version_idx_value, version_key,
};

use super::apply::DecodedOp;

/// Work that must follow a successful atomic write. Never evict a pending
/// chunk, report a confirmation or drop a local draft on a failed commit.
#[derive(Default)]
pub(crate) struct Receipts {
    committed: Vec<(u64, u64)>,
    moved_blobs: Vec<(ChunkId, bool)>,
    pub events: Vec<Event>,
}

pub(crate) fn record_version(b: &mut WriteBatch, s: &SpaceId, seq: u64, op: &DecodedOp) {
    if let Some(v) = &op.version {
        b.put(
            table::VERSION,
            version_key(s, &v.node_id, seq, op.index),
            v.to_cbor(),
        );
        b.put(
            table::VERSION_IDX,
            version_idx_key(s, &v.version_id),
            version_idx_value(&v.node_id, seq, op.index),
        );
    }
}

impl Receipts {
    /// Preserve every part of the original write together for export. Never
    /// roll back a consumed counter when the user discards a recovery row.
    pub fn retain(
        &mut self,
        b: &mut WriteBatch,
        s: SpaceId,
        mut intent: Intent,
        code: &'static str,
    ) {
        if let Some(signed) = intent.signed.take() {
            b.delete(table::OWN_BATCH, own_batch_key(&s, signed.device_seq));
        }
        intent.state = IntentState::Blocked;
        intent.pending_bytes = 0;
        intent.blocked = Some(code.into());
        put_rec(b, table::OUTBOX, outbox_key(&s, intent.id), &intent);
        self.events.push(Event::WriteBlocked {
            space: s,
            intent: intent.id,
            code: fsync_proto::ErrorCode::Other(code.into()),
        });
    }

    pub async fn confirm(
        &mut self,
        inner: &Inner,
        b: &mut WriteBatch,
        s: SpaceId,
        intent: &Intent,
        seq: u64,
    ) -> Result<(), Error> {
        if let Some(signed) = &intent.signed {
            b.delete(table::OWN_BATCH, own_batch_key(&s, signed.device_seq));
        }
        let local = crate::objects::local_seq(intent.id);
        for (index, op) in intent.ops.iter().enumerate() {
            if let (Some(node), "version" | "tombstone" | "moved") = (op.node_id, op.kind.as_str())
            {
                b.delete(table::VERSION, version_key(&s, &node, local, index as u32));
            }
        }
        b.delete(table::OUTBOX, outbox_key(&s, intent.id));
        if intent.ops.iter().any(|op| op.kind == "doc") {
            b.delete(table::DOCUMENT_DRAFT, outbox_key(&s, intent.id));
        }
        for m in &intent.uploads {
            let key = pending_obj_key(&s, m);
            if let Some(j) = inner
                .db
                .get_rec::<UploadJob>(table::PENDING_OBJ, &key)
                .await?
            {
                // Keep the manifest even for files larger than the entire cache.
                let fits = j.chunks.iter().map(|c| c.1).sum::<u64>()
                    <= inner.config.policy.cache_limit_bytes;
                self.moved_blobs
                    .extend(j.chunks.iter().map(|c| (c.0, fits || c.0.0 == m.0)));
            }
            b.delete(table::PENDING_OBJ, key);
        }
        self.committed.push((intent.id, seq));
        Ok(())
    }

    pub async fn finish(self, inner: &Inner, space: SpaceId) -> Result<(), Error> {
        crate::objects::upload::pending_to_cache(inner, &self.moved_blobs).await?;
        if !self.committed.is_empty()
            || self
                .events
                .iter()
                .any(|e| matches!(e, Event::WriteBlocked { .. }))
        {
            crate::outbox::refresh_counts(inner).await?;
        }
        for e in self.events {
            inner.emit(e);
        }
        for (intent, seq) in self.committed {
            inner.emit(Event::WriteCommitted { space, intent, seq });
        }
        Ok(())
    }
}
