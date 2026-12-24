//! Logs (client.md C-9): verification of served records, op application, persistence of
//! the highest verified `(seq, head)`, faults, and batch building.

pub(crate) mod apply;
pub(crate) mod build;
pub(crate) mod verify;

use fsync_proto::codec::Encode;
use fsync_proto::ids::{Head, SpaceId};
use fsync_proto::log::log_record_bytes;
use fsync_tree::OpPos;

use crate::config::{VERIFY_GROUP_BYTES, VERIFY_GROUP_RECORDS};
use crate::error::{Error, TamperReport};
use crate::events::Event;
use crate::host::WriteBatch;
use crate::inner::{Inner, SpaceCell, SpaceState, SpaceStatus};
use crate::keyring::keys::Deriver;
use crate::log::verify::{GroupCtx, Outcome, Stop, VerifiedRecord, verify_record};
use crate::store::{
    Intent, SpaceRecord, dev_seq_key, outbox_key, own_batch_key, pending_obj_key, put_rec, seq_key,
    table, version_idx_key, version_idx_value, version_key,
};

/// What [`apply_records`] achieved.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// Every record was verified (or already known).
    Done,
    /// A gap: refetch from the verified position.
    Gap,
    /// Verification stopped without tamper (status set on the cell).
    Stopped(Stop),
}

/// Records a tamper finding for a space (C-9.4): persists `SpaceRecord.fault`, stops the
/// space, emits `Event::Tamper`.
pub(crate) async fn fault_space(
    inner: &Inner,
    cell: &SpaceCell,
    report: TamperReport,
) -> Result<(), Error> {
    let mut report = report;
    report.space = Some(cell.id);
    let mut rec = cell.rec();
    rec.fault = Some(fsync_proto::codec::Bytes(report.to_cbor()));
    let mut b = WriteBatch::default();
    put_rec(&mut b, table::SPACE, cell.id.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    *cell.rec.borrow_mut() = rec;
    *cell.status.borrow_mut() = SpaceStatus::Faulted(report.clone());
    inner.update_status(|s| {
        if !s.faulted.contains(&cell.id) {
            s.faulted.push(cell.id);
        }
    });
    inner.emit(Event::Tamper {
        space: Some(cell.id),
        report,
    });
    Ok(())
}

/// Runs `f`; a tamper error faults the space and is returned.
pub(crate) async fn guard<T>(
    inner: &Inner,
    cell: &SpaceCell,
    r: Result<T, Error>,
) -> Result<T, Error> {
    if let Err(Error::Tamper(rep)) = &r
        && !cell.is_faulted()
    {
        fault_space(inner, cell, rep.clone()).await?;
    }
    r
}

/// Makes sure the verified tree is loaded (C-11.2). `None` if no epoch key is obtainable.
pub(crate) async fn ensure_tree(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<bool, Error> {
    cell.check_engine()?;
    if st.tree.is_some() {
        return Ok(true);
    }
    let Some(view) = cell.view() else {
        return Ok(false);
    };
    let d = Deriver::new(inner);
    let Some(cur) = view.state.current_epoch() else {
        return Ok(false);
    };
    let mut keys = None;
    for e in (0..=cur).rev() {
        if let Some(k) = d.epoch_keys(&cell.id, e) {
            keys = Some(k);
            break;
        }
    }
    let Some(keys) = keys else {
        return Ok(false);
    };
    let rec = cell.rec();
    st.tree = Some(crate::tree::load_tree(inner, &cell.id, &rec, &keys).await?);
    Ok(true)
}

/// Verifies, applies and commits served records `(seq, head, batch bytes)` in order
/// (C-9.2–C-9.4, C-5.3 item 2), in groups of at most 256 records / 4 MiB. Called with the
/// space mutex held. A keyring that is behind a batch is fetched once (C-9.2 step 2).
pub(crate) async fn apply_records(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    records: Vec<(u64, Head, Vec<u8>)>,
) -> Result<Applied, Error> {
    cell.check_not_faulted()?;
    let r = apply_inner(inner, cell, st, records).await;
    guard(inner, cell, r).await
}

async fn apply_inner(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    records: Vec<(u64, Head, Vec<u8>)>,
) -> Result<Applied, Error> {
    let s = cell.id;
    let me = inner.identity.borrow().as_ref().map(|i| i.device_id());
    let mut keyring_fetched = false;
    let mut i = 0;
    while i < records.len() {
        let Some(view) = cell.view() else {
            return Ok(Applied::Stopped(Stop::KeyringAhead));
        };
        if !ensure_tree(inner, cell, st).await? {
            *cell.status.borrow_mut() = SpaceStatus::KeyUnavailable;
            return Ok(Applied::Stopped(Stop::KeyUnavailable));
        }
        let mut ctx = GroupCtx::new(s, cell.rec(), me);
        let mut group: Vec<(VerifiedRecord, Vec<apply::DecodedOp>)> = Vec::new();
        let mut bytes = 0usize;
        let mut stop: Option<Stop> = None;
        let mut failure: Option<Error> = None;
        while i < records.len() && group.len() < VERIFY_GROUP_RECORDS && bytes < VERIFY_GROUP_BYTES
        {
            let (seq, head, b) = &records[i];
            let out = match verify_record(inner, &mut ctx, &view, *seq, *head, b).await {
                Ok(o) => o,
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            };
            match out {
                Outcome::Skip => {
                    i += 1;
                }
                Outcome::Stop(x) => {
                    stop = Some(x);
                    break;
                }
                Outcome::Verified(v) => {
                    let epoch = v.batch.ops.first().map(|o| o.epoch).unwrap_or(0);
                    let keys = Deriver::new(inner).epoch_keys(&s, epoch);
                    match apply::decode_ops(inner, &s, &view, keys.as_deref(), &v.batch, v.seq) {
                        Ok(ops) => {
                            ctx.advance(&v);
                            bytes += b.len();
                            group.push((*v, ops));
                            i += 1;
                        }
                        Err(x) => {
                            stop = Some(x);
                            break;
                        }
                    }
                }
            }
        }
        if !group.is_empty() {
            commit_group(inner, cell, st, ctx, group).await?;
        }
        if let Some(e) = failure {
            return Err(e);
        }
        match stop {
            None => {}
            Some(Stop::KeyringAhead) if !keyring_fetched => {
                keyring_fetched = true;
                crate::keyring::fetch_keyring(inner, cell).await?;
            }
            Some(Stop::KeyringAhead) => {
                *cell.status.borrow_mut() = SpaceStatus::KeyringIncomplete;
                return Ok(Applied::Stopped(Stop::KeyringAhead));
            }
            Some(Stop::Gap) => return Ok(Applied::Gap),
            Some(Stop::KeyUnavailable) => {
                *cell.status.borrow_mut() = SpaceStatus::KeyUnavailable;
                return Ok(Applied::Stopped(Stop::KeyUnavailable));
            }
            Some(Stop::UnsupportedEngine) => {
                *cell.status.borrow_mut() = SpaceStatus::UnsupportedEngine;
                return Ok(Applied::Stopped(Stop::UnsupportedEngine));
            }
        }
    }
    if matches!(
        *cell.status.borrow(),
        SpaceStatus::KeyringIncomplete | SpaceStatus::KeyUnavailable
    ) {
        *cell.status.borrow_mut() = SpaceStatus::Ok;
    }
    Ok(Applied::Done)
}

/// Applies the decoded ops to the verified tree and commits the group (C-5.3 item 2).
async fn commit_group(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    ctx: GroupCtx,
    group: Vec<(VerifiedRecord, Vec<apply::DecodedOp>)>,
) -> Result<(), Error> {
    let s: SpaceId = cell.id;
    let mut b = WriteBatch::default();
    let mut events = Vec::new();
    let mut committed = Vec::new();
    // C-10.2 step 4: `Pending` blobs of committed jobs become `Cache` blobs after the commit.
    let mut moved_blobs = Vec::new();
    let mut vnodes = std::collections::BTreeSet::new();
    // Take the in-memory tree until the commit succeeds. A page, document
    // or KV failure must not leave a partially applied group in memory.
    let mut tree = st
        .tree
        .take()
        .ok_or_else(|| Error::Protocol("tree not loaded".into()))?;
    let mut documents = crate::document::fold::Fold::default();
    let mut rec: SpaceRecord = ctx.rec;
    for (v, ops) in &group {
        let epoch = v.batch.ops.first().map_or(0, |op| op.epoch);
        documents
            .before_batch(inner, cell, &mut tree.state, v.seq, epoch)
            .await?;
        let own_intent: Option<Intent> = match v.own_intent {
            Some(id) => inner.db.get_rec(table::OUTBOX, &outbox_key(&s, id)).await?,
            None => None,
        };
        let mut conflict = false;
        for op in ops {
            if let fsync_tree::Input::Version(vi) = &op.input {
                vnodes.insert(vi.node);
            }
            let pos = OpPos {
                seq: v.seq,
                idx: op.index,
            };
            let (outcome, event) = documents
                .apply(
                    inner,
                    cell,
                    &mut tree.state,
                    pos,
                    v.batch.device_id,
                    op.input.clone(),
                )
                .await?;
            if let Some(event) = event {
                events.push(event);
            }
            // The server acknowledges a signed batch, not its effect. A
            // concurrent promotion can hide a valid update in the old tree.
            // The engine may also reject a merge that exceeds its limits.
            if let Some(intent) = &own_intent
                && let Some(local) = intent.ops.get(op.index as usize)
                && (crate::document::has_draft(intent)
                    || (local.kind == "version" && !intent.uploads.is_empty()))
                && let Some(node) = local.node_id
                && (outcome != fsync_tree::Outcome::Applied
                    || tree
                        .state
                        .path(node)
                        .await
                        .map_err(crate::tree::terr)?
                        .is_none())
            {
                conflict = true;
            }
            if let Some(vr) = &op.version {
                b.put(
                    table::VERSION,
                    version_key(&s, &vr.node_id, v.seq, op.index),
                    vr.to_cbor(),
                );
                b.put(
                    table::VERSION_IDX,
                    version_idx_key(&s, &vr.version_id),
                    version_idx_value(&vr.node_id, v.seq, op.index),
                );
            }
            if let Some(e) = &op.event {
                events.push(e.clone());
            }
        }
        b.put(table::LOG_HEAD, seq_key(&s, v.seq), v.head.0.to_vec());
        b.put(
            table::BATCH_LOG,
            seq_key(&s, v.seq),
            log_record_bytes(v.seq, &v.head, &v.bytes),
        );
        for k in &v.anchors_done {
            b.delete(table::ANCHOR_CHECK, k.clone());
        }
        if let Some(mut intent) = own_intent {
            b.delete(table::OWN_BATCH, own_batch_key(&s, v.batch.device_seq));
            if conflict {
                // Keep all local version records and pending chunks of this
                // transaction together until the user explicitly discards it.
                // Clearing the signature prevents cancellation from rolling
                // back the device counter of an already verified append.
                let code = crate::outbox::WRITE_CONFLICT;
                intent.signed = None;
                intent.state = crate::store::IntentState::Blocked;
                intent.blocked = Some(code.into());
                put_rec(&mut b, table::OUTBOX, outbox_key(&s, intent.id), &intent);
                events.push(Event::WriteBlocked {
                    space: s,
                    intent: intent.id,
                    code: fsync_proto::ErrorCode::Other(code.into()),
                });
                continue;
            }
            for op in ops {
                if let Some(vr) = &op.version {
                    b.delete(
                        table::VERSION,
                        version_key(
                            &s,
                            &vr.node_id,
                            crate::objects::local_seq(intent.id),
                            op.index,
                        ),
                    );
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
                    .get_rec::<crate::store::UploadJob>(table::PENDING_OBJ, &key)
                    .await?
                {
                    // Keep the manifest even for files larger than the entire cache.
                    let fits = j.chunks.iter().map(|c| c.1).sum::<u64>()
                        <= inner.config.policy.cache_limit_bytes;
                    moved_blobs.extend(j.chunks.iter().map(|c| (c.0, fits || c.0.0 == m.0)));
                }
                b.delete(table::PENDING_OBJ, key);
            }
            committed.push((intent.id, v.seq));
        }
    }
    documents.persist(&mut b, s);
    for (d, n) in &ctx.dev_seqs {
        b.put(table::DEV_SEQ, dev_seq_key(&s, d), n.to_be_bytes().to_vec());
    }
    // spec 8.2: concurrent versions leave several heads (Event::Conflict).
    for n in vnodes {
        if let Ok(Some(r)) = tree.state.record(n).await
            && r.in_conflict()
        {
            events.push(Event::Conflict { space: s, node: n });
        }
    }
    tree.persist_dirty(&s, &mut b);
    rec.tree_last = tree.last_record();
    rec.pending_docs = tree.pending_docs();
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    st.tree = Some(tree);
    let seq = rec.seq;
    *cell.rec.borrow_mut() = rec;
    inner.live.committed(inner, s, &ctx.dev_seqs);
    crate::tree::invalidate(cell);
    // One scan of the remaining jobs for every committed chunk (not one per chunk).
    crate::objects::upload::pending_to_cache(inner, &moved_blobs).await?;
    if !committed.is_empty()
        || events
            .iter()
            .any(|e| matches!(e, Event::WriteBlocked { .. }))
    {
        crate::outbox::refresh_counts(inner).await?;
    }
    for e in events {
        inner.emit(e);
    }
    for (intent, at) in committed {
        inner.emit(Event::WriteCommitted {
            space: s,
            intent,
            seq: at,
        });
    }
    inner.emit(Event::SpaceUpdated { space: s, seq });
    inner.wake(crate::inner::Wake::Outbox(s));
    Ok(())
}

#[cfg(test)]
mod tests;
