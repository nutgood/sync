//! Retention (server.md S-9.6; spec 8.5).
//!
//! The server enforces retention using only `plain` fields, log positions and commit
//! times (the `version` records written by the batch commit, S-9.2 step 12).
//!
//! Entry points for other components:
//! - [`prune_node_versions_none`]: the `versions: none` pruning of S-9.2 step 12 (and the
//!   deferred pruning at the end of a `KeyringAppend`, S-9.3 step 9);
//! - [`space_retention`]: the effective policy of a space (S-9.12.4);
//! - [`Pass`]: the worker's evaluation of one space (S-9.6.4), page by page;
//! - [`touch`] and [`plan_changed`]: what makes the worker visit a space.
//!
//! Between those events a space's versions change only when one ages into the next phase
//! or out of the trash. [`next_removal`] computes that time exactly, so an unchanged
//! space is not visited before it, and never again if there is none.

use std::collections::BTreeMap;

use fsync_proto::api::{Keep, NoneKeyword, Retention, RetentionVersions, VersionRule};

use crate::clock::{DAY, Ms};
use crate::domain::manifests::unref_manifest;
use crate::domain::usage::{plan_of, policy};
use crate::nsmanifest::effective_retention;
use crate::state::AppState;
use crate::store::deadlines::wake::{self, Queue};
use crate::store::tables::{self, RetentionCursorRow, SpaceRow, VersionRow};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, WriteTx};

/// Records per retention transaction (S-9.6.4); a node is never split.
pub const RETENTION_PAGE: usize = 1_000;

/// One version record of a node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeRecord {
    pub seq: u64,
    pub op: u16,
    pub row: VersionRow,
}

/// `{versions: "none", trash_days: 0}`.
pub fn versions_none() -> Retention {
    Retention {
        versions: RetentionVersions::None(NoneKeyword::None),
        trash_days: 0,
    }
}

/// Whether the policy keeps no versions.
pub fn is_versions_none(r: &Retention) -> bool {
    matches!(r.versions, RetentionVersions::None(_))
}

/// Days since the epoch → (year, month 1-12) (proleptic Gregorian, UTC).
pub fn year_month(ms: Ms) -> (i64, u32) {
    let z = ms.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m)
}

/// The phase covering `age` (S-9.6.2): phase i covers `[start_i, start_i + for_days_i ·
/// DAY)`; `None` when older than the end of the last bounded phase.
pub fn phase_of(age: Ms, rules: &[VersionRule]) -> Option<usize> {
    let age = i128::from(age.max(0));
    let mut start: i128 = 0;
    for (i, r) in rules.iter().enumerate() {
        match r.for_days {
            None => return Some(i),
            Some(d) => {
                let end = start + i128::from(d) * i128::from(DAY);
                if age < end {
                    return Some(i);
                }
                start = end;
            }
        }
    }
    None
}

/// Deterministic evaluation of one node (S-9.6.2). Returns the indices (into
/// `records`) of the records to remove.
///
/// - Heads are the records not superseded; the node is deleted when every head is a
///   `tombstone` (`moved` heads follow the version policy, spec 8.5).
/// - A deleted node past its trash period (`trash_days`, 0 with `versions: none`) loses
///   every record.
/// - Otherwise only non-heads are removed: all of them with `versions: none`; per phase
///   with rules (`all` keeps all, `daily`/`monthly` keep the greatest `(seq, op)` per UTC
///   day/month), and everything older than the last bounded phase.
/// - A head, or a node's only remaining version, is never removed unless the node is
///   deleted (spec 8.5 MUST).
pub fn evaluate_node(records: &[NodeRecord], r: &Retention, now: Ms) -> Vec<usize> {
    let heads: Vec<usize> = (0..records.len())
        .filter(|&i| !records[i].row.superseded)
        .collect();
    let none = is_versions_none(r);
    let deleted = !heads.is_empty() && heads.iter().all(|&i| records[i].row.kind == "tombstone");
    if deleted {
        let newest = heads
            .iter()
            .map(|&i| records[i].row.committed_ms)
            .max()
            .unwrap_or(0);
        let trash = if none { 0 } else { i64::from(r.trash_days) };
        if i128::from(now) >= i128::from(newest) + i128::from(trash) * i128::from(DAY) {
            return (0..records.len()).collect();
        }
    }
    // Without any head (never produced by the commit path), protect the newest record so
    // the node keeps a version.
    let protected: Option<usize> = if heads.is_empty() {
        (0..records.len()).max_by_key(|&i| (records[i].seq, records[i].op))
    } else {
        None
    };
    let candidates: Vec<usize> = (0..records.len())
        .filter(|&i| records[i].row.superseded && Some(i) != protected)
        .collect();
    let rules = match &r.versions {
        RetentionVersions::None(_) => return candidates,
        RetentionVersions::Rules(rules) => rules,
    };
    // Group key → (best (seq, op), index).
    let mut best: BTreeMap<(usize, i64), ((u64, u16), usize)> = BTreeMap::new();
    let mut remove = Vec::new();
    let mut grouped = Vec::new();
    for &i in &candidates {
        let rec = &records[i];
        let age = now.saturating_sub(rec.row.committed_ms);
        let Some(phase) = phase_of(age, rules) else {
            remove.push(i);
            continue;
        };
        let group = match rules[phase].keep {
            Keep::All => continue,
            Keep::Daily => rec.row.committed_ms.div_euclid(DAY),
            Keep::Monthly => {
                let (y, m) = year_month(rec.row.committed_ms);
                y * 12 + i64::from(m)
            }
        };
        grouped.push(((phase, group), i));
        let e = best.entry((phase, group)).or_insert(((rec.seq, rec.op), i));
        if (rec.seq, rec.op) > e.0 {
            *e = ((rec.seq, rec.op), i);
        }
    }
    for (g, i) in grouped {
        if best.get(&g).map(|b| b.1) != Some(i) {
            remove.push(i);
        }
    }
    remove.sort_unstable();
    remove
}

/// When [`evaluate_node`] first selects something from `records`, given that it selects
/// nothing at `now` and nothing is written in the meantime.
///
/// Versions only become removable by entering a phase (or leaving the last one). The
/// calendar group of a record never changes and older records enter each phase first. So
/// a record entering a grouped phase causes a removal exactly when the record before it
/// is of the same day or month, and has not moved on to a later phase itself.
pub fn next_removal(records: &[NodeRecord], r: &Retention, now: Ms) -> Option<Ms> {
    let mut next: Option<i128> = None;
    let mut found = |at: i128| next = Some(next.map_or(at, |n| n.min(at)));
    let mut heads = records.iter().filter(|r| !r.row.superseded).peekable();
    if heads.peek().is_some() && heads.clone().all(|h| h.row.kind == "tombstone") {
        let newest = heads.map(|h| h.row.committed_ms).max().unwrap_or(0);
        let trash = if is_versions_none(r) { 0 } else { r.trash_days };
        found(i128::from(newest) + i128::from(trash) * i128::from(DAY));
    }
    if let RetentionVersions::Rules(rules) = &r.versions {
        let mut times: Vec<Ms> = records
            .iter()
            .filter(|r| r.row.superseded)
            .map(|r| r.row.committed_ms)
            .collect();
        times.sort_unstable();
        for (i, &at) in times.iter().enumerate() {
            let before = i.checked_sub(1).map(|i| times[i]);
            let mut start: i128 = 0;
            for rule in rules {
                let Some(days) = rule.for_days else { break };
                start += i128::from(days) * i128::from(DAY);
                let enters = i128::from(at) + start;
                if enters <= i128::from(now) {
                    continue;
                }
                let phase = |committed: Ms| {
                    let age = enters - i128::from(committed);
                    phase_of(Ms::try_from(age).unwrap_or(Ms::MAX), rules)
                };
                let entered = phase(at);
                let removes = match entered.map(|p| rules[p].keep) {
                    None => true,
                    Some(Keep::All) => false,
                    Some(Keep::Daily) => before.is_some_and(|b| {
                        b.div_euclid(DAY) == at.div_euclid(DAY) && phase(b) == entered
                    }),
                    Some(Keep::Monthly) => before
                        .is_some_and(|b| year_month(b) == year_month(at) && phase(b) == entered),
                };
                if removes {
                    found(enters);
                    break;
                }
            }
        }
    }
    // Beyond the range of the clock is never.
    next.and_then(|at| Ms::try_from(at.max(i128::from(now) + 1)).ok())
}

/// The effective retention of a space (S-9.12.4): owner's plan → instance → verified
/// manifest → protocol default; a verified manifest's `versions: none` is final.
pub fn space_retention(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    space: &SpaceRow,
    now: Ms,
) -> Result<Retention, StoreError> {
    let p = policy(&state.metering, tx, &space.namespace, now)?;
    let acct = tables::account::T.get(tx, &tables::account::key(&space.owner))?;
    let plan = acct.as_ref().and_then(|a| plan_of(&state.cfg, a));
    Ok(effective_retention(&state.cfg, plan, &p))
}

fn node_prefix(space: &[u8; 16], node_tag: &[u8; 32]) -> Vec<u8> {
    let mut k = tables::version::key(space, node_tag, 0, 0);
    k.truncate(48);
    k
}

/// Every record of one node, ordered by `(seq, op)`.
pub fn node_records(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    node_tag: &[u8; 32],
) -> Result<Vec<NodeRecord>, StoreError> {
    let prefix = node_prefix(space, node_tag);
    let mut out = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::version::T.scan(tx, r, RETENTION_PAGE, Dir::Asc)?;
        for (k, row) in &rows {
            let key = tables::version::decode_key(k)?;
            out.push(NodeRecord {
                seq: key.seq,
                op: key.op,
                row: row.clone(),
            });
        }
        if rows.len() < RETENTION_PAGE {
            return Ok(out);
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
}

/// `remove_record` (S-9.6.3): deletes `version[...]` and its `version_id[...]` row, and
/// releases its manifest reference (`unref_manifest`). Other records' superseded flags
/// are unchanged (removal never creates heads).
pub fn remove_record(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    node_tag: &[u8; 32],
    rec: &NodeRecord,
    now: Ms,
) -> Result<(), StoreError> {
    tables::version::T.delete(tx, &tables::version::key(space, node_tag, rec.seq, rec.op))?;
    let vk = tables::version_id::key(space, node_tag, &rec.row.version_id);
    if tables::version_id::T
        .get(tx, &vk)?
        .is_some_and(|v| v.seq == rec.seq && v.op == rec.op)
    {
        tables::version_id::T.delete(tx, &vk)?;
    }
    if let Some(m) = &rec.row.manifest_id {
        unref_manifest(tx, owner, space, m, now)?;
    }
    for attachment in &rec.row.derivatives {
        unref_manifest(tx, owner, space, &attachment.manifest_id, now)?;
    }
    Ok(())
}

/// Evaluates one node under `r` and removes what it selects; returns the number removed.
pub fn prune_node(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    node_tag: &[u8; 32],
    r: &Retention,
    now: Ms,
) -> Result<u64, StoreError> {
    let records = node_records(tx, space, node_tag)?;
    let remove = evaluate_node(&records, r, now);
    for &i in &remove {
        remove_record(tx, owner, space, node_tag, &records[i], now)?;
    }
    Ok(remove.len() as u64)
}

/// S-9.2 step 12 `versions: none` (spec 8.5 "A superseded version is then removed as soon
/// as its successor commits, and a deleted node is removed at once with no trash"):
/// removes every superseded record of the node, or every record when all heads are
/// tombstones. Call in the commit transaction after the batch's version records were
/// written, when [`space_retention`] [`is_versions_none`].
pub fn prune_node_versions_none(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    node_tag: &[u8; 32],
    now: Ms,
) -> Result<u64, StoreError> {
    prune_node(tx, owner, space, node_tag, &versions_none(), now)
}

/// Evaluate the space in the next worker pass. Whatever supersedes a version or deletes
/// a node calls this in the same transaction. Nothing else a commit does can make a
/// record removable.
pub fn touch(
    tx: &mut (impl WriteTx + ?Sized),
    space: &[u8; 16],
    now: Ms,
) -> Result<(), StoreError> {
    wake::touch(tx, Queue::Retention, space, now)
}

/// Whether the record alone suggests that its node may lose records some day. A node
/// without such a record keeps everything under any policy.
pub fn prunable(row: &VersionRow) -> bool {
    row.superseded || row.kind == "tombstone"
}

/// Call after changing `account.plan`, in the same transaction. The next worker pass
/// finds the account's spaces to which the new retention applies.
pub fn plan_changed(
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    now: Ms,
) -> Result<(), StoreError> {
    wake::restart(tx, Queue::Owner, account, now)
}

/// One page of whole nodes.
struct Page {
    nodes: Vec<([u8; 32], Vec<NodeRecord>)>,
    /// Last key read. Absent on the final page.
    after: Option<Vec<u8>>,
}

/// At most [`RETENTION_PAGE`] records after `after`, extended to the end of the last node.
fn read_page(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    after: &[u8],
) -> Result<Page, StoreError> {
    let prefix = tables::version::prefix1(space);
    let mut buf = Vec::new();
    let mut r = KeyRange::prefix(&prefix, &mut buf);
    if !after.is_empty() {
        r = r.with_start(std::ops::Bound::Excluded(after));
    }
    let mut rows = tables::version::T.scan(tx, r, RETENTION_PAGE, Dir::Asc)?;
    let more = rows.len() == RETENTION_PAGE;
    let mut nodes: Vec<([u8; 32], Vec<NodeRecord>)> = Vec::new();
    let mut last = None;
    loop {
        let full = rows.len() == RETENTION_PAGE;
        for (k, row) in std::mem::take(&mut rows) {
            let key = tables::version::decode_key(&k)?;
            let rec = NodeRecord {
                seq: key.seq,
                op: key.op,
                row,
            };
            match nodes.last_mut() {
                Some((node, records)) if *node == key.node_tag => records.push(rec),
                _ => nodes.push((key.node_tag, vec![rec])),
            }
            last = Some(k);
        }
        let (true, Some((node, _)), Some(k)) = (full, nodes.last(), &last) else {
            break;
        };
        // Never evaluate part of a node.
        let prefix = node_prefix(space, node);
        let mut buf = Vec::new();
        let r = KeyRange::prefix(&prefix, &mut buf).with_start(std::ops::Bound::Excluded(k));
        rows = tables::version::T.scan(tx, r, RETENTION_PAGE, Dir::Asc)?;
    }
    Ok(Page {
        nodes,
        after: last.filter(|_| more),
    })
}

fn policy_digest(r: &Retention) -> Result<Vec<u8>, StoreError> {
    let bytes = serde_json::to_vec(r).map_err(|e| StoreError::Backend(e.to_string()))?;
    Ok(blake3::hash(&bytes).as_bytes().to_vec())
}

/// The inputs of a pass other than the version records. Unchanged from the first page to
/// the last, they prove that no record was added behind the cursor and that every node
/// was measured by the same policy.
struct Inputs {
    space: SpaceRow,
    policy: Retention,
    digest: Vec<u8>,
    seq: u64,
}

impl Inputs {
    /// `None` when the space is gone or closed.
    fn read(
        state: &AppState,
        tx: &mut (impl ReadTx + ?Sized),
        id: &[u8; 16],
        now: Ms,
    ) -> Result<Option<Inputs>, StoreError> {
        let Some(space) = tables::space::T
            .get(tx, &tables::space::key(id))?
            .filter(|s| s.status == "active")
        else {
            return Ok(None);
        };
        let policy = space_retention(state, tx, &space, now)?;
        // Every commit advances the head in the transaction adding its versions.
        let seq = tables::space_head::T
            .get(tx, &tables::space_head::key(id))?
            .map_or(0, |h| h.seq);
        Ok(Some(Inputs {
            digest: policy_digest(&policy)?,
            space,
            policy,
            seq,
        }))
    }

    fn start(&self, now: Ms) -> RetentionCursorRow {
        RetentionCursorRow {
            after: Vec::new(),
            pass_started_ms: now,
            seq: Some(self.seq),
            policy: self.digest.clone(),
            next_ms: None,
        }
    }
}

/// A pass over one space (S-9.6.4), held by the worker between transactions.
#[derive(Clone, Debug)]
pub struct Pass {
    task: wake::Task,
    space: [u8; 16],
    /// Progress so far. `None` before the first page.
    cursor: Option<RetentionCursorRow>,
}

/// What to do after one page.
#[derive(Clone, Debug)]
pub enum Step {
    /// The page has records to remove, see [`Pass::prune`].
    Prune(Pass),
    /// Nothing to remove up to here.
    Continue(Pass),
    /// Every page was evaluated, see [`Pass::finish`].
    Finish(Pass),
    /// The pass is over, or belongs to another process now.
    Done,
}

impl Pass {
    pub(crate) fn new(task: wake::Task) -> Result<Pass, StoreError> {
        let space =
            task.row.as_slice().try_into().map_err(|_| {
                StoreError::corrupt(crate::store::Table::Due, "expected a space id")
            })?;
        Ok(Pass {
            task,
            space,
            cursor: None,
        })
    }

    /// Continue the given progress, or that of an interrupted pass, if it still applies.
    fn resume(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        inputs: &Inputs,
        now: Ms,
    ) -> Result<RetentionCursorRow, StoreError> {
        let cursor = match &self.cursor {
            Some(c) => Some(c.clone()),
            None => {
                tables::retention_cursor::T.get(tx, &tables::retention_cursor::key(&self.space))?
            }
        };
        Ok(cursor
            .filter(|c| c.seq.is_some() && c.policy == inputs.digest)
            .unwrap_or_else(|| inputs.start(now)))
    }

    fn at(self, cursor: RetentionCursorRow) -> Pass {
        Pass {
            cursor: Some(cursor),
            ..self
        }
    }

    /// Evaluates the next page without changing anything. Most visits find nothing to
    /// remove, and then need a single write at the end.
    pub fn inspect(
        self,
        state: &AppState,
        tx: &mut (impl ReadTx + ?Sized),
        now: Ms,
    ) -> Result<Step, StoreError> {
        if !self.task.current(tx)? {
            return Ok(Step::Done);
        }
        let Some(inputs) = Inputs::read(state, tx, &self.space, now)? else {
            return Ok(Step::Finish(self));
        };
        let mut cursor = self.resume(tx, &inputs, now)?;
        let page = read_page(tx, &self.space, &cursor.after)?;
        for (_, records) in &page.nodes {
            if !evaluate_node(records, &inputs.policy, now).is_empty() {
                return Ok(Step::Prune(self.at(cursor)));
            }
            let next = next_removal(records, &inputs.policy, now);
            cursor.next_ms = cursor.next_ms.into_iter().chain(next).min();
        }
        Ok(match page.after {
            Some(after) => {
                cursor.after = after;
                Step::Continue(self.at(cursor))
            }
            None => Step::Finish(self.at(cursor)),
        })
    }

    /// Evaluates the same page again and removes what it selects, all in one
    /// transaction. Returns the number removed.
    pub fn prune(
        self,
        state: &AppState,
        tx: &mut (impl WriteTx + ?Sized),
        now: Ms,
    ) -> Result<(u64, Step), StoreError> {
        if !self.task.current(tx)? {
            return Ok((0, Step::Done));
        }
        let Some(inputs) = Inputs::read(state, tx, &self.space, now)? else {
            return Ok((0, Step::Finish(self)));
        };
        let mut cursor = self.resume(tx, &inputs, now)?;
        let page = read_page(tx, &self.space, &cursor.after)?;
        let mut removed = 0;
        for (node, mut records) in page.nodes {
            // Ascending, see `evaluate_node`.
            for i in evaluate_node(&records, &inputs.policy, now)
                .into_iter()
                .rev()
            {
                let rec = records.remove(i);
                remove_record(tx, &inputs.space.owner, &self.space, &node, &rec, now)?;
                removed += 1;
            }
            let next = next_removal(&records, &inputs.policy, now);
            cursor.next_ms = cursor.next_ms.into_iter().chain(next).min();
        }
        let Some(after) = page.after else {
            self.at(cursor).finish(state, tx, now)?;
            return Ok((removed, Step::Done));
        };
        cursor.after = after;
        let pass = self.at(cursor);
        pass.save(tx)?;
        Ok((removed, Step::Continue(pass)))
    }

    /// Lets another process continue from here.
    pub fn save(&self, tx: &mut (impl WriteTx + ?Sized)) -> Result<(), StoreError> {
        match &self.cursor {
            Some(c) if self.task.current(tx)? => {
                tables::retention_cursor::T.put(tx, &tables::retention_cursor::key(&self.space), c)
            }
            _ => Ok(()),
        }
    }

    /// Schedules the next visit, or none. A commit or policy change during the pass may
    /// concern pages it had already read. Visit those again in the next run.
    pub fn finish(
        &self,
        state: &AppState,
        tx: &mut (impl WriteTx + ?Sized),
        now: Ms,
    ) -> Result<(), StoreError> {
        if !self.task.current(tx)? {
            return Ok(());
        }
        let next = match (Inputs::read(state, tx, &self.space, now)?, &self.cursor) {
            (None, _) => None,
            (Some(i), Some(c)) if c.seq == Some(i.seq) && c.policy == i.digest => c.next_ms,
            _ => Some(now),
        };
        tables::retention_cursor::T.delete(tx, &tables::retention_cursor::key(&self.space))?;
        wake::settle(tx, Queue::Retention, &self.space, next)
    }
}

/// When the space needs its next visit, according to its first page. Larger spaces with
/// anything prunable are always worth a full pass.
pub fn next_visit(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    now: Ms,
) -> Result<Option<Ms>, StoreError> {
    let Some(inputs) = Inputs::read(state, tx, space, now)? else {
        return Ok(None);
    };
    let page = read_page(tx, space, &[])?;
    if page.after.is_some() {
        return Ok(Some(now));
    }
    let mut next = None;
    for (_, records) in &page.nodes {
        if !evaluate_node(records, &inputs.policy, now).is_empty() {
            return Ok(Some(now));
        }
        next = next
            .into_iter()
            .chain(next_removal(records, &inputs.policy, now))
            .min();
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(seq: u64, kind: &str, committed_ms: Ms, superseded: bool) -> NodeRecord {
        NodeRecord {
            seq,
            op: 0,
            row: VersionRow {
                derivatives: vec![],
                author: None,
                kind: kind.into(),
                version_id: [seq as u8; 32],
                parents: vec![],
                manifest_id: Some([seq as u8; 32]),
                committed_ms,
                superseded,
            },
        }
    }

    const T0: Ms = 1_780_000_000_000; // 2026-05-28

    /// spec 8.5 / S-9.6.2: the protocol default keeps every version for 30 days.
    #[test]
    fn default_keeps_all_for_30_days() {
        let r = Retention::default();
        let recs: Vec<_> = (0..10)
            .map(|i| rec(i + 1, "version", T0 + i as i64 * 3_600_000, i < 9))
            .collect();
        assert!(evaluate_node(&recs, &r, T0 + 29 * DAY).is_empty());
    }

    /// spec 8.5 / S-9.6.2: then one per day for a year (the greatest (seq, op) per UTC
    /// day), then one per month.
    #[test]
    fn default_daily_then_monthly() {
        let r = Retention::default();
        // Four superseded versions on one day, plus the head later.
        let day = T0 - T0.rem_euclid(DAY);
        let mut recs: Vec<_> = (0..4)
            .map(|i| rec(i + 1, "version", day + i as i64 * 3_600_000, true))
            .collect();
        recs.push(rec(5, "version", day + 3 * DAY, false));
        let now = day + 40 * DAY;
        assert_eq!(evaluate_node(&recs, &r, now), vec![0, 1, 2]);
        // Monthly phase (> 395 days): versions in two different months keep one each.
        let mut recs = vec![
            rec(1, "version", day, true),
            rec(2, "version", day + DAY, true),
            rec(3, "version", day + 40 * DAY, true),
            rec(4, "version", day + 41 * DAY, true),
            rec(5, "version", day + 500 * DAY, false),
        ];
        let now = day + 480 * DAY;
        let got = evaluate_node(&recs, &r, now);
        // Whatever month boundaries fall where, one record per (phase, month) survives.
        assert!(got.len() >= 2 && got.len() <= 3, "{got:?}");
        assert!(!got.contains(&4), "the head is never removed");
        recs.truncate(1);
        recs[0].row.superseded = false;
        assert!(evaluate_node(&recs, &r, now + 10_000 * DAY).is_empty());
    }

    /// S-9.6.2: records older than the end of the last bounded phase are removed; heads
    /// are never removed (spec 8.5 MUST).
    #[test]
    fn bounded_rules_expire_old_versions() {
        let r = Retention {
            versions: RetentionVersions::Rules(vec![VersionRule {
                keep: Keep::All,
                for_days: Some(10),
            }]),
            trash_days: 5,
        };
        let recs = vec![
            rec(1, "version", T0, true),
            rec(2, "version", T0 + 5 * DAY, true),
            rec(3, "version", T0 + 6 * DAY, false),
        ];
        assert!(evaluate_node(&recs, &r, T0 + 9 * DAY).is_empty());
        assert_eq!(evaluate_node(&recs, &r, T0 + 10 * DAY), vec![0]);
        assert_eq!(evaluate_node(&recs, &r, T0 + 1000 * DAY), vec![0, 1]);
    }

    /// spec 8.5: deleted nodes stay in the trash for `trash_days`, then go entirely;
    /// moved nodes follow the version policy, not the trash rule.
    #[test]
    fn trash_and_moved() {
        let r = Retention::default();
        let recs = vec![
            rec(1, "version", T0, true),
            rec(2, "tombstone", T0 + DAY, false),
        ];
        assert!(evaluate_node(&recs, &r, T0 + 30 * DAY).is_empty());
        assert_eq!(evaluate_node(&recs, &r, T0 + 31 * DAY), vec![0, 1]);
        let moved = vec![
            rec(1, "version", T0, true),
            rec(2, "moved", T0 + DAY, false),
        ];
        assert!(evaluate_node(&moved, &r, T0 + 31 * DAY).is_empty());
        // A node with a tombstone head and a live head (conflict) is not deleted.
        let mixed = vec![
            rec(1, "version", T0, false),
            rec(2, "tombstone", T0 + DAY, false),
        ];
        assert!(evaluate_node(&mixed, &r, T0 + 1000 * DAY).is_empty());
    }

    /// spec 8.5 "No versions": superseded versions go at once, a deleted node at once
    /// with no trash (whatever `trash_days` says).
    #[test]
    fn versions_none_policy() {
        let mut r = versions_none();
        r.trash_days = 30;
        let recs = vec![
            rec(1, "version", T0, true),
            rec(2, "version", T0 + 1, true),
            rec(3, "version", T0 + 2, false),
        ];
        assert_eq!(evaluate_node(&recs, &r, T0 + 2), vec![0, 1]);
        let del = vec![
            rec(1, "version", T0, true),
            rec(2, "tombstone", T0 + 2, false),
        ];
        assert_eq!(evaluate_node(&del, &r, T0 + 2), vec![0, 1]);
        // Only version: never removed.
        let one = vec![rec(1, "version", T0, false)];
        assert!(evaluate_node(&one, &r, T0 + 100 * DAY).is_empty());
    }

    /// Adversarial: no heads at all (never produced by commits) keeps the newest record;
    /// future commit times and huge `for_days` neither panic nor remove.
    #[test]
    fn adversarial_inputs() {
        let r = versions_none();
        let recs = vec![rec(1, "version", T0, true), rec(2, "version", T0, true)];
        assert_eq!(evaluate_node(&recs, &r, T0), vec![0]);
        let big = Retention {
            versions: RetentionVersions::Rules(vec![
                VersionRule {
                    keep: Keep::Daily,
                    for_days: Some(u32::MAX),
                },
                VersionRule {
                    keep: Keep::Monthly,
                    for_days: Some(u32::MAX),
                },
            ]),
            trash_days: u32::MAX,
        };
        let recs = vec![
            rec(1, "version", i64::MAX, true),
            rec(2, "tombstone", i64::MAX, false),
        ];
        assert!(evaluate_node(&recs, &big, 0).is_empty());
        assert!(evaluate_node(&[], &big, T0).is_empty());
        assert_eq!(phase_of(-5, &[]), None);
    }

    /// `next_removal` is the first time `evaluate_node` selects anything, for random
    /// histories and policies including empty, repeated and unbounded phases.
    #[test]
    fn next_removal_matches_the_evaluation() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let hour = DAY / 24;
        let (mut waited, mut never) = (0, 0);
        for case in 0..4_000 {
            let mut rules: Vec<_> = (0..random(4))
                .map(|_| VersionRule {
                    keep: [Keep::All, Keep::Daily, Keep::Monthly][random(3) as usize],
                    for_days: Some(random(12) as u32),
                })
                .collect();
            if random(2) == 0 {
                rules.push(VersionRule {
                    keep: [Keep::All, Keep::Daily, Keep::Monthly][random(3) as usize],
                    for_days: None,
                });
            }
            let policy = if random(12) == 0 {
                versions_none()
            } else {
                Retention {
                    versions: RetentionVersions::Rules(rules),
                    trash_days: random(20) as u32,
                }
            };
            let kinds = ["version", "tombstone", "moved"];
            let n = random(7);
            let mut records: Vec<_> = (1..=n)
                .map(|seq| {
                    let at = T0 - T0 % hour + random(24 * 15) as Ms * hour;
                    let kind = kinds[random(3) as usize];
                    rec(seq, kind, at, seq < n && random(5) > 0)
                })
                .collect();
            let mut now = T0 + random(24 * 20) as Ms * hour;
            for _ in 0..12 {
                for i in evaluate_node(&records, &policy, now).into_iter().rev() {
                    records.remove(i);
                }
                assert!(evaluate_node(&records, &policy, now).is_empty());
                let end = now + 90 * DAY;
                let expected = (now / hour + 1..=end / hour)
                    .map(|h| h * hour)
                    .find(|&t| !evaluate_node(&records, &policy, t).is_empty());
                let next = next_removal(&records, &policy, now);
                assert_eq!(
                    next.filter(|&t| t <= end),
                    expected,
                    "{case}: {policy:?} {records:?}"
                );
                match next {
                    Some(t) => (now, waited) = (t, waited + 1),
                    None => {
                        never += 1;
                        break;
                    }
                }
            }
        }
        assert!(waited > 1_000 && never > 1_000, "{waited} {never}");
    }

    #[test]
    fn calendar() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(951_782_400_000), (2000, 2)); // 2000-02-29
        assert_eq!(year_month(951_868_800_000), (2000, 3));
        assert_eq!(year_month(-1), (1969, 12));
    }
}
