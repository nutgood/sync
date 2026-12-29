//! Bounded scans of one collection and one relation. A cursor can point
//! past dead rows. Never expose those keys to a newly admitted reader.
use super::*;
use crate::store::{K, KeyReader};
use fsync_crypto::{aead, secret::AeadKey};
use std::ops::Bound;
use zeroize::Zeroizing;

const TTL: Ms = 300_000;
const CURSOR_DOMAIN: &[u8] = b"fsync/references/query/1";
// Discriminator zero is reserved for durable, cluster-wide reference data.
const CURSOR_KEY: &[u8] = b"\x00query/1";

// All API replicas need the same cursor key, including after a restart.
// This is independent of the application's content and signing keys.
// PostgreSQL drops transient state on promotion. Use the replicated
// reference table so survivors and newly started replicas still agree.
pub(crate) fn cursor_key(tx: &mut dyn WriteTx) -> DbResult<AeadKey> {
    if let Some(raw) = tx.get(T, CURSOR_KEY)? {
        let raw = Zeroizing::new(raw);
        return AeadKey::from_slice(&raw).map_err(|_| StoreError::corrupt(T, "invalid query key"));
    }
    let key =
        AeadKey::generate().map_err(|_| StoreError::Backend("query key unavailable".into()))?;
    tx.put(T, CURSOR_KEY, key.expose_secret())?;
    Ok(key)
}

fn expired() -> ApiError {
    ApiError::new(ErrorCode::CursorExpired)
}

fn binding(req: &Request<'_>, q: &SelectLinks, until: Ms) -> ApiResult<K> {
    let Principal::Session { session, .. } = req.principal else {
        return Err(ApiError::unauthorized());
    };
    let mut filter = q.clone();
    filter.cursor = None;
    Ok(K::new()
        .id(CURSOR_DOMAIN)
        .id(&session.account_id)
        .id(&session.device_id)
        .ms(until)
        .id(&filter.to_cbor()))
}

// The suffix might name a previously deleted object. Encrypt it even
// for count-only replies, bound to this exact selection and device.
fn seal(req: &Request<'_>, q: &SelectLinks, suffix: &[u8]) -> ApiResult<Bytes> {
    let key = req
        .state
        .reference_cursor_key
        .as_ref()
        .ok_or_else(expired)?;
    let until = req.now.saturating_add(TTL);
    let nonce = aead::random_nonce().map_err(ApiError::internal)?;
    let sealed = aead::seal(key, &nonce, binding(req, q, until)?.as_slice(), suffix);
    Ok(Bytes(
        [until.to_be_bytes().as_slice(), &nonce, &sealed].concat(),
    ))
}

fn resume(req: &Request<'_>, q: &SelectLinks, token: &Bytes) -> ApiResult<Vec<u8>> {
    let key = req
        .state
        .reference_cursor_key
        .as_ref()
        .ok_or_else(expired)?;
    let bytes = &token.0;
    if bytes.len() != 8 + 24 + 24 + 16 {
        return Err(expired());
    }
    let until = Ms::from_be_bytes(bytes[..8].try_into().map_err(|_| expired())?);
    if until <= req.now {
        return Err(expired());
    }
    let nonce = bytes[8..32].try_into().map_err(|_| expired())?;
    aead::open(key, nonce, binding(req, q, until)?.as_slice(), &bytes[32..]).map_err(|_| expired())
}

/// Resolve current authority before processing a continuation or revealing
/// whether a predicate was valid. Index-only relations remain owner-only.
pub fn query(
    state: &AppState,
    tx: &mut dyn ReadTx,
    p: &Principal,
    q: &SelectLinks,
) -> ApiResult<LinkPage> {
    if !state.cfg.shared_refs {
        return Err(ApiError::not_found());
    }
    let limit = usize::from(q.limit);
    if q.minimum != VERSION || !(1..=QUERY_ROWS).contains(&limit) {
        return Err(ApiError::invalid(
            "unsupported relation query version or page size",
        ));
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
    // Membership and lifetime changes have a global floor. A link
    // change in another audience does not affect this selection. A
    // changed field matters only to a filtered list or count.
    if q.cut == 0 || q.cut > lib.cut {
        return Err(changed());
    }
    if q.cut < lib.cut {
        if lib.query_floor == 0
            || (q.cut < lib.query_floor
                && !removals::unchanged(tx, id, lib.query_floor, q.cut, album.audience)?)
        {
            return Err(changed());
        }
        let bounds = [
            Some(audience_cut(id, album.audience)),
            q.predicate
                .as_ref()
                .map(|_| last_annotation(id, &q.collection, q.policy)),
        ];
        for bound in bounds.into_iter().flatten() {
            if cbor::<u64>(tx, bound)?.is_some_and(|at| at > q.cut) {
                return Err(changed());
            }
        }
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
    let position = q
        .cursor
        .as_ref()
        .map(|token| resume(&req, q, token))
        .transpose()?;
    let (mut page, next) = select(tx, q, &policy, position.as_deref())?;
    if let Some(suffix) = next {
        page.next = Some(seal(&req, q, &suffix)?);
    }
    Ok(page)
}

// Only the request boundary handles sealed tokens. The index has no
// per-cursor persistence and never returns a dead row to the caller.
pub(super) fn select(
    tx: &mut dyn ReadTx,
    q: &SelectLinks,
    policy: &Policy,
    position: Option<&[u8]>,
) -> ApiResult<(LinkPage, Option<Vec<u8>>)> {
    let limit = usize::from(q.limit);
    let prefix = endpoint(BY_ALBUM, q.library, &q.collection).id(&q.policy.0);
    let mut end = Vec::new();
    let mut range = KeyRange::prefix(prefix.as_slice(), &mut end);
    let after;
    if let Some(suffix) = position {
        after = prefix.clone().id(suffix);
        range = range.with_start(Bound::Excluded(after.as_slice()));
    }
    let mut rows = tx.scan(T, range, limit + 1, Dir::Asc)?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let mut page = LinkPage {
        cut: q.cut,
        matched: 0,
        links: Vec::new(),
        next: None,
    };
    scan_matches(tx, q, policy, prefix.as_slice(), &rows, &mut page)?;
    let next = if more {
        let last = &rows.last().ok_or_else(bad)?.0;
        Some(
            last.strip_prefix(prefix.as_slice())
                .ok_or_else(bad)?
                .to_vec(),
        )
    } else {
        None
    };
    Ok((page, next))
}

// The two indexes are installed and removed in the same transaction.
// The forward tuple already contains both endpoints. Cross-check the
// reverse tuple and object lifetime without reading private descriptors.
fn scan_matches(
    tx: &mut dyn ReadTx,
    q: &SelectLinks,
    policy: &Policy,
    prefix: &[u8],
    rows: &[(Vec<u8>, Vec<u8>)],
    page: &mut LinkPage,
) -> ApiResult<()> {
    let id = q.library;
    let keys = rows
        .iter()
        .map(|(raw, value)| {
            let mut key = KeyReader::new(T, raw.strip_prefix(prefix).ok_or_else(bad)?);
            let object = Endpoint {
                id: RefId(key.id()?),
                incarnation: key.u64()?,
            };
            key.finish()?;
            Ok(LinkKey {
                object,
                collection: q.collection.clone(),
                policy: q.policy,
                id: decode::<RefId>(value)?,
            })
        })
        .collect::<DbResult<Vec<_>>>()?;
    // Stay within the common point-read batch on PostgreSQL and FDB.
    for wave in keys.chunks(512) {
        tx.prefetch(&mut wave.iter().flat_map(|k| {
            [
                (T, alias(OBJECT, id, k.object.id).into_vec()),
                (T, by_object(id, k).into_vec()),
                (T, alias(LINK, id, k.id).into_vec()),
            ]
        }))?;
        let mut live = Vec::with_capacity(wave.len());
        for k in wave {
            let Some(object) = load::<Object>(tx, alias(OBJECT, id, k.object.id))? else {
                continue;
            };
            if !object.live(&k.object) {
                continue;
            }
            let row = load::<Association>(tx, alias(LINK, id, k.id))?.ok_or_else(bad)?;
            if row.closed || cbor::<RefId>(tx, by_object(id, k))? != Some(k.id) {
                return Err(bad().into());
            }
            live.push((k, row));
        }
        if q.predicate.is_some() {
            // Old associations have no field projection. Fetch those
            // records together, in batches small enough for PostgreSQL
            // to cache signed records containing 8 KiB attributes.
            let events = live
                .iter()
                .filter(|(_, row)| row.public.is_none())
                .map(|(_, row)| row.attributes)
                .collect::<Vec<_>>();
            for batch in events.chunks(32) {
                tx.prefetch(
                    &mut batch
                        .iter()
                        .map(|&event| (T, event_key(id, event).into_vec())),
                )?;
            }
        }
        for (k, row) in live {
            if let Some(filter) = &q.predicate {
                let values = match row.public {
                    Some(values) => values
                        .into_iter()
                        .map(|(field, value)| Value { field, value })
                        .collect(),
                    // A library created before the projection existed can
                    // still be queried using the signed record itself.
                    None => {
                        let record = signed(tx, id, row.attributes)?.statement;
                        if record.digest() != row.attribute_hash {
                            return Err(bad().into());
                        }
                        match record.action {
                            Action::Link(l) if l.key == *k => l.attributes.public,
                            Action::Annotate(a) if a.key == *k => a.attributes.public,
                            _ => return Err(bad().into()),
                        }
                    }
                };
                if !policy.accepts(&values) {
                    return Err(bad().into());
                }
                if !filter.matches(&values) {
                    continue;
                }
            }
            page.matched += 1;
            if !q.count_only {
                page.links.push(k.id);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Dir, KeyRange, MetaStore, SqliteStore, Table, run_write};
    use std::sync::Arc;

    #[tokio::test]
    async fn active_and_restarted_replicas_share_cursors_after_transient_loss() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("server.sqlite");
        let db: Arc<dyn MetaStore> = Arc::new(SqliteStore::open(&file).unwrap());
        let (a, b) = tokio::join!(
            run_write(db.clone(), cursor_key),
            run_write(db.clone(), cursor_key)
        );
        let running = a.unwrap();
        assert!(running.expose_secret() == b.unwrap().expose_secret());
        // Simulate losing unlogged state. Only the restarted API reloads its key.
        run_write(db, |tx| -> DbResult<()> {
            for (k, _) in tx.scan(Table::Transient, KeyRange::all(), 100, Dir::Asc)? {
                tx.delete(Table::Transient, &k)?;
            }
            Ok(())
        })
        .await
        .unwrap();
        let reopened = Arc::new(SqliteStore::open(&file).unwrap());
        let restarted = run_write(reopened, cursor_key).await.unwrap();
        assert!(running.expose_secret() == restarted.expose_secret());
    }
}
