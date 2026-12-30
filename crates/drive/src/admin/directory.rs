//! Build an operator view over the protocol's actual account, space,
//! membership and accounting rows. Never scan logs, chunk indices, encrypted
//! file trees or the local login store.
//!
//! One account is read directly through its indexes. Totals and filters
//! have to visit every account. These scans stream in bounded memory and run
//! one at a time. On FoundationDB they may cross snapshots. Only their
//! small results are cached. Do not retain master
//! blobs, chain snapshots, session secrets or other private rows.
mod accounts;
mod scan;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::extract::{Path, Query};
use fsync_server::{
    ReadTx,
    auth::session,
    domain::usage,
    store::{
        Dir, KeyRange, Table, run_read, run_report,
        tables::{self as t, AccountKind, AccountStatus},
    },
};
use serde::{Deserialize, Serialize, Serializer};

use super::*;
use accounts::{PAGE, Reader};
use scan::{Overview, Window};

const FRESH: Duration = Duration::from_secs(10);
/// Recent filters, each with a bounded range of matching account ids.
const WINDOWS: usize = 16;
const MAX_FILTER: usize = 512;
const MAX_PAGE: usize = 100;

struct Entry<T> {
    generation: u64,
    started: Instant,
    finished: Instant,
    value: Arc<T>,
}

impl<T> Entry<T> {
    /// A refresh may share a scan that began after it was requested. When a
    /// scan takes longer than its result stays fresh, accept one that just
    /// finished. Otherwise a client with a timeout could never succeed.
    fn usable(&self, generation: u64, refresh: Option<Instant>) -> bool {
        let fresh = self.finished.elapsed() < FRESH;
        let slow = self.finished.duration_since(self.started) > FRESH;
        self.generation == generation
            && refresh.map_or(fresh, |asked| self.started >= asked || (slow && fresh))
    }
}

type Selected = (Filter, Entry<Window>);
type Flight = Arc<tokio::sync::Mutex<()>>;

#[derive(Default)]
struct Shared {
    /// Changes with every administrative write and refresh. A scan started
    /// before that never enters the cache.
    generation: AtomicU64,
    overview: Mutex<Option<Entry<Overview>>>,
    windows: Mutex<VecDeque<Selected>>,
}

#[derive(Default)]
pub(super) struct Cache {
    shared: Arc<Shared>,
    // At most one scan of each type per process, also after a disconnect.
    summarizing: Flight,
    selecting: Flight,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stops a scan when the browser gives up on its request.
struct Abandon(Arc<AtomicBool>);
impl Drop for Abandon {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Shared {
    fn overview(&self, refresh: Option<Instant>) -> Option<Arc<Overview>> {
        let generation = self.generation.load(Ordering::SeqCst);
        lock(&self.overview)
            .as_ref()
            .filter(|e| e.usable(generation, refresh))
            .map(|e| e.value.clone())
    }

    fn window(&self, filter: &Filter, refresh: Option<Instant>) -> Option<Arc<Window>> {
        let generation = self.generation.load(Ordering::SeqCst);
        let start = scan::start_of(filter.offset);
        let mut windows = lock(&self.windows);
        windows.retain(|(_, e)| e.usable(generation, None));
        windows
            .iter()
            .find(|(f, e)| {
                f.same(filter) && e.value.start == start && e.usable(generation, refresh)
            })
            .map(|(_, e)| e.value.clone())
    }
}

impl Cache {
    async fn overview(&self, state: &AppState, refresh: bool) -> Result<Arc<Overview>> {
        let refresh = refresh.then(Instant::now);
        if let Some(view) = self.shared.overview(refresh) {
            return Ok(view);
        }
        let flight = self.summarizing.clone().lock_owned().await;
        if let Some(view) = self.shared.overview(refresh) {
            return Ok(view);
        }
        if refresh.is_some() {
            self.invalidate();
        }
        let shared = self.shared.clone();
        let state = state.clone();
        // Finish and keep the result if this request goes away.
        tokio::spawn(async move {
            let _flight = flight;
            let generation = shared.generation.load(Ordering::SeqCst);
            let started = Instant::now();
            let db = state.meta.clone();
            let value = Arc::new(run_report(db, move |tx| scan::overview(tx, &state)).await?);
            *lock(&shared.overview) = Some(Entry {
                generation,
                started,
                finished: Instant::now(),
                value: value.clone(),
            });
            Ok(value)
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }

    async fn window(&self, state: &AppState, filter: &Filter) -> Result<Arc<Window>> {
        let refresh = filter.refresh.then(Instant::now);
        if let Some(view) = self.shared.window(filter, refresh) {
            return Ok(view);
        }
        let flight = Arc::new(self.selecting.clone().lock_owned().await);
        if let Some(view) = self.shared.window(filter, refresh) {
            return Ok(view);
        }
        let generation = self.shared.generation.load(Ordering::SeqCst);
        let started = Instant::now();
        let abandon = Abandon(Arc::default());
        let value = {
            let (state, filter) = (state.clone(), filter.clone());
            let (flight, abandoned) = (flight.clone(), abandon.0.clone());
            // The blocking callback holds the flight until it has stopped.
            run_report(state.meta.clone(), move |tx| {
                let _flight = &flight;
                scan::select(tx, &state, &filter, &abandoned, scan::SELECTION)
            })
            .await?
        };
        let value = Arc::new(value);
        if filter.q.len() + filter.namespace.len() <= MAX_FILTER {
            let mut windows = lock(&self.shared.windows);
            windows.retain(|(f, e)| !(f.same(filter) && e.value.start == value.start));
            windows.truncate(WINDOWS - 1);
            windows.push_front((
                filter.clone(),
                Entry {
                    generation,
                    started,
                    finished: Instant::now(),
                    value: value.clone(),
                },
            ));
        }
        drop(flight);
        Ok(value)
    }

    /// Never waits for a running scan. Its result will not be reused.
    pub(super) fn invalidate(&self) {
        self.shared.generation.fetch_add(1, Ordering::SeqCst);
        lock(&self.shared.overview).take();
        lock(&self.shared.windows).clear();
    }
}

fn hex_id<S: Serializer>(id: &Id, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(&hex::encode(id))
}

fn hex_owner<S: Serializer>(id: &Option<Id>, s: S) -> std::result::Result<S::Ok, S::Error> {
    id.map(hex::encode).serialize(s)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct User {
    #[serde(serialize_with = "hex_id")]
    id: Id,
    name: String,
    email: String,
    email_unverified: bool,
    source: &'static str,
    kind: AccountKind,
    #[serde(serialize_with = "hex_owner")]
    owner: Option<Id>,
    status: AccountStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset_at: Option<Ms>,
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

impl Totals {
    fn add(&mut self, u: &User) {
        if u.status == AccountStatus::Reset || u.revoked {
            return;
        }
        match u.kind {
            AccountKind::Person => {
                self.people += 1;
                self.sessions += u.sessions;
            }
            AccountKind::Machine => self.services += 1,
        }
        if u.status == AccountStatus::Suspended {
            self.suspended += 1;
        }
        self.spaces += u.spaces;
        self.used = self.used.saturating_add(u.used);
        self.stored = self.stored.saturating_add(u.stored);
        self.reserved = self.reserved.saturating_add(u.reserved);
    }
}

type DbResult<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Deserialize, Default)]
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

impl Filter {
    /// Drop differences without an effect on the result.
    fn normalize(&mut self) {
        self.q = self.q.trim().to_lowercase();
        if !matches!(self.kind.as_str(), "person" | "machine") {
            self.kind.clear();
        }
        if !matches!(
            self.status.as_str(),
            "active" | "suspended" | "revoked" | "reset"
        ) {
            self.status.clear();
        }
    }

    /// Selects the same accounts, regardless of the requested page.
    fn same(&self, other: &Self) -> bool {
        (&self.kind, &self.q, &self.namespace, &self.status)
            == (&other.kind, &other.q, &other.namespace, &other.status)
    }
}

/// Whether an account passes a normalized filter, except for its namespace.
fn matches(user: &User, filter: &Filter) -> bool {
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
    let q = filter.q.as_str();
    kind && status
        && (q.is_empty()
            || user.name.to_lowercase().contains(q)
            || user.email.to_lowercase().contains(q)
            || hex::encode(user.id).contains(q)
            || user.owner.is_some_and(|id| hex::encode(id).contains(q)))
}

fn compact(user: &User) -> Value {
    let mut value = json!(user);
    value["namespaces"] = json!(user.namespaces.len());
    value
}

pub(super) async fn list(State(admin): State<Service>, Query(mut filter): Query<Filter>) -> Reply {
    filter.normalize();
    let limit = filter.limit.unwrap_or(30).clamp(1, MAX_PAGE);
    let window = admin.directory.window(&admin.state, &filter).await?;
    let ids: Vec<Id> = window
        .ids
        .iter()
        .skip(filter.offset - window.start)
        .take(limit)
        .copied()
        .collect();
    let mut users = Vec::new();
    if !ids.is_empty() {
        let state = admin.state.clone();
        users = run_read(state.meta.clone(), move |tx| {
            scan::view(tx, &state, state.now_ms(), &ids)
        })
        .await?;
    }
    Ok(Json(
        json!({"users":users.iter().map(compact).collect::<Vec<_>>(),"total":window.total,
            "offset":filter.offset,"limit":limit,"at":window.at}),
    ))
}

pub(super) async fn summary(State(admin): State<Service>, Query(filter): Query<Filter>) -> Reply {
    let view = admin
        .directory
        .overview(&admin.state, filter.refresh)
        .await?;
    let cfg = &admin.state.cfg;
    let audit = run_read(admin.state.meta.clone(), |tx| journal::recent(tx, None, 6)).await?;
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
        "at":view.at, "totals":view.totals,"namespaces":view.namespaces,"largest":view.largest,"audit":audit,
        "host":{"apps":admin.apps,"requireNfs":cfg.require_nfs,"objects":objects,"login":admin.login,"adminLogin":{"key":admin.key.is_some(),"oidc":admin.oidc.as_ref().map(sso::Policy::details)},"origin":cfg.public_url,"backend":cfg.metadata_backend(),
            "pool":cfg.database.enabled().then_some(cfg.database.pool_size),"version":env!("CARGO_PKG_VERSION"),
            "connections":admin.state.hub.connection_count(),"started":admin.started,
            "workers":cfg.workers.enabled,"cluster":cfg.cluster,"workerLeader":admin.state.worker_leader(),"plans":plans,"defaultQuota":cfg.plans.default_plan().and_then(|p|p.quota_bytes()),
            "sessionSeconds":cfg.session.ttl_secs,"proxy":cfg.rate_limit.trust_forwarded_for}
    })))
}

/// Read one account, its owner and its services in a single transaction.
fn inspect(tx: &mut dyn ReadTx, state: &AppState, id: Id) -> DbResult<Option<Value>> {
    let now = state.now_ms();
    let mut reader = Reader::new(state, now);
    reader.grants = true;
    let mut users = reader.users(tx, &[id])?;
    let Some(owner) = users.get(&id).map(|u| u.owner) else {
        return Ok(None);
    };
    let mut devices = vec![];
    if let Some(chain) = state.chains.load(tx, &id)? {
        // A service can only be created after its owner registers it here.
        let registered: Vec<Id> = chain.machines().map(|(m, _)| m.0).collect();
        users.extend(
            reader
                .users(tx, &registered)?
                .into_iter()
                .filter(|(_, u)| u.owner == Some(id)),
        );
        let current: Vec<_> = chain.devices().filter(|d| d.removed_n.is_none()).collect();
        for page in current.chunks(PAGE) {
            tx.prefetch(&mut page.iter().flat_map(|d| {
                let key = d.device_id.0;
                [
                    (Table::DeviceSignin, t::device_signin::key(&id, &key)),
                    (Table::Host, session::hold_key(&id, &key)),
                ]
            }))?;
            for device in page {
                let key = device.device_id.0;
                let signin = t::device_signin::T.get(tx, &t::device_signin::key(&id, &key))?;
                devices.push(json!({"id":hex::encode(key),"label":device.label,"primary":chain.is_primary_holder(&device.device_id),
                    "blocked":session::device_blocked(tx,&id,&key)?,"client":device.client_id,
                    "signin":signin.map(|d|d.last_id_token_ms)}));
            }
        }
    }
    let services: Vec<Id> = users
        .values()
        .filter(|u| u.owner == Some(id))
        .map(|u| u.id)
        .collect();
    if let Some(owner) = owner {
        users.extend(reader.users(tx, &[owner])?);
    }
    let mut sessions = vec![];
    reader.complete(tx, &mut users, |row| {
        if row.account_id == id {
            sessions.push(
                json!({"id":row.session_id,"device":hex::encode(row.device_id),
                "created":row.created_ms,"expires":row.expires_ms}),
            );
        }
    })?;
    let user = &users[&id];
    let cfg = &state.cfg;
    let plan = cfg
        .plans
        .get(&user.plan)
        .or_else(|| cfg.plans.default_plan());
    let namespaces = user
        .namespaces
        .iter()
        .map(|(ns, a)| {
            let policy = &reader.namespaces[ns];
            let cap = plan
                .and_then(|p| p.namespace_quota_bytes(ns))
                .or(policy.cap);
            json!({"name":ns,"owned":a.owned,"shared":a.shared,"used":a.used,"reserved":a.reserved,
            "metered":policy.metered,"verified":policy.verified,"limit":cap})
        })
        .collect::<Vec<_>>();
    let compacted = |id: &Id| users.get(id).map(compact);
    let services: Vec<_> = services.iter().filter_map(compacted).collect();
    Ok(Some(
        json!({"user":compact(user),"namespaces":namespaces,"owner":owner.as_ref().and_then(compacted),
            "services":services,"devices":devices,"sessions":sessions,"grants":user.grants,"at":now}),
    ))
}

/// Always current, on any replica. Never depends on a scan of all accounts.
pub(super) async fn detail(State(admin): State<Service>, Path(key): Path<String>) -> Reply {
    let id = parse::<32>(&key)?;
    let state = admin.state.clone();
    let mut view = run_read(state.meta.clone(), move |tx| inspect(tx, &state, id))
        .await?
        .ok_or(MISSING)?;
    let libraries = admin.state.filesystem_spaces(&id);
    if !libraries.is_empty() {
        view["libraries"] = json!(libraries);
    }
    Ok(Json(view))
}
