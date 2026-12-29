//! Repair an older client which installed a checkpoint without examining
//! its own pending write. Also covers a checkpoint built from an earlier
//! log position than the keyring entry that published it.

use super::{OwnWrite, decode_extension};
use crate::error::Error;
use crate::host::WriteBatch;
use crate::inner::{Inner, SpaceCell, Wake};
use crate::log::receipts::Receipts;
use crate::log::verify::{GroupCtx, Outcome, verify_record};
use crate::store::{Intent, SignedBatch, outbox_key, put_rec, seq_key, table};
use fsync_proto::ids::{Head, SpaceId};
use fsync_proto::log::{Batch, next_head};

enum Evidence {
    Excluded,
    Found {
        seq: u64,
        previous: Head,
        head: Head,
    },
    Missing,
}

/// Only a complete sequence of verified adjacent heads rules a write out.
/// A checkpoint's final head alone says nothing about an individual edit.
/// Stop at the first gap and keep storage reads bounded on long histories.
async fn locate(
    inner: &Inner,
    s: &SpaceId,
    batch: &Batch,
    (mut at, mut previous): (u64, Head),
    through: u64,
) -> Result<Evidence, Error> {
    let id = batch.id();
    while at < through {
        let limit = (through - at).min(256) as usize;
        let rows = inner
            .db
            .scan(table::LOG_HEAD, &seq_key(s, at + 1), None, limit)
            .await?;
        if rows.is_empty() {
            return Ok(Evidence::Missing);
        }
        for (key, bytes) in rows {
            at += 1;
            if key != seq_key(s, at) {
                return Ok(Evidence::Missing);
            }
            let head = Head::from_bytes(&bytes)
                .ok_or_else(|| crate::StoreError::Corrupt("log head".into()))?;
            if next_head(&previous, &id) == head {
                return Ok(Evidence::Found {
                    seq: at,
                    previous,
                    head,
                });
            }
            previous = head;
        }
    }
    Ok(Evidence::Excluded)
}

/// Called after catching up to the advertised tip, before processing a
/// replay or removing an old signature. True means the worker should
/// reload its queue. No result is inferred from the server's POST reply.
pub(crate) async fn reconcile(
    inner: &Inner,
    cell: &SpaceCell,
    id: u64,
    sent: &SignedBatch,
) -> Result<bool, Error> {
    let s = cell.id;
    let mut st = cell.state.lock().await;
    let Some(intent) = inner
        .db
        .get_rec::<Intent>(table::OUTBOX, &outbox_key(&s, id))
        .await?
    else {
        return Ok(true);
    };
    if intent.signed.as_ref() != Some(sent) {
        return Ok(true);
    }
    let mut rec = cell.rec();
    if rec.base_seq == 0 {
        return Ok(false);
    }
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let batch = fsync_proto::from_slice::<Batch>(&sent.bytes.0)
        .map_err(|e| crate::StoreError::Corrupt(format!("pending batch: {e}")))?;
    let mut start = view.state.log_anchor(sent.keyring_len.saturating_sub(1));
    if batch.seen_seq >= start.0 {
        start = (batch.seen_seq, batch.seen_head);
    }
    // The tail after base_seq went through ordinary log verification.
    let until = if sent.keyring_len < view.state.len() {
        view.state.log_anchor(sent.keyring_len).0.min(rec.base_seq)
    } else {
        rec.base_seq
    };
    if start.0 >= until {
        return Ok(false);
    }
    let mut receipts = Receipts::default();
    let mut b = WriteBatch::default();
    match locate(inner, &s, &batch, start, until).await? {
        Evidence::Excluded => return Ok(false),
        Evidence::Missing => {
            receipts.expire(inner, &mut b, s, &mut rec, intent).await?;
        }
        Evidence::Found {
            seq,
            previous,
            head,
        } => {
            // Verify the exact bytes against the retained chain. Device
            // counters in the live database can already be past this slot.
            let mut prior = rec.clone();
            prior.seq = seq - 1;
            prior.base_seq = seq - 1;
            prior.head = previous;
            let me = inner.ready_identity()?.device_id();
            let mut ctx = GroupCtx::new(s, prior, Some(me));
            ctx.dev_seqs.insert(me, sent.device_seq.saturating_sub(1));
            ctx.heads.insert(batch.seen_seq, batch.seen_head);
            let Outcome::Verified(record) =
                verify_record(inner, &mut ctx, &view, seq, head, &sent.bytes.0).await?
            else {
                return Err(Error::Protocol("cannot verify retained receipt".into()));
            };
            if record.own_intent != Some(id) {
                return Err(Error::Protocol(
                    "retained receipt has no matching write".into(),
                ));
            }
            let ops = decode_extension(inner, &s, &view, &record)?;
            crate::log::ensure_tree(inner, cell, &mut st).await?;
            let tree = st.tree.as_ref().ok_or(Error::KeyUnavailable)?;
            OwnWrite {
                id,
                device_seq: sent.device_seq,
                seq,
                ops,
            }
            .settle(inner, s, tree, &mut b, &mut receipts)
            .await?;
        }
    }
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    *cell.rec.borrow_mut() = rec;
    crate::tree::invalidate(cell);
    let finished = receipts.finish(inner, s).await;
    inner.wake(Wake::Outbox(s));
    finished.map(|()| true)
}
