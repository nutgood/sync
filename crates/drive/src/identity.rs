//! Local and provider-backed identities for Drive. An ID token permits onboarding
//! and session initiation. The Sync server still requires a device signature to
//! establish a session, and only the client has the file decryption keys.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::host::{self, Db, INVITES, LoginToken, Registration, TEXT, TOKENS};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::extract::{DefaultBodyLimit, Extension, State};
use axum::http::{StatusCode, request::Parts};
use axum::routing::{get, post};
use axum::{Json, Router};
use fsync_crypto::rng::random32;
use fsync_server::auth::{IdTokenError, client_ip};
use fsync_server::blob::BoxFut;
use fsync_server::ratelimit::{Rate, RateLimiter};
use fsync_server::store::{Dir, KeyRange, StoreError, Table, run_read, run_write};
use fsync_server::{AppState, IdTokenVerifier, Ms, SystemClock, VerifiedIdentity};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use crate::{Failure, oidc};

pub const TOKEN_MS: Ms = 15 * 60 * 1000;
const INVITE_MS: Ms = 24 * 60 * 60 * 1000;
const HASH_WAIT: Duration = Duration::from_secs(3);
use crate::sites::{BrowserClient, DRIVE_ID as CLIENT_ID};

pub struct Identity {
    pub db: Db,
    pub login: oidc::Settings,
    salt: String,
    pub limiter: RateLimiter,
    hashes: Arc<Semaphore>,
}

pub fn digest(text: &str) -> [u8; 32] {
    *blake3::hash(text.as_bytes()).as_bytes()
}

pub fn token() -> Result<String, Failure> {
    Ok(hex::encode(random32()?))
}

impl Identity {
    pub async fn open(db: Db, dir: &Path) -> Result<Self, Failure> {
        let salt = host::initialize(db.clone(), dir).await?;
        Ok(Self {
            db,
            login: Default::default(),
            salt,
            limiter: RateLimiter::new(&Default::default(), Arc::new(SystemClock)),
            hashes: Arc::new(Semaphore::new(4)),
        })
    }

    pub fn issuer(&self) -> String {
        format!("urn:drive:{}", self.salt)
    }

    pub async fn last_origin(&self) -> Result<Option<String>, StoreError> {
        run_read(self.db.clone(), |tx| TEXT.get(tx, b"origin")).await
    }

    pub async fn remember_origin(&self, origin: &str) -> Result<(), StoreError> {
        let origin = origin.to_owned();
        run_write(self.db.clone(), move |tx| TEXT.put(tx, b"origin", &origin)).await
    }

    /// Restarting an unclaimed instance replaces its original bootstrap link.
    pub async fn invite(&self, bootstrap: bool, now: Ms) -> Result<Option<String>, Failure> {
        let code = token()?;
        let hash = digest(&code);
        let created = run_write::<_, StoreError, _>(self.db.clone(), move |tx| {
            if bootstrap
                && (!tx
                    .scan(
                        Table::Host,
                        KeyRange::prefix(host::USERS, &mut vec![]),
                        1,
                        Dir::Asc,
                    )?
                    .is_empty()
                    || !tx
                        .scan(Table::Account, KeyRange::all(), 1, Dir::Asc)?
                        .is_empty())
            {
                return Ok(false);
            }

            host::save_invite(
                tx,
                &hash,
                &Registration {
                    issued: now,
                    expires: now + INVITE_MS,
                    bootstrap,
                    label: String::new(),
                },
            )?;
            Ok(true)
        })
        .await?;
        Ok(created.then_some(code))
    }

    pub fn router(self: Arc<Self>, server: &AppState) -> Router {
        let auth = Router::new()
            .route("/config", get(config))
            .route("/login", post(login))
            .route("/logout", post(logout))
            .layer(DefaultBodyLimit::max(2048))
            .merge(oidc::router())
            .layer(Extension(server.clone()))
            .with_state(self);
        // Support installed Drive clients while all apps can use the same API.
        Router::new()
            .nest("/v1/identity", auth.clone())
            .nest("/drive", auth)
    }
}

impl IdTokenVerifier for Identity {
    fn verify<'a>(
        &'a self,
        token: &'a str,
        now: Ms,
    ) -> BoxFut<'a, Result<VerifiedIdentity, IdTokenError>> {
        Box::pin(async move {
            if !valid_token(token) {
                return self.login.native(&self.db, token, now).await;
            }
            let id = digest(token);
            let row = run_read(self.db.clone(), move |tx| {
                let Some(row) = TOKENS.get(tx, &host::login_key(&id))? else {
                    return Ok::<_, StoreError>(None);
                };
                Ok(host::allowed(tx, &row)?.then_some(row))
            })
            .await
            .map_err(|_| IdTokenError::Fetch("identity unavailable".into()))?
            .filter(|row| row.expires > now && self.login.permits(&row.issuer, &self.issuer()))
            .ok_or_else(|| IdTokenError::Invalid("sign in again".into()))?;
            Ok(VerifiedIdentity {
                issuer: row.issuer,
                email: row.email,
                unverified_email: row.unverified_email,
                subject: row.subject,
                issued_ms: row.issued,
                exp_ms: row.expires,
                audiences: vec![row.client_id.unwrap_or_else(|| CLIENT_ID.into())],
                azp: None,
            })
        })
    }
}

async fn config(State(id): State<Arc<Identity>>) -> Json<Value> {
    let mut config = id.login.public();
    config["salt"] = json!(&id.salt);
    Json(config)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    // A browser-derived login credential. Never the local store key or the Sync master key.
    credential: String,
    invite: Option<String>,
}

type Rejection = (StatusCode, &'static str);
const INTERNAL: Rejection = (
    StatusCode::INTERNAL_SERVER_ERROR,
    "Local sign-in is unavailable.",
);
const DENIED: Rejection = (
    StatusCode::UNAUTHORIZED,
    "Check your username and password.",
);
const INVALID: Rejection = (
    StatusCode::FORBIDDEN,
    "This registration link is invalid or expired.",
);
const LIMITED: Rejection = (
    StatusCode::TOO_MANY_REQUESTS,
    "Too many attempts. Try again in a minute.",
);

pub fn valid_token(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

fn valid_name(s: &str) -> bool {
    (3..=40).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

async fn login(
    State(id): State<Arc<Identity>>,
    Extension(server): Extension<AppState>,
    Extension(client): Extension<BrowserClient>,
    parts: Parts,
    Json(req): Json<Login>,
) -> Result<Json<Value>, Rejection> {
    if !id.login.local {
        return Err((
            StatusCode::FORBIDDEN,
            "Local sign-in is disabled. Use single sign-on.",
        ));
    }
    if !valid_name(&req.username) || !valid_token(&req.credential) {
        return Err((StatusCode::BAD_REQUEST, "Invalid username or credential."));
    }
    let ip = client_ip(&server, &parts.headers, &parts.extensions);
    id.limiter.sweep_idle();
    id.limiter
        .requests(&server)
        .check_many(&[
            (&format!("ip:{ip}"), Rate::per(30., 60., 30.)),
            (&format!("user:{}", req.username), Rate::per(10., 60., 10.)),
        ])
        .await
        .map_err(|err| {
            if err.status() == StatusCode::TOO_MANY_REQUESTS {
                LIMITED
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Local sign-in is unavailable.",
                )
            }
        })?;
    let access = authenticate_as(&id, req, server.now_ms(), &client.0).await?;
    Ok(Json(json!({"token": access, "lifetime": TOKEN_MS})))
}

#[cfg(test)]
async fn authenticate(id: &Identity, req: Login, now: Ms) -> Result<String, Rejection> {
    authenticate_as(id, req, now, CLIENT_ID).await
}

async fn authenticate_as(
    id: &Identity,
    req: Login,
    now: Ms,
    client_id: &str,
) -> Result<String, Rejection> {
    let name = req.username;
    let pass = Zeroizing::new(req.credential);
    let register = req.invite.as_deref().map(digest);
    let user = host::user_key(&name);
    let key = user.clone();
    let phc = if let Some(hash) = register {
        if !req.invite.as_deref().is_some_and(valid_token)
            || run_read(id.db.clone(), move |tx| {
                INVITES.get(tx, &host::invite_key(&hash))
            })
            .await
            .map_err(|_| INTERNAL)?
            .is_none_or(|invite| invite.expires <= now)
        {
            return Err(INVALID);
        }
        None
    } else {
        run_read(id.db.clone(), move |tx| TEXT.get(tx, &key))
            .await
            .map_err(|_| INTERNAL)?
    };
    // Keep expensive password work off both the executor and database connections.
    // A brief queue absorbs simultaneous sign-ins by unrelated users.
    let slot = tokio::time::timeout(HASH_WAIT, id.hashes.clone().acquire_owned())
        .await
        .map_err(|_| LIMITED)?
        .map_err(|_| INTERNAL)?;
    let phc = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let argon = Argon2::default();
        if register.is_some() {
            let salt = SaltString::encode_b64(&random32().map_err(|_| INTERNAL)?[..16])
                .map_err(|_| INTERNAL)?;
            return Ok(argon
                .hash_password(pass.as_bytes(), &salt)
                .map_err(|_| INTERNAL)?
                .to_string());
        }
        let Some(phc) = phc else {
            let salt = SaltString::encode_b64(&[0; 16]).map_err(|_| INTERNAL)?;
            let _ = argon.hash_password(pass.as_bytes(), &salt);
            return Err(DENIED);
        };
        let hash = PasswordHash::new(&phc).map_err(|_| INTERNAL)?;
        argon
            .verify_password(pass.as_bytes(), &hash)
            .map_err(|_| DENIED)?;
        Ok(phc)
    })
    .await
    .map_err(|_| INTERNAL)??;
    let access = token().map_err(|_| INTERNAL)?;
    let access_hash = digest(&access);
    let row = LoginToken {
        client_id: Some(client_id.to_owned()),
        issuer: id.issuer(),
        email: Some(format!("{name}@drive.invalid")),
        unverified_email: None,
        subject: name,
        issued: now,
        expires: now + TOKEN_MS,
    };
    run_write::<_, StoreError, _>(id.db.clone(), move |tx| {
        if !host::allowed(tx, &row)? {
            return Ok(Err((
                StatusCode::FORBIDDEN,
                "Access to this account is suspended. Contact your administrator.",
            )));
        }
        let current = TEXT.get(tx, &user)?;
        if let Some(hash) = register {
            if INVITES
                .get(tx, &host::invite_key(&hash))?
                .is_none_or(|invite| invite.expires <= now)
            {
                return Ok(Err(INVALID));
            }
            if current.is_some() {
                return Ok(Err((StatusCode::CONFLICT, "That username is taken.")));
            }
            host::remove_invite(tx, &hash)?;
            host::clear_bootstrap(tx)?;
            TEXT.put(tx, &user, &phc)?;
        } else if current.as_ref() != Some(&phc) {
            return Ok(Err(DENIED));
        }

        host::save_token(tx, &access_hash, &row)?;
        Ok(Ok(()))
    })
    .await
    .map_err(|_| INTERNAL)??;
    Ok(access)
}

#[derive(Deserialize)]
struct Logout {
    token: String,
}

async fn logout(
    State(id): State<Arc<Identity>>,
    Json(req): Json<Logout>,
) -> Result<StatusCode, Rejection> {
    let hash = digest(&req.token);
    run_write(id.db.clone(), move |tx| host::forget_token(tx, &hash))
        .await
        .map_err(|_| INTERNAL)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn open(dir: &Path) -> Identity {
        let db = fsync_server::store::SqliteStore::open(dir.join("meta.sqlite3")).unwrap();
        Identity::open(Arc::new(db), dir).await.unwrap()
    }

    fn login_req(invite: Option<String>) -> Login {
        Login {
            username: "alex".into(),
            credential: "a".repeat(64),
            invite,
        }
    }

    #[tokio::test]
    async fn closed_registration_and_expiring_local_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let id = open(tmp.path()).await;
        let code = id.invite(true, 0).await.unwrap().unwrap();
        let first = id.invite(true, 1).await.unwrap().unwrap();
        assert_eq!(
            authenticate(&id, login_req(Some(code)), 2).await,
            Err(INVALID)
        );
        assert_eq!(authenticate(&id, login_req(None), 2).await, Err(DENIED));
        let access = authenticate(&id, login_req(Some(first.clone())), 3)
            .await
            .unwrap();
        assert_eq!(
            authenticate(&id, login_req(Some(first)), 4).await,
            Err(INVALID)
        );
        assert!(id.invite(true, 4).await.unwrap().is_none());
        let mut wrong = login_req(None);
        wrong.credential = "b".repeat(64);
        assert_eq!(authenticate(&id, wrong, 5).await, Err(DENIED));
        let restart = open(tmp.path()).await;
        let v = restart.verify(&access, 6).await.unwrap();
        assert_eq!(v.email.as_deref(), Some("alex@drive.invalid"));
        assert_eq!(v.issuer, format!("urn:drive:{}", id.salt));
        assert!(v.issued_to(CLIENT_ID));
        assert!(restart.verify(&access, 3 + TOKEN_MS).await.is_err());
        let token = authenticate(&restart, login_req(None), 7).await.unwrap();
        let restart = Arc::new(restart);
        logout(
            State(restart.clone()),
            Json(Logout {
                token: token.clone(),
            }),
        )
        .await
        .unwrap();
        assert!(restart.verify(&token, 8).await.is_err());
    }

    #[tokio::test]
    async fn simultaneous_password_checks_wait_briefly_for_their_turn() {
        let dir = tempfile::tempdir().unwrap();
        let id = open(dir.path()).await;
        let code = id.invite(false, 1).await.unwrap().unwrap();
        authenticate(&id, login_req(Some(code)), 2).await.unwrap();
        let slots = id.hashes.clone().acquire_many_owned(4).await.unwrap();
        let (result, ()) = tokio::join!(authenticate(&id, login_req(None), 3), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(slots);
        });
        result.unwrap();
        // The queue is bounded even when nobody finishes.
        let _slots = id.hashes.clone().acquire_many_owned(4).await.unwrap();
        assert_eq!(authenticate(&id, login_req(None), 4).await, Err(LIMITED));
    }

    #[tokio::test]
    async fn invite_consumption_is_atomic_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let id = open(dir.path()).await;
        let code = id.invite(false, 10).await.unwrap().unwrap();
        authenticate(&id, login_req(Some(code)), 11).await.unwrap();
        let code = id.invite(false, 12).await.unwrap().unwrap();
        assert_eq!(
            authenticate(&id, login_req(Some(code.clone())), 13)
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        let mut other = login_req(Some(code));
        other.username = "bob".into();
        authenticate(&id, other, 14).await.unwrap();
        let expired = id.invite(false, 15).await.unwrap().unwrap();
        assert_eq!(
            authenticate(&id, login_req(Some(expired)), 15 + INVITE_MS).await,
            Err(INVALID)
        );
    }

    #[tokio::test]
    async fn imports_the_previous_local_database_once() {
        let dir = tempfile::tempdir().unwrap();
        let filename = dir.path().join("drive.sqlite3");
        let old = rusqlite::Connection::open(&filename).unwrap();
        old.execute_batch(
            "
            CREATE TABLE instance (id INTEGER PRIMARY KEY, salt TEXT);
            INSERT INTO instance VALUES (1,'original');
            CREATE TABLE public_origin (id INTEGER PRIMARY KEY, origin TEXT);
            INSERT INTO public_origin VALUES (1,'https://example.org');
            CREATE TABLE users (name TEXT PRIMARY KEY, phc TEXT);
            CREATE TABLE invites (hash BLOB PRIMARY KEY, expires INTEGER, bootstrap INTEGER);
            CREATE TABLE tokens (hash BLOB PRIMARY KEY, name TEXT, expires INTEGER);
        ",
        )
        .unwrap();
        let login = login_req(None);
        let salt = SaltString::encode_b64(&[42; 16]).unwrap();
        let phc = Argon2::default()
            .hash_password(login.credential.as_bytes(), &salt)
            .unwrap()
            .to_string();
        old.execute("INSERT INTO users VALUES ('alex', ?)", [phc])
            .unwrap();
        let code = token().unwrap();
        let access = token().unwrap();
        old.execute("INSERT INTO invites VALUES (?, 50, 0)", [digest(&code)])
            .unwrap();
        old.execute(
            "INSERT INTO tokens VALUES (?, 'alex', 50)",
            [digest(&access)],
        )
        .unwrap();
        drop(old);
        let id = open(dir.path()).await;
        assert_eq!(
            id.last_origin().await.unwrap().as_deref(),
            Some("https://example.org")
        );
        assert_eq!(
            id.verify(&access, 10).await.unwrap().issuer,
            "urn:drive:original"
        );
        authenticate(&id, login, 11).await.unwrap();
        let mut other = login_req(Some(code.clone()));
        other.username = "drew".into();
        authenticate(&id, other, 20).await.unwrap();
        drop(id);
        let id = open(dir.path()).await;
        assert_eq!(
            authenticate(&id, login_req(Some(code)), 21).await,
            Err(INVALID)
        );
        assert!(filename.exists());
    }

    #[tokio::test]
    async fn competing_registrations_consume_one_invite_once() {
        let dir = tempfile::tempdir().unwrap();
        let id = open(dir.path()).await;
        let code = id.invite(false, 1).await.unwrap().unwrap();
        let mut second = login_req(Some(code.clone()));
        second.username = "barry".into();
        let (a, b) = tokio::join!(
            authenticate(&id, login_req(Some(code)), 2),
            authenticate(&id, second, 2)
        );
        assert!(matches!(
            (a, b),
            (Ok(_), Err(INVALID)) | (Err(INVALID), Ok(_))
        ));
    }

    #[test]
    fn names_are_unambiguous_local_addresses() {
        for good in ["alice", "b-1", "1_2"] {
            assert!(valid_name(good));
        }
        for bad in ["", "..", "ALICE", "user@site", ".a0", "a/b", "bob\0"] {
            assert!(!valid_name(bad));
        }
    }
}
