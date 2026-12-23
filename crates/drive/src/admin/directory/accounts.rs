//! Indexed reads for a bounded set of accounts. Every index used here is
//! keyed by account first, so the work follows the size of the requested
//! accounts. Referenced rows are fetched in batches, not one by one per
//! owner, space, session or device.
use std::ops::Bound;

use fsync_server::{domain::state::machine_registrations, store::prefix_successor};

use super::*;

/// Rows per page, and per batch of point reads.
pub(super) const PAGE: usize = 512;
/// Accounts sharing one batched index lookup, and keys for each of them.
const GROUP: usize = 64;
const PER_ACCOUNT: usize = 16;
/// Chain snapshots hold several post-quantum public keys. Bound each page.
const CHAIN_BYTES: usize = 2 << 20;
const SAMPLE: usize = 8;
/// Owned spaces remembered to skip a second lookup through the membership.
const OWNED: usize = 16_384;

pub(super) type Users = BTreeMap<Id, User>;

/// The part of an account-keyed index to visit.
#[derive(Clone, Copy)]
pub(super) enum Rows<'a> {
    /// After the first account, up to and including the second. Reads
    /// neighbors together and includes rows without an account.
    Between(Option<Id>, Option<Id>),
    /// Only these accounts, in ascending order.
    Of(&'a [Id]),
}

fn account_of(key: &[u8]) -> DbResult<Id> {
    key.get(..32)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| StoreError::Backend("invalid account index key".into()))
}

fn upper(end: &[u8]) -> Bound<&[u8]> {
    if end.is_empty() {
        Bound::Unbounded
    } else {
        Bound::Excluded(end)
    }
}

/// Follow a range to its end, a page at a time.
fn pages<V>(
    tx: &mut dyn ReadTx,
    range: KeyRange<'_>,
    read: impl Fn(&mut dyn ReadTx, KeyRange<'_>) -> DbResult<Vec<(Vec<u8>, V)>>,
    mut visit: impl FnMut(&mut dyn ReadTx, Vec<(Vec<u8>, V)>) -> DbResult<()>,
) -> DbResult<()> {
    let mut after = None::<Vec<u8>>;
    loop {
        let next = after
            .as_deref()
            .map_or(range, |k| range.with_start(Bound::Excluded(k)));
        let page = read(tx, next)?;
        let more = page.len() == PAGE;
        after = page.last().map(|(k, _)| k.clone());
        visit(tx, page)?;
        if !more {
            return Ok(());
        }
    }
}

fn between<T>(
    after: Option<Id>,
    last: Option<Id>,
    f: impl FnOnce(KeyRange<'_>) -> DbResult<T>,
) -> DbResult<T> {
    let (mut lo, mut hi) = (Vec::new(), Vec::new());
    let start = match after {
        Some(id) => {
            prefix_successor(&id, &mut lo);
            // Nothing sorts after the highest possible account.
            if lo.is_empty() {
                Bound::Excluded(&[0xff; 256][..])
            } else {
                Bound::Included(&lo[..])
            }
        }
        None => Bound::Unbounded,
    };
    if let Some(id) = last {
        prefix_successor(&id, &mut hi);
    }
    f(KeyRange::new(start, upper(&hi)))
}

/// Visit pages of index keys in ascending order per account.
fn keys(
    tx: &mut dyn ReadTx,
    table: Table,
    rows: Rows<'_>,
    mut visit: impl FnMut(&mut dyn ReadTx, &[Vec<u8>]) -> DbResult<()>,
) -> DbResult<()> {
    let mut follow = |tx: &mut dyn ReadTx, range: KeyRange<'_>| {
        pages(
            tx,
            range,
            |tx, r| tx.scan(table, r, PAGE, Dir::Asc),
            |tx, page| visit(tx, &page.into_iter().map(|(k, _)| k).collect::<Vec<_>>()),
        )
    };
    let ids = match rows {
        Rows::Between(after, last) => return between(after, last, |range| follow(tx, range)),
        Rows::Of([id]) => return follow(tx, KeyRange::prefix(id, &mut Vec::new())),
        Rows::Of(ids) => ids,
    };
    for group in ids.chunks(GROUP) {
        let prefixes: Vec<_> = group.iter().map(|id| id.to_vec()).collect();
        let found = tx.prefix_keys(table, &prefixes, PER_ACCOUNT)?;
        let mut batch = Vec::new();
        let mut long = Vec::new();
        for (prefix, mut page) in prefixes.iter().zip(found) {
            if page.len() == PER_ACCOUNT {
                long.extend(page.last().map(|last| (prefix, last.clone())));
            }
            batch.append(&mut page);
        }
        for page in batch.chunks(PAGE) {
            visit(tx, page)?;
        }
        for (prefix, last) in long {
            let mut end = Vec::new();
            let range = KeyRange::prefix(prefix, &mut end).with_start(Bound::Excluded(&last));
            pages(
                tx,
                range,
                |tx, r| tx.scan(table, r, PAGE, Dir::Asc),
                |tx, page| visit(tx, &page.into_iter().map(|(k, _)| k).collect::<Vec<_>>()),
            )?;
        }
    }
    Ok(())
}

/// Read the counters of sorted accounts. There is no batched prefix read for
/// counters, but one page can answer several accounts. Grow pages while most
/// rows are useful and shrink them on a sparse match. Never more requests
/// than one per account and full page.
fn counters(
    tx: &mut dyn ReadTx,
    table: Table,
    ids: &[Id],
    mut visit: impl FnMut(&[u8], i64) -> DbResult<()>,
) -> DbResult<()> {
    let mut end = Vec::new();
    if let Some(id) = ids.last() {
        prefix_successor(id, &mut end);
    }
    let mut limit = PAGE / 2;
    let mut next = 0;
    let mut after = None::<Vec<u8>>;
    while next < ids.len() {
        let start = after
            .as_deref()
            .map_or(Bound::Included(&ids[next][..]), Bound::Excluded);
        let page = tx.scan_counters(table, KeyRange::new(start, upper(&end)), limit, Dir::Asc)?;
        let mut useful = 0;
        for (key, n) in &page {
            let id = account_of(key)?;
            while ids.get(next).is_some_and(|n| *n < id) {
                next += 1;
            }
            if ids.get(next) == Some(&id) {
                useful += 1;
                visit(key, *n)?;
            }
        }
        if page.len() < limit {
            break;
        }
        // The last account can have more rows.
        after = page
            .last()
            .filter(|(key, _)| ids.get(next).is_some_and(|id| key.starts_with(id)))
            .map(|(key, _)| key.clone());
        limit = if useful * 2 >= page.len() {
            (limit * 2).min(PAGE)
        } else {
            (limit / 4).max(16)
        };
    }
    Ok(())
}

/// Read the chain snapshots of sorted owners. They are too large to prefetch.
/// Read ranges when at least half of a sample is needed. Account ids are
/// uniformly distributed, so otherwise a range would mostly transfer chains
/// of unrelated accounts, and a point read per owner is faster.
fn chains(
    tx: &mut dyn ReadTx,
    owners: &[Id],
    mut visit: impl FnMut(&Id, &[u8]) -> DbResult<()>,
) -> DbResult<()> {
    let mut end = Vec::new();
    if let Some(id) = owners.last() {
        prefix_successor(id, &mut end);
    }
    let mut limit = SAMPLE;
    let mut next = 0;
    while next < owners.len() {
        let range = KeyRange::new(Bound::Included(&owners[next][..]), upper(&end));
        let page = tx.scan_capped(Table::ChainState, range, limit, Dir::Asc, CHAIN_BYTES)?;
        let Some((last, _)) = page.last() else {
            return Ok(());
        };
        let last = account_of(last)?;
        let mut useful = 0;
        for (key, value) in &page {
            let id = account_of(key)?;
            if owners.binary_search(&id).is_ok() {
                useful += 1;
                visit(&id, value)?;
            }
        }
        next = owners.partition_point(|id| *id <= last);
        if useful * 2 < page.len() {
            break;
        }
        limit = PAGE;
    }
    for id in &owners[next..] {
        if let Some(value) = tx.get(Table::ChainState, &t::chain_state::key(id))? {
            visit(id, &value)?;
        }
    }
    Ok(())
}

/// One consistent view of the accounts requested in a transaction.
pub(super) struct Reader<'a> {
    state: &'a AppState,
    pub now: Ms,
    /// Policies of every namespace seen so far. The usage totals only cover
    /// the visited accounts.
    pub namespaces: BTreeMap<String, Namespace>,
    unresolved: Vec<String>,
    /// Describe each grant of a service account, not just their number.
    pub grants: bool,
}

impl<'a> Reader<'a> {
    pub fn new(state: &'a AppState, now: Ms) -> Self {
        Self {
            state,
            now,
            namespaces: BTreeMap::new(),
            unresolved: Vec::new(),
            grants: false,
        }
    }

    pub fn namespace(&mut self, name: &str) -> &mut Namespace {
        if !self.namespaces.contains_key(name) {
            self.unresolved.push(name.to_owned());
        }
        self.namespaces.entry(name.to_owned()).or_default()
    }

    fn policies(&mut self, tx: &mut dyn ReadTx) -> DbResult<()> {
        for names in std::mem::take(&mut self.unresolved).chunks(PAGE) {
            tx.prefetch(
                &mut names
                    .iter()
                    .map(|n| (Table::NsManifest, t::ns_manifest::key(n))),
            )?;
            for name in names {
                let policy = usage::policy(&self.state.metering, tx, name, self.now)?;
                let summary = self.namespaces.entry(name.clone()).or_default();
                summary.metered = usage::metered(&policy);
                summary.verified = policy.verified;
                summary.trusted = policy.trusted;
                summary.fetched = policy.fetched_ms;
                summary.cap = policy.manifest_quota;
            }
        }
        Ok(())
    }

    /// The account's own row. Leaves the encrypted master blob behind.
    pub fn user(&self, id: Id, row: t::AccountRow) -> User {
        let cfg = &self.state.cfg;
        let local = row.issuer.starts_with("urn:drive:");
        let machine = row.kind == AccountKind::Machine;
        let quota = usage::quota_of(cfg, &row);
        let plan_quota = usage::plan_of(cfg, &row)
            .and_then(|p| p.quota_bytes())
            .unwrap_or(0);
        let unverified = !local && !row.email_verified && row.unverified_email.is_some();
        let email = if local {
            String::new()
        } else if unverified {
            row.unverified_email.unwrap_or_default()
        } else {
            row.email
        };
        let name = if machine {
            "Service account".to_owned()
        } else if email.is_empty() {
            row.subject
        } else {
            email.clone()
        };
        User {
            id,
            name,
            email,
            email_unverified: unverified,
            source: if machine {
                "Service"
            } else if local {
                "Local"
            } else {
                "OIDC"
            },
            kind: row.kind,
            owner: row.owner,
            status: row.status,
            revoked: false,
            owner_suspended: false,
            created: row.created_ms,
            plan: row.plan,
            quota,
            custom_quota: row.quota_override.is_some(),
            plan_quota,
            used: 0,
            reserved: 0,
            stored: 0,
            spaces: 0,
            sessions: 0,
            last_seen: None,
            namespaces: BTreeMap::new(),
            grants: vec![],
        }
    }

    pub fn users(&self, tx: &mut dyn ReadTx, ids: &[Id]) -> DbResult<Users> {
        let mut users = Users::new();
        for ids in ids.chunks(PAGE) {
            tx.prefetch(&mut ids.iter().map(|id| (Table::Account, t::account::key(id))))?;
            for id in ids {
                if let Some(row) = t::account::T.get(tx, &t::account::key(id))? {
                    users.insert(*id, self.user(*id, row));
                }
            }
        }
        Ok(users)
    }

    /// Labels and revocations come from the owner's signed chain. Only the
    /// owner recorded for an account may name or revoke it.
    pub fn machines(&self, tx: &mut dyn ReadTx, users: &mut Users) -> DbResult<()> {
        let owners: std::collections::BTreeSet<Id> = users
            .values()
            .filter(|u| u.kind == AccountKind::Machine)
            .filter_map(|u| u.owner)
            .collect();
        let owners: Vec<_> = owners.into_iter().collect();
        for owners in owners.chunks(PAGE) {
            tx.prefetch(
                &mut owners
                    .iter()
                    .map(|id| (Table::Account, t::account::key(id))),
            )?;
            let mut held = Vec::with_capacity(owners.len());
            for id in owners {
                held.push(
                    t::account::T
                        .get(tx, &t::account::key(id))?
                        .is_none_or(|o| o.status != AccountStatus::Active),
                );
            }
            chains(tx, owners, |owner, value| {
                let held = owners.binary_search(owner).is_ok_and(|i| held[i]);
                for reg in machine_registrations(owner, value)? {
                    if let Some(user) = users
                        .get_mut(&reg.account)
                        .filter(|u| u.owner.as_ref() == Some(owner))
                    {
                        user.name = reg.label;
                        user.revoked = reg.revoked;
                        user.owner_suspended = held;
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Count active spaces an account owns or can reach through a current grant.
    pub fn spaces(
        &mut self,
        tx: &mut dyn ReadTx,
        users: &mut Users,
        rows: Rows<'_>,
    ) -> DbResult<()> {
        let mut owned = HashMap::<[u8; 16], Id>::new();
        keys(tx, Table::SpaceByOwner, rows, |tx, page| {
            let mut found = Vec::with_capacity(page.len());
            for key in page {
                let key = t::space_by_owner::decode_key(key)?;
                if users.contains_key(&key.owner) {
                    found.push((key.owner, key.space_id));
                }
            }
            if owned.len() < OWNED {
                owned.extend(found.iter().map(|(id, space)| (*space, *id)));
            }
            for (id, _, space) in active(tx, found)? {
                if space.owner == id
                    && let Some(user) = users.get_mut(&id)
                {
                    user.spaces += 1;
                    self.namespace(&space.namespace);
                    user.namespaces.entry(space.namespace).or_default().owned += 1;
                }
            }
            Ok(())
        })?;
        // Most entries are the owners' own. Collect the rest in full batches.
        let mut found = Vec::new();
        keys(tx, Table::AccountSpace, rows, |tx, page| {
            for key in page {
                let key = t::account_space::decode_key(key)?;
                if users.contains_key(&key.account_id)
                    && owned.get(&key.space_id) != Some(&key.account_id)
                {
                    found.push((key.account_id, key.space_id));
                }
            }
            if found.len() >= PAGE {
                self.shared(tx, users, std::mem::take(&mut found))?;
            }
            Ok(())
        })?;
        self.shared(tx, users, found)
    }

    fn shared(
        &mut self,
        tx: &mut dyn ReadTx,
        users: &mut Users,
        found: Vec<(Id, [u8; 16])>,
    ) -> DbResult<()> {
        let mut shared = active(tx, found)?;
        shared.retain(|(id, _, space)| space.owner != *id);
        tx.prefetch(
            &mut shared
                .iter()
                .map(|(id, space, _)| (Table::Member, t::member::key(space, id))),
        )?;
        for (id, space_id, space) in shared {
            let Some(member) = t::member::T.get(tx, &t::member::key(&space_id, &id))? else {
                continue;
            };
            if member.kind == "link" || member.expiry_ms.is_some_and(|exp| exp <= self.now) {
                continue;
            }
            let Some(user) = users.get_mut(&id) else {
                continue;
            };
            let ns = space.namespace;
            self.namespace(&ns);
            if self.grants && user.kind == AccountKind::Machine && !user.revoked {
                user.grants.push(json!({"space":hex::encode(space_id),"namespace":ns,"role":member.role,
                    "limit":member.writer_limit,"checkpoint":member.checkpointer,"inherited":member.inherited,"expires":member.expiry_ms}));
            }
            user.namespaces.entry(ns).or_default().shared += 1;
        }
        Ok(())
    }

    /// Add storage counters, then charge the metered namespaces.
    pub fn usage(
        &mut self,
        tx: &mut dyn ReadTx,
        users: &mut Users,
        rows: Rows<'_>,
    ) -> DbResult<()> {
        for table in [Table::NsUsed, Table::NsReserved] {
            let mut add = |key: &[u8], n: i64| -> DbResult<()> {
                let count = n.max(0) as u64;
                let used = table == Table::NsUsed;
                let (id, ns) = if used {
                    let k = t::ns_used::decode_key(key)?;
                    (k.owner, k.namespace)
                } else {
                    let k = t::ns_reserved::decode_key(key)?;
                    (k.owner, k.namespace)
                };
                let total = self.namespace(&ns);
                let sum = if used {
                    &mut total.used
                } else {
                    &mut total.reserved
                };
                *sum = sum.saturating_add(count);
                if let Some(user) = users.get_mut(&id) {
                    let access = user.namespaces.entry(ns).or_default();
                    if used {
                        access.used = count;
                    } else {
                        access.reserved = count;
                    }
                }
                Ok(())
            };
            match rows {
                Rows::Between(after, last) => between(after, last, |range| {
                    pages(
                        tx,
                        range,
                        |tx, r| tx.scan_counters(table, r, PAGE, Dir::Asc),
                        |_, page| page.iter().try_for_each(|(key, n)| add(key, *n)),
                    )
                })?,
                Rows::Of(ids) => counters(tx, table, ids, &mut add)?,
            }
        }
        self.policies(tx)?;
        for user in users.values_mut() {
            for (ns, access) in &user.namespaces {
                user.stored = user.stored.saturating_add(access.used);
                if self.namespaces.get(ns).is_some_and(|n| n.metered) {
                    user.used = user.used.saturating_add(access.used);
                    user.reserved = user.reserved.saturating_add(access.reserved);
                }
            }
        }
        Ok(())
    }

    /// Visit sessions without copying their MAC keys out of the transaction.
    pub fn sessions(
        &self,
        tx: &mut dyn ReadTx,
        users: &mut Users,
        rows: Rows<'_>,
        mut visit: impl FnMut(&t::SessionRow),
    ) -> DbResult<()> {
        keys(tx, Table::SessionByDevice, rows, |tx, page| {
            let mut found = Vec::with_capacity(page.len());
            for key in page {
                let key = t::session_by_device::decode_key(key)?;
                if users.contains_key(&key.account_id) {
                    found.push((key.account_id, t::session::key(&key.token_hash)));
                }
            }
            tx.prefetch(&mut found.iter().map(|(_, key)| (Table::Session, key.clone())))?;
            for (id, key) in found {
                if let Some(row) = t::session::T.get(tx, &key)?
                    && row.account_id == id
                    && let Some(user) = users.get_mut(&id)
                {
                    user.last_seen = user.last_seen.max(Some(row.created_ms));
                    if row.expires_ms > self.now {
                        user.sessions += 1;
                        visit(&row);
                    }
                }
            }
            Ok(())
        })
    }

    /// Unexpired sessions of all accounts, in one ordered read. Much cheaper
    /// than looking up each session through the index of its account.
    pub fn open_sessions(&self, tx: &mut dyn ReadTx) -> DbResult<u64> {
        let mut open = 0;
        pages(
            tx,
            KeyRange::all(),
            |tx, r| t::session::T.scan(tx, r, PAGE, Dir::Asc),
            |_, page| {
                open += page.iter().filter(|(_, s)| s.expires_ms > self.now).count() as u64;
                Ok(())
            },
        )?;
        Ok(open)
    }

    fn signins(&self, tx: &mut dyn ReadTx, users: &mut Users, ids: &[Id]) -> DbResult<()> {
        keys(tx, Table::DeviceSignin, Rows::Of(ids), |tx, page| {
            tx.prefetch(&mut page.iter().map(|key| (Table::DeviceSignin, key.clone())))?;
            for key in page {
                let id = t::device_signin::decode_key(key)?.account_id;
                if let Some(row) = t::device_signin::T.get(tx, key)?
                    && let Some(user) = users.get_mut(&id)
                {
                    user.last_seen = user.last_seen.max(Some(row.last_id_token_ms));
                }
            }
            Ok(())
        })
    }

    /// Everything displayed for these accounts. Reports each open session.
    pub fn complete(
        &mut self,
        tx: &mut dyn ReadTx,
        users: &mut Users,
        session: impl FnMut(&t::SessionRow),
    ) -> DbResult<()> {
        let ids: Vec<Id> = users.keys().copied().collect();
        self.machines(tx, users)?;
        self.spaces(tx, users, Rows::Of(&ids))?;
        self.usage(tx, users, Rows::Of(&ids))?;
        self.sessions(tx, users, Rows::Of(&ids), session)?;
        self.signins(tx, users, &ids)
    }
}

/// Active spaces among these index entries, in the same order.
fn active(
    tx: &mut dyn ReadTx,
    found: Vec<(Id, [u8; 16])>,
) -> DbResult<Vec<(Id, [u8; 16], t::SpaceRow)>> {
    tx.prefetch(&mut found.iter().map(|(_, s)| (Table::Space, t::space::key(s))))?;
    let mut out = Vec::with_capacity(found.len());
    for (id, space) in found {
        if let Some(row) = t::space::T.get(tx, &t::space::key(&space))?
            && row.status == "active"
        {
            out.push((id, space, row));
        }
    }
    Ok(out)
}
