//! A deleted audience no longer authorizes requests. Its original signed
//! membership statements are needed to authenticate the source journal,
//! including edits made by a collection writer. Move that prefix during
//! normal space purge and release it with the source library.
use super::*;

fn closed(id: LibraryId, space: SpaceId) -> crate::store::K {
    key(CLOSED, id).id(&space.0)
}

fn record(id: LibraryId, space: SpaceId, n: u32) -> crate::store::K {
    key(ARCHIVE, id).id(&space.0).u64(n.into())
}

pub(super) fn close(
    tx: &mut (impl WriteTx + ?Sized),
    id: LibraryId,
    space: SpaceId,
    event: u64,
) -> DbResult<()> {
    for kind in [BY_AUDIENCE, DIRECT_AUDIENCE] {
        cleanup::schedule(tx, id, event, key(kind, id).id(&space.0))?;
    }
    let last: Epoch = cbor(tx, audience_key(id, space))?.ok_or_else(bad)?;
    put_cbor(tx, closed(id, space), &last)
}

/// If the active source still needs this evidence, move it atomically
/// instead of uncharging it when the deleted audience is purged.
pub(crate) fn retain_entry(
    tx: &mut (impl WriteTx + ?Sized),
    space: &[u8; 16],
    n: u32,
    bytes: &[u8],
) -> DbResult<bool> {
    let space = SpaceId(*space);
    let Some(id) = cbor::<LibraryId>(tx, origin(space))? else {
        return Ok(false);
    };
    let Some(last) = cbor::<Epoch>(tx, closed(id, space))? else {
        return Ok(false);
    };
    if n >= last.length {
        return Ok(false);
    }
    let Some(lib) = load::<Library>(tx, key(LIBRARY, id))? else {
        return Ok(false);
    };
    if lib.source == space
        || !tables::space::T
            .get(tx, &tables::space::key(&lib.source.0))?
            .is_some_and(|s| s.status == "active")
    {
        return Ok(false);
    }
    tx.put(T, record(id, space, n).as_slice(), bytes)?;
    Ok(true)
}

pub fn archive(
    state: &AppState,
    tx: &mut dyn ReadTx,
    principal: &Principal,
    q: &Archive,
) -> ApiResult<EvidencePage> {
    if !state.cfg.shared_refs {
        return Err(ApiError::not_found());
    }
    let req = Request {
        state,
        principal,
        id: q.library,
        now: state.now_ms(),
    };
    let lib = req.library(tx)?;
    req.owner(tx, &lib)?;
    let last = cbor::<Epoch>(tx, closed(req.id, q.space))?.ok_or_else(ApiError::not_found)?;
    if last.space != q.space || lib.source == q.space || q.start >= last.length {
        return Err(ApiError::not_found());
    }
    let mut entries = Vec::new();
    let mut size = 0;
    for n in (q.start..last.length).take(128) {
        let bytes = match tx.get(T, record(req.id, q.space, n).as_slice())? {
            Some(raw) => raw,
            None => {
                tables::keyring::T
                    .get(tx, &tables::keyring::key(&q.space.0, n))?
                    .ok_or_else(bad)?
                    .entry
            }
        };
        if !entries.is_empty() && size + bytes.len() > 1024 * 1024 {
            break;
        }
        size += bytes.len();
        entries.push(Bytes(bytes));
    }
    Ok(EvidencePage { last, entries })
}
