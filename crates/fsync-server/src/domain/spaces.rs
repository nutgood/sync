//! Space reads, leases, checkpoints and deletion (server.md S-10.5.2-S-10.5.4,
//! S-10.5.6, S-10.5.8-S-10.5.10, S-9.13; spec 6.4-6.7, 7.5).

use std::time::Duration;

use bytes::Bytes;
use fsync_proto::ErrorCode;
use fsync_proto::api::{
    CheckpointInfo, Checkpoints, Lease, ObjectionInfo, Page, Role, SpacePage, SpaceSummary,
};
use fsync_proto::ids::{AccountId, EntryHash, Hash32, Head, ManifestId, SpaceId};
use fsync_proto::log::log_record_bytes;

use crate::auth::{Principal, SessionCtx};
use crate::clock::Ms;
use crate::domain::commit::{record_position, retry_secs};
use crate::domain::state::{
    Need, SpaceAuth, authorize_space, mark_space_tree_deleted, space_keys, space_tree,
    space_visible_to_device, wire_time,
};
use crate::error::{ApiError, ApiResult};
use crate::http::Pagination;
use crate::hub::SpaceEvent;
use crate::ids::{IdPrefix, mint_id};
use crate::state::{AppState, Effect};
use crate::store::tables::{self, LeaseRow};
use crate::store::{Dir, KeyRange, run_read, run_write};

/// Most keyring entries per `GET .../keyring` response (S-10.5.4).
pub const KEYRING_PAGE: usize = 10_000;
/// Byte cap of a `GET .../keyring` response (at least one entry; DOS-1/INT-1,
/// implementation note server-review-1).
pub const KEYRING_MAX_RESPONSE: usize = 16 << 20;
/// Default and largest `limit` of `GET .../log` (S-10.5.6).
pub const LOG_DEFAULT_LIMIT: usize = 1000;
pub const LOG_MAX_LIMIT: usize = 10_000;
/// Response size cap of `GET .../log` (at least one record is returned).
pub const LOG_MAX_RESPONSE: usize = 16 << 20;
/// Longest long-poll `wait` (S-10.5.6).
pub const MAX_WAIT_SECS: u64 = 30;
/// Lease lifetime (spec 7.5, S-10.5.8).
pub const LEASE_MS: Ms = 5_000;

/// `SpaceSummary` from an authorization (S-10.5.3).
fn summary(st: &AppState, tx: &mut dyn crate::ReadTx, a: &SpaceAuth) -> ApiResult<SpaceSummary> {
    let h = a
        .head
        .as_ref()
        .ok_or_else(|| ApiError::internal("space without head").space_id(a.space_id))?;
    Ok(SpaceSummary {
        #[cfg(target_arch = "wasm32")]
        inventory_at: {
            let _ = (st, tx);
            None
        },
        #[cfg(not(target_arch = "wasm32"))]
        inventory_at: if st.pools.enabled() {
            crate::pools::native::protected::requested(tx, a, h)?
        } else {
            None
        },
        space_id: SpaceId(a.space_id),
        namespace: a.space.namespace.clone(),
        owner: AccountId(a.space.owner),
        parent: a.space.parent.map(SpaceId),
        role: Role::parse(&a.role).unwrap_or(Role::Reader),
        checkpointer: a.checkpointer,
        seq: h.seq,
        head: Head(h.head),
        keyring_n: h.keyring_len.saturating_sub(1),
        keyring_hash: EntryHash(h.keyring_hash),
        oldest_seq: h.oldest_seq,
        region: a.space.region.clone(),
    })
}

/// `GET /v1/spaces/{id}` (S-10.5.3): Session or Link, Read.
pub async fn get_space(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
) -> ApiResult<SpaceSummary> {
    let st = state.clone();
    let p = p.clone();
    run_read(state.meta.clone(), move |tx| {
        let a = authorize_space(&st.chains, tx, &p, space, Need::Read, st.now_ms())?;
        summary(&st, tx, &a)
    })
    .await
}

/// `GET /v1/spaces` (S-10.5.2): the spaces this device can open, by space_id.
pub async fn list_spaces(
    state: &AppState,
    session: &SessionCtx,
    namespace: Option<String>,
    page: Pagination,
) -> ApiResult<Page<SpaceSummary>> {
    Ok(
        list_space_page(state, session, namespace, page, false, false)
            .await?
            .page,
    )
}

pub(crate) async fn list_space_page(
    state: &AppState,
    session: &SessionCtx,
    namespace: Option<String>,
    page: Pagination,
    partial: bool,
    recoverable: bool,
) -> ApiResult<SpacePage> {
    let after = match &page.after {
        Some(a) => Some(crate::http::parse_hex::<16>(a, "after")?),
        None => None,
    };
    let st = state.clone();
    let s = session.clone();
    let p = Principal::Session {
        ip: std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        session: session.clone(),
    };
    let (rows, account_chain_len) = run_read(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let chain = st
            .chains
            .load(tx, &s.account_id)?
            .ok_or_else(ApiError::unauthorized)?;
        // Merge the two sorted indexes before pagination, using the same
        // exclusive cursor. Direct shares that overlap a server grant appear
        // only once. Ordinary installations still need one range scan.
        #[cfg(not(target_arch = "wasm32"))]
        let shared = st.pools.has_imports()
            && chain.server_share_holder(&fsync_proto::ids::DeviceId(s.device_id));
        #[cfg(target_arch = "wasm32")]
        let shared = false;
        let indexes = [s.account_id, fsync_proto::keyring::SERVER_MEMBER.0];
        let subjects = &indexes[..if shared { 2 } else { 1 }];
        let mut out = Vec::new();
        let mut cursor = after;
        'outer: loop {
            // Fetch visibility and head rows in batches. Keep the normal
            // authorization path and the same snapshot for the whole page.
            let window = (page.limit + 1).clamp(64, 1000);
            let mut ids = Vec::new();
            #[cfg(not(target_arch = "wasm32"))]
            let mut common = Vec::new();
            for subject in subjects {
                let mut buf = Vec::new();
                let prefix = tables::account_space::prefix1(subject);
                let mut r = KeyRange::prefix(&prefix, &mut buf);
                let start = cursor.map(|sid| tables::account_space::key(subject, &sid));
                if let Some(c) = &start {
                    r = r.with_start(std::ops::Bound::Excluded(c.as_slice()));
                }
                for key in tables::account_space::T.scan_keys(tx, r, window, Dir::Asc)? {
                    let id = tables::account_space::decode_key(&key)?.space_id;
                    #[cfg(not(target_arch = "wasm32"))]
                    if *subject == fsync_proto::keyring::SERVER_MEMBER.0 {
                        common.push(id);
                    }
                    ids.push(id);
                }
            }
            if shared {
                ids.sort_unstable();
                ids.dedup();
                ids.truncate(window);
            }
            let last = ids.last().copied();
            let done = ids.len() < window;
            let keys = ids.iter().flat_map(|id| space_keys(id, &s.account_id));
            #[cfg(not(target_arch = "wasm32"))]
            let keys = keys.chain(
                common
                    .iter()
                    .take_while(|id| Some(**id) <= last)
                    .flat_map(crate::pools::native::sharing::membership_keys),
            );
            let mut page_keys = keys;
            tx.prefetch(&mut page_keys)?;
            for sid in ids {
                let Some(row) =
                    space_visible_to_device(&chain, tx, &s.account_id, &s.device_id, &sid, now)?
                else {
                    continue;
                };
                if namespace.as_ref().is_some_and(|n| *n != row.namespace) {
                    continue;
                }
                let a = authorize_space(&st.chains, tx, &p, sid, Need::Read, now)?;
                // Older clients only understand direct grants. Filter
                // before applying the page limit and deriving its cursor.
                if a.via_primary && !recoverable {
                    continue;
                }
                // Never hide an authorization or storage failure. A missing
                // head after successful authorization is local to this space.
                let item = if partial && a.head.is_none() {
                    Err(SpaceId(sid))
                } else {
                    Ok(summary(&st, tx, &a)?)
                };
                out.push((hex::encode(sid), item));
                if out.len() > page.limit {
                    break 'outer;
                }
            }
            if done {
                break;
            }
            cursor = last;
        }
        Ok::<_, ApiError>((out, recoverable.then(|| chain.len())))
    })
    .await?;
    let pg = Pagination {
        after: None,
        limit: page.limit,
    };
    let Page { items, next } = pg.page(rows);
    let mut result = SpacePage {
        account_chain_len,
        page: Page {
            items: Vec::with_capacity(items.len()),
            next,
        },
        unavailable: Vec::new(),
    };
    for item in items {
        match item {
            Ok(space) => result.page.items.push(space),
            Err(id) => result.unavailable.push(id),
        }
    }
    if !result.unavailable.is_empty() {
        tracing::warn!(
            count = result.unavailable.len(),
            "space listing encountered missing log heads"
        );
    }
    Ok(result)
}

/// `GET /v1/spaces/{id}/keyring` (S-10.5.4): raw entries `n > after` (from 0 when absent),
/// at most 10,000, as a CBOR sequence.
pub async fn keyring_get(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
    after: Option<u32>,
) -> ApiResult<Vec<u8>> {
    let st = state.clone();
    let p = p.clone();
    run_read(state.meta.clone(), move |tx| {
        authorize_space(&st.chains, tx, &p, space, Need::Read, st.now_ms())?;
        let start = match after {
            Some(a) => match a.checked_add(1) {
                Some(s) => s,
                None => return Ok(Vec::new()),
            },
            None => 0,
        };
        let from = tables::keyring::key(&space, start);
        let prefix = tables::keyring::prefix1(&space);
        let mut buf = Vec::new();
        let r = KeyRange::prefix(&prefix, &mut buf)
            .with_start(std::ops::Bound::Included(from.as_slice()));
        read_keyring_capped(tx, r)
    })
    .await
}

/// Keyring entries in `r`, up to [`KEYRING_PAGE`] or [`KEYRING_MAX_RESPONSE`] bytes (at
/// least one), concatenated (the client repeats with `after`).
fn read_keyring_capped(
    tx: &mut (impl crate::store::ReadTx + ?Sized),
    r: KeyRange<'_>,
) -> ApiResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut cursor: Option<Vec<u8>> = None;
    let mut taken = 0usize;
    loop {
        let rr = match &cursor {
            Some(c) => r.with_start(std::ops::Bound::Excluded(c.as_slice())),
            None => r,
        };
        let want = (KEYRING_PAGE - taken).min(256);
        let rows = tables::keyring::T.scan_capped(
            tx,
            rr,
            want,
            Dir::Asc,
            KEYRING_MAX_RESPONSE.saturating_sub(out.len()),
        )?;
        let n = rows.len();
        for (k, row) in rows {
            if !out.is_empty() && out.len() + row.entry.len() > KEYRING_MAX_RESPONSE {
                return Ok(out);
            }
            out.extend_from_slice(&row.entry);
            taken += 1;
            cursor = Some(k);
        }
        if n < want || taken >= KEYRING_PAGE {
            return Ok(out);
        }
    }
}

/// Log records `after+1 ..` up to `limit` or 16 MiB (at least one).
fn read_records(
    tx: &mut (impl crate::store::ReadTx + ?Sized),
    space: &[u8; 16],
    after: u64,
    limit: usize,
) -> ApiResult<Vec<(u64, [u8; 32], Bytes)>> {
    let prefix = tables::log::prefix1(space);
    let from = tables::log::key(space, after.saturating_add(1));
    let mut out = Vec::new();
    let mut size = 0usize;
    let mut cursor: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        r = match &cursor {
            Some(c) => r.with_start(std::ops::Bound::Excluded(c.as_slice())),
            None => r.with_start(std::ops::Bound::Included(from.as_slice())),
        };
        let want = (limit - out.len()).min(1000);
        let rows = tables::log::T.scan_capped(
            tx,
            r,
            want,
            Dir::Asc,
            LOG_MAX_RESPONSE.saturating_sub(size),
        )?;
        let n = rows.len();
        for (k, row) in rows {
            let seq = tables::log::decode_key(&k)?.seq;
            if !out.is_empty() && size + row.batch.len() > LOG_MAX_RESPONSE {
                return Ok(out);
            }
            size += row.batch.len() + 48;
            out.push((seq, row.head, Bytes::from(row.batch)));
            cursor = Some(k);
        }
        if n < want || out.len() >= limit {
            return Ok(out);
        }
    }
}

/// Encodes records as a CBOR sequence of `LogRecord` (batch embedded as a data item).
pub fn encode_records(records: &[(u64, [u8; 32], Bytes)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (seq, head, b) in records {
        out.extend_from_slice(&log_record_bytes(*seq, &Head(*head), b));
    }
    out
}

/// Parameters of `GET .../log`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogQuery {
    pub after: u64,
    pub limit: usize,
    pub wait: Duration,
}

/// Revalidate the exact session or link in the snapshot that serves the
/// history, including after a long poll has slept. The HTTP middleware
/// cannot cover access changes that occur during that wait.
fn log_available(
    st: &AppState,
    tx: &mut (impl crate::store::ReadTx + ?Sized),
    p: &Principal,
    space: [u8; 16],
    after: u64,
    now: Ms,
) -> ApiResult<bool> {
    use crate::domain::state::space_keys;
    match p {
        Principal::Session { session, .. } => {
            tx.prefetch(
                &mut session
                    .check_keys()
                    .chain(space_keys(&space, &session.account_id)),
            )?;
            crate::auth::session::lookup_session_tx(&st.chains, tx, &session.token_hash, now)?;
        }
        Principal::Link {
            token_hash,
            link_id,
            ..
        } => {
            let k = tables::link_token::key(token_hash);
            tx.prefetch(
                &mut space_keys(&space, link_id)
                    .into_iter()
                    .chain([(tables::link_token::TABLE, k.clone())]),
            )?;
            if !tables::link_token::T
                .get(tx, &k)?
                .is_some_and(|l| l.space_id == space && l.link_id == *link_id)
            {
                return Err(ApiError::not_found());
            }
        }
        _ => return Err(ApiError::unauthorized()),
    }
    let a = authorize_space(&st.chains, tx, p, space, Need::Read, now)?;
    let h = a
        .head
        .ok_or_else(|| ApiError::internal("space without head"))?;
    if after.saturating_add(1) < h.oldest_seq {
        return Err(ApiError::new(ErrorCode::SeqTruncated).oldest_seq(h.oldest_seq));
    }
    if after > h.seq {
        return Err(ApiError::invalid("after is beyond the log head"));
    }
    Ok(after < h.seq)
}

/// `GET /v1/spaces/{id}/log` (S-10.5.6).
pub async fn log_get(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
    q: LogQuery,
) -> ApiResult<Vec<u8>> {
    let read = |state: &AppState| {
        let st = state.clone();
        let p = p.clone();
        async move {
            run_read(st.meta.clone(), move |tx| {
                if log_available(&st, tx, &p, space, q.after, st.now_ms())? {
                    read_records(tx, &space, q.after, q.limit)
                } else {
                    Ok(Vec::new())
                }
            })
            .await
        }
    };

    // Serve the first page in the same transaction as the position.
    // Links never present a position, so a snapshot suffices.
    let recs = if let Principal::Session { session, .. } = p {
        let st = state.clone();
        let p = p.clone();
        let (account, device) = (session.account_id, session.device_id);
        run_write(state.meta.clone(), move |tx| {
            let now = st.now_ms();
            let available = log_available(&st, tx, &p, space, q.after, now)?;
            tx.prefetch_for_update(&mut std::iter::once((
                tables::position::TABLE,
                tables::position::key(&space, &device),
            )))?;
            record_position(tx, &space, &account, &device, q.after, now)?;
            if available {
                read_records(tx, &space, q.after, q.limit)
            } else {
                Ok(Vec::new())
            }
        })
        .await?
    } else {
        read(state).await?
    };
    if !recs.is_empty() || q.wait.is_zero() {
        return Ok(encode_records(&recs));
    }
    // Long poll: subscribe first, re-read, then wait for a `Batches` event.
    let mut bus = state.hub.space_bus(space);
    let recs = read(state).await?;
    if !recs.is_empty() {
        return Ok(encode_records(&recs));
    }
    let deadline = crate::runtime::time::Instant::now() + q.wait;
    // At shutdown answer like an expired wait. The client polls again elsewhere.
    let mut draining = std::pin::pin!(state.coordination.draining());
    loop {
        let event = tokio::select! {
            biased;
            () = &mut draining => break,
            event = crate::runtime::time::timeout_at(deadline, bus.recv()) => event,
        };
        match event {
            Err(_) => break,
            Ok(Ok(ev)) => match &*ev {
                SpaceEvent::Batches { .. }
                | SpaceEvent::LogAdvanced { .. }
                | SpaceEvent::ServerAccessChanged
                | SpaceEvent::Deleted => break,
                _ => continue,
            },
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => break,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
        }
    }
    let recs = read(state).await?;
    Ok(encode_records(&recs))
}

/// `POST /v1/spaces/{id}/lease` (S-10.5.8, SI-24): admin; a live lease (any holder,
/// including the caller) → `lease_held`; else a new 5-second lease.
pub async fn lease(state: &AppState, p: &Principal, space: [u8; 16]) -> ApiResult<Lease> {
    let _guard = state.hub.lock_spaces(&[space]).await;
    let id = mint_id(IdPrefix::Lease)?;
    let receipt = crate::idempotency::receipt();
    let st = state.clone();
    let p = p.clone();
    run_write(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let a = authorize_space(&st.chains, tx, &p, space, Need::Admin, now)?;
        let Principal::Session { session, .. } = &p else {
            return Err(ApiError::unauthorized());
        };
        if let Some(l) = tables::lease::T
            .get(tx, &tables::lease::key(&space))?
            .filter(|l| l.expires_ms > now)
        {
            return Err(
                ApiError::new(ErrorCode::LeaseHeld).retry_after(retry_secs(l.expires_ms, now))
            );
        }
        let _ = a;
        let row = LeaseRow {
            lease_id: id.clone(),
            account_id: session.account_id,
            device_id: session.device_id,
            expires_ms: now + LEASE_MS,
        };
        tables::lease::T.put(tx, &tables::lease::key(&space), &row)?;
        let response = Lease {
            lease_id: row.lease_id,
            expires_at: wire_time(row.expires_ms),
        };
        receipt.json(tx, &response)?;
        Ok(response)
    })
    .await
}

/// `GET /v1/spaces/{id}/checkpoints` (S-10.5.9): unreleased checkpoints by keyring_n with
/// their objections by seq.
pub async fn checkpoints(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
) -> ApiResult<Checkpoints> {
    let st = state.clone();
    let p = p.clone();
    run_read(state.meta.clone(), move |tx| {
        let a = authorize_space(&st.chains, tx, &p, space, Need::Read, st.now_ms())?;
        let oldest_seq = a.head.map_or(1, |h| h.oldest_seq);
        let prefix = tables::checkpoint::prefix1(&space);
        let mut out = Vec::new();
        let mut cursor: Option<Vec<u8>> = None;
        loop {
            let mut buf = Vec::new();
            let mut r = KeyRange::prefix(&prefix, &mut buf);
            if let Some(c) = &cursor {
                r = r.with_start(std::ops::Bound::Excluded(c.as_slice()));
            }
            let rows = tables::checkpoint::T.scan(tx, r, 1000, Dir::Asc)?;
            for (k, c) in &rows {
                if c.released {
                    continue;
                }
                let n = tables::checkpoint::decode_key(k)?.keyring_n;
                let objections = objections_of(tx, &space, n)?;
                out.push(CheckpointInfo {
                    keyring_n: n,
                    seq: c.seq,
                    head: Head(c.head),
                    manifest_id: ManifestId(c.manifest_id),
                    state_hash: Hash32(c.state_hash),
                    signed_at: wire_time(c.signed_ms),
                    objections,
                });
            }
            if rows.len() < 1000 {
                break;
            }
            cursor = rows.last().map(|(k, _)| k.clone());
        }
        Ok::<_, ApiError>(Checkpoints {
            checkpoints: out,
            oldest_seq,
        })
    })
    .await
}

/// The objections to checkpoint `n` of `space`, by seq.
pub fn objections_of(
    tx: &mut (impl crate::store::ReadTx + ?Sized),
    space: &[u8; 16],
    n: u32,
) -> ApiResult<Vec<ObjectionInfo>> {
    let prefix = crate::store::K::new().id(space).u32(n).into_vec();
    let mut out = Vec::new();
    let mut cursor: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(c) = &cursor {
            r = r.with_start(std::ops::Bound::Excluded(c.as_slice()));
        }
        let keys = tables::objection::T.scan_keys(tx, r, 1000, Dir::Asc)?;
        for k in &keys {
            let key = tables::objection::decode_key(k)?;
            out.push(ObjectionInfo {
                seq: key.seq,
                account_id: AccountId(key.account_id),
            });
        }
        if keys.len() < 1000 {
            break;
        }
        cursor = keys.last().cloned();
    }
    Ok(out)
}

/// `DELETE /v1/spaces/{id}` (S-10.5.10, S-9.13): owner; the space and every descendant
/// become `deleted`; subscriptions close.
pub async fn delete_space(state: &AppState, p: &Principal, space: [u8; 16]) -> ApiResult<()> {
    for _ in 0..3 {
        let tree = run_read(state.meta.clone(), move |tx| {
            Ok::<_, ApiError>(space_tree(tx, space)?)
        })
        .await?;
        let guard = state.hub.lock_spaces(&tree).await;
        let st = state.clone();
        let p2 = p.clone();
        let locked = tree.clone();
        let receipt = crate::idempotency::receipt();
        let deleted = state
            .write_effects(move |tx| {
                let now = st.now_ms();
                authorize_space(&st.chains, tx, &p2, space, Need::Owner, now)?;
                let now_tree = space_tree(tx, space)?;
                if now_tree.iter().any(|s| !locked.contains(s)) {
                    return Ok::<_, ApiError>((false, vec![]));
                }
                let changed = mark_space_tree_deleted(tx, space, now)?;
                for s in &changed {
                    tables::lease::T.delete(tx, &tables::lease::key(s))?;
                }
                let effects = changed
                    .into_iter()
                    .map(|s| Effect::Space(s, SpaceEvent::Deleted))
                    .collect();
                receipt.empty(tx, 202)?;
                Ok((true, effects))
            })
            .await?;
        if deleted {
            drop(guard);
            return Ok(());
        }
    }
    Err(ApiError::unavailable())
}
