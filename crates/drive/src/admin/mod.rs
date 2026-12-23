//! Opt-in operator API. Neither a normal Drive login nor a Sync session
//! grants access. An authorized OIDC identity or bootstrap key can be exchanged
//! for a short-lived operator session. The browser never needs to persist either credential.
mod actions;
mod directory;
mod journal;
mod sso;

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, Request, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use fsync_server::{
    AppState, Ms, StoreError,
    auth::client_ip,
    ratelimit::{Rate, RateLimiter},
    run_write,
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{
    Failure,
    identity::{digest, token},
};

const IDLE: Ms = 30 * 60_000;
const LIFETIME: Ms = 8 * 60 * 60_000;
const MAX_SESSIONS: usize = 32;

type Result<T> = std::result::Result<T, Problem>;
type Reply = Result<Json<Value>>;
type Service = Arc<Admin>;
type Id = [u8; 32];

#[derive(Debug)]
struct Problem(StatusCode, &'static str);
impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

impl From<StoreError> for Problem {
    fn from(_: StoreError) -> Self {
        UNAVAILABLE
    }
}

const UNAVAILABLE: Problem = Problem(
    StatusCode::SERVICE_UNAVAILABLE,
    "The administration service is unavailable.",
);
const UNAUTHORIZED: Problem = Problem(StatusCode::UNAUTHORIZED, "Sign in to Sync admin.");
const MISSING: Problem = Problem(StatusCode::NOT_FOUND, "This record no longer exists.");
fn bad(msg: &'static str) -> Problem {
    Problem(StatusCode::BAD_REQUEST, msg)
}

fn parse<const N: usize>(s: &str) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    hex::decode_to_slice(s, &mut bytes).map_err(|_| bad("Invalid identifier."))?;
    Ok(bytes)
}

struct Admin {
    state: AppState,
    login: Value,
    drive_url: String,
    apps: Vec<Value>,
    key: Option<blake3::Hash>,
    oidc: Option<sso::Policy>,
    limiter: RateLimiter,
    sessions: Mutex<HashMap<Id, Session>>,
    directory: directory::Cache,
    storage_checks: Arc<tokio::sync::Semaphore>,
    started: Ms,
}
struct Session {
    operator: Operator,
    expires: Ms,
    idle: Ms,
}
#[derive(Clone)]
struct Operator {
    key: Id,
    label: String,
}

pub fn read_key(path: &Path) -> std::result::Result<blake3::Hash, Failure> {
    let contents = Zeroizing::new(
        std::fs::read_to_string(path).map_err(|_| "cannot read the admin token file")?,
    );
    let key = contents.trim_end_matches(['\n', '\r']);
    if !(32..=512).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("admin token must contain 32 to 512 printable ASCII characters without spaces. Generate one with drive admin-key".into());
    }
    Ok(blake3::hash(key.as_bytes()))
}

pub fn router(
    state: &AppState,
    key: Option<blake3::Hash>,
    config: Value,
    sites: &crate::Sites,
) -> std::result::Result<Router, Failure> {
    let mut admin_config = state.cfg.clone();
    admin_config.public_url.clone_from(&sites.admin);
    let oidc = sso::Policy::load(&admin_config)?;
    if key.is_none() && oidc.is_none() {
        return Ok(Router::new());
    }
    let has_key = key.is_some();
    let has_oidc = oidc.is_some();
    let admin = Arc::new(Admin {
        state: state.clone(),
        login: config,
        drive_url: sites.drive.clone(),
        apps: sites.apps.iter().map(|(url, id)| {
            let prefix = if id.as_ref()==crate::sites::DRIVE_ID { "drive" } else { "sync" };
            json!({"origin":url,"clientId":id.as_ref(), "callback":format!("{url}/{prefix}/oidc/callback")})
        }).collect(),
        key,
        oidc,
        limiter: RateLimiter::new(&Default::default(), state.clock.clone()),
        sessions: Mutex::new(HashMap::new()),
        directory: directory::Cache::default(),
        storage_checks: Arc::new(tokio::sync::Semaphore::new(2)),
        started: state.now_ms(),
    });
    let protected = Router::new()
        .route("/session", delete(logout))
        .route("/summary", get(directory::summary))
        .route("/storage", get(storage))
        .route("/users", get(directory::list))
        .route("/users/{id}", get(directory::detail).patch(actions::update))
        .route("/invitations", get(actions::invites).post(actions::invite))
        .route("/invitations/{id}", delete(actions::revoke_invite))
        .route("/audit", get(journal::list))
        .route_layer(middleware::from_fn_with_state(admin.clone(), authorize));
    let mut api = protected
        .route("/config", get(sso::config))
        .layer(DefaultBodyLimit::max(4096));
    if has_key {
        api = api.route("/login", post(login));
    }
    if has_oidc {
        api = api
            .route("/oidc/start", post(sso::start))
            .route("/oidc/finish", post(sso::finish))
            .layer(DefaultBodyLimit::max(16 * 1024));
    }
    Ok(Router::new().nest("/admin/api", api.with_state(admin)))
}

fn bearer(headers: &HeaderMap) -> Result<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| (32..=512).contains(&v.len()))
        .ok_or(UNAUTHORIZED)
}

fn throttle(admin: &Admin, parts: &Parts, method: &str) -> Result<()> {
    let ip = client_ip(&admin.state, &parts.headers, &parts.extensions);
    admin.limiter.sweep_idle();
    admin
        .limiter
        .check_many(&[(&format!("admin:{method}:{ip}"), Rate::per(10., 60., 10.))])
        .map_err(|_| {
            Problem(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Try again in a minute.",
            )
        })
}

async fn login(State(admin): State<Service>, parts: Parts) -> Reply {
    throttle(&admin, &parts, "key")?;
    let candidate = blake3::hash(bearer(&parts.headers)?.as_bytes());
    if Some(candidate) != admin.key {
        return Err(Problem(
            StatusCode::UNAUTHORIZED,
            "Check your administrator key.",
        ));
    }
    issue(&admin, "Admin".into(), None).await
}

async fn issue(admin: &Admin, label: String, provider_expiry: Option<Ms>) -> Reply {
    let session = Zeroizing::new(token().map_err(|_| UNAVAILABLE)?);
    let now = admin.state.now_ms();
    let expires = provider_expiry.unwrap_or(Ms::MAX).min(now + LIFETIME);
    if expires <= now {
        return Err(UNAUTHORIZED);
    }
    let method = if provider_expiry.is_some() {
        "oidc"
    } else {
        "key"
    };
    let op = Operator {
        key: digest(&session),
        label: label.clone(),
    };
    let event = journal::Event::new(
        &op,
        now,
        "Signed in",
        None,
        if provider_expiry.is_some() {
            "Administrator session started with OpenID Connect".into()
        } else {
            "Administrator session started".into()
        },
    )?;
    run_write(admin.state.meta.clone(), move |tx| event.record(tx)).await?;
    let mut sessions = admin.sessions.lock().map_err(|_| UNAVAILABLE)?;
    sessions.retain(|_, s| s.expires > now && s.idle > now);
    if sessions.len() >= MAX_SESSIONS {
        // An authorized operator must be able to recover from an abandoned tab.
        if let Some(key) = sessions.iter().min_by_key(|(_, s)| s.idle).map(|(k, _)| *k) {
            sessions.remove(&key);
        }
    }
    sessions.insert(
        op.key,
        Session {
            operator: op,
            expires,
            idle: now + IDLE,
        },
    );
    Ok(Json(
        json!({"session":session.as_str(),"expires":expires,"idle":IDLE,"method":method,"operator":label}),
    ))
}

async fn authorize(State(admin): State<Service>, mut req: Request, next: Next) -> Result<Response> {
    let key = digest(bearer(req.headers())?);
    let now = admin.state.now_ms();
    let operator = {
        let mut sessions = admin.sessions.lock().map_err(|_| UNAVAILABLE)?;
        sessions.retain(|_, s| s.expires > now && s.idle > now);
        let active = sessions.get_mut(&key).ok_or(UNAUTHORIZED)?;
        active.idle = now + IDLE;
        active.operator.clone()
    };
    req.headers_mut().remove(header::AUTHORIZATION);
    req.extensions_mut().insert(operator);
    Ok(next.run(req).await)
}

// Query storage only when the operator opens Instance. No recursive walk of
// encrypted objects or database catalog access on the normal request path.
async fn storage(State(admin): State<Service>) -> Reply {
    let permit = admin
        .storage_checks
        .clone()
        .try_acquire_owned()
        .map_err(|_| UNAVAILABLE)?;
    let sample = tokio::task::spawn_blocking(move || {
        // Keep the permit until the blocking work finishes, even on timeout.
        let _permit = permit;
        let state = &admin.state;
        let mut cleanup = None;
        let volume = if state.cfg.s3.is_some() {
            use fsync_server::store::{Dir, KeyRange, tables::object_reap};
            let mut next = None;
            // The key starts with the deadline. Avoid a count or a bucket listing.
            if state
                .meta
                .read(&mut |tx| {
                    let keys = object_reap::T.scan_keys(tx, KeyRange::all(), 1, Dir::Asc)?;
                    next = keys
                        .first()
                        .map(|key| object_reap::decode_key(key))
                        .transpose()?
                        .map(|row| row.after_ms);
                    Ok(())
                })
                .is_ok()
            {
                cleanup = Some(json!({"next":next}));
            }
            None
        } else {
            fs4::statvfs(state.cfg.blobs_dir())
                .ok()
                .filter(|v| v.total_space() > 0)
                .map(|v| json!({"total":v.total_space(),"available":v.available_space()}))
        };
        let database = admin.state.meta.stats().ok().flatten();
        Json(json!({"database":database, "volume":volume, "cleanup":cleanup, "at":state.now_ms()}))
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), sample)
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)
}

async fn logout(
    State(admin): State<Service>,
    Extension(op): Extension<Operator>,
) -> Result<StatusCode> {
    admin
        .sessions
        .lock()
        .map_err(|_| UNAVAILABLE)?
        .remove(&op.key);
    let event = journal::Event::new(
        &op,
        admin.state.now_ms(),
        "Signed out",
        None,
        "Administrator session ended".into(),
    )?;
    run_write(admin.state.meta.clone(), move |tx| event.record(tx)).await?;
    Ok(StatusCode::NO_CONTENT)
}
