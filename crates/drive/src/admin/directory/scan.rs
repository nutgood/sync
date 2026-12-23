//! Questions about every account. Stream them in id order and keep only
//! totals, one entry per namespace and a bounded selection of account ids.
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    accounts::{Reader, Rows, Users},
    *,
};

/// Account rows include an encrypted master blob, so also limit bytes.
const PAGE: usize = 512;
const PAGE_BYTES: usize = 2 << 20;
/// Service accounts wait for their owners' chains in batches, so an owner
/// of many services is normally read once.
const MACHINES: usize = 4096;
/// Consecutive results kept to serve nearby pages without another scan.
pub(super) const WINDOW: usize = 2000;
/// Sort at most this many results at once. Deeper pages take more passes.
pub(super) const SELECTION: usize = 65_536;
const LARGEST: usize = 5;

/// A bounded summary. Contains no account beyond the largest few.
pub(super) struct Overview {
    pub at: Ms,
    pub totals: Totals,
    pub namespaces: BTreeMap<String, Namespace>,
    pub largest: Vec<Value>,
}

/// Pass each page of accounts with the range of ids it covers, ending with
/// an empty page for the rest of the key space.
fn accounts(
    tx: &mut dyn ReadTx,
    reader: &mut Reader<'_>,
    mut visit: impl FnMut(&mut dyn ReadTx, &mut Reader<'_>, Users, Rows<'_>) -> DbResult<()>,
) -> DbResult<()> {
    let mut after = None::<Id>;
    loop {
        let range = after
            .as_ref()
            .map_or_else(KeyRange::all, |id| KeyRange::after(id));
        let page = t::account::T.scan_capped(tx, range, PAGE, Dir::Asc, PAGE_BYTES)?;
        let mut users = Users::new();
        let mut last = None;
        for (key, row) in page {
            let id = t::account::decode_key(&key)?.account_id;
            users.insert(id, reader.user(id, row));
            last = Some(id);
        }
        visit(tx, reader, users, Rows::Between(after, last))?;
        if last.is_none() {
            return Ok(());
        }
        after = last;
    }
}

pub(super) fn overview(tx: &mut dyn ReadTx, state: &AppState) -> DbResult<Overview> {
    let now = state.now_ms();
    let mut reader = Reader::new(state, now);
    let mut totals = Totals::default();
    let mut largest = std::collections::BTreeSet::new();
    let mut machines = Users::new();
    let mut other_sessions = 0;

    let mut after = None::<Vec<u8>>;
    loop {
        let range = after.as_deref().map_or_else(KeyRange::all, KeyRange::after);
        let page = t::ns_spaces::T.scan(tx, range, PAGE, Dir::Asc)?;
        for (key, n) in &page {
            if *n > 0 {
                let name = t::ns_spaces::decode_key(key)?.namespace;
                reader.namespace(&name).spaces = *n as u64;
            }
        }
        if page.len() < PAGE {
            break;
        }
        after = page.last().map(|(key, _)| key.clone());
    }

    accounts(tx, &mut reader, |tx, reader, mut users, rows| {
        let end = users.is_empty();
        if !end {
            reader.spaces(tx, &mut users, rows)?;
        }
        reader.usage(tx, &mut users, rows)?;
        // Subtract these from the total below. Most sessions belong to people.
        let (mut excluded, mut users): (Users, Users) = users
            .into_iter()
            .partition(|(_, u)| u.kind == AccountKind::Machine || u.status == AccountStatus::Reset);
        let ids: Vec<Id> = excluded.keys().copied().collect();
        let sparse = ids.len() * 8 < ids.len() + users.len();
        let part = if sparse { Rows::Of(&ids) } else { rows };
        if !ids.is_empty() {
            reader.sessions(tx, &mut excluded, part, |_| other_sessions += 1)?;
        }
        users.append(&mut excluded);
        for (id, mut user) in users {
            for ns in user.namespaces.keys() {
                let total = reader.namespace(ns);
                match user.kind {
                    AccountKind::Person => total.people += 1,
                    AccountKind::Machine => total.services += 1,
                }
            }
            if user.status == AccountStatus::Reset {
                continue;
            }
            if user.kind == AccountKind::Machine {
                // The rest depends on whether the owner has revoked it.
                user.namespaces.clear();
                machines.insert(id, user);
                continue;
            }
            totals.add(&user);
            largest.insert((Reverse(user.stored), Reverse(user.created), id));
            if largest.len() > LARGEST {
                largest.pop_last();
            }
        }
        if machines.len() >= MACHINES || end {
            reader.machines(tx, &mut machines)?;
            for user in std::mem::take(&mut machines).values() {
                totals.add(user);
            }
        }
        Ok(())
    })?;
    totals.sessions = reader.open_sessions(tx)?.saturating_sub(other_sessions);
    totals.namespaces = reader.namespaces.len();
    let ids: Vec<Id> = largest.into_iter().map(|(_, _, id)| id).collect();
    Ok(Overview {
        at: now,
        totals,
        namespaces: reader.namespaces,
        largest: view(tx, state, now, &ids)?.iter().map(compact).collect(),
    })
}

/// Load these accounts and keep their order. Skips any that no longer exist.
pub(super) fn view(
    tx: &mut dyn ReadTx,
    state: &AppState,
    now: Ms,
    ids: &[Id],
) -> DbResult<Vec<User>> {
    let mut reader = Reader::new(state, now);
    let mut users = reader.users(tx, ids)?;
    reader.complete(tx, &mut users, |_| {})?;
    Ok(ids.iter().filter_map(|id| users.remove(id)).collect())
}

/// Newest first, then by id.
type Rank = (Reverse<Ms>, Id);

/// Consecutive matches of a filter, starting at `start`.
pub(super) struct Window {
    pub at: Ms,
    pub total: usize,
    pub start: usize,
    pub ids: Vec<Id>,
}

pub(super) fn start_of(offset: usize) -> usize {
    offset - offset % WINDOW
}

pub(super) fn select(
    tx: &mut dyn ReadTx,
    state: &AppState,
    filter: &Filter,
    abandoned: &AtomicBool,
    selection: usize,
) -> DbResult<Window> {
    let now = state.now_ms();
    let start = start_of(filter.offset);
    // Any page beginning in this window also ends in it.
    let end = start.saturating_add(WINDOW + MAX_PAGE);
    let mut ids = Vec::new();
    let mut position = 0;
    let mut boundary = None::<Rank>;
    loop {
        let room = (end - position).min(selection);
        let mut heap = BinaryHeap::with_capacity(room + 1);
        let mut total = 0;
        matching(tx, state, now, filter, abandoned, |rank| {
            total += 1;
            if boundary.is_none_or(|b| rank > b) {
                heap.push(rank);
                if heap.len() > room {
                    heap.pop();
                }
            }
        })?;
        let ranks = heap.into_sorted_vec();
        ids.extend(
            ranks
                .iter()
                .skip(start.saturating_sub(position))
                .map(|r| r.1),
        );
        position += ranks.len();
        boundary = ranks.last().copied();
        if position >= end || position >= total || start >= total || boundary.is_none() {
            return Ok(Window {
                at: now,
                total,
                start,
                ids,
            });
        }
    }
}

fn matching(
    tx: &mut dyn ReadTx,
    state: &AppState,
    now: Ms,
    filter: &Filter,
    abandoned: &AtomicBool,
    mut found: impl FnMut(Rank),
) -> DbResult<()> {
    let mut reader = Reader::new(state, now);
    // A name or an effective status needs the owner's chain. Anything else
    // about a service account is in its own row.
    let signed = !filter.q.is_empty() || !matches!(filter.status.as_str(), "" | "reset");
    let mut machines = Users::new();
    accounts(tx, &mut reader, |tx, reader, mut users, rows| {
        if abandoned.load(Ordering::Relaxed) {
            return Err(StoreError::Aborted);
        }
        let end = users.is_empty();
        let scanned = users.len();
        users.retain(|_, u| {
            let machine = u.kind == AccountKind::Machine;
            if machine && signed && filter.kind != "person" {
                return true;
            }
            matches(u, filter)
        });
        if signed {
            let (services, people): (Users, Users) = users
                .into_iter()
                .partition(|(_, u)| u.kind == AccountKind::Machine);
            machines.extend(services);
            users = people;
        }
        // Neighbors are cheaper to read together unless few of them match.
        let ids: Vec<Id> = users.keys().copied().collect();
        let rows = if ids.len() * 8 < scanned {
            Rows::Of(&ids)
        } else {
            rows
        };
        within(tx, reader, users, rows, &filter.namespace, &mut found)?;
        if machines.len() >= MACHINES || end {
            let mut batch = std::mem::take(&mut machines);
            reader.machines(tx, &mut batch)?;
            batch.retain(|_, u| matches(u, filter));
            let ids: Vec<Id> = batch.keys().copied().collect();
            within(
                tx,
                reader,
                batch,
                Rows::Of(&ids),
                &filter.namespace,
                &mut found,
            )?;
        }
        Ok(())
    })
}

/// Report the accounts with data or active access in a namespace.
fn within(
    tx: &mut dyn ReadTx,
    reader: &mut Reader<'_>,
    mut users: Users,
    rows: Rows<'_>,
    namespace: &str,
    found: &mut impl FnMut(Rank),
) -> DbResult<()> {
    if !namespace.is_empty() && !users.is_empty() {
        // Usage alone identifies most accounts, with one batched read.
        let counters = |id: &Id| {
            [
                (Table::NsUsed, t::ns_used::key(id, namespace)),
                (Table::NsReserved, t::ns_reserved::key(id, namespace)),
            ]
        };
        let ids: Vec<Id> = users.keys().copied().collect();
        for ids in ids.chunks(PAGE) {
            tx.prefetch(&mut ids.iter().flat_map(counters))?;
            for id in ids {
                for (table, key) in counters(id) {
                    if tx.counter(table, &key)? != 0 {
                        if let Some(user) = users.remove(id) {
                            found((Reverse(user.created), *id));
                        }
                        break;
                    }
                }
            }
        }
        // The rest can only have access through one of its active spaces.
        if t::ns_spaces::T.get(tx, &t::ns_spaces::key(namespace))? <= 0 {
            return Ok(());
        }
        let rest: Vec<Id> = users.keys().copied().collect();
        let rows = match rows {
            Rows::Between(..) if rest.len() * 8 >= ids.len() => rows,
            _ => Rows::Of(&rest),
        };
        if !rest.is_empty() {
            reader.spaces(tx, &mut users, rows)?;
            users.retain(|_, u| u.namespaces.contains_key(namespace));
        }
    }
    for (id, user) in users {
        found((Reverse(user.created), id));
    }
    Ok(())
}
