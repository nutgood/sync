//! Rebuild a verified tree that another build folded (client.md C-12.5).
//!
//! The rules which decide whether a signed document update is valid can change
//! between builds, while the tree keeps the old verdicts. Such a tree differs
//! from a replay of its own log, so this device would object to its own
//! checkpoints. A small row names the rules and the exact tree they produced.

use super::{base_state, rebase};
use crate::error::Error;
use crate::events::Event;
use crate::host::WriteBatch;
use crate::inner::{Inner, SpaceCell, SpaceState, Wake};
use crate::store::{SpaceRecord, cbor_record, meta_key, put_rec, seq_key, table};
use crate::tree::VerifiedTree;
use fsync_proto::codec::from_slice;
use fsync_proto::ids::{ManifestId, SpaceId};
use fsync_proto::log::Batch;
use fsync_proto::op::OpPlain;

/// Raise this whenever a build can judge a document update, a document
/// snapshot or a new document history differently from the one before.
pub(crate) const DOCUMENT_RULES: u32 = 1;

/// Builds without this row ignore it. They still move the tree, so the row
/// counts only while it names the current position and base.
#[derive(Debug, PartialEq, Eq)]
struct Folded {
    seq: u64,
    base: Option<ManifestId>,
    rules: u32,
}
cbor_record!(Folded {
    seq: "seq",
    base: "base",
    rules: "rules"
});

impl Folded {
    fn of(rec: &SpaceRecord) -> Self {
        Folded {
            seq: rec.seq,
            base: rec.tree_base.map(|b| b.cp_id),
            rules: DOCUMENT_RULES,
        }
    }
}

pub(super) fn key(s: &SpaceId) -> Vec<u8> {
    [meta_key::DOCUMENT_RULES_PREFIX, &s.0].concat()
}

/// Belongs in the commit that moves the tree to `rec`.
pub(crate) fn mark(b: &mut WriteBatch, s: &SpaceId, rec: &SpaceRecord) {
    put_rec(b, table::META, key(s), &Folded::of(rec));
}

/// Whether this build's rules produced the stored tree.
pub(crate) async fn current(inner: &Inner, cell: &SpaceCell) -> Result<bool, Error> {
    if cell.rules_current.get() {
        return Ok(true);
    }
    let rec = cell.rec();
    let empty = rec.seq == 0 && rec.tree_base.is_none() && rec.tree_last.is_none();
    let current = empty
        || inner
            .db
            .get(table::META, &key(&cell.id))
            .await?
            .is_some_and(|row| from_slice::<Folded>(&row).ok() == Some(Folded::of(&rec)));
    cell.rules_current.set(current);
    Ok(current)
}

/// Called with the space mutex held, before the tree is extended, signed
/// against or sealed. A failure leaves the previous tree readable. Returns
/// `false` if this device no longer has what it takes to rebuild. It then
/// keeps its tree and must not write a checkpoint of it.
pub(crate) async fn refresh(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<bool, Error> {
    crate::log::settle_commit(inner, cell, st).await?;
    if current(inner, cell).await? {
        return Ok(true);
    }
    match rebuild(inner, cell, st).await {
        Ok(()) => {
            inner.checkpoint_wait(cell, None);
            Ok(true)
        }
        Err(e) if missing(&e) => {
            cell.rebuild_tried.set(Some(inner.now_ms()));
            Ok(false)
        }
        Err(e) => {
            inner.checkpoint_wait(cell, Some(&e));
            Err(e)
        }
    }
}

/// As [`refresh`] for served records. The space list and the retry timer
/// pull the whole space. A push in between must not repeat a stopped replay.
pub(crate) async fn before_records(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<(), Error> {
    crate::log::settle_commit(inner, cell, st).await?;
    if current(inner, cell).await? {
        return Ok(());
    }
    let now = inner.now_ms();
    if let Some(e) = cell.recent_checkpoint_stop(now) {
        return Err(e);
    }
    if cell
        .rebuild_tried
        .get()
        .is_some_and(|at| now.abs_diff(at) < crate::config::DOCUMENT_RETRY_MS)
    {
        return Ok(());
    }
    refresh(inner, cell, st).await.map(|_| ())
}

/// Neither a retry nor waiting brings these back.
pub(crate) fn missing(e: &Error) -> bool {
    matches!(
        e,
        Error::KeyUnavailable
            | Error::VersionGone
            | Error::NotFound
            | Error::Protocol(_)
            | Error::FaultyWriter(_)
            | Error::Server {
                code: fsync_proto::ErrorCode::NotFound,
                ..
            }
    )
}

/// The base stays. It is a checkpoint which this device verified or started
/// from, and its log may be gone. Everything after it is replayed, and the
/// result replaces the old tree in one commit.
async fn rebuild(inner: &Inner, cell: &SpaceCell, st: &mut SpaceState) -> Result<(), Error> {
    let rec = cell.rec();
    if !affected(inner, cell, &rec).await? {
        let mut b = WriteBatch::default();
        mark(&mut b, &cell.id, &rec);
        inner.db.commit(b).await?;
        cell.rules_current.set(true);
        return Ok(());
    }
    let state = base_state(inner, cell).await?;
    rebase(inner, cell, st, VerifiedTree { state }, rec.tree_base).await?;
    inner.emit(Event::SpaceUpdated {
        space: cell.id,
        seq: rec.seq,
    });
    inner.wake(Wake::Outbox(cell.id));
    Ok(())
}

/// Most spaces hold no documents. Reading their log once is enough. This also
/// finds a gap before the replay starts.
async fn affected(inner: &Inner, cell: &SpaceCell, rec: &SpaceRecord) -> Result<bool, Error> {
    let mut log = Retained::new(cell.id, rec.tree_base.map_or(0, |b| b.seq), rec.seq);
    let mut found = false;
    while let Some(rows) = log.next(inner).await? {
        for (seq, batch) in rows {
            let epoch = batch.ops.first().map_or(0, |op| op.epoch);
            found = found
                || batch
                    .ops
                    .iter()
                    .any(|op| matches!(op.plain, OpPlain::Doc | OpPlain::Snapshot(_)))
                || crate::document::history::boundary(cell, seq, epoch).is_some();
        }
    }
    Ok(found)
}

/// The verified log `(from, to]` in table `batch_log`, a bounded page at a
/// time. The history after a base can be as long as the space.
pub(super) struct Retained {
    space: SpaceId,
    at: u64,
    to: u64,
}

impl Retained {
    pub(super) fn new(space: SpaceId, from: u64, to: u64) -> Self {
        Retained {
            space,
            at: from,
            to,
        }
    }

    pub(super) async fn next(&mut self, inner: &Inner) -> Result<Option<Vec<(u64, Batch)>>, Error> {
        if self.at >= self.to {
            return Ok(None);
        }
        let rows = inner
            .db
            .scan(
                table::BATCH_LOG,
                &seq_key(&self.space, self.at + 1),
                Some(&seq_key(&self.space, self.to.saturating_add(1))),
                64,
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (k, raw) in rows {
            let corrupt = |e: &dyn std::fmt::Display| {
                Error::Store(crate::host::StoreError::Corrupt(format!("batch_log: {e}")))
            };
            if k != seq_key(&self.space, self.at + 1) {
                return Err(self.gap());
            }
            let (seq, _, b) = fsync_proto::log::split_log_record(&raw).map_err(|e| corrupt(&e))?;
            out.push((seq, from_slice(b).map_err(|e| corrupt(&e))?));
            self.at += 1;
        }
        if out.is_empty() {
            return Err(self.gap());
        }
        Ok(Some(out))
    }

    fn gap(&self) -> Error {
        Error::Protocol(format!(
            "batch_log does not hold ({}, {}]",
            self.at, self.to
        ))
    }
}
