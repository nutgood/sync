//! Build a consistent operator view over the protocol's actual account,
//! space, membership and accounting rows. Never scan logs, chunk indices,
//! encrypted file trees or the local login store. Do not retain master blobs,
//! chain snapshots, session secrets or other private rows in the cache.
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use axum::extract::{Path, Query};
use fsync_server::{
    ReadTx,
    auth::session,
    domain::usage,
    store::{
        Dir, KeyRange, Table, run_read,
        tables::{self as t, AccountKind, AccountStatus},
    },
};
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Default)]
pub(super) struct Cache(tokio::sync::Mutex<Option<(Instant, Arc<Directory>)>>);

impl Cache {
    async fn get(&self, state: &AppState, refresh: bool) -> Result<Arc<Directory>> {
        let mut cache = self.0.lock().await;
        if !refresh
            && let Some((at, view)) = cache.as_ref()
            && at.elapsed() < Duration::from_secs(10)
        {
            return Ok(view.clone());
        }
        let state = state.clone();
        let view = Arc::new(run_read(state.meta.clone(), move |tx| snapshot(tx, &state)).await?);
        *cache = Some((Instant::now(), view.clone()));
        Ok(view)
    }
    pub(super) async fn invalidate(&self) {
        self.0.lock().await.take();
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct User {
    id: String,
    name: String,
    email: String,
    email_unverified: bool,
    source: String,
    kind: AccountKind,
    owner: Option<String>,
    status: AccountStatus,
    revoked: bool,
    owner_suspended: bool,
    created: Ms,
    plan: String,
    quota: u64,
    custom_quota: bool,
    plan_quota: u64,
    used: u64,
    reserved: u64,
    stored: u64,
    spaces: u64,
    sessions: u64,
    last_seen: Option<Ms>,
    #[serde(skip)]
    namespaces: BTreeMap<String, Access>,
    #[serde(skip)]
    grants: Vec<Value>,
}

#[derive(Serialize, Default)]
struct Access {
    owned: u64,
    shared: u64,
    used: u64,
    reserved: u64,
}

#[derive(Serialize, Default)]
struct Namespace {
    spaces: u64,
    people: u64,
    services: u64,
    used: u64,
    reserved: u64,
    metered: bool,
    verified: bool,
    trusted: bool,
    fetched: Option<Ms>,
    cap: Option<u64>,
}

#[derive(Default)]
struct Directory {
    at: Ms,
    users: BTreeMap<Id, User>,
    namespaces: BTreeMap<String, Namespace>,
}

#[derive(Serialize, Default)]
struct Totals {
    people: usize,
    services: usize,
    suspended: usize,
    sessions: u64,
    spaces: u64,
    used: u64,
    reserved: u64,
    stored: u64,
    namespaces: usize,
}

impl Directory {
    fn totals(&self) -> Totals {
        let mut out = Totals {
            namespaces: self.namespaces.len(),
            ..Default::default()
        };
        for u in self.users.values() {
            if u.status == AccountStatus::Reset || u.revoked {
                continue;
            }
            match u.kind {
                AccountKind::Person => {
                    out.people += 1;
                    out.sessions += u.sessions;
                }
                AccountKind::Machine => out.services += 1,
            }
            if u.status == AccountStatus::Suspended {
                out.suspended += 1;
            }
            out.spaces += u.spaces;
            out.used = out.used.saturating_add(u.used);
            out.stored = out.stored.saturating_add(u.stored);
            out.reserved = out.reserved.saturating_add(u.reserved);
        }
        out
    }
}

type DbResult<T> = std::result::Result<T, StoreError>;

/// Apply a visitor to a bounded page at a time, never collecting raw rows.
fn each(
    tx: &mut dyn ReadTx,
    table: Table,
    mut visit: impl FnMut(&[u8], &[u8]) -> DbResult<()>,
) -> DbResult<()> {
    let mut after = None::<Vec<u8>>;
    let size = if table == Table::Account { 32 } else { 512 };
    loop {
        let rows = tx.scan(
            table,
            after.as_deref().map_or_else(KeyRange::all, KeyRange::after),
            size,
            Dir::Asc,
        )?;
        for (key, value) in &rows {
            visit(key, value)?;
        }
        if rows.len() < size {
            return Ok(());
        }
        after = rows.last().map(|r| r.0.clone());
    }
}

fn snapshot(tx: &mut dyn ReadTx, state: &AppState) -> DbResult<Directory> {
    let now = state.now_ms();
    let mut view = Directory {
        at: now,
        ..Default::default()
    };
    let users = &mut view.users;
    let namespaces = &mut view.namespaces;
    each(tx, Table::Account, |k, v| {
        let id = t::account::decode_key(k)?.account_id;
        let row: t::AccountRow = t::decode_row(Table::Account, v)?;
        let local = row.issuer.starts_with("urn:drive:");
        let quota = usage::quota_of(&state.cfg, &row);
        let plan_quota = usage::plan_of(&state.cfg, &row)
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
        let name = if row.kind == AccountKind::Machine {
            "Service account".to_owned()
        } else if email.is_empty() {
            row.subject.clone()
        } else {
            email.clone()
        };
        let source = if row.kind == AccountKind::Machine {
            "Service"
        } else if local {
            "Local"
        } else {
            "OIDC"
        };
        users.insert(
            id,
            User {
                id: hex::encode(id),
                name,
                email,
                email_unverified: unverified,
                source: source.into(),
                kind: row.kind,
                owner: row.owner.map(hex::encode),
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
            },
        );
        Ok(())
    })?;
    let owners: std::collections::BTreeSet<_> = users
        .values()
        .filter_map(|r| r.owner.as_ref())
        .filter_map(|id| parse::<32>(id).ok())
        .collect();
    for id in owners {
        let held = users
            .get(&id)
            .is_none_or(|u| u.status != AccountStatus::Active);
        if let Some(chain) = state.chains.load(tx, &id)? {
            for (machine, reg) in chain.machines() {
                if let Some(user) = users.get_mut(&machine.0) {
                    user.name.clone_from(&reg.label);
                    user.revoked = reg.revoked_n.is_some();
                    user.owner_suspended = held;
                }
            }
        }
    }
    let mut spaces = HashMap::new();
    each(tx, Table::Space, |key, v| {
        let row: t::SpaceRow = t::decode_row(Table::Space, v)?;
        if row.status == "active" {
            let id = t::space::decode_key(key)?.space_id;
            if let Some(user) = users.get_mut(&row.owner) {
                user.spaces += 1;
                user.namespaces
                    .entry(row.namespace.clone())
                    .or_default()
                    .owned += 1;
            }
            namespaces.entry(row.namespace.clone()).or_default().spaces += 1;
            spaces.insert(id, (row.owner, row.namespace));
        }
        Ok(())
    })?;
    each(tx, Table::Member, |key, v| {
        let member: t::MemberRow = t::decode_row(Table::Member, v)?;
        if member.kind == "link" || member.expiry_ms.is_some_and(|exp| exp <= now) {
            return Ok(());
        }
        let k = t::member::decode_key(key)?;
        if let Some((owner, ns)) = spaces.get(&k.space_id)
            && *owner != k.subject_id
            && let Some(user) = users.get_mut(&k.subject_id)
        {
            user.namespaces.entry(ns.clone()).or_default().shared += 1;
            if user.kind == AccountKind::Machine && !user.revoked {
                user.grants.push(json!({"space":hex::encode(k.space_id),"namespace":ns,"role":member.role,
                    "limit":member.writer_limit,"checkpoint":member.checkpointer,"inherited":member.inherited,"expires":member.expiry_ms}));
            }
        }
        Ok(())
    })?;
    for table in [Table::NsUsed, Table::NsReserved] {
        let mut after = None::<Vec<u8>>;
        loop {
            let rows = tx.scan_counters(
                table,
                after.as_deref().map_or_else(KeyRange::all, KeyRange::after),
                512,
                Dir::Asc,
            )?;
            let more = rows.len() == 512;
            for (key, n) in rows {
                let (id, ns) = if table == Table::NsUsed {
                    let k = t::ns_used::decode_key(&key)?;
                    (k.owner, k.namespace)
                } else {
                    let k = t::ns_reserved::decode_key(&key)?;
                    (k.owner, k.namespace)
                };
                let count = n.max(0) as u64;
                let total = namespaces.entry(ns.clone()).or_default();
                if table == Table::NsUsed {
                    total.used = total.used.saturating_add(count)
                } else {
                    total.reserved = total.reserved.saturating_add(count)
                }
                if let Some(user) = users.get_mut(&id) {
                    let access = user.namespaces.entry(ns).or_default();
                    if table == Table::NsUsed {
                        access.used = count;
                    } else {
                        access.reserved = count;
                    }
                }
                after = Some(key);
            }
            if !more {
                break;
            }
        }
    }
    for (ns, summary) in namespaces.iter_mut() {
        let policy = usage::policy(&state.metering, tx, ns, now)?;
        summary.metered = usage::metered(&policy);
        summary.verified = policy.verified;
        summary.trusted = policy.trusted;
        summary.fetched = policy.fetched_ms;
        summary.cap = policy.manifest_quota;
    }
    for user in users.values_mut() {
        for (ns, access) in &user.namespaces {
            let total = namespaces.entry(ns.clone()).or_default();
            match user.kind {
                AccountKind::Person => total.people += 1,
                AccountKind::Machine => total.services += 1,
            }
            user.stored = user.stored.saturating_add(access.used);
            if total.metered {
                user.used = user.used.saturating_add(access.used);
                user.reserved = user.reserved.saturating_add(access.reserved);
            }
        }
    }
    each(tx, Table::DeviceSignin, |key, v| {
        let signed: t::DeviceSigninRow = t::decode_row(Table::DeviceSignin, v)?;
        if let Some(user) = users.get_mut(&t::device_signin::decode_key(key)?.account_id) {
            user.last_seen = user.last_seen.max(Some(signed.last_id_token_ms));
        }
        Ok(())
    })?;
    each(tx, Table::Session, |_, v| {
        let session: t::SessionRow = t::decode_row(Table::Session, v)?;
        if let Some(user) = users.get_mut(&session.account_id) {
            user.last_seen = user.last_seen.max(Some(session.created_ms));
            if session.expires_ms > now {
                user.sessions += 1;
            }
        }
        Ok(())
    })?;
    Ok(view)
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Filter {
    kind: String,
    q: String,
    namespace: String,
    status: String,
    offset: usize,
    limit: Option<usize>,
    refresh: bool,
}

fn matches(user: &User, filter: &Filter, q: &str) -> bool {
    let kind = match filter.kind.as_str() {
        "person" => user.kind == AccountKind::Person,
        "machine" => user.kind == AccountKind::Machine,
        _ => true,
    };
    let status = match filter.status.as_str() {
        "active" => user.status == AccountStatus::Active && !user.revoked && !user.owner_suspended,
        "suspended" => user.status == AccountStatus::Suspended || user.owner_suspended,
        "revoked" => user.revoked,
        "reset" => user.status == AccountStatus::Reset,
        _ => true,
    };
    kind && status
        && (filter.namespace.is_empty() || user.namespaces.contains_key(&filter.namespace))
        && (q.is_empty()
            || user.name.to_lowercase().contains(q)
            || user.email.to_lowercase().contains(q)
            || user.id.contains(q)
            || user.owner.as_ref().is_some_and(|id| id.contains(q)))
}

fn compact(user: &User) -> Value {
    let mut value = json!(user);
    value["namespaces"] = json!(user.namespaces.len());
    value
}

pub(super) async fn list(State(admin): State<Service>, Query(filter): Query<Filter>) -> Reply {
    let view = admin.directory.get(&admin.state, filter.refresh).await?;
    let q = filter.q.trim().to_lowercase();
    let mut results = view
        .users
        .values()
        .filter(|u| matches(u, &filter, &q))
        .collect::<Vec<_>>();
    results.sort_unstable_by_key(|u| (std::cmp::Reverse(u.created), &u.id));
    let total = results.len();
    let limit = filter.limit.unwrap_or(30).clamp(1, 100);
    let users = results
        .into_iter()
        .skip(filter.offset)
        .take(limit)
        .map(compact)
        .collect::<Vec<_>>();
    Ok(Json(
        json!({"users":users,"total":total,"offset":filter.offset,"limit":limit,"at":view.at}),
    ))
}

pub(super) async fn summary(State(admin): State<Service>, Query(filter): Query<Filter>) -> Reply {
    let view = admin.directory.get(&admin.state, filter.refresh).await?;
    let cfg = &admin.state.cfg;
    let audit = run_read(admin.state.meta.clone(), |tx| journal::recent(tx, None, 6)).await?;
    let mut users = view
        .users
        .values()
        .filter(|u| u.kind == AccountKind::Person && u.status != AccountStatus::Reset)
        .collect::<Vec<_>>();
    users.sort_unstable_by_key(|u| (std::cmp::Reverse(u.stored), std::cmp::Reverse(u.created)));
    let largest = users.into_iter().take(5).map(compact).collect::<Vec<_>>();
    let plans = cfg
        .plans
        .plan
        .iter()
        .map(|p| json!({"name":p.name,"quota":p.quota_bytes()}))
        .collect::<Vec<_>>();
    // Keep credential paths, role ARNs, endpoint URLs and the rest of S3Config private.
    let objects = cfg.s3.as_ref().map(|s| {
        json!({"bucket":s.bucket,"prefix":s.prefix,"region":s.region,
            "auth":s.auth,"maxRequests":s.max_requests})
    });
    Ok(Json(json!({
        "at":view.at, "totals":view.totals(),"namespaces":view.namespaces,"largest":largest,"audit":audit,
        "host":{"apps":admin.apps,"requireNfs":cfg.require_nfs,"objects":objects,"login":admin.login,"adminLogin":{"key":admin.key.is_some(),"oidc":admin.oidc.as_ref().map(sso::Policy::details)},"origin":cfg.public_url,"backend":if cfg.database.enabled(){"PostgreSQL"}else{"SQLite"},
            "pool":cfg.database.enabled().then_some(cfg.database.pool_size),"version":env!("CARGO_PKG_VERSION"),
            "connections":admin.state.hub.connection_count(),"started":admin.started,
            "workers":cfg.workers.enabled,"cluster":cfg.cluster,"workerLeader":admin.state.worker_leader(),"plans":plans,"defaultQuota":cfg.plans.default_plan().and_then(|p|p.quota_bytes()),
            "sessionSeconds":cfg.session.ttl_secs,"proxy":cfg.rate_limit.trust_forwarded_for}
    })))
}

fn device_details(
    tx: &mut dyn ReadTx,
    state: &AppState,
    id: Id,
) -> DbResult<(Vec<Value>, Vec<Value>)> {
    let now = state.now_ms();
    let mut devices = vec![];
    let mut sessions = vec![];
    if let Some(chain) = state.chains.load(tx, &id)? {
        for device in chain.devices() {
            if device.removed_n.is_some() {
                continue;
            }
            let key = device.device_id.0;
            let signin = t::device_signin::T.get(tx, &t::device_signin::key(&id, &key))?;
            devices.push(json!({"id":hex::encode(key),"label":device.label,"primary":chain.is_primary_holder(&device.device_id),
                "blocked":session::device_blocked(tx,&id,&key)?,"client":device.client_id,
                "signin":signin.map(|d|d.last_id_token_ms)}));
        }
    }
    let prefix = t::session_by_device::prefix1(&id);
    let mut after = None::<Vec<u8>>;
    loop {
        let mut hi = Vec::new();
        let mut range = KeyRange::prefix(&prefix, &mut hi);
        if let Some(key) = &after {
            range.start = std::ops::Bound::Excluded(key);
        }
        let keys = t::session_by_device::T.scan_keys(tx, range, 256, Dir::Asc)?;
        for key in &keys {
            let index = t::session_by_device::decode_key(key)?;
            if let Some(row) = t::session::T.get(tx, &index.token_hash)?
                && row.expires_ms > now
                && row.account_id == id
            {
                sessions.push(
                    json!({"id":row.session_id,"device":hex::encode(row.device_id),
                    "created":row.created_ms,"expires":row.expires_ms}),
                );
            }
        }
        if keys.len() < 256 {
            break;
        }
        after = keys.last().cloned();
    }
    Ok((devices, sessions))
}

pub(super) async fn detail(
    State(admin): State<Service>,
    Path(key): Path<String>,
    Query(filter): Query<Filter>,
) -> Reply {
    let id = parse::<32>(&key)?;
    let view = admin.directory.get(&admin.state, filter.refresh).await?;
    let user = view.users.get(&id).ok_or(MISSING)?;
    let state = admin.state.clone();
    let (devices, sessions) =
        run_read(state.meta.clone(), move |tx| device_details(tx, &state, id)).await?;
    let services = view
        .users
        .values()
        .filter(|u| u.owner.as_ref() == Some(&user.id))
        .map(compact)
        .collect::<Vec<_>>();
    let owner = user
        .owner
        .as_ref()
        .and_then(|s| parse::<32>(s).ok())
        .and_then(|id| view.users.get(&id))
        .map(compact);
    let plan = admin
        .state
        .cfg
        .plans
        .get(&user.plan)
        .or_else(|| admin.state.cfg.plans.default_plan());
    let namespaces = user
        .namespaces
        .iter()
        .map(|(ns, a)| {
            let policy = &view.namespaces[ns];
            let cap = plan
                .and_then(|p| p.namespace_quota_bytes(ns))
                .or(policy.cap);
            json!({"name":ns,"owned":a.owned,"shared":a.shared,"used":a.used,"reserved":a.reserved,
            "metered":policy.metered,"verified":policy.verified,"limit":cap})
        })
        .collect::<Vec<_>>();
    Ok(Json(
        json!({"user":compact(user),"namespaces":namespaces,"owner":owner,"services":services,
        "devices":devices,"sessions":sessions,"grants":user.grants,"at":view.at}),
    ))
}
