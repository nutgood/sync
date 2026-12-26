//! Space purge (server.md S-9.13, S-12.1 `Purge`).
//!
//! Thirty days after a space was deleted, its rows are removed in transactions of at most
//! 1,000 rows, phase by phase (re-running continues where a crash stopped): manifest
//! references (to 0), version records, log (uncharging its bytes), keyring (likewise),
//! members and their `account_space` rows, positions, checkpoints, objections, lease,
//! cursors, invitations, reservations (releasing reserved bytes), reachability rows,
//! writer counters, link tokens, and finally the space's own rows. Reservations and link
//! tokens have per-space reverse indexes. Upgrades backfill these once from read-only
//! pages and recheck the rows in small transactions before using them.

use crate::clock::{DAY, Ms};
use crate::domain::manifests::{counter_u64, sub_clamped, unref_manifest_n};
use crate::domain::quota::release_reservation;
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::tables::{self, SpaceRow};
use crate::store::{
    CounterRows, Dir, KeyRange, Rows, StoreError, Table, WriteTx, run_read, run_write,
};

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

/// Backfill only pre-upgrade rows. Creation and removal already maintain the
/// reverse indexes atomically. Read the row again while writing the index
/// to avoid resurrecting a reservation or token removed during migration.
async fn index_existing<V>(
    db: &std::sync::Arc<dyn crate::MetaStore>,
    source: tables::MapTable<V>,
    index: tables::MapTable<tables::Empty>,
    key: fn(&[u8], &V) -> Result<Vec<u8>, StoreError>,
) -> Result<(), StoreError>
where
    V: serde::Serialize + serde::de::DeserializeOwned + 'static,
{
    let marker = [0, index.table.id()];
    loop {
        let Some(keys) = run_read(db.clone(), move |tx| {
            let after = tx.get(Table::Due, &marker)?;
            let range = match after.as_deref() {
                None => KeyRange::all(),
                Some([]) => return Ok::<_, StoreError>(None),
                Some(k) => KeyRange::after(k),
            };
            Ok(Some(source.scan_keys(tx, range, BATCH, Dir::Asc)?))
        })
        .await?
        else {
            return Ok(());
        };
        for group in keys.chunks(24) {
            let group = group.to_vec();
            run_write(db.clone(), move |tx| {
                tx.prefetch(&mut group.iter().map(|k| (source.table, k.clone())))?;
                let mut entries = Vec::new();
                for k in &group {
                    if let Some(row) = source.get(tx, k)? {
                        entries.push(key(k, &row)?);
                    }
                }
                tx.prefetch_for_update(&mut entries.iter().map(|k| (index.table, k.clone())))?;
                for k in entries {
                    index.put(tx, &k, &tables::Empty {})?;
                }
                Ok::<_, StoreError>(())
            })
            .await?;
        }
        let next = if keys.len() == BATCH {
            keys.last().unwrap().clone()
        } else {
            Vec::new()
        };
        let done = next.is_empty();
        crate::store::deadlines::advance(db, marker, next).await?;
        if done {
            return Ok(());
        }
    }
}

async fn build_indexes(db: &std::sync::Arc<dyn crate::MetaStore>) -> Result<(), StoreError> {
    use tables::{link_token, link_token_by_space, reservation, reservation_by_space};
    index_existing(db, reservation::T, reservation_by_space::T, |k, row| {
        Ok(reservation_by_space::key(
            &row.space_id,
            &reservation::decode_key(k)?.reservation_id,
        ))
    })
    .await?;
    index_existing(db, link_token::T, link_token_by_space::T, |k, row| {
        Ok(link_token_by_space::key(
            &row.space_id,
            &link_token::decode_key(k)?.token_hash,
        ))
    })
    .await
}

/// Each phase scans one space prefix. We can skip finished phases while
/// the worker is running because the space is already closed to writes.
/// A restart repeats the empty prefix scans and resumes from remaining rows.
#[derive(Clone, Copy)]
enum Phase {
    References(u8),
    Manifests,
    Versions,
    History,
    Members,
    Invitations,
    Reservations,
    Chunks,
    Links,
    Finish,
}

fn purge_step(
    tx: &mut (impl WriteTx + ?Sized),
    s: &[u8; 16],
    now: Ms,
    phase: Phase,
) -> Result<(u64, Option<Phase>), StoreError> {
    let Some(space) = tables::space::T.get(tx, &tables::space::key(s))? else {
        return Ok((0, None));
    };
    if space.status != "deleted" {
        return Ok((0, None));
    }
    let owner = space.owner;
    let p = tables::space::key(s);
    let mut buf = Vec::new();
    // Keep high-fanout writes under the prefix budget even when every
    // token, account, invitation and chunk has a different prefix.
    const GROUP: usize = 24;
    let (n, limit, next) = match phase {
        Phase::References(stage) => {
            let (n, more) = crate::domain::references::purge_source(tx, *s, stage)?;
            return Ok((n, Some(more.map_or(Phase::Manifests, Phase::References))));
        }
        Phase::Manifests => {
            let rows = scan_counter_prefix(tx, Table::SpaceManifest, &p, BATCH)?;
            let manifests = rows
                .iter()
                .map(|(k, _)| Ok(tables::space_manifest::decode_key(k)?.manifest_id))
                .collect::<Result<Vec<_>, StoreError>>()?;
            tx.prefetch_for_update(&mut manifests.iter().flat_map(|m| {
                [
                    (Table::SpaceManifest, tables::space_manifest::key(s, m)),
                    (Table::Mroot, tables::mroot::key(&owner, m)),
                    (Table::Mstate, tables::mstate::key(&owner, m)),
                    (Table::ChunkRef, tables::chunk_ref::key(&owner, m)),
                    (Table::ManifestDrop, tables::manifest_drop::key(&owner, m)),
                    (
                        Table::ManifestSpace,
                        tables::manifest_space::key(&owner, m, s),
                    ),
                ]
            }))?;
            for ((k, n), m) in rows.iter().zip(manifests) {
                unref_manifest_n(tx, &owner, s, &m, counter_u64(*n), now)?;
                tx.delete(Table::SpaceManifest, k)?;
            }
            (rows.len(), BATCH, Phase::Versions)
        }
        Phase::Versions => {
            let mut n = 0;
            for t in [
                Table::Version,
                Table::VersionId,
                Table::LogHead,
                Table::Devseq,
                Table::Devbatch,
            ] {
                n += drain(tx, t, &p, BATCH - n)?;
                if n == BATCH {
                    break;
                }
            }
            (n, BATCH, Phase::History)
        }
        Phase::History => {
            // Log batches and keyring entries can be large. Bound how many
            // encoded payloads are resident at once.
            const BYTES: usize = 16 << 20;
            let logs = tables::log::T.scan_capped(
                tx,
                KeyRange::prefix(&p, &mut buf),
                BATCH,
                Dir::Asc,
                BYTES,
            )?;
            let mut bytes = 0u64;
            let mut n = logs.len();
            for (k, row) in logs {
                bytes = bytes.saturating_add(row.batch.len() as u64);
                tx.delete(Table::Log, &k)?;
            }
            if n == 0 {
                let keys = tables::keyring::T.scan_capped(
                    tx,
                    KeyRange::prefix(&p, &mut buf),
                    BATCH,
                    Dir::Asc,
                    BYTES,
                )?;
                n += keys.len();
                for (k, row) in keys {
                    if !crate::domain::references::retain_entry(
                        tx,
                        s,
                        tables::keyring::decode_key(&k)?.n,
                        &row.entry,
                    )? {
                        bytes = bytes.saturating_add(row.entry.len() as u64);
                    }
                    tx.delete(Table::Keyring, &k)?;
                }
            }
            sub_clamped(
                tx,
                tables::ns_used::T,
                &tables::ns_used::key(&owner, &space.namespace),
                bytes,
            )?;
            if n > 0 {
                return Ok((n as u64, Some(phase)));
            }
            (0, BATCH, Phase::Members)
        }
        Phase::Members => {
            let rows = scan_prefix(tx, Table::Member, &p, GROUP)?;
            let mut accounts = Vec::new();
            for (k, _) in &rows {
                let subj = tables::member::decode_key(k)?.subject_id;
                accounts.push(tables::account_space::key(&subj, s));
            }
            tx.prefetch_for_update(&mut accounts.iter().map(|k| (Table::AccountSpace, k.clone())))?;
            for ((k, _), account) in rows.iter().zip(accounts) {
                tx.delete(Table::AccountSpace, &account)?;
                tx.delete(Table::Member, k)?;
            }
            (rows.len(), GROUP, Phase::Invitations)
        }
        Phase::Invitations => {
            let keys = tables::invite_by_space::T.scan_keys(
                tx,
                KeyRange::prefix(&p, &mut buf),
                GROUP,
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
            (keys.len(), GROUP, Phase::Reservations)
        }
        Phase::Reservations => {
            let keys = tables::reservation_by_space::T.scan_keys(
                tx,
                KeyRange::prefix(&p, &mut buf),
                GROUP,
                Dir::Asc,
            )?;
            for k in &keys {
                let id = tables::reservation_by_space::decode_key(k)?.reservation_id;
                if let Some(row) = tables::reservation::T.get(tx, &tables::reservation::key(&id))?
                    && row.space_id == *s
                {
                    release_reservation(tx, &id, &row)?;
                } else {
                    tx.delete(Table::ReservationBySpace, k)?;
                }
            }
            (keys.len(), GROUP, Phase::Chunks)
        }
        Phase::Chunks => {
            let keys = tables::space_chunk::T.scan_keys(
                tx,
                KeyRange::prefix(&p, &mut buf),
                GROUP,
                Dir::Asc,
            )?;
            let mut reverse = Vec::new();
            for k in &keys {
                let c = tables::space_chunk::decode_key(k)?.chunk_id;
                reverse.push(tables::chunk_space::key(&c, s));
            }
            tx.prefetch_for_update(&mut reverse.iter().map(|k| (Table::ChunkSpace, k.clone())))?;
            for (k, reverse) in keys.iter().zip(reverse) {
                tx.delete(Table::ChunkSpace, &reverse)?;
                tx.delete(Table::SpaceChunk, k)?;
            }
            (keys.len(), GROUP, Phase::Links)
        }
        Phase::Links => {
            let keys = tables::link_token_by_space::T.scan_keys(
                tx,
                KeyRange::prefix(&p, &mut buf),
                GROUP,
                Dir::Asc,
            )?;
            for k in &keys {
                let hash = tables::link_token_by_space::decode_key(k)?.token_hash;
                let key = tables::link_token::key(&hash);
                if tables::link_token::T
                    .get(tx, &key)?
                    .is_some_and(|r| r.space_id == *s)
                {
                    tx.delete(Table::LinkToken, &key)?;
                }
                tx.delete(Table::LinkTokenBySpace, k)?;
            }
            (keys.len(), GROUP, Phase::Finish)
        }
        Phase::Finish => {
            let mut n = 0;
            for t in [
                Table::Position,
                Table::Checkpoint,
                Table::Objection,
                Table::OverquotaDay,
                Table::WriterUsed,
                Table::WriterReserved,
                Table::SpaceChild,
            ] {
                n += drain(tx, t, &p, BATCH - n)?;
                if n == BATCH {
                    return Ok((n as u64, Some(phase)));
                }
            }
            tables::lease::T.delete(tx, &tables::lease::key(s))?;
            tables::retention_cursor::T.delete(tx, &tables::retention_cursor::key(s))?;
            finish_space(tx, s, &space)?;
            return Ok((n as u64 + 1, None));
        }
    };
    Ok((n as u64, Some(if n == limit { phase } else { next })))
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
    build_indexes(&state.meta).await?;
    purge_matching(state, s, None).await
}

async fn purge_matching(state: &AppState, s: [u8; 16], due: Option<Ms>) -> Result<u64, ApiError> {
    let mut total = 0u64;
    let mut phase = Phase::References(0);
    loop {
        let now = state.now_ms();
        let (n, next) = run_write(state.meta.clone(), move |tx| {
            if let Some(at) = due
                && !tables::space::T
                    .get(tx, &tables::space::key(&s))?
                    .is_some_and(|row| tables::space::T.due(&row) == Some(at))
            {
                return Ok::<_, ApiError>((0, None));
            }
            Ok::<_, ApiError>(purge_step(tx, &s, now, phase)?)
        })
        .await?;
        total += n;
        let Some(next) = next else {
            return Ok(total);
        };
        phase = next;
    }
}

/// Purge worker (S-12.1): spaces with `deleted_ms + 30 d <= now`.
pub async fn run(state: &AppState) -> Result<u64, ApiError> {
    use crate::store::deadlines;
    deadlines::backfill(&state.meta, tables::space::T).await?;
    build_indexes(&state.meta).await?;
    let now = state.now_ms();
    deadlines::visit(&state.meta, tables::space::T, now, |entry| async move {
        let s = tables::space::decode_key(&entry.row)?.space_id;
        let changed = purge_matching(state, s, Some(entry.deadline)).await? > 0;
        if changed {
            state.kicks.kick(crate::workers::Worker::ManifestDrops);
        }
        run_write(state.meta.clone(), move |tx| {
            tx.delete(Table::Due, &entry.index)
        })
        .await?;
        Ok(u64::from(changed))
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::store::sqlite::SqliteStore;
    use crate::store::tables::{LinkTokenRow, ReservationRow};
    use crate::store::{MetaStore, run_read};

    /// Upgrade two pages plus a tail of old data. Purge only the selected
    /// space and recover from a restart after a partially drained index.
    #[tokio::test]
    async fn reverse_indexes_survive_restarts_and_isolate_each_space() {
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
                    confidentiality: Default::default(),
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
                let sp = if i % 30 == 0 { s } else { other };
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
        build_indexes(&store).await.unwrap();
        build_indexes(&store).await.unwrap();
        let mut phase = Phase::References(0);
        let mut restarted = false;
        let mut steps = 0;
        loop {
            let (n, next) = run_write(store.clone(), move |tx| purge_step(tx, &s, 0, phase))
                .await
                .unwrap();
            assert!(n as usize <= BATCH, "{n} rows in one transaction");
            steps += 1;
            assert!(steps < 30, "the scans make progress");
            let Some(next) = next else {
                break;
            };
            if !restarted && matches!(phase, Phase::Reservations) {
                restarted = true;
                phase = Phase::References(0);
            } else {
                phase = next;
            }
        }
        assert!(restarted);
        let (res, links) = run_read(store.clone(), move |tx| {
            let r = tables::reservation::T.scan(tx, KeyRange::all(), 10_000, Dir::Asc)?;
            let l = tables::link_token::T.scan(tx, KeyRange::all(), 10_000, Dir::Asc)?;
            for index in [Table::LinkTokenBySpace, Table::ReservationBySpace] {
                let remaining = tx.scan(index, KeyRange::all(), 10_000, Dir::Asc)?;
                assert_eq!(remaining.len(), total - total.div_ceil(30));
                assert!(remaining.iter().all(|(k, _)| k.starts_with(&other)));
            }
            assert_eq!(r.len(), total - total.div_ceil(30));
            Ok::<_, ApiError>((
                r.iter().filter(|(_, v)| v.space_id == s).count(),
                (l.len(), l.iter().filter(|(_, v)| v.space_id == s).count()),
            ))
        })
        .await
        .unwrap();
        assert_eq!(res, 0);
        assert_eq!(links.1, 0);
        assert_eq!(links.0, total - total.div_ceil(30));
    }
}
