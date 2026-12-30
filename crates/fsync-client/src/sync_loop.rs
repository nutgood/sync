//! The background loop (client.md C-15): followed spaces, HTTP catch-up, realtime and
//! long-poll modes, notifications and periodic work.

#[cfg(test)]
mod checkpoint_tests;
#[cfg(test)]
mod consistency;
#[cfg(test)]
mod poll_tests;
mod resume;
mod subscriptions;

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use fsync_proto::ErrorCode;
use fsync_proto::api::SpaceSummary;
use fsync_proto::codec::{Encode, split_seq};
use fsync_proto::ids::{Head, SpaceId};
use fsync_proto::log::split_log_record;
use fsync_proto::realtime::{Frame, Message};
use futures::StreamExt;
use futures::future::{Either, LocalBoxFuture, select};
use futures::stream::FuturesUnordered;

use crate::api::realtime::{RtConn, realtime_url};
use crate::checkpoint::Mode;
use crate::config::{
    DOCUMENT_RETRY_MS, LOG_PAGE_LIMIT, LONG_POLL_WAIT_S, QUOTA_RETRY_MS, RT_DEAD_AFTER_MS,
    RT_PING_INTERVAL_MS, SPACE_LIST_REFRESH_MS, SPACE_PAGE_LIMIT, SUBSCRIBE_PER_CONNECTION,
    SUBSCRIBE_PER_MESSAGE, TICK_MS,
};
use crate::error::{Error, TamperCheck, TamperReport};
use crate::events::Event;
use crate::host::{StoreError, WriteBatch};
use crate::inner::{Inner, SpaceCell, SpaceStatus, Wake};
use crate::log::{Applied, apply_records, guard};
use crate::outbox::{Flushed, flush_space};
use crate::retry::Backoff;
use crate::store::{SpaceRecord, put_rec, table};

/// The base URL named by a `wrong_region` answer.
pub(crate) fn region_base(inner: &Inner, api: Option<String>) -> Result<String, Error> {
    let Some(api) = api else {
        return Err(Error::Protocol("wrong_region without api".into()));
    };
    // The override receives session-authenticated requests: same scheme rule as the
    // configured instance (C-1, `allow_http` only in tests).
    let api = api.trim_end_matches('/').to_string();
    if !(api.starts_with("https://") || (inner.config.allow_http && api.starts_with("http://"))) {
        return Err(Error::Protocol(
            "wrong_region names a base URL that is not https".into(),
        ));
    }
    Ok(api)
}

/// Stores a `wrong_region` override (C-17.4) for the space.
pub(crate) async fn set_region(
    inner: &Inner,
    cell: &SpaceCell,
    api: Option<String>,
) -> Result<(), Error> {
    let api = region_base(inner, api)?;
    let mut rec = cell.rec();
    if rec.api.as_deref() == Some(api.as_str()) {
        return Err(Error::Protocol("wrong_region loop".into()));
    }
    rec.api = Some(api);
    let mut b = WriteBatch::default();
    put_rec(&mut b, table::SPACE, cell.id.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    *cell.rec.borrow_mut() = rec;
    Ok(())
}

/// Parses a log response (CBOR sequence of `LogRecord`) into `(seq, head, batch bytes)`.
/// Undecodable framing is tamper (`NonCanonical`); the batch itself is checked by C-9.2.
pub(crate) fn parse_log(s: &SpaceId, body: &[u8]) -> Result<Vec<(u64, Head, Vec<u8>)>, Error> {
    let items = split_seq(body).map_err(|e| {
        Error::tamper(TamperReport::space(
            *s,
            TamperCheck::NonCanonical,
            format!("log response: {e}"),
        ))
    })?;
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        let (seq, head, b) = split_log_record(it).map_err(|e| {
            Error::tamper(TamperReport::space(
                *s,
                TamperCheck::NonCanonical,
                format!("log record: {e}"),
            ))
        })?;
        out.push((seq, head, b.to_vec()));
    }
    Ok(out)
}

/// C-15.3: catches one space up over HTTP (rollback checks, keyring, log pages).
/// Also reports a document that stopped the replay of a checkpoint.
pub(crate) async fn catch_up(inner: &Inner, cell: &SpaceCell) -> Result<(), Error> {
    match pull(inner, cell, None).await?.1 {
        Some(stop) => Err(stop),
        None => Ok(()),
    }
}

/// A successful partial pull is useful for browsing, but cannot rule out an
/// accepted write. Only return true after verifying through the advertised tip.
/// A checkpoint that could not be replayed does not change that.
pub(crate) async fn catch_up_covered(inner: &Inner, cell: &SpaceCell) -> Result<bool, Error> {
    catch_up_listed(inner, cell, None).await
}

async fn catch_up_listed(
    inner: &Inner,
    cell: &SpaceCell,
    listed: Option<&SpaceSummary>,
) -> Result<bool, Error> {
    Ok(pull(inner, cell, listed).await?.0)
}

async fn pull(
    inner: &Inner,
    cell: &SpaceCell,
    listed: Option<&SpaceSummary>,
) -> Result<(bool, Option<Error>), Error> {
    cell.check_not_faulted()?;
    let mut st = cell.state.lock().await;
    let mut inventory = None;
    let mut stopped = None;
    let pending = cell.rec.borrow().pending_promotion.is_some();
    let r = catch_up_locked(
        inner,
        cell,
        &mut st,
        listed.filter(|_| !pending),
        &mut inventory,
        &mut stopped,
    )
    .await;
    let covered = guard(inner, cell, r).await?;
    if covered {
        cell.initial_log_covered.set(true);
        inner.document_wait(cell, None);
    }
    if pending && cell.rec.borrow().pending_promotion.is_none() {
        inner.wake(Wake::Refresh);
    }
    drop(st);
    if let Some(seq) = inventory {
        // Publication is independent of accepting a signed log batch.
        // The server requests this again until a complete listing arrives.
        let _ = crate::native::inventory(inner, cell, seq).await;
    }
    Ok((covered, stopped))
}

async fn space_summary(inner: &Inner, cell: &SpaceCell) -> Result<SpaceSummary, Error> {
    match inner.api.space_get(&cell.id, cell.base()).await {
        Err(Error::Server {
            code: ErrorCode::WrongRegion,
            problem,
        }) => {
            set_region(inner, cell, problem.api.clone()).await?;
            inner.api.space_get(&cell.id, cell.base()).await
        }
        r => r,
    }
}

/// An earlier direct grant can still open an intermediate checkpoint
/// while the current grant needs the parent. Do not commit to a starting
/// position until the keys for the current epoch are also available.
fn bootstrap_epoch(inner: &Inner, cell: &SpaceCell) -> Option<u32> {
    let keys = crate::keyring::keys::Deriver::new(inner);
    let current = cell.view()?.state.current_epoch()?;
    keys.epoch_keys(&cell.id, current)?;
    keys.first_obtainable(&cell.id)
}

async fn catch_up_locked(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut crate::inner::SpaceState,
    listed: Option<&SpaceSummary>,
    inventory: &mut Option<u64>,
    stopped: &mut Option<Error>,
) -> Result<bool, Error> {
    let s = cell.id;
    crate::log::settle_commit(inner, cell, st).await?;
    // Step 1: position and rollback checks (C-8.1 step 3, C-9.4).
    // On reconnect an unchanged, verified tip needs no second HTTP request.
    // Compare under the lock. A local write or push can outpace a list page.
    // An explicit coverage check always needs a new read from the space.
    let current = listed.filter(|summary| {
        let rec = cell.rec.borrow();
        summary.space_id == s
            && rec.api.is_none()
            && summary.seq == rec.seq
            && summary.head == rec.head
            && i64::from(summary.keyring_n) == rec.keyring_n
            && summary.keyring_hash == rec.keyring_hash
    });
    let direct;
    let summary = match current {
        Some(summary) => summary,
        None => {
            direct = space_summary(inner, cell).await?;
            &direct
        }
    };
    let rec = cell.rec();
    crate::keyring::check_summary_keyring(&s, &rec, summary.keyring_n, &summary.keyring_hash)?;
    if summary.seq < rec.seq {
        return Err(Error::tamper(
            TamperReport::space(
                s,
                TamperCheck::LogRollback,
                format!("server seq {} below the verified {}", summary.seq, rec.seq),
            )
            .at_seq(rec.seq),
        ));
    }
    if summary.seq == rec.seq && summary.head != rec.head && rec.seq >= rec.base_seq {
        return Err(Error::tamper(
            TamperReport::space(
                s,
                TamperCheck::NotExtending,
                "server head differs from the verified head at the same seq",
            )
            .at_seq(rec.seq),
        ));
    }
    // Step 2: keyring.
    if rec.keyring_n < 0 || i64::from(summary.keyring_n) > rec.keyring_n {
        crate::keyring::fetch_keyring(inner, cell).await?;
    }
    // Do not install an opaque, unsupported checkpoint on a cold device.
    // Keep this space paused without blocking other spaces in the account.
    if cell.view().is_none() || cell.check_engine().is_err() {
        return Ok(false);
    }
    // Step 3: bootstrap (C-9.7) or log pages.
    let rec = cell.rec();
    let fresh = rec.seq == 0 && rec.tree_base.is_none() && rec.tree_last.is_none();
    // A promoted space starts from its seq-0 checkpoint (C-14.2 step 3, PT-8.7): its
    // structure is in that tree, not in the log.
    let seq0 = cell
        .view()
        .is_some_and(|v| v.state.checkpoints().any(|(_, b)| b.seq == 0));
    if fresh && seq0 {
        match bootstrap_epoch(inner, cell) {
            Some(f) => {
                if !crate::checkpoint::bootstrap_promoted(inner, cell, st, f, summary.oldest_seq)
                    .await?
                {
                    return Ok(false);
                }
            }
            None => {
                *cell.status.borrow_mut() = SpaceStatus::KeyUnavailable;
                return Ok(false);
            }
        }
    }
    let rec = cell.rec();
    if let Some(base) = rec.tree_base
        && base.seq.saturating_add(1) < summary.oldest_seq
        && summary.oldest_seq <= rec.seq.saturating_add(1)
    {
        crate::checkpoint::recover_base(inner, cell, st, base, summary).await?;
    }
    let rec = cell.rec();
    if rec.seq < summary.seq {
        let f = crate::keyring::keys::Deriver::new(inner).first_obtainable(&s);
        let fresh = rec.seq == 0 && rec.tree_base.is_none();
        let truncated = summary.oldest_seq > rec.seq + 1;
        // Case 3: a fresh replica whose first obtainable epoch is above 0 never replays
        // from genesis.
        let key_limited = fresh && f.is_some_and(|f| f > 0);
        if f.is_none() {
            *cell.status.borrow_mut() = SpaceStatus::KeyUnavailable;
            return Ok(false);
        }
        if (truncated || key_limited)
            && !crate::checkpoint::bootstrap(inner, cell, st, f.unwrap_or(0)).await?
        {
            return Ok(false);
        }
    }
    // C-12.5: extend and compare only a tree of this build's document rules.
    crate::checkpoint::rules::refresh(inner, cell, st, false).await?;
    let mut redirected = false;
    loop {
        let rec = cell.rec();
        if rec.seq >= summary.seq {
            break;
        }
        let body = match inner
            .api
            .log_get(&s, rec.seq, LOG_PAGE_LIMIT, None, cell.base())
            .await
        {
            // C-17.4: `wrong_region` on any space call → store the override and repeat,
            // at most once per catch-up (a server alternating between two bases must not
            // keep the client looping without backoff).
            Err(Error::Server {
                code: ErrorCode::WrongRegion,
                problem,
            }) => {
                if redirected {
                    return Err(Error::Protocol(
                        "wrong_region again after a redirect".into(),
                    ));
                }
                redirected = true;
                set_region(inner, cell, problem.api.clone()).await?;
                continue;
            }
            Err(Error::Server {
                code: ErrorCode::SeqTruncated,
                ..
            }) => {
                let f = crate::keyring::keys::Deriver::new(inner)
                    .first_obtainable(&s)
                    .unwrap_or(0);
                if crate::checkpoint::bootstrap(inner, cell, st, f).await?
                    && cell.rec().seq > rec.seq
                {
                    continue;
                }
                return Ok(false);
            }
            r => r?,
        };
        let records = parse_log(&s, &body)?;
        if records.is_empty() {
            break;
        }
        match apply_records(inner, cell, st, records).await? {
            Applied::Done | Applied::Gap => {}
            Applied::Stopped(crate::log::verify::Stop::KeyUnavailable) => {
                if let Some(f) = crate::keyring::keys::Deriver::new(inner).first_obtainable(&s)
                    && crate::checkpoint::can_rejoin(inner, cell, f)?
                    && crate::checkpoint::bootstrap(inner, cell, st, f).await?
                    && cell.rec().seq > rec.seq
                {
                    continue;
                }
                break;
            }
            Applied::Stopped(_) => break,
        }
        if cell.rec().seq == rec.seq {
            // No progress (only known records served); avoid spinning.
            break;
        }
    }
    // C-12.4: verify checkpoints the log now covers (and rebase onto them).
    *stopped = crate::checkpoint::process_verified(inner, cell, st).await?;
    // C-5.3 item 5: rewrap intents of this device's verified history breaks.
    crate::membership::run_duties_for(inner, cell, st).await?;
    if summary.inventory_at == Some(summary.seq) && summary.seq == cell.rec.borrow().seq {
        *inventory = summary.inventory_at;
    }
    Ok(cell.rec.borrow().seq >= summary.seq)
}

/// C-13.4 trigger "on each space-list refresh": completes accepted invitations of spaces
/// this account administers. Only store errors are returned.
async fn complete_invites(inner: &Inner) -> Result<(), Error> {
    match crate::invites::complete_pending(inner).await {
        Err(Error::Store(e)) => Err(Error::Store(e)),
        _ => Ok(()),
    }
}

/// After records arrived by push or long poll: a history-break duty of this space whose
/// rewraps are now verified writes its checkpoint immediately (C-14.1 "When a space's
/// rewraps are verified it immediately writes a checkpoint"), not at the next tick. The
/// outbox worker does the same once a document snapshot landed. Never waits for the
/// outbox. Only store errors are returned.
pub(crate) async fn after_push(inner: &Inner, s: &SpaceId) -> Result<(), Error> {
    if let Some(c) = inner.space_cell(s)
        && let Err(Error::Store(e)) = crate::checkpoint::tick(inner, &c, Mode::Background).await
    {
        return Err(Error::Store(e));
    }
    if inner
        .db
        .scan_prefix(table::BREAK_DUTY, &s.0)
        .await?
        .is_empty()
    {
        return Ok(());
    }
    match crate::membership::run_space_duties(inner, s, Mode::Background).await {
        Err(Error::Store(e)) => Err(Error::Store(e)),
        _ => Ok(()),
    }
}

/// C-12.1 "evaluated after each verified commit": the cadence check of every followed
/// space by an explicit flush. Only store errors are returned.
async fn checkpoint_ticks(inner: &Inner) -> Result<(), Error> {
    for c in followed(inner) {
        if let Err(Error::Store(e)) = crate::checkpoint::tick(inner, &c, Mode::Foreground).await {
            return Err(Error::Store(e));
        }
    }
    Ok(())
}

/// Whether a checkpoint left a snapshot which the outbox can still send.
async fn unsent_snapshots(inner: &Inner) -> Result<bool, Error> {
    {
        let st = inner.status.borrow();
        if st.pending_batches <= st.blocked.len() as u64 {
            return Ok(false);
        }
    }
    for c in followed(inner) {
        let rows = crate::outbox::active_intents(inner, &c.id).await?;
        if rows
            .first()
            .is_some_and(|i| i.state != crate::store::IntentState::Blocked)
            && rows
                .iter()
                .any(|i| i.ops.iter().any(crate::document::is_snapshot))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Run the minute duties on a scheduled refresh even if the last tick
/// arrived late. Otherwise the retry can wake just after the full check.
async fn scheduled_maintenance(
    inner: &Inner,
    now: u64,
    last_tick: &mut u64,
    refreshed: bool,
) -> Result<(), Error> {
    if refreshed || now >= *last_tick + TICK_MS {
        *last_tick = now;
        periodic(inner, refreshed).await?;
    }
    Ok(())
}

/// Periodic work of `run()` (C-15.6), every `TICK_MS`: checkpoint cadence (C-12.1),
/// history-break duties (C-5.3 item 5), an unfinished revocation and pending admin
/// rotations (C-14.4), invitation completion (C-13.4) and cache eviction (C-5.5).
/// Only store errors are returned.
pub(crate) async fn periodic(inner: &Inner, refreshed: bool) -> Result<(), Error> {
    fn keep(r: Result<(), Error>) -> Result<(), Error> {
        match r {
            Err(Error::Store(e)) => Err(Error::Store(e)),
            _ => Ok(()),
        }
    }
    if inner.ready_identity().is_err() {
        return Ok(());
    }
    for c in followed(inner) {
        // A quiet space has no other reason to pull again.
        if c.checkpoint_stopped() && c.recent_checkpoint_stop(inner.now_ms()).is_none() {
            keep(catch_up(inner, &c).await)?;
        }
        keep(crate::checkpoint::tick(inner, &c, Mode::Background).await)?;
    }
    keep(crate::membership::run_duties(inner, Mode::Background).await)?;
    keep(crate::membership::resume_revocation(inner).await)?;
    keep(crate::membership::run_rotations(inner).await)?;
    keep(
        crate::machine::maintain(inner, Mode::Background)
            .await
            .map(|_| ()),
    )?;
    if refreshed {
        complete_invites(inner).await?;
    } else {
        keep(crate::invites::retry_pending(inner).await)?;
    }
    // Last: once a new master key is issued, spaces wait for its ceremony.
    keep(crate::account::onboard::resume_master_key(inner).await)?;
    inner.pins.wake();
    keep(crate::objects::cache::evict(inner).await)?;
    inner.set_storage_full(false);
    Ok(())
}

/// C-15.1: pages through `GET /v1/spaces` and follows what is listed.
pub(crate) async fn refresh_spaces(inner: &Inner) -> Result<Vec<SpaceSummary>, Error> {
    // Space creations with an unknown outcome are finished first (C-17.3).
    crate::resume_creates(inner, None).await?;
    list_and_follow(inner).await
}

/// Read the space list after pending creates have been handled.
pub(crate) async fn list_and_follow(inner: &Inner) -> Result<Vec<SpaceSummary>, Error> {
    list_for_sync(inner, false).await
}

async fn list_for_sync(inner: &Inner, partial: bool) -> Result<Vec<SpaceSummary>, Error> {
    let ns = match inner.config.policy.follow {
        crate::config::Follow::Namespace => Some(inner.config.namespace.clone()),
        crate::config::Follow::All => None,
    };
    let _listing = inner.list_lock.lock().await;
    // Only a verified space followed before this request can be missing.
    // A space created while we page through the results may be newer.
    let mut changes: BTreeMap<_, _> = inner
        .spaces
        .borrow()
        .values()
        .filter(|c| {
            let r = c.rec.borrow();
            r.followed && r.keyring_n >= 0 && ns.as_deref().is_none_or(|n| r.namespace == n)
        })
        .map(|c| (c.id, (c.clone(), false)))
        .collect();
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = inner
            .api
            .space_listing(
                ns.as_deref(),
                after.as_deref(),
                SPACE_PAGE_LIMIT,
                partial,
                true,
            )
            .await?;
        if let Some(len) = page.account_chain_len {
            inner.account_hint.set(Some((len, inner.now_ms())));
        }
        // A temporarily unavailable space is not a revocation. Preserve
        // its existing record without inventing one for an unseen space.
        for id in page.unavailable {
            changes.remove(&id);
        }
        all.extend(page.page.items);
        match page.page.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    let mut added = BTreeMap::new();
    for sum in &all {
        let id = sum.space_id;
        changes.remove(&id);
        match inner.space_cell(&id) {
            Some(c) => {
                c.mount_deleted.set(false);
                if !c.rec.borrow().followed {
                    changes.insert(id, (c, true));
                }
            }
            None => {
                added.insert(
                    id,
                    SpaceRecord::new(sum.namespace.clone(), sum.owner, sum.parent),
                );
            }
        }
    }

    // The followed flag shares a durable record with the verified head
    // and keyring. Serialize only changed spaces with in-flight commits,
    // in the same ID order as multi-space keyring writes.
    let mut guards = Vec::with_capacity(changes.len());
    for (cell, _) in changes.values() {
        guards.push(cell.state.lock().await);
    }
    let installing = if added.is_empty() {
        None
    } else {
        let lock = inner.install_lock.lock().await;
        // A successful promotion can publish the same child while we wait
        // on a different space. Never overwrite its verified record.
        added.retain(|id, _| inner.space_cell(id).is_none());
        Some(lock)
    };
    let mut b = WriteBatch::default();
    for (cell, followed) in changes.values() {
        let mut rec = cell.rec();
        rec.followed = *followed;
        put_rec(&mut b, table::SPACE, cell.id.0.to_vec(), &rec);
    }
    for (id, rec) in &added {
        put_rec(&mut b, table::SPACE, id.0.to_vec(), rec);
    }
    inner.db.commit(b).await?;
    for (id, rec) in &added {
        inner
            .spaces
            .borrow_mut()
            .insert(*id, SpaceCell::new(*id, rec.clone()));
    }
    drop(installing);
    let mut newly_followed = false;
    for (cell, followed) in changes.values() {
        newly_followed |= *followed;
        cell.rec.borrow_mut().followed = *followed;
        inner.refresh_engine_status(cell);
        inner.emit(Event::SpaceAccessChanged { space: cell.id });
    }
    drop(guards);
    inner.pins.wake();
    inner.live.prune(inner);
    if !added.is_empty() || newly_followed {
        // C-15.1: the running loop subscribes or long-polls the new spaces.
        inner.wake(Wake::Followed);
    }
    for s in added.into_keys() {
        inner.emit(Event::SpaceAdded { space: s });
    }
    Ok(all)
}

/// Loads every space of the local store at open (records, keyring views, epoch keys).
pub(crate) async fn load_spaces(inner: &Inner) -> Result<(), Error> {
    // App and group readers may never have signed an entry here. Load our
    // own chain as well as the authors' chains before deriving offline roles.
    if let Ok(id) = inner.ready_identity() {
        crate::account::chain::load_chain(inner, &id.account_id()).await?;
    }
    let mut update_required = BTreeSet::new();
    let mut faulted = Vec::new();
    for (k, v) in inner.db.scan(table::SPACE, &[], None, usize::MAX).await? {
        let Some(s) = SpaceId::from_bytes(&k) else {
            continue;
        };
        let rec: SpaceRecord = fsync_proto::from_slice(&v)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("space: {e}"))))?;
        let cell = SpaceCell::new(s, rec);
        if let Some(view) = crate::keyring::load_view(inner, &s).await? {
            *cell.view.borrow_mut() = Some(Rc::new(view));
        }
        inner.spaces.borrow_mut().insert(s, cell.clone());
        crate::keyring::load_epoch_keys(inner, &cell).await?;
        if cell.is_faulted() {
            faulted.push(s);
        } else if cell.needs_update() {
            update_required.insert(s);
        }
    }
    inner.update_status(|st| {
        st.faulted = faulted;
        st.update_required = update_required;
    });
    Ok(())
}

fn followed(inner: &Inner) -> Vec<Rc<SpaceCell>> {
    inner
        .spaces
        .borrow()
        .values()
        .filter(|c| c.rec.borrow().followed && !c.is_faulted())
        .cloned()
        .collect()
}

/// An inherited grant may need every ancestor's verified keyring before
/// the first pull. Remove each space once so even a cycle in an unverified
/// listing terminates. This is scheduling only, never proof of membership.
fn pull_order(inner: &Inner) -> Vec<Rc<SpaceCell>> {
    let cells = followed(inner);
    // In particular, a list of independent spaces is already in order.
    if cells
        .iter()
        .all(|c| c.rec.borrow().parent.is_none_or(|p| p < c.id))
    {
        return cells;
    }
    let mut pending: BTreeMap<_, _> = cells.into_iter().map(|c| (c.id, c)).collect();
    let mut ordered = Vec::with_capacity(pending.len());
    while let Some((_, cell)) = pending.pop_first() {
        let start = ordered.len();
        let mut next = Some(cell);
        while let Some(c) = next {
            next = c.rec.borrow().parent.and_then(|id| pending.remove(&id));
            ordered.push(c);
        }
        ordered[start..].reverse();
    }
    ordered
}

/// Catch up the other spaces even if one backend asks for a retry. Surface
/// transport failures, including a rate limit's retry hint, to explicit flushes.
async fn catch_up_all(inner: &Inner) -> Result<(), Error> {
    let mut retry = None;
    for c in pull_order(inner) {
        match catch_up(inner, &c).await {
            Ok(()) => {}
            Err(Error::Store(e)) => return Err(Error::Store(e)),
            Err(Error::Offline) => return Err(Error::Offline),
            Err(e) if e.is_document_stop() || crate::membership::transient(&e) => {
                retry.get_or_insert(e);
            }
            Err(_) => {}
        }
    }
    retry.map_or(Ok(()), Err)
}

// A wake for another space must not bypass Retry-After or reset this space's backoff.
type FlushRetries = BTreeMap<SpaceId, (u64, Backoff)>;

/// Flushes every space with intents; returns the soonest retry delay requested.
async fn flush_all(inner: &Inner, retries: &mut FlushRetries) -> Result<Option<u64>, Error> {
    Ok(flush_all_settled(inner, retries).await?.retry)
}

#[derive(Default)]
struct FlushPass {
    retry: Option<u64>,
    waiting: bool,
    // Keep processing independent spaces before reporting a stopped queue.
    stopped: Option<Error>,
}

async fn flush_all_settled(inner: &Inner, retries: &mut FlushRetries) -> Result<FlushPass, Error> {
    crate::outbox::repair_counts(inner).await?;
    crate::objects::reap(inner).await?;
    let mut pass = FlushPass::default();
    let spaces: BTreeSet<SpaceId> = inner
        .db
        .scan(table::OUTBOX, &[], None, usize::MAX)
        .await?
        .iter()
        .filter_map(|(k, _)| SpaceId::from_bytes(&k[..16]))
        .collect();
    retries.retain(|s, _| spaces.contains(s));
    for s in spaces {
        if retries
            .get(&s)
            .is_some_and(|(until, _)| *until > inner.now_ms())
        {
            continue;
        }
        let (_, mut backoff) = retries.remove(&s).unwrap_or_default();
        let Some(cell) = inner.space_cell(&s) else {
            continue;
        };
        let delay = match flush_space(inner, &cell, &mut backoff).await {
            Ok(Flushed::RetryAfter(ms)) => ms,
            Ok(Flushed::Empty | Flushed::Blocked) => continue,
            Ok(Flushed::Waiting) => {
                pass.waiting = true;
                continue;
            }
            Err(Error::Store(e)) => return Err(Error::Store(e)),
            Err(e) if e.is_document_stop() => {
                pass.stopped = Some(e);
                DOCUMENT_RETRY_MS
            }
            // Includes pulls before signing and after an accepted append.
            Err(e) if crate::membership::transient(&e) => {
                if matches!(e, Error::Offline) {
                    inner.set_online(false);
                }
                e.problem()
                    .and_then(|p| p.retry_after)
                    .map(|seconds| seconds.saturating_mul(1000))
                    .unwrap_or_else(|| backoff.next_delay())
            }
            Err(e) => {
                pass.stopped.get_or_insert(e);
                continue;
            }
        };
        retries.insert(s, (inner.now_ms().saturating_add(delay), backoff));
    }
    pass.retry = retries
        .values()
        .map(|(until, _)| until.saturating_sub(inner.now_ms()))
        .min();
    // A session pulls every space first, so both directions could store.
    inner.set_storage_full(false);
    Ok(pass)
}

/// `Sync::flush` (C-3.1): drives catch-up and the outbox until every followed space is
/// caught up with the position read at call time and the outbox is empty or blocked.
pub(crate) async fn flush(inner: &Inner) -> Result<(), Error> {
    let result = flush_inner(inner).await;
    // HTTP can fail before the live socket notices a disconnect. This
    // includes the first space listing, before we even reach the outbox.
    if matches!(result, Err(Error::Offline)) && inner.status.borrow().online {
        inner.set_online(false);
        // Ask a live session to check once on the transition. If it also
        // fails, the loop's normal reconnect backoff takes over.
        if inner.status.borrow().realtime {
            inner.wake(Wake::Refresh);
        }
    }
    result
}

async fn flush_inner(inner: &Inner) -> Result<(), Error> {
    crate::objects::reap(inner).await?;
    if inner.ready_identity().is_err() {
        return Ok(());
    }
    crate::outbox::repair_counts(inner).await?;
    refresh_spaces(inner).await?;
    for cell in followed(inner) {
        cell.retry_checkpoint();
    }
    // A foreground sync just reached the server, even if there was nothing
    // to upload. Resume a disconnected loop without waiting out its old
    // backoff. Do this only on the transition, never on every manual flush.
    if !inner.status.borrow().online {
        inner.set_online(true);
        if inner.config.policy.use_realtime
            && !inner.status.borrow().realtime
            && inner.wake_rx.borrow().is_none()
        {
            inner.wake(Wake::Refresh);
        }
    }
    let mut retries = FlushRetries::new();
    for pass_index in 0..64 {
        if let Err(e) = catch_up_all(inner).await {
            if e.is_document_stop() {
                // Let independent queues progress, but don't retry the same
                // large fold in this foreground pass or report success.
                let until = inner.now_ms().saturating_add(DOCUMENT_RETRY_MS);
                {
                    let status = inner.status.borrow();
                    for &id in status.waiting_for_memory.union(&status.document_errors) {
                        // A local signing stop is independent of this
                        // failed replay and can retry immediately.
                        if inner
                            .space_cell(&id)
                            .is_some_and(|cell| cell.replay_stopped())
                        {
                            retries.insert(id, (until, Backoff::new()));
                        }
                    }
                }
                flush_all_settled(inner, &mut retries).await?;
                crate::outbox::refresh_counts(inner).await?;
            }
            return Err(e);
        }
        // Reconcile delegates once per explicit flush. A new history break
        // may enqueue rewraps, which this same pass must also settle.
        if pass_index == 0
            && let Err(Error::Store(e)) = crate::machine::maintain(inner, Mode::Foreground).await
        {
            return Err(Error::Store(e));
        }
        if let Err(Error::Store(e)) = crate::membership::run_duties(inner, Mode::Foreground).await {
            return Err(Error::Store(e));
        }
        let pass = flush_all_settled(inner, &mut retries).await?;
        // Done when nothing is pending beyond blocked intents, or when every queue is
        // empty or stopped at a blocked intent (intents queued behind it wait, C-16.4).
        let pending = crate::outbox::refresh_counts(inner).await.map(|_| {
            let st = inner.status.borrow();
            st.pending_batches > st.blocked.len() as u64
        })? && (pass.waiting || pass.retry.is_some());
        if let Some(e @ (Error::DocumentMemory | Error::DocumentEngine)) = pass.stopped {
            return Err(e);
        }
        if !pending {
            catch_up_all(inner).await?;
            // A history-break checkpoint must follow the final committed rewrap
            // batch. A foreground-only caller may have no periodic tick to do it.
            if let Err(Error::Store(e)) =
                crate::membership::run_duties(inner, Mode::Foreground).await
            {
                return Err(Error::Store(e));
            }
            // C-12.1: the checkpoint condition is evaluated after verified commits.
            checkpoint_ticks(inner).await?;
            // An interrupted checkpoint is no failure of this flush, but its
            // snapshot is a queued write like any other.
            if pass.stopped.is_none() && unsent_snapshots(inner).await? {
                continue;
            }
            // C-14.4: an interrupted revocation, then due epoch rotations after another
            // member's `account-key` (step 5).
            crate::membership::resume_revocation(inner).await?;
            if let Err(Error::Store(e)) = crate::membership::run_rotations(inner).await {
                return Err(Error::Store(e));
            }
            // A failed download is reflected by PinState. It cannot undo a
            // successful write or turn a settled outbox into a sync failure.
            let _ = crate::pins::refresh(inner, false).await;
            crate::account::onboard::resume_master_key(inner).await?;
            return pass.stopped.map_or(Ok(()), Err);
        }
        if let Some(ms) = pass.retry {
            inner.host.clock.sleep_ms(ms).await;
        }
    }
    Err(Error::Protocol("flush did not converge".into()))
}

// ------------------------------------------------------------------ notifications

/// C-15.5. Notifications are hints only; nothing is trusted from them.
pub(crate) async fn handle_notify(inner: &Inner, kind: &str, r: &str) -> Result<(), Error> {
    match kind {
        "enrollment_requested" => {
            for e in inner.api.enrollments_list().await? {
                inner.emit(Event::EnrollmentRequested {
                    enrollment_id: e.enrollment_id,
                });
            }
        }
        "invite_received" => {
            for i in inner.api.my_invites().await? {
                inner.emit(Event::InviteReceived {
                    invite: i.invite_id,
                });
            }
        }
        "invite_accepted" => {
            crate::invites::complete_pending(inner).await?;
        }
        "spaces_changed" => {
            resume::list(inner).await?;
        }
        "space_added" => {
            resume::list(inner).await?;
            if let Some(s) = SpaceId::from_hex(r)
                && let Some(c) = inner.space_cell(&s)
            {
                let _ = catch_up(inner, &c).await;
            }
        }
        // Sent when a reset starts and when it is cancelled.
        "reset_started" => {
            crate::account::onboard::me(inner).await?;
        }
        "master_blob_fetched" => {
            let _ = crate::account::onboard::me(inner).await?;
            inner.emit(Event::MasterBlobFetched);
        }
        "checkpoint_objection" => {
            if let Some(s) = SpaceId::from_hex(r)
                && let Some(c) = inner.space_cell(&s)
            {
                let cps = inner.api.checkpoints(&s, c.base()).await?;
                for cp in cps.checkpoints {
                    if !cp.objections.is_empty() {
                        inner.emit(Event::CheckpointObjection {
                            space: s,
                            keyring_n: cp.keyring_n,
                        });
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

// ------------------------------------------------------------------ run()

enum Tick {
    Failed(Error),
    Frame(Result<Option<Message>, Error>),
    Wake(Option<Wake>),
    Timer,
    Poll(SpaceId, Result<Vec<u8>, Error>),
    /// The realtime loop's outbox flush ended (C-15.2 step 4).
    Flushed(Result<Option<u64>, Error>, FlushRetries),
}

/// `Sync::run` (C-3.1, C-15): returns on shutdown or a fatal store error. A full
/// store is not fatal: nothing was applied, so the loop waits and tries again.
pub(crate) async fn run(inner: Rc<Inner>) -> Result<(), Error> {
    let Some(mut wake_rx) = inner.wake_rx.borrow_mut().take() else {
        return Err(Error::InvalidArgument("run() is already running".into()));
    };
    let mut backoff = Backoff::new();
    let r = {
        let main = run_loop(&inner, &mut wake_rx, &mut backoff);
        let background = futures::future::join(
            crate::pins::run(&inner),
            crate::objects::streaming::run(&inner),
        );
        futures::pin_mut!(main, background);
        match select(main, background).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => Ok(()),
        }
    };
    *inner.wake_rx.borrow_mut() = Some(wake_rx);
    r
}

async fn run_loop(
    inner: &Inner,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    backoff: &mut Backoff,
) -> Result<(), Error> {
    // A session resets its own backoff as soon as it connects, long before
    // it stores anything. Count these failures apart.
    let mut full = Backoff::new();
    loop {
        match run_sessions(inner, wake_rx, backoff).await {
            Err(Error::Store(StoreError::QuotaExceeded)) => {
                if !inner.status.borrow().storage_full {
                    full.reset();
                    inner.set_storage_full(true);
                }
                if wait(inner, wake_rx, full.next_delay()).await? {
                    return Ok(());
                }
            }
            result => return result,
        }
    }
}

async fn run_sessions(
    inner: &Inner,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    backoff: &mut Backoff,
) -> Result<(), Error> {
    loop {
        if inner.shutdown.get() {
            return Ok(());
        }
        crate::outbox::repair_counts(inner).await?;
        if inner.ready_identity().is_err() {
            // Nothing to sync yet; wait for a wake-up (sign-up, confirmation) or a tick.
            if wait(inner, wake_rx, TICK_MS).await? {
                return Ok(());
            }
            continue;
        }
        let r = session(inner, wake_rx, backoff).await;
        match r {
            Ok(true) => return Ok(()),
            Ok(false) => {
                // C-15.2 step 5: disconnected; back off before reconnecting.
                let d = backoff.next_delay();
                if wait(inner, wake_rx, d).await? {
                    return Ok(());
                }
            }
            Err(Error::Store(e)) => return Err(Error::Store(e)),
            Err(Error::Server {
                code: ErrorCode::Unauthorized,
                ..
            }) => {
                // C-7.1: the device may have been removed.
                crate::account::onboard::check_removed(inner).await?;
                if inner.ready_identity().is_ok() {
                    let d = backoff.next_delay();
                    if wait(inner, wake_rx, d).await? {
                        return Ok(());
                    }
                }
            }
            Err(e) => {
                if matches!(e, Error::Offline) {
                    inner.set_online(false);
                }
                let d = backoff.next_delay();
                if wait(inner, wake_rx, d).await? {
                    return Ok(());
                }
            }
        }
    }
}

/// Wait for the timer or a change to the account or connection. Return true on shutdown.
async fn wait(
    inner: &Inner,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    ms: u64,
) -> Result<bool, Error> {
    let mut sleep = inner.host.clock.sleep_ms(ms);
    while !inner.shutdown.get() {
        match select(wake_rx.next(), &mut sleep).await {
            // Both transports drain the outbox on connect. Starting a new
            // attempt per keystroke would burn through the backoff in seconds.
            // Keep polling the original timer while edits arrive.
            Either::Left((Some(Wake::Outbox(_)), _)) => {
                crate::outbox::repair_counts(inner).await?;
            }
            Either::Left((Some(Wake::Live), _)) => continue,
            Either::Left((Some(Wake::Shutdown) | None, _)) => return Ok(true),
            Either::Left((Some(Wake::Refresh | Wake::Unlocked | Wake::Followed), _))
            | Either::Right(_) => {
                return Ok(inner.shutdown.get());
            }
        }
    }
    Ok(true)
}

/// A live channel and the local expiry of its authenticated session.
struct Connected {
    rt: RtConn,
    expires_ms: u64,
}

/// Unsupported transports stay on HTTP. An upgrade blocked in transit may
/// recover later. Authentication and protocol errors still go to the caller.
async fn connect(inner: &Inner) -> Result<Option<Connected>, Error> {
    let session = inner.api.sessions.current(&inner.api).await?;
    let url = realtime_url(&inner.api.instance()?.realtime);
    let conn = match inner.host.transport.connect_realtime(&url).await {
        Ok(c) => c,
        Err(crate::host::TransportError::Unsupported) => return Ok(None),
        Err(_) => return Err(Error::Offline),
    };
    let rt = RtConn::new(conn);
    let welcome = match select(
        Box::pin(rt.handshake(&session)),
        inner.host.clock.sleep_ms(RT_DEAD_AFTER_MS),
    )
    .await
    {
        Either::Left((r, _)) => r,
        Either::Right(_) => Err(Error::Offline),
    };
    match welcome {
        Ok(expires) => Ok(Some(Connected {
            rt,
            expires_ms: session.local_ms(expires),
        })),
        Err(e) => {
            rt.close().await;
            Err(e)
        }
    }
}

/// One run of the selected transport (C-15.2, C-15.4).
async fn session(
    inner: &Inner,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    backoff: &mut Backoff,
) -> Result<bool, Error> {
    let first = if inner.config.policy.use_realtime {
        connect(inner).await
    } else {
        Ok(None)
    };
    let channel = match first {
        Ok(Some(connected)) => Some(connected),
        Ok(None) => long_poll(inner, wake_rx, backoff, false).await?,
        Err(Error::Offline) => long_poll(inner, wake_rx, backoff, true).await?,
        Err(e) => return Err(e),
    };
    let Some(Connected { rt, mut expires_ms }) = channel else {
        return Ok(true);
    };
    inner.update_status(|s| s.realtime = true);
    let r = realtime_body(inner, &rt, wake_rx, backoff, &mut expires_ms).await;
    inner.live.disconnect(inner);
    inner.update_status(|s| s.realtime = false);
    rt.close().await;
    r
}

/// A re-HELLO in progress on an open connection (C-7.4): its frames arrive through the
/// loop's single receive path, so pushes keep being handled while it runs.
struct Rehello {
    session: Rc<crate::session::Session>,
    client_nonce: [u8; 32],
    hello_id: u64,
    prove_id: Option<u64>,
}

async fn realtime_body(
    inner: &Inner,
    rt: &RtConn,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    backoff: &mut Backoff,
    expires_ms: &mut u64,
) -> Result<bool, Error> {
    // 2. Catch up over HTTP, then subscribe (at most 10,000 per connection).
    resume::run(inner, |pulls| async move {
        let mut flush = None;
        let result =
            realtime_session(inner, rt, wake_rx, backoff, expires_ms, pulls, &mut flush).await;
        // Losing the socket must not interrupt a local transaction between
        // its durable commit and publication to the in-memory replica.
        if let Some(active) = flush
            && let Some((finished, _)) = active.finish_writes().await
        {
            finished?;
        }
        result
    })
    .await
}

async fn realtime_session<'a>(
    inner: &'a Inner,
    rt: &RtConn,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    backoff: &mut Backoff,
    expires_ms: &mut u64,
    mut pulls: resume::Pulls<'_>,
    flush_fut: &mut Option<FlushFuture<'a>>,
) -> Result<bool, Error> {
    // C-13.4: notifications sent while disconnected are lost; the space-list refresh
    // completes accepted invitations.
    complete_invites(inner).await?;
    let subscribed = pulls.follow(&BTreeSet::new(), SUBSCRIBE_PER_CONNECTION);
    let mut subscribed_ids: BTreeSet<SpaceId> = subscribed.iter().map(|c| c.id).collect();
    let mut pending_subs = subscriptions::Subscriptions::default();
    pending_subs.add(rt, &subscribed).await?;
    // C-15.2 step 4: the outbox flush runs as its own future next to the receive path, so
    // PINGs are answered, keepalives sent and pushes applied during a long upload (the
    // server closes a connection it has heard nothing from for 90 s). At most one runs; a
    // request while it runs starts another when it ends.
    let mut want_flush = true;
    let mut flush_retries = Some(FlushRetries::new());
    let mut retry_at: Option<u64> = None;
    backoff.reset();
    let mut last_rx = inner.now_ms();
    let mut last_ping = inner.now_ms();
    let mut last_refresh = inner.now_ms();
    let mut last_quota = inner.now_ms();
    let mut last_tick = inner.now_ms();
    let mut rehello: Option<Rehello> = None;
    // The only `recv()` on this connection (C-2.3 transports may serialise receivers).
    let mut recv_fut: LocalBoxFuture<'_, Result<Option<Message>, Error>> = Box::pin(rt.recv());
    loop {
        if inner.shutdown.get() {
            return Ok(true);
        }
        if want_flush
            && flush_fut.is_none()
            && let Some(mut fb) = flush_retries.take()
        {
            want_flush = false;
            retry_at = None;
            *flush_fut = Some(inner.db.background(async move {
                let r = flush_all(inner, &mut fb).await;
                (r, fb)
            }));
        }
        if let Some(frame) = inner.live.next(inner) {
            rt.send(&Message::new(0, Frame::Live(frame))).await?;
        }
        let now = inner.now_ms();
        // Re-HELLO 60 s before expiry; while one runs, wait until expiry at most.
        let session_due = if rehello.is_none() {
            expires_ms.saturating_sub(60_000)
        } else {
            *expires_ms
        };
        let mut deadline = (last_ping + RT_PING_INTERVAL_MS)
            .min(last_rx + RT_DEAD_AFTER_MS)
            .min(last_tick + TICK_MS)
            .min(last_refresh + SPACE_LIST_REFRESH_MS)
            .min(session_due.max(now));
        if let Some(t) = retry_at {
            deadline = deadline.min(t);
        }
        if let Some(t) = pending_subs.deadline() {
            if t <= now {
                pending_subs
                    .retry_due(inner, rt, &mut subscribed_ids, now)
                    .await?;
                continue;
            }
            deadline = deadline.min(t);
        }
        if let Some(t) = inner.live.deadline() {
            deadline = deadline.min(t);
        }
        let sleep = inner.host.clock.sleep_ms(deadline.saturating_sub(now));
        let poll_next = pulls.next();
        let flush_next = async {
            match flush_fut.as_mut() {
                Some(f) => f.await,
                None => futures::future::pending().await,
            }
        };
        let others = select(
            Box::pin(async { Tick::Wake(wake_rx.next().await) }),
            Box::pin(async {
                match select(
                    Box::pin(select(Box::pin(sleep), Box::pin(poll_next))),
                    Box::pin(flush_next),
                )
                .await
                {
                    Either::Left((Either::Left(_), _)) => Tick::Timer,
                    Either::Left((Either::Right((event, _)), _)) => event,
                    Either::Right(((r, fb), _)) => Tick::Flushed(r, fb),
                }
            }),
        );
        let tick = match select(recv_fut, others).await {
            Either::Left((m, _)) => {
                recv_fut = Box::pin(rt.recv());
                Tick::Frame(m)
            }
            Either::Right((Either::Left((t, _)), rf)) => {
                recv_fut = rf;
                t
            }
            Either::Right((Either::Right((t, _)), rf)) => {
                recv_fut = rf;
                t
            }
        };
        let tick = match tick {
            Tick::Flushed(r, fb) => {
                *flush_fut = None;
                flush_retries = Some(fb);
                if let Some(ms) = r? {
                    retry_at = Some(inner.now_ms().saturating_add(ms));
                }
                continue;
            }
            t => t,
        };
        // The outbox flush keeps running while the tick is handled: a handler that waits on
        // a lock the flush holds (the space mutex during its post-append catch-up, say)
        // would otherwise wait forever, since the flush is only polled here.
        let handle = async {
            match tick {
                Tick::Failed(e) => return Err(e),
                Tick::Frame(Err(Error::Protocol(_))) => return Ok(Some(false)), // reconnect
                Tick::Frame(Err(e)) => return Err(e),
                Tick::Frame(Ok(None)) => return Ok(Some(false)),
                Tick::Frame(Ok(Some(m))) => {
                    last_rx = inner.now_ms();
                    match m.frame {
                        Frame::Challenge(c)
                            if rehello
                                .as_ref()
                                .is_some_and(|r| r.prove_id.is_none() && r.hello_id == m.id) =>
                        {
                            if let Some(r) = rehello.as_mut() {
                                r.prove_id = Some(
                                    rt.send_prove(&r.session, &r.client_nonce, &c.server_nonce)
                                        .await?,
                                );
                            }
                        }
                        Frame::Welcome(w)
                            if rehello.as_ref().is_some_and(|r| r.prove_id == Some(m.id)) =>
                        {
                            if let Some(r) = rehello.take() {
                                *expires_ms = r.session.local_ms(w.expires.0.saturating_mul(1000));
                            }
                        }
                        Frame::Reject(p)
                            if rehello.as_ref().is_some_and(|r| {
                                r.hello_id == m.id || r.prove_id == Some(m.id)
                            }) =>
                        {
                            return Err(Error::server(p));
                        }
                        Frame::Keyring(k) => {
                            if let Some(c) = inner.space_cell(&k.space_id) {
                                let raw: Vec<Vec<u8>> =
                                    k.entries.iter().map(|e| e.to_cbor()).collect();
                                let st = c.state.lock().await;
                                let r = crate::keyring::apply_pushed(inner, &c, raw).await;
                                let r = guard(inner, &c, r).await;
                                drop(st);
                                pulls.settle(&c, r.map(|_| ()))?;
                            }
                        }
                        Frame::Batches(b) => {
                            // The batch bytes exactly as served (C-9.2 verifies them).
                            let recs = rt.take_raw_batches();
                            if let Some(c) = inner.space_cell(&b.space_id)
                                && !c.is_faulted()
                            {
                                let mut st = c.state.lock().await;
                                let r = apply_records(inner, &c, &mut st, recs).await;
                                drop(st);
                                let result = match r {
                                    Ok(Applied::Gap) => catch_up(inner, &c).await,
                                    other => other.map(|_| ()),
                                };
                                pulls.settle(&c, result)?;
                                after_push(inner, &c.id).await?;
                            }
                        }
                        Frame::Notify(n) => {
                            pulls.notify(&n.kind, &n.r#ref).await;
                            if n.kind == "space_added" || n.kind == "spaces_changed" {
                                subscribed_ids.retain(|s| {
                                    inner.space_cell(s).is_some_and(|c| c.rec.borrow().followed)
                                });
                                let new = pulls.follow(
                                    &subscribed_ids,
                                    SUBSCRIBE_PER_CONNECTION.saturating_sub(subscribed_ids.len()),
                                );
                                if !new.is_empty() {
                                    subscribed_ids.extend(new.iter().map(|c| c.id));
                                    pending_subs.add(rt, &new).await?;
                                }
                            }
                        }
                        Frame::Ping => rt.send(&Message::new(m.id, Frame::Pong)).await?,
                        Frame::Pong => {}
                        Frame::Live(frame) => {
                            // Bad or stale live messages cannot fault a durable
                            // replica. A failed counter write drops this update.
                            if m.id == 0 {
                                let _ = inner.live.receive(inner, frame).await;
                            }
                        }
                        Frame::Ack(_) => {
                            if let Some(spaces) = pending_subs.ack(m.id) {
                                inner.live.subscribed(spaces);
                            }
                        }
                        Frame::Reject(p) => {
                            if let Some(spaces) = pending_subs.reject(m.id, &p, inner.now_ms()) {
                                // C-15.2: catch the rejected message's spaces up over HTTP, drop
                                // the one named by the problem, resubscribe the rest.
                                let mut again = Vec::new();
                                for s in spaces {
                                    if let Some(c) = inner.space_cell(&s) {
                                        pulls.settle(&c, catch_up(inner, &c).await)?;
                                        if p.space_id != Some(s) {
                                            again.push(c);
                                        } else {
                                            subscribed_ids.remove(&s);
                                        }
                                    }
                                }
                                if !again.is_empty() {
                                    pending_subs.add(rt, &again).await?;
                                }
                            }
                        }
                        _ => return Ok(Some(false)),
                    }
                }
                Tick::Wake(None) | Tick::Wake(Some(Wake::Shutdown)) => return Ok(Some(true)),
                Tick::Wake(Some(w @ (Wake::Refresh | Wake::Unlocked | Wake::Followed))) => {
                    pulls.on_wake(w).await?;
                    // C-15.1: subscribe the spaces followed since the connection started.
                    let new = pulls.follow(
                        &subscribed_ids,
                        SUBSCRIBE_PER_CONNECTION.saturating_sub(subscribed_ids.len()),
                    );
                    if !new.is_empty() {
                        subscribed_ids.extend(new.iter().map(|c| c.id));
                        pending_subs.add(rt, &new).await?;
                    }
                }
                Tick::Wake(Some(Wake::Outbox(_))) => want_flush = true,
                Tick::Wake(Some(Wake::Live)) => {} // sent at the top of the loop
                Tick::Flushed(..) => {}            // handled above
                Tick::Poll(s, r) => pulls.repoll(s, r).await?,
                Tick::Timer => {
                    let now = inner.now_ms();
                    if now >= last_rx + RT_DEAD_AFTER_MS {
                        return Ok(Some(false));
                    }
                    if now >= last_ping + RT_PING_INTERVAL_MS {
                        last_ping = now;
                        let id = rt.next_id();
                        rt.send(&Message::new(id, Frame::Ping)).await?;
                    }
                    if rehello.is_some() && now >= *expires_ms {
                        // The re-HELLO did not complete before the old session expired.
                        return Ok(Some(false));
                    }
                    if rehello.is_none() && now + 60_000 >= *expires_ms {
                        // C-7.4: new session and HELLO on the same connection before expiry;
                        // CHALLENGE and WELCOME arrive through the receive path above.
                        let session = inner.api.sessions.reopen(&inner.api).await?;
                        let (client_nonce, hello_id) = rt.send_hello(&session).await?;
                        rehello = Some(Rehello {
                            session,
                            client_nonce,
                            hello_id,
                            prove_id: None,
                        });
                    }
                    let refresh = now >= last_refresh + SPACE_LIST_REFRESH_MS;
                    if refresh {
                        last_refresh = now;
                        pulls.refresh().await?;
                    }
                    if now >= last_quota + QUOTA_RETRY_MS {
                        last_quota = now;
                        crate::outbox::unblock_quota(inner).await?;
                    }
                    if retry_at.is_some_and(|t| now >= t) {
                        retry_at = None;
                        want_flush = true;
                    }
                    scheduled_maintenance(inner, now, &mut last_tick, refresh).await?;
                }
            }
            Ok::<Option<bool>, Error>(None)
        };
        let mut flushed = None;
        let out = match flush_fut.as_mut() {
            None => handle.await,
            Some(f) => {
                let handle = std::pin::pin!(handle);
                match select(handle, f).await {
                    Either::Left((o, _)) => o,
                    Either::Right((done, handle)) => {
                        flushed = Some(done);
                        handle.await
                    }
                }
            }
        };
        if let Some((r, fb)) = flushed {
            *flush_fut = None;
            flush_retries = Some(fb);
            if let Some(ms) = r? {
                retry_at = Some(inner.now_ms().saturating_add(ms));
            }
        }
        if let Some(v) = out? {
            return Ok(v);
        }
    }
}

/// A running outbox flush of the realtime loop, returning its backoff with the result.
type FlushFuture<'a> = crate::store::Background<'a, (Result<Option<u64>, Error>, FlushRetries)>;

fn poll_delay(result: Result<bool, Error>, backoff: &mut Backoff) -> Result<u64, Error> {
    match result {
        Ok(true) => {
            backoff.reset();
            Ok(0)
        }
        Ok(false) => Ok(backoff.next_delay()),
        Err(e) if e.is_document_stop() => Ok(DOCUMENT_RETRY_MS),
        Err(Error::Store(e)) => Err(Error::Store(e)),
        Err(e) => Ok(e
            .problem()
            .and_then(|p| p.retry_after)
            .filter(|&seconds| seconds > 0)
            .map(|seconds| seconds.saturating_mul(1000))
            .unwrap_or_else(|| backoff.next_delay())),
    }
}

/// Handles one long-poll result (C-15.4, C-17.4) in either mode; returns the delay before
/// the space's next poll, or `None` to stop polling it (no longer followed, or faulted).
/// Records are applied; `seq_truncated` bootstraps (C-9.7); `wrong_region` stores the
/// override (a second redirect in a row backs off); `rate_limited` and `internal` /
/// `unavailable` wait `Retry-After` or the backoff (C-17.2); `not_member` / `not_found`
/// back off and refresh the space list (the space was deleted or access revoked); other
/// errors back off. Only store errors are returned.
pub(crate) async fn after_poll(
    inner: &Inner,
    c: &SpaceCell,
    r: Result<Vec<u8>, Error>,
    backoff: &mut Backoff,
    redirected: &mut BTreeSet<SpaceId>,
) -> Result<Option<u64>, Error> {
    let s = c.id;
    if !matches!(
        r,
        Err(Error::Server {
            code: ErrorCode::WrongRegion,
            ..
        })
    ) {
        redirected.remove(&s);
    }
    let delay = match r {
        Ok(body) => {
            inner.set_online(true);
            let applied = match parse_log(&s, &body) {
                Ok(recs) if !recs.is_empty() && !c.is_faulted() => {
                    let mut st = c.state.lock().await;
                    let result = apply_records(inner, c, &mut st, recs).await;
                    drop(st);
                    let progress = match result {
                        Ok(Applied::Gap) => catch_up_covered(inner, c).await,
                        Ok(Applied::Done) => Ok(true),
                        Ok(Applied::Stopped(_)) => Ok(false),
                        Err(e) => Err(e),
                    };
                    if progress.is_ok() {
                        after_push(inner, &s).await?;
                    }
                    progress
                }
                Ok(_) => Ok(true),
                Err(e) => {
                    let _state = c.state.lock().await;
                    guard(inner, c, Err::<bool, Error>(e)).await
                }
            };
            // A successful HTTP response can still leave the cursor stuck.
            // A failed chain fetch or a missing key must not cause a tight
            // loop re-downloading the same page.
            poll_delay(applied, backoff)?
        }
        Err(Error::Server {
            code: ErrorCode::SeqTruncated,
            ..
        }) => poll_delay(catch_up_covered(inner, c).await, backoff)?,
        Err(Error::Offline) => {
            inner.set_online(false);
            backoff.next_delay()
        }
        Err(Error::Server {
            code: ErrorCode::WrongRegion,
            problem,
        }) => {
            // C-17.4: store the override; the next poll goes there.
            let _state = c.state.lock().await;
            let ok = match set_region(inner, c, problem.api.clone()).await {
                Err(Error::Store(e)) => return Err(Error::Store(e)),
                other => other.is_ok(),
            };
            if !ok || !redirected.insert(s) {
                backoff.next_delay()
            } else {
                0
            }
        }
        Err(Error::Server {
            code: ErrorCode::NotMember | ErrorCode::NotFound,
            ..
        }) => {
            inner.wake(Wake::Refresh);
            backoff.next_delay()
        }
        Err(e) => poll_delay(Err(e), backoff)?,
    };
    if c.rec.borrow().followed && !c.is_faulted() {
        Ok(Some(delay))
    } else {
        Ok(None)
    }
}

/// Probe independently of HTTP. A gateway silently dropping upgrades must
/// not interrupt log reads or an outbox flush. Spread retries across clients.
async fn reconnect(inner: &Inner, enabled: bool) -> Result<Connected, Error> {
    if !enabled {
        return futures::future::pending().await;
    }
    // HTTP can recover between a failed upgrade and the first successful
    // poll. Retry promptly, then back off even if HTTP keeps succeeding.
    // Sharing HTTP's backoff would hammer a gateway that blocks upgrades.
    let mut backoff = Backoff::new();
    loop {
        inner.host.clock.sleep_ms(backoff.next_delay()).await;
        match connect(inner).await {
            Ok(Some(connected)) => return Ok(connected),
            Ok(None) => return futures::future::pending().await,
            Err(Error::Offline) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Long-poll mode (C-15.4). Return the live channel on recovery, None on shutdown.
async fn long_poll(
    inner: &Inner,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    backoff: &mut Backoff,
    retry_live: bool,
) -> Result<Option<Connected>, Error> {
    resume::run(inner, |pulls| {
        poll_session(inner, wake_rx, backoff, retry_live, pulls)
    })
    .await
}

async fn poll_session(
    inner: &Inner,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    backoff: &mut Backoff,
    retry_live: bool,
    pulls: resume::Pulls<'_>,
) -> Result<Option<Connected>, Error> {
    backoff.reset();
    // One slot is enough. A request during a flush asks for one more pass.
    let (flush, requests) = futures::channel::mpsc::channel(0);
    let (events, wakes) = futures::channel::mpsc::unbounded();
    // Neither an upload nor a handler waiting for a lock may hold up the
    // other, a shutdown or a recovered socket.
    let mut outbox = inner.db.background(poll_outbox(inner, requests));
    let mut spaces = inner.db.background(poll_spaces(inner, wakes, pulls));
    let result = {
        let stop = select(
            Box::pin(poll_wakes(inner, wake_rx, flush, events)),
            Box::pin(reconnect(inner, retry_live)),
        );
        match select(stop, select(&mut outbox, &mut spaces)).await {
            Either::Left((Either::Left(_), _)) => Ok(None),
            Either::Left((Either::Right((connection, _)), _)) => connection.map(Some),
            Either::Right((Either::Left((r, _)) | Either::Right((r, _)), _)) => r.map(|_| None),
        }
    };
    // Abandon requests, but let local commits reach the in-memory replica.
    // The next session lists, follows and flushes everything again, so it
    // needs neither the wakes nor the other errors dropped here.
    let (outbox, spaces) = futures::join!(outbox.finish_writes(), spaces.finish_writes());
    for finished in [outbox, spaces].into_iter().flatten() {
        if let Err(Error::Store(e)) = finished {
            if let Ok(Some(connected)) = &result {
                connected.rt.close().await;
            }
            return Err(Error::Store(e));
        }
    }
    result
}

/// Route wakes to the two workers. Return on shutdown.
async fn poll_wakes(
    inner: &Inner,
    wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<Wake>,
    mut flush: futures::channel::mpsc::Sender<()>,
    events: futures::channel::mpsc::UnboundedSender<Wake>,
) {
    while !inner.shutdown.get() {
        match wake_rx.next().await {
            None | Some(Wake::Shutdown) => return,
            Some(Wake::Outbox(_)) => {
                let _ = flush.try_send(()); // full: a pass is already due
            }
            Some(Wake::Live) => {} // long-poll has no live path
            Some(w @ (Wake::Refresh | Wake::Unlocked | Wake::Followed)) => {
                let _ = events.unbounded_send(w);
            }
        }
    }
}

/// The only outbox worker of a long-poll session: one pass at a time, on
/// connect, on request and when a space's retry is due.
async fn poll_outbox(
    inner: &Inner,
    mut requests: futures::channel::mpsc::Receiver<()>,
) -> Result<(), Error> {
    let mut retries = FlushRetries::new();
    loop {
        let request = match flush_all(inner, &mut retries).await? {
            None => requests.next().await,
            Some(ms) => match select(requests.next(), inner.host.clock.sleep_ms(ms)).await {
                Either::Left((request, _)) => request,
                Either::Right(_) => Some(()),
            },
        };
        if request.is_none() {
            return Ok(());
        }
    }
}

async fn poll_spaces(
    inner: &Inner,
    mut wakes: futures::channel::mpsc::UnboundedReceiver<Wake>,
    mut pulls: resume::Pulls<'_>,
) -> Result<(), Error> {
    complete_invites(inner).await?;
    pulls.follow(&BTreeSet::new(), 0);
    let mut last_refresh = inner.now_ms();
    let mut last_quota = inner.now_ms();
    let mut last_tick = inner.now_ms();
    loop {
        let now = inner.now_ms();
        let deadline = (last_refresh + SPACE_LIST_REFRESH_MS)
            .min(last_quota + QUOTA_RETRY_MS)
            .min(last_tick + TICK_MS);
        let sleep = inner
            .host
            .clock
            .sleep_ms(deadline.saturating_sub(now).max(1));
        let poll_next = pulls.next();
        let next = select(
            wakes.next(),
            Box::pin(select(Box::pin(sleep), Box::pin(poll_next))),
        );
        let tick = match next.await {
            Either::Left((w, _)) => Tick::Wake(w),
            Either::Right((Either::Left(_), _)) => Tick::Timer,
            Either::Right((Either::Right((event, _)), _)) => event,
        };
        match tick {
            Tick::Failed(e) => return Err(e),
            Tick::Wake(None) | Tick::Wake(Some(Wake::Shutdown)) => return Ok(()),
            Tick::Wake(Some(w @ (Wake::Refresh | Wake::Unlocked | Wake::Followed))) => {
                pulls.on_wake(w).await?;
                pulls.follow(&BTreeSet::new(), 0);
            }
            Tick::Wake(Some(Wake::Outbox(_) | Wake::Live)) => {} // see poll_wakes
            Tick::Poll(s, r) => pulls.repoll(s, r).await?,
            Tick::Timer => {
                let now = inner.now_ms();
                let refresh = now >= last_refresh + SPACE_LIST_REFRESH_MS;
                if refresh {
                    last_refresh = now;
                    // Pick up missed keyring changes without issuing a
                    // second request for every unchanged space.
                    pulls.refresh().await?;
                    pulls.follow(&BTreeSet::new(), 0);
                }
                if now >= last_quota + QUOTA_RETRY_MS {
                    // C-16.4: `quota_exceeded` intents are retried every 15 min.
                    last_quota = now;
                    crate::outbox::unblock_quota(inner).await?;
                }
                scheduled_maintenance(inner, now, &mut last_tick, refresh).await?;
            }
            Tick::Frame(_) | Tick::Flushed(..) => {}
        }
    }
}

/// C-5.5 blob collection at open: `Pending` blobs not referenced by any `pending_obj`
/// job are deleted; `Page` blobs are kept while any space has a checkpoint base (M1 keeps
/// the `Page` blobs of the current bases and deletes the rest only when no space has one);
/// `Cache` eviction (LRU beyond the limit) is `objects::cache`'s (C-10.6).
pub(crate) async fn collect_blobs(inner: &Inner) -> Result<(), Error> {
    let mut referenced: BTreeSet<[u8; 32]> = BTreeSet::new();
    for (_, v) in inner
        .db
        .scan(table::PENDING_OBJ, &[], None, usize::MAX)
        .await?
    {
        let job: crate::store::UploadJob = fsync_proto::from_slice(&v)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("job: {e}"))))?;
        for c in &job.chunks {
            referenced.insert(c.0.0);
        }
    }
    for id in inner.db.blob_list(crate::host::BlobKind::Pending).await? {
        if !referenced.contains(&id) {
            inner
                .db
                .blob_delete(crate::host::BlobKind::Pending, &id)
                .await?;
        }
    }
    let any_base = inner
        .spaces
        .borrow()
        .values()
        .any(|c| c.rec.borrow().tree_base.is_some());
    if !any_base {
        for id in inner.db.blob_list(crate::host::BlobKind::Page).await? {
            inner
                .db
                .blob_delete(crate::host::BlobKind::Page, &id)
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod flush_tests {
    use super::*;
    use crate::objects::tests::setup;
    use pollster::block_on;

    #[test]
    fn revocation_and_regrant_are_ordered_with_an_in_flight_space_commit() {
        let (srv, sync, space) = setup("membership@drive.invalid");
        block_on(async {
            let id = space.id();
            let cell = sync.inner.space_cell(&id).unwrap();
            let held = cell.state.lock().await;
            let mut committing = cell.rec();

            // An older background list sees a revocation while the previous
            // keyring or log commit still owns this space's record.
            let removed = srv.state.borrow_mut().spaces.remove(&id).unwrap();
            let mut older = Box::pin(resume::list(&sync.inner));
            // The fake transport yields once after preparing the response.
            // The second poll must still wait for the outstanding commit.
            assert!(futures::poll!(&mut older).is_pending());
            assert!(futures::poll!(&mut older).is_pending());
            assert!(cell.rec().followed);

            // A foreground refresh starts after access has been restored.
            srv.state.borrow_mut().spaces.insert(id, removed);
            let mut newer = Box::pin(sync.spaces());
            assert!(futures::poll!(&mut newer).is_pending());
            assert!(futures::poll!(&mut newer).is_pending());
            committing.api = Some("https://region.example.org".to_owned());
            *cell.rec.borrow_mut() = committing;
            drop(held);
            assert!(older.await.unwrap().is_empty());
            assert!(!cell.rec().followed);
            assert_eq!(newer.await.unwrap().len(), 1);
            assert!(space.verified_info().is_ok());
            let stored: SpaceRecord = sync
                .inner
                .db
                .get_rec(table::SPACE, &id.0)
                .await
                .unwrap()
                .unwrap();
            assert!(stored.followed);
            assert_eq!(stored.api.as_deref(), Some("https://region.example.org"));
        });
    }

    #[test]
    fn a_local_commit_after_listing_rechecks_the_space_instead_of_reporting_rollback() {
        let (srv, sync, space) = setup("newer@drive.invalid");
        block_on(async {
            let listed = resume::list(&sync.inner).await.unwrap();
            let cell = sync.inner.space_cell(&space.id()).unwrap();
            let direct = format!("/v1/spaces/{}", space.id().to_hex());
            let calls = || {
                srv.state
                    .borrow()
                    .log
                    .iter()
                    .filter(|(_, path)| path.ends_with(&direct))
                    .count()
            };
            srv.state.borrow_mut().log.clear();
            assert!(
                catch_up_listed(&sync.inner, &cell, listed.first())
                    .await
                    .unwrap()
            );
            assert_eq!(calls(), 0);
            space.mkdir("/later").await.unwrap();
            space.flush().await.unwrap();
            assert!(cell.rec.borrow().seq > listed[0].seq);
            let before = calls();
            assert!(
                catch_up_listed(&sync.inner, &cell, listed.first())
                    .await
                    .unwrap()
            );
            assert_eq!(calls(), before + 1);
            assert!(!cell.is_faulted());
        });
    }

    #[test]
    fn a_missing_head_does_not_block_other_spaces_in_either_transport() {
        use crate::host::{HttpResponse, Method};
        use fsync_proto::api::SpacePage;
        use std::cell::Cell;
        for live in [true, false] {
            let (srv, sync, broken) = setup("resume@drive.invalid");
            let good = block_on(sync.create_space("ready")).unwrap();
            block_on(sync.flush()).unwrap();
            let id = broken.id();
            let fail = Rc::new(Cell::new(true));
            let attempts = Rc::new(Cell::new(0));
            let blocked = fail.clone();
            let count = attempts.clone();
            srv.set_intercept(move |req| {
                if !blocked.get() || !req.url.ends_with(&format!("/v1/spaces/{}", id.to_hex())) {
                    return None;
                }
                count.set(count.get() + 1);
                let mut p = fsync_proto::Problem::new(
                    if live {
                        ErrorCode::Internal
                    } else {
                        ErrorCode::Unavailable
                    },
                    "try again",
                );
                p.retry_after = Some(2);
                Some(HttpResponse {
                    status: p.status,
                    headers: vec![],
                    body: serde_json::to_vec(&p).unwrap(),
                })
            });
            let blocked = fail.clone();
            srv.set_tamper(move |req, response| {
                if blocked.get() && req.url.contains("partial=true") {
                    let mut page: SpacePage = serde_json::from_slice(&response.body).unwrap();
                    page.page.items.retain(|s| s.space_id != id);
                    page.unavailable.push(id);
                    response.body = serde_json::to_vec(&page).unwrap();
                }
            });
            // Foreground callers still get a failure.
            assert!(matches!(block_on(sync.flush()), Err(Error::Server { .. })));
            attempts.set(0);
            srv.state.borrow_mut().log.clear();
            srv.enable_realtime();
            block_on(async {
                let (_tx, mut rx) = futures::channel::mpsc::unbounded();
                let mut backoff = Backoff::new();
                let mut task = Box::pin(async {
                    if live {
                        let Connected { rt, mut expires_ms } =
                            connect(&sync.inner).await.unwrap().unwrap();
                        realtime_body(&sync.inner, &rt, &mut rx, &mut backoff, &mut expires_ms)
                            .await
                            .unwrap();
                    } else {
                        long_poll(&sync.inner, &mut rx, &mut backoff, false)
                            .await
                            .unwrap();
                    }
                });
                let receiving = |space: SpaceId| {
                    let state = srv.state.borrow();
                    if live {
                        state
                            .subscriptions
                            .iter()
                            .any(|(_, _, batch)| batch.iter().any(|s| s.space_id == space))
                    } else {
                        state.log.iter().any(|(method, path)| {
                            *method == Method::Get
                                && path.ends_with(&format!("/{}/log", space.to_hex()))
                        })
                    }
                };
                let start = srv.clock.now.get();
                for _ in 0..120 {
                    assert!(futures::poll!(&mut task).is_pending());
                    if receiving(good.id()) && attempts.get() >= 2 {
                        break;
                    }
                }
                assert!(receiving(good.id()));
                assert!(!receiving(id));
                assert!(attempts.get() >= 2);
                assert!(srv.clock.now.get() >= start + 2000);
                assert!(sync.inner.space_cell(&id).unwrap().rec.borrow().followed);
                let direct = format!("/v1/spaces/{}", good.id().to_hex());
                assert!(
                    !srv.state
                        .borrow()
                        .log
                        .iter()
                        .any(|(_, path)| path.ends_with(&direct))
                );
                fail.set(false);
                for _ in 0..120 {
                    assert!(futures::poll!(&mut task).is_pending());
                    if receiving(id) {
                        break;
                    }
                }
                assert!(receiving(id));
                if live {
                    assert_eq!(srv.rt_connects(), 1);
                    assert_eq!(srv.state.borrow().subscriptions.len(), 2);
                }
            });
        }
    }

    #[test]
    fn busy_subscription_backs_off_without_polling_each_space() {
        use fsync_proto::Problem;
        let (srv, sync, _) = setup("busy@drive.invalid");
        block_on(sync.create_space("second")).unwrap();
        block_on(sync.flush()).unwrap();
        srv.enable_realtime();
        let mut limited = Problem::new(ErrorCode::RateLimited, "wait");
        limited.retry_after = Some(7);
        srv.state.borrow_mut().reject_subscriptions.extend([
            Problem::new(ErrorCode::Unavailable, "busy"),
            Problem::new(ErrorCode::Internal, "retry"),
            limited,
        ]);
        block_on(async {
            let Connected { rt, mut expires_ms } = connect(&sync.inner).await.unwrap().unwrap();
            let (_tx, mut rx) = futures::channel::mpsc::unbounded();
            let mut backoff = Backoff::new();
            let mut task = Box::pin(realtime_body(
                &sync.inner,
                &rt,
                &mut rx,
                &mut backoff,
                &mut expires_ms,
            ));
            for _ in 0..100 {
                assert!(futures::poll!(&mut task).is_pending());
                if srv.state.borrow().subscriptions.len() >= 4 {
                    break;
                }
            }
            let state = srv.state.borrow();
            let attempts = &state.subscriptions;
            assert_eq!(attempts.len(), 4);
            assert_eq!(attempts[0].2.len(), 2);
            for (window, delay) in attempts.windows(2).zip([250..500, 500..1000, 7000..7001]) {
                assert!(delay.contains(&(window[1].0 - window[0].0)), "{window:?}");
                assert_eq!(window[0].1, window[1].1, "unexpected HTTP traffic");
                assert_eq!(window[0].2, window[1].2);
            }
            assert_eq!(srv.rt_connects(), 1);
        });
    }

    #[test]
    fn failed_upgrade_retries_early_then_backs_off_independently_of_http() {
        let (srv, sync, _) = setup("probe@drive.invalid");
        srv.enable_realtime();
        srv.block_upgrades(true);
        block_on(async {
            let mut probe = Box::pin(reconnect(&sync.inner, true));
            for ceiling in [
                500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000,
            ] {
                let before = srv.clock.now.get();
                assert!(futures::poll!(&mut probe).is_pending());
                let delay = srv.clock.now.get() - before;
                assert!((ceiling / 2..ceiling).contains(&delay), "delay {delay} ms");
                // HTTP stays usable throughout the outage. A successful
                // sync must not restart the WebSocket retry schedule.
                sync.flush().await.unwrap();
            }
            srv.block_upgrades(false);
            let connected = probe.await.unwrap();
            assert_eq!(srv.rt_connects(), 1);
            connected.rt.close().await;
        });
    }

    #[test]
    fn reconnect_delay_survives_typing_but_not_shutdown_or_refresh() {
        let (srv, sync, space) = setup("typing@drive.invalid");
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        for _ in 0..100 {
            tx.unbounded_send(Wake::Outbox(space.id())).unwrap();
            tx.unbounded_send(Wake::Live).unwrap();
        }
        let before = srv.clock.now.get();
        assert!(!block_on(wait(&sync.inner, &mut rx, 2_000)).unwrap());
        assert_eq!(srv.clock.now.get(), before + 2_000);
        for event in [
            Wake::Followed,
            Wake::Refresh,
            Wake::Unlocked,
            Wake::Shutdown,
        ] {
            tx.unbounded_send(Wake::Outbox(space.id())).unwrap();
            tx.unbounded_send(event.clone()).unwrap();
            assert_eq!(
                block_on(wait(&sync.inner, &mut rx, 60_000)).unwrap(),
                event == Wake::Shutdown
            );
        }
        assert_eq!(srv.clock.now.get(), before + 2_000);
    }

    #[test]
    fn a_failed_foreground_sync_corrects_a_stale_live_status_and_wakes_once() {
        let (srv, sync, _space) = setup("outage@example.org");
        let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
        while rx.try_recv().is_ok() {}
        let sync = &sync;
        block_on(resume::run(&sync.inner, |mut pulls| async move {
            // Lose HTTP before the socket reports the disconnect. A second
            // manual check must not queue another automatic attempt.
            sync.inner.update_status(|s| s.realtime = true);
            assert!(sync.status().online);
            srv.set_break_after(|r| r.url.contains("/v1/spaces?"));
            for _ in 0..2 {
                assert!(matches!(sync.flush().await, Err(Error::Offline)));
                assert!(!sync.status().online);
            }
            srv.set_break_after(|_| false);
            let wake = rx.try_recv().unwrap();
            assert_eq!(wake, Wake::Refresh);
            pulls.on_wake(wake).await?;
            assert!(sync.status().online);
            assert!(rx.try_recv().is_err());
            Ok(())
        }))
        .unwrap();
    }

    #[test]
    fn a_successful_foreground_sync_wakes_a_disconnected_loop_once() {
        use crate::host::Host;
        use crate::store::memory::MemoryStore;
        use crate::testing::flows::{server, signed_up};
        use crate::testing::{TestIdTokens, config};

        let srv = server();
        let mut cfg = config("laptop");
        cfg.policy.use_realtime = true;
        let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone())
            .with_id_tokens(TestIdTokens::new("resume@drive.invalid"));
        let sync = block_on(crate::Sync::open(cfg, host)).unwrap();
        signed_up(&sync);
        // Simulate a loop waiting to retry a failed connection. A successful
        // explicit sync must interrupt that delay even with no queued files.
        let mut rx = sync.inner.wake_rx.borrow_mut().take().unwrap();
        while rx.try_recv().is_ok() {}
        sync.inner.set_online(false);
        block_on(sync.flush()).unwrap();
        assert!(sync.status().online && !sync.status().realtime);
        assert_eq!(rx.try_recv().unwrap(), Wake::Refresh);
        block_on(sync.flush()).unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn background_retries_both_outbox_pulls() {
        for after_append in [false, true] {
            let (server, sync, space) = setup("retry@drive.invalid");
            let healthy = block_on(sync.space("healthy")).unwrap();
            block_on(healthy.flush()).unwrap();
            block_on(space.mkdir("/draft")).unwrap();
            let before = server.log_len(&space.id());
            let path = format!("/v1/spaces/{}", space.id().to_hex());
            let pulls = std::cell::Cell::new(0);
            server.set_intercept(move |req| {
                if !req.url.ends_with(&path) {
                    return None;
                }
                let pull = pulls.get();
                pulls.set(pull + 1);
                if pull != usize::from(after_append) {
                    return None;
                }
                let code = if after_append {
                    ErrorCode::Unavailable
                } else {
                    ErrorCode::RateLimited
                };
                let mut problem = fsync_proto::Problem::new(code, "retry");
                problem.retry_after = (!after_append).then_some(7);
                Some(crate::host::HttpResponse {
                    status: problem.status,
                    headers: vec![],
                    body: serde_json::to_vec(&problem).unwrap(),
                })
            });
            let mut backoff = FlushRetries::new();
            let delay = block_on(flush_all(&sync.inner, &mut backoff))
                .unwrap()
                .unwrap();
            if after_append {
                assert!((250..500).contains(&delay));
            } else {
                assert_eq!(delay, 7000);
            }
            assert_eq!(
                server.log_len(&space.id()),
                before + usize::from(after_append)
            );
            block_on(healthy.mkdir("/also")).unwrap();
            assert_eq!(
                block_on(flush_all(&sync.inner, &mut backoff)).unwrap(),
                Some(delay)
            );
            assert!(block_on(healthy.pending()).unwrap().is_empty());
            assert_eq!(block_on(space.pending()).unwrap().len(), 1);
            server.clock.advance(delay);
            assert_eq!(
                block_on(flush_all(&sync.inner, &mut backoff)).unwrap(),
                None
            );
            assert!(block_on(space.pending()).unwrap().is_empty());
            assert_eq!(server.log_len(&space.id()), before + 1);
        }
    }

    #[test]
    fn stopped_queue_preserves_writes_and_allows_healthy_flush() {
        for faulted in [false, true] {
            let (_, sync, space) = setup("stopped@drive.invalid");
            let healthy = block_on(sync.space("healthy")).unwrap();
            block_on(healthy.mkdir("/also")).unwrap();
            block_on(space.mkdir("/pending")).unwrap();
            let pending = block_on(space.pending()).unwrap();
            let cell = sync.inner.space_cell(&space.id()).unwrap();
            if faulted {
                block_on(crate::log::fault_space(
                    &sync.inner,
                    &cell,
                    TamperReport::space(space.id(), TamperCheck::LogRollback, "rollback"),
                ))
                .unwrap();
            } else {
                *cell.status.borrow_mut() = SpaceStatus::KeyUnavailable;
            }
            let error = block_on(sync.flush()).unwrap_err();
            if faulted {
                assert!(matches!(error, Error::SpaceFaulted(id) if id == space.id()));
            } else {
                assert!(matches!(error, Error::KeyUnavailable));
            }
            assert!(block_on(healthy.pending()).unwrap().is_empty());
            assert_eq!(block_on(space.pending()).unwrap(), pending);
        }
    }
}
