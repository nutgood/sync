//! Verified document folding shared by ordinary log verification, checkpoint
//! replay and scratch verification. Updates are staged only for applied ops.
use std::collections::BTreeMap;

use fsync_document::Replica;
use fsync_proto::op::{DOC_ENGINE, OpKind, PayloadBody, unpad_payload};
use fsync_tree::{Input, NoEffect, OpPos, Outcome, TreeState, kind};

use super::{Frontier, snapshot};
use crate::inner::{Inner, SpaceCell};
use crate::tree::{ClientPages, terr};
use crate::{DeviceId, Error, Event, NodeId, SpaceId, WriteBatch};

#[derive(Default)]
pub(crate) struct Fold {
    changed: BTreeMap<NodeId, Replica>,
    archives: WriteBatch,
    epoch: u32,
    /// What this device had written to a document whose content was copied
    /// into a new history. The copy no longer names those operations.
    copied: BTreeMap<NodeId, Frontier>,
}

impl Fold {
    /// The replica this fold produced, if it changed the document.
    pub(super) fn replica(&self, node: NodeId) -> Option<&Replica> {
        self.changed.get(&node)
    }

    pub(super) fn copied(&self, node: NodeId) -> Option<&Frontier> {
        self.copied.get(&node)
    }

    pub(super) fn archives(&self) -> &WriteBatch {
        &self.archives
    }

    /// Persist once per document, in the same commit as the tree and log.
    pub(crate) fn persist(self, batch: &mut WriteBatch, space: SpaceId) {
        batch.extend(self.archives);
        for (id, replica) in self.changed {
            snapshot::persist(batch, space, id, &replica);
        }
    }

    /// This runs on live verification and on checkpoint scratch trees. The
    /// signed anchor identifies exactly one boundary, even on group replay.
    pub(crate) async fn before_batch(
        &mut self,
        inner: &Inner,
        cell: &SpaceCell,
        state: &mut TreeState<ClientPages>,
        seq: u64,
        epoch: u32,
    ) -> Result<(), Error> {
        self.epoch = epoch;
        let Some(cut) = super::history::boundary(cell, seq, epoch) else {
            return Ok(());
        };
        let mut after = None;
        loop {
            let page = state.records(after, 256).await.map_err(terr)?;
            if page.is_empty() {
                return Ok(());
            }
            for (id, record) in page {
                after = Some(id);
                if !super::history::needs_cut(&record) {
                    continue;
                }
                let live = state.path(id).await.map_err(terr)?.is_some();
                let previous = if let Some(r) = self.changed.remove(&id) {
                    r
                } else if let Some(doc) = &record.doc {
                    snapshot::verified(inner, cell, id, doc).await?.0
                } else {
                    Replica::default()
                };
                cut.archive(&mut self.archives, id, &record, &previous, live);
                let replacement = if live && record.doc.is_some() {
                    if let Ok(me) = inner.ready_identity() {
                        self.copied
                            .entry(id)
                            .or_default()
                            .extend(previous.frontier_of(me.device_id()));
                    }
                    cut.copy(id, &previous)?
                } else {
                    Replica::default()
                };
                state
                    .restart_document(
                        id,
                        seq,
                        (live && record.doc.is_some()).then(|| replacement.state_hash()),
                    )
                    .await
                    .map_err(terr)?;
                self.changed.insert(id, replacement);
            }
        }
    }

    pub(crate) async fn apply(
        &mut self,
        inner: &Inner,
        cell: &SpaceCell,
        state: &mut TreeState<ClientPages>,
        pos: OpPos,
        device: DeviceId,
        input: Input,
    ) -> Result<(Outcome, Option<Event>), Error> {
        let outcome = match input {
            Input::Doc(d) if d.engine == DOC_ENGINE && d.engine_version <= 1 => {
                let node = d.node;
                let Some(record) = state.record(node).await.map_err(terr)?.filter(|r| {
                    r.kind == kind::DOCUMENT
                        && r.doc.as_ref().is_none_or(|ds| ds.engine == d.engine)
                }) else {
                    // Let the reducer classify a missing target or engine mismatch.
                    let outcome = state.apply(pos, Input::Doc(d)).await.map_err(terr)?;
                    return Ok((outcome, None));
                };
                let Ok((header, PayloadBody::Doc(data))) = unpad_payload(&d.payload, OpKind::Doc)
                else {
                    return invalid(state, cell.id, pos, "Malformed document update").await;
                };
                if header.doc_id != Some(node) || header.engine_version != d.engine_version {
                    return invalid(state, cell.id, pos, "Mismatched document update").await;
                }
                let fetched;
                let current = match self.changed.get(&node) {
                    Some(r) => r,
                    None => {
                        fetched = match &record.doc {
                            Some(doc) => snapshot::verified(inner, cell, node, doc).await?.0,
                            None => Replica::default(),
                        };
                        &fetched
                    }
                };
                let Some(next) = super::judge(current, device, &data)? else {
                    return invalid(
                        state,
                        cell.id,
                        pos,
                        "Invalid document update or peer history",
                    )
                    .await;
                };
                let outcome = state
                    .apply_document(pos, d, next.state_hash())
                    .await
                    .map_err(terr)?;
                if outcome == Outcome::Applied {
                    self.changed.insert(node, next);
                }
                outcome
            }
            Input::Snapshot(s) => {
                // Drop stale proposals via the ordinary reducer before doing any
                // fetch. An applied snapshot must be decryptable and complete.
                let mut trial = state.fork();
                if trial
                    .apply(pos, Input::Snapshot(s.clone()))
                    .await
                    .map_err(terr)?
                    == Outcome::Applied
                {
                    let Some(replica) = snapshot::open(inner, cell, &s).await? else {
                        return invalid(state, cell.id, pos, "Invalid document snapshot").await;
                    };
                    self.changed.entry(s.node).or_insert(replica);
                }
                // A fork has an empty dirty-key set. Reapply on the real tree
                // so earlier writes from this group are persisted as well.
                state.apply(pos, Input::Snapshot(s)).await.map_err(terr)?
            }
            Input::Version(moved) if moved.kind == fsync_tree::HeadKind::Moved => {
                let outcome = state
                    .apply(pos, Input::Version(moved.clone()))
                    .await
                    .map_err(terr)?;
                if outcome == Outcome::Applied {
                    super::history::promotion(
                        &mut self.archives,
                        inner,
                        cell,
                        state,
                        &moved,
                        self.epoch,
                        self.changed.get(&moved.node),
                    )
                    .await?;
                }
                outcome
            }
            other => state.apply(pos, other).await.map_err(terr)?,
        };
        Ok((outcome, None))
    }
}

async fn invalid(
    state: &mut TreeState<ClientPages>,
    space: SpaceId,
    pos: OpPos,
    reason: &str,
) -> Result<(Outcome, Option<Event>), Error> {
    let outcome = state
        .apply(pos, Input::Invalid(NoEffect::Malformed))
        .await
        .map_err(terr)?;
    Ok((
        outcome,
        Some(Event::FaultyOp {
            space,
            seq: pos.seq,
            index: pos.idx,
            reason: reason.into(),
        }),
    ))
}
