//! Usage accessors (server.md S-9.5.1, S-9.5.3) and the usage calls (S-10.4.2,
//! S-10.4.3).
//!
//! These are the inputs every quota decision uses; the reservation and batch rules of
//! S-9.5.2/S-9.5.4 (in `domain::quota`) and `POST /v1/spaces` call them:
//!
//! - [`quota_of`]: `account.quota_override` if set, else the plan quota;
//! - [`metered`]: the namespace's effective metering is `account`;
//! - [`ns_cap`]: plan `namespace_quota[ns]`, else the verified manifest `quota`;
//! - [`account_used`]: `Σ ns_used[O, ns]` over metered namespaces;
//! - [`over_quota`]: S-9.5.3 (`used >= limit`, SI-44).

use std::collections::{BTreeMap, BTreeSet};

use fsync_proto::api::{AccountUsage, Metering, NamespaceUsage, SpaceUsage, Usage, WriterUsage};
use fsync_proto::ids::{AccountId, DeviceId};

use crate::auth::{Principal, SessionCtx};
use crate::clock::Ms;
use crate::config::{Config, PlanConfig};
use crate::domain::state::{Need, authorize_space, space_visible_to_device};
use crate::error::{ApiError, ApiResult};
use crate::nsmanifest::{MeteringKeys, NsPolicy, ns_policy};
use crate::state::AppState;
use crate::store::tables::{self, AccountRow};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, run_read};

/// The account's plan (its own, else the default plan).
pub fn plan_of<'a>(cfg: &'a Config, acct: &AccountRow) -> Option<&'a PlanConfig> {
    cfg.plans
        .get(&acct.plan)
        .or_else(|| cfg.plans.default_plan())
}

/// `quota(O)` (S-9.5.1).
pub fn quota_of(cfg: &Config, acct: &AccountRow) -> u64 {
    acct.quota_override
        .or_else(|| plan_of(cfg, acct).and_then(PlanConfig::quota_bytes))
        .unwrap_or(0)
}

/// `metered(ns, now)` (S-9.5.1): effective metering `account` (instance metering on).
pub fn metered(p: &NsPolicy) -> bool {
    p.metering == Metering::Account
}

/// `ns_cap(O, ns)` (S-9.5.1): a plan override, else the verified manifest's quota.
pub fn ns_cap(plan: Option<&PlanConfig>, ns: &str, p: &NsPolicy) -> Option<u64> {
    plan.and_then(|pl| pl.namespace_quota_bytes(ns))
        .or(p.manifest_quota)
}

/// Every `ns_used[owner, *]` row.
pub fn ns_used_rows(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
) -> Result<Vec<(String, u64)>, StoreError> {
    let prefix = tables::ns_used::prefix1(owner);
    let mut out = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::ns_used::T.scan(tx, r, 1000, Dir::Asc)?;
        for (k, n) in &rows {
            out.push((
                tables::ns_used::decode_key(k)?.namespace,
                u64::try_from(*n).unwrap_or(0),
            ));
        }
        if rows.len() < 1000 {
            break;
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
    Ok(out)
}

/// Every `ns_reserved[owner, *]` row.
pub fn ns_reserved_rows(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
) -> Result<Vec<(String, u64)>, StoreError> {
    let prefix = tables::ns_reserved::prefix1(owner);
    let mut out = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::ns_reserved::T.scan(tx, r, 1000, Dir::Asc)?;
        for (k, n) in &rows {
            out.push((
                tables::ns_reserved::decode_key(k)?.namespace,
                u64::try_from(*n).unwrap_or(0),
            ));
        }
        if rows.len() < 1000 {
            break;
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
    Ok(out)
}

/// The reserved bytes that count against `quota(O)`: `Σ ns_reserved[O, ns]` over metered
/// namespaces (spec 14.5 "metering: none ... does not count against the account's
/// quota"; implementation note server-storage-2). Computed per namespace, like
/// [`account_used`], so a change of a namespace's metering cannot unbalance it.
pub fn account_reserved(
    keys: &MeteringKeys,
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    now: Ms,
) -> Result<u64, StoreError> {
    let mut sum = 0u64;
    let rows = ns_reserved_rows(tx, owner)?;
    prefetch_policies(tx, &rows)?;
    for (ns, reserved) in rows {
        if reserved > 0 && metered(&policy(keys, tx, &ns, now)?) {
            sum = sum.saturating_add(reserved);
        }
    }
    Ok(sum)
}

/// `account_used(O)` (S-9.5.1): bytes in metered namespaces only (SI-45).
pub fn account_used(
    keys: &MeteringKeys,
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    now: Ms,
) -> Result<u64, StoreError> {
    let mut sum = 0u64;
    let rows = ns_used_rows(tx, owner)?;
    prefetch_policies(tx, &rows)?;
    for (ns, used) in rows {
        let mut t = DynTx(tx);
        if metered(&ns_policy(keys, &mut t, &ns, now)?) {
            sum = sum.saturating_add(used);
        }
    }
    Ok(sum)
}

// A user can have data in many apps. Fetch the namespace policies in
// batches instead of doing a separate network round trip for each app.
fn prefetch_policies(
    tx: &mut (impl ReadTx + ?Sized),
    rows: &[(String, u64)],
) -> Result<(), StoreError> {
    tx.prefetch(&mut rows.iter().map(|(namespace, _)| {
        (
            crate::Table::NsManifest,
            tables::ns_manifest::key(namespace),
        )
    }))
}

/// Adapter: any `ReadTx` as `&mut dyn ReadTx`.
struct DynTx<'a, T: ReadTx + ?Sized>(&'a mut T);

impl<T: ReadTx + ?Sized> ReadTx for DynTx<'_, T> {
    fn get(&mut self, t: crate::store::Table, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.get(t, key)
    }
    fn scan(
        &mut self,
        t: crate::store::Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<crate::store::Rows, StoreError> {
        self.0.scan(t, r, limit, dir)
    }
    fn counter(&mut self, t: crate::store::Table, key: &[u8]) -> Result<i64, StoreError> {
        self.0.counter(t, key)
    }
    fn scan_counters(
        &mut self,
        t: crate::store::Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<crate::store::CounterRows, StoreError> {
        self.0.scan_counters(t, r, limit, dir)
    }
}

/// The namespace policy of `ns` from any transaction type.
pub fn policy(
    keys: &MeteringKeys,
    tx: &mut (impl ReadTx + ?Sized),
    ns: &str,
    now: Ms,
) -> Result<NsPolicy, StoreError> {
    ns_policy(keys, &mut DynTx(tx), ns, now)
}

fn counter_u64(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// `over_quota(S, W)` (S-9.5.3): any of the owner's account quota (metered namespaces),
/// the namespace cap, or the writer limit is reached (`used >= limit`, SI-44).
pub fn over_quota(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    ns: &str,
    space: Option<&[u8; 16]>,
    writer: &[u8; 32],
    now: Ms,
) -> Result<bool, StoreError> {
    let Some(acct) = tables::account::T.get(tx, &tables::account::key(owner))? else {
        return Ok(true);
    };
    let p = policy(&state.metering, tx, ns, now)?;
    if metered(&p) && account_used(&state.metering, tx, owner, now)? >= quota_of(&state.cfg, &acct)
    {
        return Ok(true);
    }
    if let Some(cap) = ns_cap(plan_of(&state.cfg, &acct), ns, &p)
        && counter_u64(tables::ns_used::T.get(tx, &tables::ns_used::key(owner, ns))?) >= cap
    {
        return Ok(true);
    }
    if let Some(s) = space
        && let Some(limit) = tables::member::T
            .get(tx, &tables::member::key(s, writer))?
            .and_then(|m| m.writer_limit)
        && counter_u64(tables::writer_used::T.get(tx, &tables::writer_used::key(s, writer))?)
            >= limit
    {
        return Ok(true);
    }
    Ok(false)
}

/// `GET /v1/me/usage` (S-10.4.2).
pub async fn me_usage(state: &AppState, ctx: &SessionCtx) -> ApiResult<Usage> {
    let st = state.clone();
    let (a, d) = (ctx.account_id, ctx.device_id);
    run_read(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let acct = tables::account::T
            .get(tx, &tables::account::key(&a))?
            .ok_or_else(ApiError::unauthorized)?;
        let chain = st.chains.load(tx, &a)?.ok_or_else(ApiError::unauthorized)?;
        let used_rows: BTreeMap<String, u64> = ns_used_rows(tx, &a)?.into_iter().collect();
        let mut namespaces: BTreeSet<String> = used_rows.keys().cloned().collect();
        // Namespaces of spaces A owns.
        scan_prefix(
            tx,
            &tables::space_by_owner::prefix1(&a),
            crate::store::Table::SpaceByOwner,
            |tx, k| {
                let s = tables::space_by_owner::decode_key(k)?.space_id;
                if let Some(row) = tables::space::T
                    .get(tx, &tables::space::key(&s))?
                    .filter(|r| r.status == "active")
                {
                    namespaces.insert(row.namespace);
                }
                Ok(())
            },
        )?;
        // A device without the primary key sees only namespaces of its listed spaces.
        if !chain.is_primary_holder(&DeviceId(d)) {
            let mut visible = BTreeSet::new();
            scan_prefix(
                tx,
                &tables::account_space::prefix1(&a),
                crate::store::Table::AccountSpace,
                |tx, k| {
                    let s = tables::account_space::decode_key(k)?.space_id;
                    if let Some(row) = space_visible_to_device(&chain, tx, &a, &d, &s, now)? {
                        visible.insert(row.namespace);
                    }
                    Ok(())
                },
            )?;
            namespaces.retain(|n| visible.contains(n));
        }
        let plan = plan_of(&st.cfg, &acct);
        let mut rows = Vec::new();
        let mut used_total = 0u64;
        for (ns, used) in &used_rows {
            if metered(&policy(&st.metering, tx, ns, now)?) {
                used_total = used_total.saturating_add(*used);
            }
        }
        for ns in namespaces {
            let p = policy(&st.metering, tx, &ns, now)?;
            rows.push(NamespaceUsage {
                used: used_rows.get(&ns).copied().unwrap_or(0),
                quota: ns_cap(plan, &ns, &p),
                metering: p.metering,
                namespace: ns,
            });
        }
        Ok::<_, ApiError>(Usage {
            account: AccountUsage {
                used: used_total,
                reserved: account_reserved(&st.metering, tx, &a, now)?,
                quota: quota_of(&st.cfg, &acct),
                plan: acct.plan.clone(),
            },
            namespaces: rows,
        })
    })
    .await
}

/// Visits every key with `prefix` in a map table.
fn scan_prefix<T: ReadTx + ?Sized>(
    tx: &mut T,
    prefix: &[u8],
    table: crate::store::Table,
    mut f: impl FnMut(&mut T, &[u8]) -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tx.scan(table, r, 1000, Dir::Asc)?;
        for (k, _) in &rows {
            f(tx, k)?;
        }
        if rows.len() < 1000 {
            return Ok(());
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
}

/// `GET /v1/spaces/{space_id}/usage` (S-10.4.3): every writer with a `writer_used` row or
/// a current person/machine membership, ordered by account id.
pub async fn space_usage(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
) -> ApiResult<SpaceUsage> {
    let st = state.clone();
    let p = p.clone();
    run_read(state.meta.clone(), move |tx| {
        authorize_space(&st.chains, tx, &p, space, Need::Admin, st.now_ms())?;
        let mut writers: BTreeMap<[u8; 32], (u64, Option<u64>)> = BTreeMap::new();
        let prefix = tables::writer_used::prefix1(&space);
        let mut after: Option<Vec<u8>> = None;
        loop {
            let mut buf = Vec::new();
            let mut r = KeyRange::prefix(&prefix, &mut buf);
            if let Some(a) = &after {
                r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
            }
            let rows = tables::writer_used::T.scan(tx, r, 1000, Dir::Asc)?;
            for (k, n) in &rows {
                let w = tables::writer_used::decode_key(k)?.writer;
                writers.entry(w).or_insert((0, None)).0 = counter_u64(*n);
            }
            if rows.len() < 1000 {
                break;
            }
            after = rows.last().map(|(k, _)| k.clone());
        }
        let prefix = tables::member::prefix1(&space);
        let mut after: Option<Vec<u8>> = None;
        loop {
            let mut buf = Vec::new();
            let mut r = KeyRange::prefix(&prefix, &mut buf);
            if let Some(a) = &after {
                r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
            }
            let rows = tables::member::T.scan(tx, r, 1000, Dir::Asc)?;
            for (k, m) in &rows {
                if !matches!(m.kind.as_str(), "person" | "machine") {
                    continue;
                }
                let w = tables::member::decode_key(k)?.subject_id;
                writers.entry(w).or_insert((0, None)).1 = m.writer_limit;
            }
            if rows.len() < 1000 {
                break;
            }
            after = rows.last().map(|(k, _)| k.clone());
        }
        // A writer that is no longer a member keeps its bytes but has no limit.
        Ok::<_, ApiError>(SpaceUsage {
            writers: writers
                .into_iter()
                .map(|(w, (bytes, limit))| WriterUsage {
                    account_id: AccountId(w),
                    bytes,
                    limit,
                })
                .collect(),
        })
    })
    .await
}
