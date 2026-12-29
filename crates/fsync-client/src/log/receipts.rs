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
    removed: bool,
    moved_blobs: Vec<(ChunkId, bool)>,
    pub events: Vec<Event>,
}

/// The verifier matched our signed batch at this device position. An
/// orphan pointer must not prevent the rest of the log from advancing,
/// or accidentally confirm a different write in a restored profile.
pub(crate) async fn matching_intents(
    inner: &Inner,
    b: &mut WriteBatch,
    s: &SpaceId,
    device_seq: u64,
    id: u64,
) -> Result<Vec<Intent>, Error> {
    let row = inner
        .db
        .get_rec::<Intent>(table::OUTBOX, &outbox_key(s, id))
        .await?;
    if let Some(intent) = row
        && let Some(sent) = &intent.signed
        && sent.device_seq == device_seq
    {
        let tail = crate::outbox::compact::members(inner, s, id, sent).await?;
        let mut rows = vec![intent];
        rows.extend(tail);
        return Ok(rows);
    }
    b.delete(table::OWN_BATCH, own_batch_key(s, device_seq));
    Ok(Vec::new())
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
            if code == crate::outbox::CONFIRMATION_EXPIRED {
                put_rec(
                    b,
                    table::META,
                    crate::store::archived_signature_key(&s, intent.id),
                    &signed,
                );
            }
        }
        intent.state = IntentState::Blocked;
        intent.pending_bytes = 0;
        intent.blocked = Some(code.into());
        crate::outbox::put_recovery(b, &s, &mut intent);
        self.events.push(Event::WriteBlocked {
            space: s,
            intent: intent.id,
            code: fsync_proto::ErrorCode::Other(code.into()),
        });
    }

    /// An expired append is never a confirmation. Preserve user changes
    /// for export. Regenerable jobs have different recovery semantics.
    pub async fn expire(
        &mut self,
        inner: &Inner,
        b: &mut WriteBatch,
        s: SpaceId,
        rec: &mut crate::store::SpaceRecord,
        mut intent: Intent,
    ) -> Result<(), Error> {
        let signed = intent
            .signed
            .as_ref()
            .ok_or_else(|| Error::Protocol("missing expired signature".into()))?;
        // Reuse only the last verified floor. If the server consumed the
        // uncertain slot, the next independent write follows ordinary
        // BadDeviceSeq reconciliation. Never re-sign the expired user edit.
        if rec.device_seq == signed.device_seq {
            rec.device_seq = rec.device_seq.saturating_sub(1);
        }
        if intent.derivative.is_some() || intent.discard_base_head.is_some() {
            // A preview can be regenerated. A Trash decision is bound to
            // one head. Its caller checks the receipt in the verified tree.
            return self.remove(inner, b, s, &intent, false).await;
        }
        if intent.uploads.is_empty() {
            for (_, bytes) in inner.db.scan_prefix(table::BREAK_DUTY, &s.0).await? {
                let duty = fsync_proto::from_slice::<crate::store::BreakDuty>(&bytes)
                    .map_err(|e| crate::StoreError::Corrupt(format!("history duty: {e}")))?;
                if duty.intents.contains(&intent.id) {
                    // Rewraps are idempotent. Preserve the duty's intent
                    // ID and let the worker seal it with the current keys.
                    b.delete(table::OWN_BATCH, own_batch_key(&s, signed.device_seq));
                    intent.signed = None;
                    intent.state = IntentState::Ready;
                    intent.blocked = None;
                    put_rec(b, table::OUTBOX, outbox_key(&s, intent.id), &intent);
                    return Ok(());
                }
            }
        }
        for member in crate::outbox::compact::members(inner, &s, intent.id, signed).await? {
            self.retain(b, s, member, crate::outbox::CONFIRMATION_EXPIRED);
        }
        self.retain(b, s, intent, crate::outbox::CONFIRMATION_EXPIRED);
        Ok(())
    }

    pub async fn confirm(
        &mut self,
        inner: &Inner,
        b: &mut WriteBatch,
        s: SpaceId,
        intent: &Intent,
        seq: u64,
    ) -> Result<(), Error> {
        self.remove(inner, b, s, intent, true).await?;
        self.committed.push((intent.id, seq));
        Ok(())
    }

    async fn remove(
        &mut self,
        inner: &Inner,
        b: &mut WriteBatch,
        s: SpaceId,
        intent: &Intent,
        confirmed: bool,
    ) -> Result<(), Error> {
        if let Some(signed) = &intent.signed {
            b.delete(table::OWN_BATCH, own_batch_key(&s, signed.device_seq));
        }
        crate::outbox::forget_staged_versions(inner, b, &s, intent, confirmed).await?;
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
        self.removed = true;
        Ok(())
    }

    pub async fn finish(self, inner: &Inner, space: SpaceId) -> Result<(), Error> {
        // Once the log is durable, publish the result even if a later store
        // operation fails. Return that error after notifying observers.
        let cached = crate::objects::upload::pending_to_cache(inner, &self.moved_blobs).await;
        let mut counts = Ok(());
        if self.removed
            || self
                .events
                .iter()
                .any(|e| matches!(e, Event::WriteBlocked { .. }))
        {
            counts = crate::outbox::refresh_counts(inner).await;
        }
        for e in self.events {
            inner.emit(e);
        }
        for (intent, seq) in self.committed {
            inner.emit(Event::WriteCommitted { space, intent, seq });
        }
        counts.and(cached)
    }
}
