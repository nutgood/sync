//! Space purge (server.md S-9.13, S-12.1 `Purge`).
//!
//! Thirty days after a space was deleted, its rows are removed in transactions of at most
//! 1,000 rows, phase by phase (re-running continues where a crash stopped): manifest
//! references (to 0), version records, log (uncharging its bytes), keyring (likewise),
//! members and their `account_space` rows, positions, checkpoints, objections, lease,
//! cursors, invitations, reservations (releasing reserved bytes), reachability rows,
//! writer counters, link tokens, and finally the space's own rows. Reservations and link
//! tokens have no per-space index: their tables are scanned once, page by page, with a
//! cursor carried between transactions ([`ScanCursors`]). Every transaction touches at most 1,000 rows,
//! scanned rows of the unindexed tables included (ROB-6, implementation note
//! server-review-1).

use crate::clock::{DAY, Ms};
use crate::domain::manifests::{counter_u64, sub_clamped, unref_manifest_n};
use crate::domain::quota::release_reservation;
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::tables::{self, SpaceRow};
use crate::store::{CounterRows, Dir, KeyRange, Rows, StoreError, Table, WriteTx, run_write};

use super::BATCH;

/// A deleted space is purged 30 days after `deleted_ms` (S-9.13).
pub const PURGE_AFTER_MS: Ms = 30 * DAY;

fn scan_prefix(
    tx: &mut (impl WriteTx + ?Sized),
    t: Table,
    prefix: &[u8],
    limit: usize,
) -> Result<Rows, StoreError> {
    let mut buf = Vec::new();
    tx.scan(
        t,
        KeyRange::prefix(prefix, &mut buf),
        limit.max(1),
        Dir::Asc,
    )
}

fn scan_counter_prefix(
    tx: &mut (impl WriteTx + ?Sized),
    t: Table,
    prefix: &[u8],
    limit: usize,
) -> Result<CounterRows, StoreError> {
    let mut buf = Vec::new();
    tx.scan_counters(
        t,
        KeyRange::prefix(prefix, &mut buf),
        limit.max(1),
        Dir::Asc,
    )
}

/// Deletes up to `budget` rows of `t` under `prefix`; returns the number deleted.
fn drain(
    tx: &mut (impl WriteTx + ?Sized),
    t: Table,
    prefix: &[u8],
    budget: usize,
) -> Result<usize, StoreError> {
    let keys: Vec<Vec<u8>> = if t.kind() == crate::store::TableKind::Counter {
        scan_counter_prefix(tx, t, prefix, budget)?
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    } else {
        scan_prefix(tx, t, prefix, budget)?
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    };
    for k in &keys {
        tx.delete(t, k)?;
    }
    Ok(keys.len())
}

/// Progress of a full-table scan across purge transactions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Scan {
    #[default]
    Start,
    /// Continue after this key.
    After(Vec<u8>),
    Done,
}

/// Where the scans of the unindexed tables stand (kept by [`purge_space`] between
/// transactions; a restart scans again from the start, which is correct but slower).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanCursors {
    pub reservations: Scan,
    pub link_tokens: Scan,
}

/// One purge transaction of at most [`BATCH`] rows. Returns `(rows, done, cursors)`; the
/// new cursors apply only if the transaction commits.
pub fn purge_step(
    tx: &mut (impl WriteTx + ?Sized),
    s: &[u8; 16],
    now: Ms,
    cursors: &ScanCursors,
) -> Result<(u64, bool, ScanCursors), StoreError> {
    let mut cur = cursors.clone();
    let Some(space) = tables::space::T.get(tx, &tables::space::key(s))? else {
        return Ok((0, true, cur));
    };
    if space.status != "deleted" {
        return Ok((0, true, cur));
    }
    let owner = space.owner;
    let p = tables::space::key(s); // the 16-byte prefix shared by every per-space table
    let mut budget = BATCH;
    let mut used = 0usize;
    macro_rules! spend {
        ($n:expr) => {{
            let n: usize = $n;
            used += n;
            budget = budget.saturating_sub(n);
            if budget == 0 {
                return Ok((used as u64, false, cur));
            }
        }};
    }
    // 1. Manifest references, to 0 (SI-12: snapshot/view references go only now).
    for (k, n) in scan_counter_prefix(tx, Table::SpaceManifest, &p, budget)? {
        let m = tables::space_manifest::decode_key(&k)?.manifest_id;
        unref_manifest_n(tx, &owner, s, &m, counter_u64(n), now)?;
        // `add` deletes a counter that reaches 0; a stray non-positive row goes too.
        tx.delete(Table::SpaceManifest, &k)?;
        spend!(1);
    }
    // 2. Version records.
    spend!(drain(tx, Table::Version, &p, budget)?);
    spend!(drain(tx, Table::VersionId, &p, budget)?);
    // 3. Log: the space's share of log bytes leaves the owner's usage.
    let mut buf = Vec::new();
    let rows = tables::log::T.scan(tx, KeyRange::prefix(&p, &mut buf), budget, Dir::Asc)?;
    let mut bytes = 0u64;
    for (k, row) in &rows {
        bytes = bytes.saturating_add(row.batch.len() as u64);
        tx.delete(Table::Log, k)?;
    }
    sub_clamped(
        tx,
        tables::ns_used::T,
        &tables::ns_used::key(&owner, &space.namespace),
        bytes,
    )?;
    spend!(rows.len());
    spend!(drain(tx, Table::LogHead, &p, budget)?);
    spend!(drain(tx, Table::Devseq, &p, budget)?);
    spend!(drain(tx, Table::Devbatch, &p, budget)?);
    // 4. Keyring: likewise its bytes.
    let mut buf = Vec::new();
    let rows = tables::keyring::T.scan(tx, KeyRange::prefix(&p, &mut buf), budget, Dir::Asc)?;
    let mut bytes = 0u64;
    for (k, row) in &rows {
        bytes = bytes.saturating_add(row.entry.len() as u64);
        tx.delete(Table::Keyring, k)?;
    }
    sub_clamped(
        tx,
        tables::ns_used::T,
        &tables::ns_used::key(&owner, &space.namespace),
        bytes,
    )?;
    spend!(rows.len());
    // 5. Members and their account_space rows.
    let rows = scan_prefix(tx, Table::Member, &p, budget)?;
    for (k, _) in &rows {
        let subj = tables::member::decode_key(k)?.subject_id;
        tables::account_space::T.delete(tx, &tables::account_space::key(&subj, s))?;
        tx.delete(Table::Member, k)?;
    }
    spend!(rows.len());
    // 6. Positions, checkpoints, objections, cursors, allowance counters, lease.
    for t in [
        Table::Position,
        Table::Checkpoint,
        Table::Objection,
        Table::OverquotaDay,
    ] {
        spend!(drain(tx, t, &p, budget)?);
    }
    tables::lease::T.delete(tx, &tables::lease::key(s))?;
    tables::retention_cursor::T.delete(tx, &tables::retention_cursor::key(s))?;
    // 7. Invitations.
    let mut buf = Vec::new();
    let keys = tables::invite_by_space::T.scan_keys(
        tx,
        KeyRange::prefix(&p, &mut buf),
        budget,
        Dir::Asc,
    )?;
    for k in &keys {
        let id = tables::invite_by_space::decode_key(k)?.invite_id;
        if let Some(inv) = tables::invite::T.get(tx, &tables::invite::key(&id))? {
            tables::invite_by_email::T
                .delete(tx, &tables::invite_by_email::key(&inv.email_lc, &id))?;
        }
        tables::invite::T.delete(tx, &tables::invite::key(&id))?;
        tx.delete(Table::InviteBySpace, k)?;
    }
    spend!(keys.len());
    // 8. Reservations of the space (no per-space index): one page of the table per
    // transaction, scanned rows counted against the budget.
    while cur.reservations != Scan::Done {
        let r = match &cur.reservations {
            Scan::After(a) => KeyRange::after(a),
            _ => KeyRange::all(),
        };
        let rows = tables::reservation::T.scan(tx, r, budget, Dir::Asc)?;
        for (k, row) in &rows {
            if row.space_id == *s {
                let id = tables::reservation::decode_key(k)?.reservation_id;
                release_reservation(tx, &id, row)?;
            }
        }
        cur.reservations = match rows.last() {
            Some((k, _)) if rows.len() >= budget => Scan::After(k.clone()),
            _ => Scan::Done,
        };
        spend!(rows.len());
    }
    // 9. Reachability rows.
    let mut buf = Vec::new();
    let keys =
        tables::space_chunk::T.scan_keys(tx, KeyRange::prefix(&p, &mut buf), budget, Dir::Asc)?;
    for k in &keys {
        let c = tables::space_chunk::decode_key(k)?.chunk_id;
        tables::chunk_space::T.delete(tx, &tables::chunk_space::key(&c, s))?;
        tx.delete(Table::SpaceChunk, k)?;
    }
    spend!(keys.len());
    // 10. Writer counters.
    spend!(drain(tx, Table::WriterUsed, &p, budget)?);
    spend!(drain(tx, Table::WriterReserved, &p, budget)?);
    // 11. Link tokens of the space (keyed by token hash), likewise.
    while cur.link_tokens != Scan::Done {
        let r = match &cur.link_tokens {
            Scan::After(a) => KeyRange::after(a),
            _ => KeyRange::all(),
        };
        let rows = tables::link_token::T.scan(tx, r, budget, Dir::Asc)?;
        for (k, row) in &rows {
            if row.space_id == *s {
                tx.delete(Table::LinkToken, k)?;
            }
        }
        cur.link_tokens = match rows.last() {
            Some((k, _)) if rows.len() >= budget => Scan::After(k.clone()),
            _ => Scan::Done,
        };
        spend!(rows.len());
    }
    // 12. The space itself.
    spend!(drain(tx, Table::SpaceChild, &p, budget)?);
    finish_space(tx, s, &space)?;
    Ok((used as u64 + 1, true, cur))
}

fn finish_space(
    tx: &mut (impl WriteTx + ?Sized),
    s: &[u8; 16],
    space: &SpaceRow,
) -> Result<(), StoreError> {
    if let Some(parent) = &space.parent {
        tables::space_child::T.delete(tx, &tables::space_child::key(parent, s))?;
    }
    tables::space_by_owner::T.delete(tx, &tables::space_by_owner::key(&space.owner, s))?;
    tables::space_head::T.delete(tx, &tables::space_head::key(s))?;
    tables::keyring_state::T.delete(tx, &tables::keyring_state::key(s))?;
    tables::space::T.delete(tx, &tables::space::key(s))
}

/// Purges one space completely (all of its purge transactions).
pub async fn purge_space(state: &AppState, s: [u8; 16]) -> Result<u64, ApiError> {
    purge_matching(state, s, None).await
}

async fn purge_matching(state: &AppState, s: [u8; 16], due: Option<Ms>) -> Result<u64, ApiError> {
    let mut total = 0u64;
    let mut cursors = ScanCursors::default();
    loop {
        let now = state.now_ms();
        let c = cursors.clone();
        let (n, done, next) = run_write(state.meta.clone(), move |tx| {
            if let Some(at) = due
                && !tables::space::T
                    .get(tx, &tables::space::key(&s))?
                    .is_some_and(|row| tables::space::T.due(&row) == Some(at))
            {
                return Ok::<_, ApiError>((0, true, c.clone()));
            }
            Ok::<_, ApiError>(purge_step(tx, &s, now, &c)?)
        })
        .await?;
        cursors = next;
        total += n;
        if done {
            return Ok(total);
        }
    }
}

/// Purge worker (S-12.1): spaces with `deleted_ms + 30 d <= now`.
pub async fn run(state: &AppState) -> Result<u64, ApiError> {
    use crate::store::deadlines;
    deadlines::backfill(&state.meta, tables::space::T).await?;
    let now = state.now_ms();
    let mut purged = 0;
    loop {
        let entries = deadlines::page(&state.meta, Table::Space, now).await?;
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            let s = tables::space::decode_key(&entry.row)?.space_id;
            if purge_matching(state, s, Some(entry.deadline)).await? > 0 {
                purged += 1;
            }
            run_write(state.meta.clone(), move |tx| {
                tx.delete(Table::Due, &entry.index)
            })
            .await?;
        }
    }
    if purged > 0 {
        state.kicks.kick(crate::workers::Worker::ManifestDrops);
    }
    Ok(purged)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::store::sqlite::SqliteStore;
    use crate::store::tables::{LinkTokenRow, ReservationRow};
    use crate::store::{MetaStore, run_read};

    /// S-9.13 module contract ("transactions of at most 1,000 rows"), ROB-6: the
    /// reservation and link-token tables, which have no per-space index, are scanned once
    /// across transactions (cursor), each transaction scanning at most BATCH rows; only the
    /// space's rows go.
    #[tokio::test]
    async fn unindexed_scans_are_bounded_and_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn MetaStore> =
            Arc::new(SqliteStore::open(dir.path().join("p.sqlite3")).unwrap());
        let (s, other) = ([1u8; 16], [2u8; 16]);
        let total = 2 * BATCH + 10;
        run_write(store.clone(), move |tx| {
            tables::space::T.put(
                tx,
                &tables::space::key(&s),
                &SpaceRow {
                    namespace: "org.example.x".into(),
                    owner: [9; 32],
                    parent: None,
                    region: "default".into(),
                    status: "deleted".into(),
                    created_ms: 0,
                    deleted_ms: Some(0),
                    min_suite: 1,
                },
            )?;
            for i in 0..total {
                let sp = if i % 100 == 0 { s } else { other };
                tables::reservation::T.put(
                    tx,
                    &tables::reservation::key(&format!("r_{i:06}")),
                    &ReservationRow {
                        space_id: sp,
                        owner: [9; 32],
                        namespace: "org.example.x".into(),
                        writer: [8; 32],
                        bytes: 0,
                        consumed: 0,
                        expires_ms: i64::MAX,
                    },
                )?;
                let mut th = [0u8; 32];
                th[..8].copy_from_slice(&(i as u64).to_be_bytes());
                tables::link_token::T.put(
                    tx,
                    &tables::link_token::key(&th),
                    &LinkTokenRow {
                        space_id: sp,
                        link_id: [7; 32],
                    },
                )?;
            }
            Ok::<_, ApiError>(())
        })
        .await
        .unwrap();
        let mut cursors = ScanCursors::default();
        let mut steps = 0;
        loop {
            let c = cursors.clone();
            let (n, done, next) = run_write(store.clone(), move |tx| {
                Ok::<_, ApiError>(purge_step(tx, &s, 0, &c)?)
            })
            .await
            .unwrap();
            assert!(n as usize <= BATCH + 1, "{n} rows in one transaction");
            cursors = next;
            steps += 1;
            assert!(steps < 20, "the scans make progress");
            if done {
                break;
            }
        }
        let (res, links) = run_read(store.clone(), move |tx| {
            let r = tables::reservation::T.scan(tx, KeyRange::all(), 10_000, Dir::Asc)?;
            let l = tables::link_token::T.scan(tx, KeyRange::all(), 10_000, Dir::Asc)?;
            Ok::<_, ApiError>((
                r.iter().filter(|(_, v)| v.space_id == s).count(),
                (l.len(), l.iter().filter(|(_, v)| v.space_id == s).count()),
            ))
        })
        .await
        .unwrap();
        assert_eq!(res, 0);
        assert_eq!(links.1, 0);
        assert_eq!(links.0, total - total.div_ceil(100));
    }
}
