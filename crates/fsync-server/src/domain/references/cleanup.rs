//! Durable, bounded physical cascade. A page removes its own work from the
//! reverse index in the same transaction. Retrying always starts at the first
//! remaining row. Authority was already removed by the signed tombstone.
use super::*;
use crate::domain::manifests::unref_manifest;
use crate::store::K;

pub(super) fn schedule(
    tx: &mut (impl WriteTx + ?Sized),
    id: LibraryId,
    event: u64,
    prefix: K,
) -> DbResult<()> {
    let k = key(CLEANUP, id).u64(event).id(&prefix.as_slice()[..1]);
    tx.put(T, k.as_slice(), prefix.as_slice())
}

fn remove_if_same(tx: &mut dyn WriteTx, index: K, expected: RefId) -> DbResult<()> {
    if cbor::<RefId>(tx, index.clone())? == Some(expected) {
        tx.delete(T, index.as_slice())?;
    }
    Ok(())
}

pub(super) fn unlink(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    k: &LinkKey,
    mut row: Association,
) -> DbResult<()> {
    delivery::retire_path(
        tx,
        id,
        &k.object,
        Path {
            kind: Recipient::Link,
            id: k.id,
        },
        &row,
        delivery::PathChange::Remove,
    )?;
    tx.delete(
        T,
        path_key(id, k.object.id, Recipient::Link, k.id).as_slice(),
    )?;
    for index in [by_object(id, k), by_album(id, k), by_policy(id, k)] {
        remove_if_same(tx, index, k.id)?;
    }
    row.closed = true;
    put(tx, alias(LINK, id, k.id), &row)
}

pub(super) fn revoke(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    g: &Direct,
    mut row: Association,
) -> DbResult<()> {
    delivery::retire_path(
        tx,
        id,
        &g.object,
        Path {
            kind: Recipient::Direct,
            id: g.id,
        },
        &row,
        delivery::PathChange::Remove,
    )?;
    tx.delete(
        T,
        path_key(id, g.object.id, Recipient::Direct, g.id).as_slice(),
    )?;
    remove_if_same(
        tx,
        endpoint(DIRECT_OBJECT, id, &g.object).id(&g.audience.space.0),
        g.id,
    )?;
    remove_if_same(
        tx,
        key(DIRECT_AUDIENCE, id).id(&g.audience.space.0).id(&g.id.0),
        g.id,
    )?;
    row.closed = true;
    put(tx, alias(DIRECT, id, g.id), &row)
}

// Each job may be empty. Limit both the job scans and the actual work.
const JOBS_PER_PAGE: usize = 8;

/// Drain at most one page from a single library. Several short cleanup
/// jobs can share the transaction and its row budget.
pub fn page(tx: &mut dyn WriteTx, now: Ms, requested: usize) -> DbResult<usize> {
    drain_page(tx, None, now, requested, JOBS_PER_PAGE)
}

fn drain_page(
    tx: &mut dyn WriteTx,
    selected: Option<&[u8]>,
    now: Ms,
    requested: usize,
    jobs: usize,
) -> DbResult<usize> {
    let limit = tx.maintenance_page(requested.clamp(1, 128)).clamp(1, 128);
    let mut buf = Vec::new();
    let library = selected.and_then(|key| key.get(..17)).unwrap_or(&[CLEANUP]);
    let mut range = KeyRange::prefix(library, &mut buf);
    if let Some(key) = selected {
        range = range.with_start(std::ops::Bound::Included(key));
    }
    let page = tx.scan(T, range, jobs.min(limit), Dir::Asc)?;
    let Some((first, _)) = page.first() else {
        return Ok(0);
    };
    if selected.is_some_and(|key| key != first) {
        // Another worker finished this turn between selection and execution.
        return Ok(0);
    }
    let mut drained = 0;
    for (job, prefix) in &page {
        if drained == limit || job.get(..17) != first.get(..17) {
            break;
        }
        drained += drain(tx, job, prefix, now, limit - drained)?;
    }
    Ok(drained)
}

fn drain(
    tx: &mut dyn WriteTx,
    job: &[u8],
    prefix: &[u8],
    now: Ms,
    limit: usize,
) -> DbResult<usize> {
    let mut buf = Vec::new();
    let kind = *prefix.first().ok_or_else(bad)?;
    let id = prefix
        .get(1..17)
        .and_then(LibraryId::from_bytes)
        .ok_or_else(bad)?;
    let length = match kind {
        BY_ALBUM | BY_OBJECT | DIRECT_OBJECT => 41,
        BY_POLICY | MEDIA | BY_AUDIENCE | DIRECT_AUDIENCE => 33,
        DELIVERY | GENERATION_DELIVERY => 25,
        _ => return Err(bad()),
    };
    if prefix.len() != length
        || job.len() != 26
        || job.get(1..17) != Some(id.as_ref())
        || job.get(25) != Some(&kind)
    {
        return Err(bad());
    }
    let rows = tx.scan(T, KeyRange::prefix(prefix, &mut buf), limit, Dir::Asc)?;
    for (k, value) in &rows {
        match kind {
            BY_AUDIENCE => {
                // One album can have millions of links. Queue that prefix
                // independently, keyed by the unique current label event.
                let ep = decode::<Endpoint>(value)?;
                let mut album: Album = load(tx, alias(ALBUM, id, ep.id))?.ok_or_else(bad)?;
                let expected = key(BY_AUDIENCE, id).id(&album.audience.0).id(&ep.id.0);
                if k != expected.as_slice() || album.generation != ep.incarnation {
                    return Err(bad());
                }
                album.closed = true;
                put(tx, alias(ALBUM, id, ep.id), &album)?;
                schedule(tx, id, album.event, endpoint(BY_ALBUM, id, &ep))?;
                tx.delete(T, k)?;
            }
            BY_ALBUM | BY_OBJECT | BY_POLICY => {
                let alias_id = decode::<RefId>(value)?;
                let row: Association = load(tx, alias(LINK, id, alias_id))?.ok_or_else(bad)?;
                let l = link(tx, id, row.event)?;
                let expected = match kind {
                    BY_ALBUM => by_album(id, &l.key),
                    BY_OBJECT => by_object(id, &l.key),
                    _ => by_policy(id, &l.key),
                };
                if l.key.id != alias_id || expected.as_slice() != k {
                    return Err(bad());
                }
                unlink(tx, id, &l.key, row)?;
            }
            DIRECT_OBJECT | DIRECT_AUDIENCE => {
                let alias_id = decode::<RefId>(value)?;
                let row: Association = load(tx, alias(DIRECT, id, alias_id))?.ok_or_else(bad)?;
                let g = grant(tx, id, row.event)?;
                let expected = if kind == DIRECT_AUDIENCE {
                    key(DIRECT_AUDIENCE, id).id(&g.audience.space.0).id(&g.id.0)
                } else {
                    endpoint(DIRECT_OBJECT, id, &g.object).id(&g.audience.space.0)
                };
                if g.id != alias_id || expected.as_slice() != k {
                    return Err(bad());
                }
                revoke(tx, id, &g, row)?;
            }
            DELIVERY | GENERATION_DELIVERY => {
                tx.delete(T, k)?;
            }
            MEDIA => {
                let lib: Library = load(tx, key(LIBRARY, id))?.ok_or_else(bad)?;
                let manifest = decode::<fsync_proto::ids::ManifestId>(value)?;
                if k.get(prefix.len()..) != Some(manifest.as_ref()) {
                    return Err(bad());
                }
                unref_manifest(tx, &lib.owner.0, &lib.source.0, &manifest.0, now)?;
                tx.delete(T, k)?;
            }
            _ => return Err(bad()),
        }
    }
    if rows.len() < limit {
        tx.delete(T, job)?;
    }
    Ok(rows.len())
}

/// Advance the reference portion of a source space purge. The enclosing
/// worker releases every manifest in the source, including those retained
/// for trash recovery. Never unref the same manifest a second time here.
pub(crate) fn purge_source(
    tx: &mut (impl WriteTx + ?Sized),
    space: [u8; 16],
    mut stage: u8,
) -> DbResult<(u64, Option<u8>)> {
    let space = SpaceId(space);
    let Some(id) = cbor::<LibraryId>(tx, origin(space))? else {
        return Ok((0, None));
    };
    let lib = load::<Library>(tx, key(LIBRARY, id))?.ok_or_else(bad)?;
    if lib.source != space {
        return Ok((0, None));
    }
    // Drain outstanding jobs first so the regular worker never sees a
    // partially removed library. A restart repeats the empty prefix scans.
    let limit = tx.maintenance_page(128).clamp(1, 128);
    while stage <= LAST {
        let kind = match stage {
            0 => CLEANUP,
            LIBRARY | ORIGIN | CLEANUP => {
                stage += 1;
                continue;
            }
            n => n,
        };
        let prefix = key(kind, id);
        let mut buf = Vec::new();
        let page = tx.scan_capped(
            T,
            KeyRange::prefix(prefix.as_slice(), &mut buf),
            limit,
            Dir::Asc,
            2 << 20,
        )?;
        if page.is_empty() {
            stage += 1;
            continue;
        }
        let mut charged = 0;
        let n = page.len() as u64;
        for (k, v) in page {
            if kind == AUDIENCES {
                let audience = decode::<Epoch>(&v)?.space;
                if audience != space && cbor::<LibraryId>(tx, origin(audience))? == Some(id) {
                    tx.delete(T, origin(audience).as_slice())?;
                }
            } else if kind == ARCHIVE {
                charged += v.len() as u64;
            }
            tx.delete(T, &k)?;
        }
        crate::domain::manifests::sub_clamped(
            tx,
            tables::ns_used::T,
            &tables::ns_used::key(&lib.owner.0, &lib.namespace),
            charged,
        )?;
        return Ok((n, Some(stage)));
    }
    tx.delete(T, origin(space).as_slice())?;
    tx.delete(T, key(LIBRARY, id).as_slice())?;
    Ok((2, None))
}

// Commit the scheduling position separately. A malformed job must roll back
// all its writes without forcing the next transaction back to the same key.
fn choose(
    tx: &mut dyn WriteTx,
    failed: &std::collections::BTreeSet<Vec<u8>>,
) -> DbResult<Option<Vec<u8>>> {
    use crate::store::{Table, prefix_successor};
    use std::ops::Bound;
    const TURN: &[u8] = b"shared-references/cleanup-turn";
    let previous = tx.get(Table::Transient, TURN)?;
    let mut resume = Vec::new();
    if let Some(last) = &previous {
        prefix_successor(last, &mut resume);
    }
    let mut upper = Vec::new();
    let range = KeyRange::prefix(&[CLEANUP], &mut upper);
    for part in 0..2 {
        if part == 0 && resume.is_empty() {
            continue;
        }
        let range = if part == 0 {
            range.with_start(Bound::Included(resume.as_slice()))
        } else {
            range
        };
        let jobs = tx.scan(T, range, failed.len() + 1, Dir::Asc)?;
        if let Some((job, _)) = jobs.into_iter().find(|(k, _)| !failed.contains(k)) {
            // Start after this whole library next time, even when its first
            // cascade has millions of rows. Wrap when no later work exists.
            tx.put(Table::Transient, TURN, &job[..job.len().min(17)])?;
            return Ok(Some(job));
        }
    }
    if previous.is_some() {
        tx.delete(Table::Transient, TURN)?;
    }
    Ok(None)
}

/// Give the cursor backlog and cascade queue independent wall-clock budgets.
/// Each page commits separately. A failed job stays queued for the next pass.
pub(crate) async fn maintain(state: &AppState) -> ApiResult<u64> {
    use crate::runtime::Instant;
    use crate::store::run_write;
    use std::time::Duration;
    if !state.cfg.shared_refs {
        return Ok(0);
    }
    let now = state.now_ms();
    let mut total = 0;
    let mut error = None;
    let cursor_start = Instant::now();
    for _ in 0..256 {
        let result = run_write(state.meta.clone(), move |tx| expire_cursors(tx, now, 256)).await;
        match result {
            Ok(0) => break,
            Ok(n) => total += n as u64,
            Err(e) => {
                error = Some(e);
                break;
            }
        }
        if cursor_start.elapsed() >= Duration::from_secs(1) {
            break;
        }
    }
    let cleanup_start = Instant::now();
    let mut failed = std::collections::BTreeSet::new();
    let mut jobs = JOBS_PER_PAGE;
    for _ in 0..512 {
        let skip = failed.clone();
        let Some(job) = run_write(state.meta.clone(), move |tx| choose(tx, &skip)).await? else {
            break;
        };
        let k = job.clone();
        let result = run_write(state.meta.clone(), move |tx| {
            drain_page(tx, Some(&k), now, 128, jobs)
        })
        .await;
        match result {
            Ok(n) => total += n as u64,
            Err(e) => {
                error.get_or_insert(e);
                // A later job may have failed. Retry the rolled-back
                // work one job at a time before skipping any key.
                if jobs > 1 {
                    jobs = 1;
                } else {
                    failed.insert(job);
                    if failed.len() >= 64 {
                        break;
                    }
                }
            }
        }
        if cleanup_start.elapsed() >= Duration::from_secs(1) {
            break;
        }
    }
    error.map_or(Ok(total), |e| Err(e.into()))
}
