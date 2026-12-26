//! Bounded scans of one collection and one relation. A cursor can point
//! past dead rows. Never expose those keys to a newly admitted reader.
use super::*;
use crate::store::{K, Table};
use std::ops::Bound;

const TTL: Ms = 300_000;
const CURSORS: Table = Table::Transient;

fn expired() -> ApiError {
    ApiError::new(ErrorCode::CursorExpired)
}

// Use the feed's expiry index with a different token length. Neither
// endpoint accepts the other's token. The server keeps the scan position.
fn resume_key(req: &Request<'_>, q: &SelectLinks, token: &Bytes) -> ApiResult<K> {
    let Principal::Session { session, .. } = req.principal else {
        return Err(ApiError::unauthorized());
    };
    let mut filter = q.clone();
    filter.cursor = None;
    Ok(feed::token_key(token)
        .id(&session.account_id)
        .id(&session.device_id)
        .id(&filter.to_cbor()))
}

/// Resolve current authority before processing a continuation or revealing
/// whether a predicate was valid. Index-only relations remain owner-only.
pub fn query(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &SelectLinks,
) -> ApiResult<LinkPage> {
    if !state.cfg.shared_refs {
        return Err(ApiError::not_found());
    }
    if q.minimum != VERSION {
        return Err(ApiError::invalid("unsupported relation query version"));
    }
    let id = q.library;
    let req = Request {
        state,
        principal: p,
        id,
        now: state.now_ms(),
    };
    let lib = req.library(tx)?;
    let album = mutate::live_album(tx, id, &q.collection).map_err(delivery::conceal)?;
    let rel = mutate::relation(tx, id, q.policy).map_err(delivery::conceal)?;
    let owner = req.account()? == lib.owner;
    if owner {
        req.owner(tx, &lib)?;
    } else if !rel.grants || !state.cfg.shared_ref_grants {
        return Err(ApiError::not_found());
    }
    let auth = req
        .auth(
            tx,
            album.audience,
            if owner { Need::Owner } else { Need::Read },
        )
        .map_err(delivery::conceal)?;
    if auth.space.owner != lib.owner.0
        || auth.space.namespace != lib.namespace
        || (auth.space.confidentiality == fsync_proto::Confidentiality::Plaintext) != lib.readable
    {
        return Err(ApiError::not_found());
    }
    if lib.cut != q.cut {
        return Err(changed());
    }
    let Action::Declare(policy) = signed(tx, id, rel.event)?.statement.action else {
        return Err(bad().into());
    };
    if policy.id != q.policy || rel.grants != (policy.access == Access::ReadCurrent) {
        return Err(bad().into());
    }
    if q.predicate.as_ref().is_some_and(|f| !f.allowed(&policy)) {
        return Err(ApiError::invalid(
            "comparison outside the signed declaration",
        ));
    }
    let prefix = endpoint(BY_ALBUM, id, &q.collection).id(&q.policy.0);
    let mut end = Vec::new();
    let mut range = KeyRange::prefix(prefix.as_slice(), &mut end);
    let after;
    let mut until = req.now.saturating_add(TTL);
    if let Some(token) = &q.cursor {
        if token.0.len() != 41 || token.0[8] != 1 {
            return Err(expired());
        }
        until = Ms::from_be_bytes(token.0[..8].try_into().map_err(|_| expired())?);
        if until <= req.now {
            return Err(expired());
        }
        let k = resume_key(&req, q, token)?;
        after = tx
            .get(CURSORS, k.as_slice())?
            .filter(|v| v.starts_with(prefix.as_slice()))
            .ok_or_else(expired)?;
        range = range.with_start(Bound::Excluded(&after));
    }
    let mut rows = tx.scan(T, range, QUERY_ROWS + 1, Dir::Asc)?;
    let more = rows.len() > QUERY_ROWS;
    rows.truncate(QUERY_ROWS);
    let mut page = LinkPage {
        cut: q.cut,
        matched: 0,
        links: Vec::new(),
        next: None,
    };
    let ids = rows
        .iter()
        .map(|(_, v)| decode::<RefId>(v))
        .collect::<DbResult<Vec<_>>>()?;
    tx.prefetch(&mut ids.iter().map(|&i| (T, alias(LINK, id, i).into_vec())))?;
    let mut candidates = Vec::with_capacity(ids.len());
    for (index, &i) in rows.iter().zip(&ids) {
        let row = load::<Association>(tx, alias(LINK, id, i))?.ok_or_else(bad)?;
        if !row.closed {
            candidates.push((&index.0, i, row));
        }
    }
    tx.prefetch(&mut candidates.iter().flat_map(|(_, _, r)| {
        let attrs = (q.predicate.is_some() && r.attributes != r.event).then_some(r.attributes);
        std::iter::once(r.event)
            .chain(attrs)
            .map(|n| (T, event_key(id, n).into_vec()))
    }))?;
    let mut selected = Vec::new();
    for (index, i, row) in candidates {
        let add = link(tx, id, row.event)?;
        let k = add.key;
        if k.id != i
            || k.policy != policy.id
            || k.collection != q.collection
            || by_album(id, &k).as_slice() != index
            || add.audience.space != album.audience
        {
            return Err(bad().into());
        }
        if let Some(filter) = &q.predicate {
            let values = if row.event == row.attributes {
                add.attributes.public
            } else {
                let edit = signed(tx, id, row.attributes)?.statement;
                if edit.digest() != row.attribute_hash {
                    return Err(bad().into());
                }
                match edit.action {
                    Action::Annotate(a) if a.key == k => a.attributes.public,
                    _ => return Err(bad().into()),
                }
            };
            if !policy.accepts(&values) {
                return Err(bad().into());
            }
            if !filter.matches(&values) {
                continue;
            }
        }
        selected.push(k);
    }
    tx.prefetch(&mut selected.iter().flat_map(|k| {
        [
            (T, alias(OBJECT, id, k.object.id).into_vec()),
            (T, by_object(id, k).into_vec()),
        ]
    }))?;
    for k in selected {
        // The reverse index can outlive a signed trash or restore until
        // maintenance catches up. The endpoint lifetime is authoritative.
        let Some(object) = load::<Object>(tx, alias(OBJECT, id, k.object.id))? else {
            continue;
        };
        if !object.live(&k.object) {
            continue;
        }
        if cbor::<RefId>(tx, by_object(id, &k))? != Some(k.id) {
            return Err(bad().into());
        }
        page.matched += 1;
        if !q.count_only {
            page.links.push(k.id);
        }
    }
    if more {
        let random = crate::ids::random_bytes::<32>()?;
        let token = Bytes([until.to_be_bytes().as_slice(), &[1], &random].concat());
        let k = resume_key(&req, q, &token)?;
        tx.put(CURSORS, k.as_slice(), &rows.last().ok_or_else(bad)?.0)?;
        page.next = Some(token);
    }
    Ok(page)
}
