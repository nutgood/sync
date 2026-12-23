//! Retention scheduling (server.md S-9.6.4, S-12.1).
//!
//! Visits the spaces whose slot in the retention queue is due, see
//! [`crate::domain::retention`] for what creates one. The policy itself is an
//! input too. It comes from the configuration, the owner's plan and the
//! namespace manifest, and a change can make old records removable in spaces
//! nobody writes to. Every run therefore compares those sources with what the
//! last run applied, and looks for affected spaces only after a difference.

use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::clock::Ms;
use crate::domain::retention::{Pass, Step, next_visit, prunable};
use crate::error::ApiError;
use crate::nsmanifest::policy_from_row;
use crate::state::AppState;
use crate::store::deadlines::wake::{self, Queue, Task};
use crate::store::tables::{self, NsRow, SpaceRow, VersionRow, decode_row};
use crate::store::{Dir, KeyRange, StoreError, Table, run_read, run_write};
use crate::workers::Worker;

/// Read-only pages between saved positions. An interrupted pass over a large
/// space repeats at most this many.
const SAVE: u32 = 64;
const PAGE: usize = 2_048;
const BYTES: usize = 16 << 20;

/// Retention (S-9.6.4) for every space where a version may have expired. One
/// failing space is retried later and does not stop the others. The run still
/// reports an error.
pub async fn run_retention(state: &AppState) -> Result<u64, ApiError> {
    let removed = Arc::new(AtomicU64::new(0));
    let result = run(state, &removed).await;
    let removed = removed.load(Relaxed);
    // Also after an error. The records are gone and their manifests unreferenced.
    if removed > 0 {
        state.kicks.kick(Worker::ManifestDrops);
    }
    result.map(|()| removed)
}

async fn run(state: &AppState, removed: &Arc<AtomicU64>) -> Result<(), ApiError> {
    let now = state.now_ms();
    // Known work first. A long sweep after an upgrade must not delay it, even
    // if every run is interrupted.
    let mut failed = visit_due(state, now, removed).await?;
    // The searches are independent. Let each make progress before reporting.
    let policies = find_policy_changes(state, now).await;
    let owners = visit_owners(state, now).await;
    failed += visit_due(state, now, removed).await?;
    policies?;
    failed += owners?;
    if failed > 0 {
        return Err(ApiError::unavailable());
    }
    Ok(())
}

async fn visit_due(
    state: &AppState,
    cutoff: Ms,
    removed: &Arc<AtomicU64>,
) -> Result<u64, ApiError> {
    wake::drain(
        &state.meta,
        Queue::Retention,
        cutoff,
        || state.now_ms(),
        |task| visit(state.clone(), task, removed.clone()),
    )
    .await
}

/// All transactions of one space.
async fn visit(state: AppState, task: Task, removed: Arc<AtomicU64>) -> Result<(), ApiError> {
    let mut pass = Pass::new(task)?;
    let mut unsaved = 0;
    loop {
        let st = state.clone();
        let step = run_read(state.meta.clone(), move |tx| {
            pass.clone().inspect(&st, tx, st.now_ms())
        })
        .await?;
        let st = state.clone();
        let step = match step {
            Step::Prune(pass) => {
                let (n, step) = run_write(state.meta.clone(), move |tx| {
                    pass.clone().prune(&st, tx, st.now_ms())
                })
                .await?;
                removed.fetch_add(n, Relaxed);
                unsaved = 0;
                step
            }
            Step::Continue(pass) => {
                unsaved += 1;
                if unsaved == SAVE {
                    unsaved = 0;
                    let saved = pass.clone();
                    run_write(state.meta.clone(), move |tx| saved.save(tx)).await?;
                }
                Step::Continue(pass)
            }
            step => step,
        };
        match step {
            Step::Prune(next) | Step::Continue(next) => pass = next,
            Step::Finish(done) => {
                let st = state.clone();
                run_write(state.meta.clone(), move |tx| {
                    done.finish(&st, tx, st.now_ms())
                })
                .await?;
                return Ok(());
            }
            Step::Done => return Ok(()),
        }
    }
}

/// Make due whichever of `spaces` the current policies affect.
async fn reconcile(state: &AppState, spaces: Vec<[u8; 16]>, now: Ms) -> Result<(), StoreError> {
    let st = state.clone();
    wake::reconcile(&state.meta, Queue::Retention, spaces, now, move |tx, s| {
        next_visit(&st, tx, s, now)
    })
    .await
}

/// Spaces of accounts whose plan changed.
async fn visit_owners(state: &AppState, now: Ms) -> Result<u64, ApiError> {
    wake::drain(
        &state.meta,
        Queue::Owner,
        now,
        || state.now_ms(),
        |task| {
            let state = state.clone();
            async move {
                let owner: [u8; 32] = task
                    .row
                    .as_slice()
                    .try_into()
                    .map_err(|_| StoreError::corrupt(Table::Due, "expected an account id"))?;
                let mut after: Option<Vec<u8>> = None;
                loop {
                    let start = after.take();
                    let keys = run_read(state.meta.clone(), move |tx| {
                        let prefix = tables::space_by_owner::prefix1(&owner);
                        let mut buf = Vec::new();
                        let mut range = KeyRange::prefix(&prefix, &mut buf);
                        if let Some(k) = &start {
                            range = range.with_start(Bound::Excluded(k));
                        }
                        tables::space_by_owner::T.scan_keys(tx, range, PAGE, Dir::Asc)
                    })
                    .await?;
                    let Some(last) = keys.last().cloned() else {
                        break;
                    };
                    let spaces = keys
                        .iter()
                        .map(|k| Ok(tables::space_by_owner::decode_key(k)?.space_id))
                        .collect::<Result<_, StoreError>>()?;
                    reconcile(&state, spaces, now).await?;
                    after = Some(last);
                }
                // A second change has a new revision, and starts over.
                run_write(state.meta.clone(), move |tx| {
                    if task.current(tx)? {
                        wake::settle(tx, Queue::Owner, &task.row, None)?;
                    }
                    Ok::<_, StoreError>(())
                })
                .await?;
                Ok(())
            }
        },
    )
    .await
}

/// Digest of the configured policies. A new one sweeps all version records.
fn configured(state: &AppState) -> Result<[u8; 16], StoreError> {
    let plans: Vec<_> = state
        .cfg
        .plans
        .plan
        .iter()
        .map(|p| (&p.name, &p.retention))
        .collect();
    let bytes = serde_json::to_vec(&(&state.cfg.retention, &state.cfg.plans.default, plans))
        .map_err(|e| StoreError::Backend(e.to_string()))?;
    let mut tag = [0; 16];
    tag.copy_from_slice(&blake3::hash(&bytes).as_bytes()[..16]);
    Ok(tag)
}

/// A changed namespace: its applied-policy record and that record's new value.
type Change = (Vec<u8>, Vec<u8>, String);

fn applied_key(namespace: &str) -> Vec<u8> {
    [&[0, Table::NsManifest.id()], namespace.as_bytes()].concat()
}

async fn find_policy_changes(state: &AppState, now: Ms) -> Result<(), StoreError> {
    // Observe the manifests before sweeping. A full sweep then covers them.
    let changes = changed_namespaces(state, now).await?;
    let st = state.clone();
    let whole = wake::sweep(
        &state.meta,
        Queue::Retention,
        Table::Version,
        configured(state)?,
        now,
        |row| decode_row::<VersionRow>(Table::Version, row).map_or(true, |r| prunable(&r)),
        move |tx, s| next_visit(&st, tx, s, now),
    )
    .await?;
    if changes.is_empty() {
        return Ok(());
    }
    if !whole {
        visit_namespaces(state, &changes, now).await?;
    }
    for group in changes.chunks(24) {
        let group = group.to_vec();
        run_write(state.meta.clone(), move |tx| {
            for (key, applied, _) in &group {
                if applied.is_empty() {
                    tx.delete(Table::Due, key)?;
                } else {
                    tx.put(Table::Due, key, applied)?;
                }
            }
            Ok::<_, StoreError>(())
        })
        .await?;
    }
    Ok(())
}

/// Namespaces whose usable manifest retention is not the one last applied. Reads all
/// cached manifests, since one also stops applying when it is not refreshed in time.
async fn changed_namespaces(state: &AppState, now: Ms) -> Result<Vec<Change>, StoreError> {
    let mut changes = Vec::new();
    let mut after = Vec::new();
    loop {
        let st = state.clone();
        let (page, last) = run_read(state.meta.clone(), move |tx| {
            let range = KeyRange::new(Bound::Excluded(&after), Bound::Unbounded);
            let rows = tx.scan_capped(Table::NsManifest, range, PAGE, Dir::Asc, BYTES)?;
            let mut page = Vec::new();
            for (k, v) in &rows {
                let Ok(namespace) = tables::ns_manifest::decode_key(k).map(|k| k.namespace) else {
                    continue;
                };
                // An unreadable row fails its spaces. Keep checking the others.
                let Ok(row) = decode_row::<NsRow>(Table::NsManifest, v) else {
                    continue;
                };
                let applied = match policy_from_row(&st.metering, &namespace, Some(&row), now)
                    .manifest_retention
                {
                    None => Vec::new(),
                    Some(r) => {
                        let bytes = serde_json::to_vec(&r)
                            .map_err(|e| StoreError::Backend(e.to_string()))?;
                        blake3::hash(&bytes).as_bytes().to_vec()
                    }
                };
                page.push((applied_key(&namespace), applied, namespace));
            }
            tx.prefetch(&mut page.iter().map(|(k, _, _)| (Table::Due, k.clone())))?;
            let mut changed = Vec::new();
            for change in page {
                if tx.get(Table::Due, &change.0)?.unwrap_or_default() != change.1 {
                    changed.push(change);
                }
            }
            Ok::<_, StoreError>((changed, rows.last().map(|(k, _)| k.clone())))
        })
        .await?;
        changes.extend(page);
        let Some(last) = last else {
            return Ok(changes);
        };
        after = last;
    }
}

/// There is no index of spaces by namespace. Read all spaces once for any number of
/// changed manifests.
async fn visit_namespaces(state: &AppState, changes: &[Change], now: Ms) -> Result<(), StoreError> {
    let names: Arc<std::collections::HashSet<String>> =
        Arc::new(changes.iter().map(|(_, _, ns)| ns.clone()).collect());
    let mut after = Vec::new();
    loop {
        let names = names.clone();
        let (spaces, last) = run_read(state.meta.clone(), move |tx| {
            let range = KeyRange::new(Bound::Excluded(&after), Bound::Unbounded);
            let rows = tx.scan(Table::Space, range, PAGE, Dir::Asc)?;
            let mut spaces: Vec<[u8; 16]> = Vec::new();
            for (k, v) in &rows {
                if let Ok(row) = decode_row::<SpaceRow>(Table::Space, v)
                    && row.status == "active"
                    && names.contains(&row.namespace)
                {
                    spaces.push(tables::space::decode_key(k)?.space_id);
                }
            }
            Ok::<_, StoreError>((spaces, rows.last().map(|(k, _)| k.clone())))
        })
        .await?;
        reconcile(state, spaces, now).await?;
        let Some(last) = last else {
            return Ok(());
        };
        after = last;
    }
}
