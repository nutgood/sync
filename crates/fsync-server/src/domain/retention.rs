//! Retention (server.md S-9.6; spec 8.5).
//!
//! The server enforces retention using only `plain` fields, log positions and commit
//! times (the `version` records written by the batch commit, S-9.2 step 12).
//!
//! Entry points for other components:
//! - [`prune_node_versions_none`]: the `versions: none` pruning of S-9.2 step 12 (and the
//!   deferred pruning at the end of a `KeyringAppend`, S-9.3 step 9);
//! - [`space_retention`]: the effective policy of a space (S-9.12.4);
//! - [`retention_page`]: one transaction of the worker pass (S-9.6.4).

use std::collections::BTreeMap;

use fsync_proto::api::{Keep, NoneKeyword, Retention, RetentionVersions, VersionRule};

use crate::clock::{DAY, Ms};
use crate::domain::manifests::unref_manifest;
use crate::domain::usage::{plan_of, policy};
use crate::nsmanifest::effective_retention;
use crate::state::AppState;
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

/// Outcome of one retention transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetentionPage {
    pub removed: u64,
    /// The pass over this space wrapped (the cursor was reset).
    pub wrapped: bool,
}

/// One transaction of the retention pass (S-9.6.4): from `retention_cursor[S].after`,
/// at most [`RETENTION_PAGE`] records extended to the end of the last node, evaluated
/// node by node; the cursor advances, and is reset when the scan wraps.
pub fn retention_page(
    state: &AppState,
    tx: &mut (impl WriteTx + ?Sized),
    space_id: &[u8; 16],
    now: Ms,
) -> Result<RetentionPage, StoreError> {
    let Some(space) = tables::space::T
        .get(tx, &tables::space::key(space_id))?
        .filter(|s| s.status == "active")
    else {
        tables::retention_cursor::T.delete(tx, &tables::retention_cursor::key(space_id))?;
        return Ok(RetentionPage {
            removed: 0,
            wrapped: true,
        });
    };
    let policy = space_retention(state, tx, &space, now)?;
    let ck = tables::retention_cursor::key(space_id);
    let cursor = tables::retention_cursor::T.get(tx, &ck)?;
    let prefix = tables::version::prefix1(space_id);
    let rows = {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(c) = &cursor {
            r = r.with_start(std::ops::Bound::Excluded(c.after.as_slice()));
        }
        tables::version::T.scan(tx, r, RETENTION_PAGE, Dir::Asc)?
    };
    let full = rows.len() == RETENTION_PAGE;
    // Group by node; the last node is completed below.
    let mut nodes: Vec<([u8; 32], Vec<NodeRecord>)> = Vec::new();
    let mut last_key: Option<Vec<u8>> = None;
    for (k, row) in &rows {
        let key = tables::version::decode_key(k)?;
        let rec = NodeRecord {
            seq: key.seq,
            op: key.op,
            row: row.clone(),
        };
        match nodes.last_mut() {
            Some((nt, v)) if *nt == key.node_tag => v.push(rec),
            _ => nodes.push((key.node_tag, vec![rec])),
        }
        last_key = Some(k.clone());
    }
    if let (Some((nt, v)), Some(lk)) = (nodes.last_mut(), last_key.as_ref()) {
        // Extend the page to the node's end.
        let np = node_prefix(space_id, nt);
        let mut after = lk.clone();
        loop {
            let mut buf = Vec::new();
            let r = KeyRange::prefix(&np, &mut buf)
                .with_start(std::ops::Bound::Excluded(after.as_slice()));
            let more = tables::version::T.scan(tx, r, RETENTION_PAGE, Dir::Asc)?;
            for (k, row) in &more {
                let key = tables::version::decode_key(k)?;
                v.push(NodeRecord {
                    seq: key.seq,
                    op: key.op,
                    row: row.clone(),
                });
            }
            match more.last() {
                Some((k, _)) => {
                    after = k.clone();
                    last_key = Some(k.clone());
                }
                None => break,
            }
            if more.len() < RETENTION_PAGE {
                break;
            }
        }
    }
    let mut removed = 0u64;
    for (nt, recs) in &nodes {
        for &i in &evaluate_node(recs, &policy, now) {
            remove_record(tx, &space.owner, space_id, nt, &recs[i], now)?;
            removed += 1;
        }
    }
    match (full, last_key) {
        (true, Some(lk)) => {
            let started = cursor.map_or(now, |c| c.pass_started_ms);
            tables::retention_cursor::T.put(
                tx,
                &ck,
                &RetentionCursorRow {
                    after: lk,
                    pass_started_ms: started,
                },
            )?;
            Ok(RetentionPage {
                removed,
                wrapped: false,
            })
        }
        _ => {
            tables::retention_cursor::T.delete(tx, &ck)?;
            Ok(RetentionPage {
                removed,
                wrapped: true,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(seq: u64, kind: &str, committed_ms: Ms, superseded: bool) -> NodeRecord {
        NodeRecord {
            seq,
            op: 0,
            row: VersionRow {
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

    #[test]
    fn calendar() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(951_782_400_000), (2000, 2)); // 2000-02-29
        assert_eq!(year_month(951_868_800_000), (2000, 3));
        assert_eq!(year_month(-1), (1969, 12));
    }
}
