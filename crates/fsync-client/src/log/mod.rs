//! Logs (client.md C-9): verification of served records, op application, persistence of
//! the highest verified `(seq, head)`, faults, and batch building.

pub(crate) mod apply;
pub(crate) mod build;
pub(crate) mod receipts;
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
use crate::store::{SpaceRecord, dev_seq_key, put_rec, seq_key, table};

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
        s.update_required.remove(&cell.id);
        s.waiting_for_memory.remove(&cell.id);
        s.document_errors.remove(&cell.id);
        s.history_incomplete.remove(&cell.id);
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

/// A tamper error faults the space and is returned. The caller must hold
/// the space state lock until the fault record has been published.
pub(crate) async fn guard<T>(
    inner: &Inner,
    cell: &SpaceCell,
    r: Result<T, Error>,
) -> Result<T, Error> {
    if let Err(e) = &r
        && e.is_document_stop()
    {
        inner.document_wait(cell, Some(e));
    }
    if let Err(Error::Tamper(rep)) = &r
        && !cell.is_faulted()
    {
        fault_space(inner, cell, rep.clone()).await?;
    }
    r
}

/// Commit a batch that moves the verified tree. A caller can be dropped while
/// it waits. On the web the transaction still completes, so what is in memory
/// may be behind the store until the next holder of the space mutex looks.
pub(crate) async fn commit_tree(
    inner: &Inner,
    cell: &SpaceCell,
    b: WriteBatch,
) -> Result<(), Error> {
    cell.commit_open.set(true);
    let result = inner.db.commit(b).await;
    cell.commit_open.set(false);
    Ok(result?)
}

/// Called with the space mutex held. Continue from the store if nobody saw the
/// end of the last [`commit_tree`], instead of applying its records twice or
/// combining the old position with the new tree.
pub(crate) async fn settle_commit(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<(), Error> {
    if !cell.commit_open.get() {
        return Ok(());
    }
    if let Some(rec) = inner.db.get_rec(table::SPACE, &cell.id.0).await? {
        *cell.rec.borrow_mut() = rec;
    }
    st.tree = None;
    cell.rules_current.set(false);
    crate::tree::invalidate(cell);
    inner.outbox_counts_stale.set(true);
    cell.commit_open.set(false);
    Ok(())
}

/// Makes sure the verified tree is loaded (C-11.2). `None` if no epoch key is obtainable.
pub(crate) async fn ensure_tree(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<bool, Error> {
    cell.check_engine()?;
    settle_commit(inner, cell, st).await?;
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
    let before = cell.rec.borrow().seq;
    let r = async {
        crate::checkpoint::rules::refresh(inner, cell, st, false).await?;
        apply_inner(inner, cell, st, records).await
    }
    .await;
    if matches!(r, Ok(Applied::Done)) && cell.rec.borrow().seq > before {
        inner.document_wait(cell, None);
    }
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
            Some(Stop::AwaitingAppend) => return Ok(Applied::Stopped(Stop::AwaitingAppend)),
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
    let mut receipts = receipts::Receipts::default();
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
        if let Some(id) = v.displaced_intent {
            // A partial pull may have more writes by the restored device.
            // Re-sign only after verifying the rest, even after cancellation.
            cell.initial_log_covered.set(false);
            crate::outbox::displace(inner, &mut b, &s, id, v.batch.device_seq).await?;
        }
        let intents = match v.own_intent {
            Some(id) => {
                receipts::matching_intents(inner, &mut b, &s, v.batch.device_seq, id).await?
            }
            None => Vec::new(),
        };
        let mut conflicts = vec![false; intents.len()];
        let (mut member, mut offset) = (0, 0);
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
                receipts.events.push(event);
            }
            // The server acknowledges a signed batch, not its effect. A
            // concurrent promotion can hide a valid update in the old tree.
            // The engine may also reject a merge that exceeds its limits.
            let index = op.index as usize;
            while member < intents.len() && index >= offset + intents[member].ops.len() {
                offset += intents[member].ops.len();
                member += 1;
            }
            if let Some(intent) = intents.get(member)
                && let Some(local) = intent.ops.get(index - offset)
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
                conflicts[member] = true;
            }
            receipts::record_version(&mut b, &s, v.seq, op);
            if let Some(e) = &op.event {
                receipts.events.push(e.clone());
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
        for (intent, conflict) in intents.into_iter().zip(conflicts) {
            if conflict {
                receipts.retain(&mut b, s, intent, crate::outbox::WRITE_CONFLICT);
            } else {
                receipts.confirm(inner, &mut b, s, &intent, v.seq).await?;
            }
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
            receipts.events.push(Event::Conflict { space: s, node: n });
        }
    }
    tree.persist_dirty(&s, &mut b);
    rec.tree_last = tree.last_record();
    rec.pending_docs = tree.pending_docs();
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    if cell.rules_current.get() {
        crate::checkpoint::rules::mark(&mut b, &s, &rec);
    }
    commit_tree(inner, cell, b).await?;
    st.tree = Some(tree);
    for (v, _) in &group {
        if let Some(p) = &v.promotion {
            cell.recovered_mounts
                .borrow_mut()
                .insert(p.node, (p.mount, p.child));
        }
    }
    let seq = rec.seq;
    *cell.rec.borrow_mut() = rec;
    inner.live.committed(inner, s, &ctx.dev_seqs);
    crate::tree::invalidate(cell);
    let finished = receipts.finish(inner, s).await;
    inner.emit(Event::SpaceUpdated { space: s, seq });
    inner.wake(crate::inner::Wake::Outbox(s));
    finished
}

#[cfg(test)]
mod tests;
