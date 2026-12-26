//! Durable, bounded physical cascade. A page removes its own work from the
//! reverse index in the same transaction. Retrying always starts at the first
//! remaining row. Authority was already removed by the signed tombstone.
use super::*;
use crate::domain::manifests::unref_manifest;
use crate::store::K;

pub(super) fn schedule(tx: &mut dyn WriteTx, id: LibraryId, event: u64, prefix: K) -> DbResult<()> {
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

/// Drain at most one page. No network or file I/O takes place in the transaction.
pub fn page(tx: &mut dyn WriteTx, now: Ms, requested: usize) -> DbResult<usize> {
    let limit = tx.maintenance_page(requested.clamp(1, 128)).max(1);
    let mut buf = Vec::new();
    let Some((job, prefix)) = tx
        .scan(T, KeyRange::prefix(&[CLEANUP], &mut buf), 1, Dir::Asc)?
        .pop()
    else {
        return Ok(0);
    };
    let kind = *prefix.first().ok_or_else(bad)?;
    let id = prefix
        .get(1..17)
        .and_then(LibraryId::from_bytes)
        .ok_or_else(bad)?;
    if job.get(1..17) != Some(id.as_ref()) || job.get(25) != Some(&kind) {
        return Err(bad());
    }
    let rows = tx.scan(T, KeyRange::prefix(&prefix, &mut buf), limit, Dir::Asc)?;
    for (k, value) in &rows {
        match kind {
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
            DIRECT_OBJECT => {
                let alias_id = decode::<RefId>(value)?;
                let row: Association = load(tx, alias(DIRECT, id, alias_id))?.ok_or_else(bad)?;
                let g = grant(tx, id, row.event)?;
                if g.id != alias_id
                    || endpoint(DIRECT_OBJECT, id, &g.object)
                        .id(&g.audience.space.0)
                        .as_slice()
                        != k
                {
                    return Err(bad());
                }
                revoke(tx, id, &g, row)?;
            }
            DELIVERY | GENERATION_DELIVERY => {
                if prefix.len() != 25 {
                    return Err(bad());
                }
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
        tx.delete(T, &job)?;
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
