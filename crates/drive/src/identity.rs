//! Closed, local identities for a standalone drive. An ID token permits onboarding
//! and session initiation. The Sync server still requires a device signature to
//! establish a session, and only the client has the file decryption keys.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::extract::{DefaultBodyLimit, Extension, State};
use axum::http::{StatusCode, request::Parts};
use axum::routing::{get, post};
use axum::{Json, Router};
use fsync_crypto::rng::random32;
use fsync_server::auth::{IdTokenError, client_ip};
use fsync_server::blob::BoxFut;
use fsync_server::ratelimit::{Rate, RateLimiter};
use fsync_server::{AppState, IdTokenVerifier, Ms, SystemClock, VerifiedIdentity};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use crate::Failure;

const TOKEN_MS: Ms = 15 * 60 * 1000;
const INVITE_MS: Ms = 24 * 60 * 60 * 1000;
const CLIENT_ID: &str = "drive-web";

pub struct Identity {
    db: PathBuf,
    salt: String,
    limiter: RateLimiter,
    hashes: Arc<Semaphore>,
}

fn digest(text: &str) -> [u8; 32] {
    *blake3::hash(text.as_bytes()).as_bytes()
}

fn token() -> Result<String, Failure> {
    Ok(hex::encode(random32()?))
}

impl Identity {
    pub fn open(dir: &Path) -> Result<Self, Failure> {
        let db = dir.join("drive.sqlite3");
        let con = Connection::open(&db)?;
        con.execute_batch(
            "CREATE TABLE IF NOT EXISTS instance (id INTEGER PRIMARY KEY, salt TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS public_origin (id INTEGER PRIMARY KEY, origin TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS users (name TEXT PRIMARY KEY, phc TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS invites (hash BLOB PRIMARY KEY, expires INTEGER NOT NULL,
                 bootstrap INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS tokens (hash BLOB PRIMARY KEY, name TEXT NOT NULL,
                 expires INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS token_expiry ON tokens(expires);",
        )?;
        con.execute("INSERT OR IGNORE INTO instance VALUES (1, ?)", [token()?])?;
        let salt = con.query_row("SELECT salt FROM instance WHERE id = 1", [], |row| {
            row.get(0)
        })?;
        Ok(Self {
            db,
            salt,
            limiter: RateLimiter::new(&Default::default(), Arc::new(SystemClock)),
            hashes: Arc::new(Semaphore::new(4)),
        })
    }

    /// The last successfully started service, also used by a separate invite
    /// command when the operator did not supply an origin.
    pub fn last_origin(&self) -> Result<Option<String>, Failure> {
        Ok(Connection::open(&self.db)?
            .query_row("SELECT origin FROM public_origin WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// Only the process holding the data directory lock updates this value.
    pub fn remember_origin(&self, origin: &str) -> Result<(), Failure> {
        Connection::open(&self.db)?.execute(
            "INSERT OR REPLACE INTO public_origin VALUES (1, ?)",
            [origin],
        )?;
        Ok(())
    }

    /// Only the operator can issue registration links. Restarting an unclaimed
    /// instance replaces its original bootstrap link.
    pub fn invite(&self, bootstrap: bool, now: Ms) -> Result<Option<String>, Failure> {
        let mut db = Connection::open(&self.db)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if bootstrap && tx.query_row("SELECT EXISTS(SELECT 1 FROM users)", [], |r| r.get(0))? {
            return Ok(None);
        }
        tx.execute(
            "DELETE FROM invites WHERE expires <= ? OR (bootstrap AND ?)",
            params![now, bootstrap],
        )?;
        let code = token()?;
        tx.execute(
            "INSERT INTO invites VALUES (?, ?, ?)",
            params![digest(&code), now + INVITE_MS, bootstrap],
        )?;
        tx.commit()?;
        Ok(Some(code))
    }

    pub fn router(self: Arc<Self>, server: &AppState) -> Router {
        Router::new()
            .route("/drive/config", get(config))
            .route("/drive/login", post(login))
            .route("/drive/logout", post(logout))
            .layer(Extension(server.clone()))
            .layer(DefaultBodyLimit::max(2048))
            .with_state(self)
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
                return Err(IdTokenError::Malformed);
            }
            let id = digest(token);
            let db = self.db.clone();
            let (name, exp_ms) = tokio::task::spawn_blocking(move || {
                Connection::open(db)?.query_row(
                    "SELECT name, expires FROM tokens WHERE hash = ? AND expires > ?",
                    params![id, now],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Ms>(1)?)),
                )
            })
            .await
            .map_err(|_| IdTokenError::Fetch("identity unavailable".into()))?
            .map_err(|_| IdTokenError::Invalid("sign in again".into()))?;
            Ok(VerifiedIdentity {
                issuer: format!("urn:drive:{}", self.salt),
                email: Some(format!("{name}@drive.invalid")),
                subject: name,
                exp_ms,
                audiences: vec![CLIENT_ID.into()],
                azp: None,
            })
        })
    }
}

async fn config(State(id): State<Arc<Identity>>) -> Json<Value> {
    Json(json!({ "salt": id.salt }))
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

fn valid_token(s: &str) -> bool {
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
    parts: Parts,
    Json(req): Json<Login>,
) -> Result<Json<Value>, Rejection> {
    if !valid_name(&req.username) || !valid_token(&req.credential) {
        return Err((StatusCode::BAD_REQUEST, "Invalid username or credential."));
    }
    let ip = client_ip(&server, &parts.headers, &parts.extensions);
    id.limiter.sweep_idle();
    id.limiter
        .check_many(&[
            (&format!("ip:{ip}"), Rate::per(30., 60., 30.)),
            (&format!("user:{}", req.username), Rate::per(10., 60., 10.)),
        ])
        .map_err(|_| LIMITED)?;
    let slot = id.hashes.clone().try_acquire_owned().map_err(|_| LIMITED)?;
    let access = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        authenticate(&id.db, req, server.now_ms())
    })
    .await
    .map_err(|_| INTERNAL)??;
    Ok(Json(json!({"token": access, "lifetime": TOKEN_MS})))
}

fn authenticate(path: &Path, req: Login, now: Ms) -> Result<String, Rejection> {
    let name = req.username;
    let pass = Zeroizing::new(req.credential);
    let mut db = Connection::open(path).map_err(|_| INTERNAL)?;
    let argon = Argon2::default();
    let mut new_account = None;
    if let Some(invite) = req.invite {
        let hash = digest(&invite);
        if !valid_token(&invite)
            || !db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM invites WHERE hash = ? AND expires > ?)",
                    params![hash, now],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|_| INTERNAL)?
        {
            return Err(INVALID);
        }
        let salt = SaltString::encode_b64(&random32().map_err(|_| INTERNAL)?[..16])
            .map_err(|_| INTERNAL)?;
        let phc = argon
            .hash_password(pass.as_bytes(), &salt)
            .map_err(|_| INTERNAL)?
            .to_string();
        new_account = Some((hash, phc));
    } else {
        let phc: Option<String> = db
            .query_row("SELECT phc FROM users WHERE name = ?", [&name], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|_| INTERNAL)?;
        let Some(phc) = phc else {
            // Keep the cost of a failed login similar for an unknown user.
            let salt = SaltString::encode_b64(&[0; 16]).map_err(|_| INTERNAL)?;
            let _ = argon.hash_password(pass.as_bytes(), &salt);
            return Err(DENIED);
        };
        let hash = PasswordHash::new(&phc).map_err(|_| INTERNAL)?;
        argon
            .verify_password(pass.as_bytes(), &hash)
            .map_err(|_| DENIED)?;
    }
    let access = token().map_err(|_| INTERNAL)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| INTERNAL)?;
    if let Some((hash, phc)) = new_account {
        if tx
            .execute(
                "DELETE FROM invites WHERE hash = ? AND expires > ?",
                params![hash, now],
            )
            .map_err(|_| INTERNAL)?
            != 1
        {
            return Err(INVALID);
        }
        if tx
            .execute(
                "INSERT OR IGNORE INTO users VALUES (?, ?)",
                params![name, phc],
            )
            .map_err(|_| INTERNAL)?
            != 1
        {
            return Err((StatusCode::CONFLICT, "That username is taken."));
        }
        tx.execute("DELETE FROM invites WHERE bootstrap", [])
            .map_err(|_| INTERNAL)?;
    }
    tx.execute("DELETE FROM tokens WHERE expires <= ?", [now])
        .map_err(|_| INTERNAL)?;
    tx.execute(
        "INSERT INTO tokens VALUES (?, ?, ?)",
        params![digest(&access), name, now + TOKEN_MS],
    )
    .map_err(|_| INTERNAL)?;
    tx.commit().map_err(|_| INTERNAL)?;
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
    tokio::task::spawn_blocking(move || {
        Connection::open(&id.db)?.execute("DELETE FROM tokens WHERE hash = ?", [hash])
    })
    .await
    .map_err(|_| INTERNAL)?
    .map_err(|_| INTERNAL)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let id = Identity::open(tmp.path()).unwrap();
        let code = id.invite(true, 0).unwrap().unwrap();
        let first = id.invite(true, 1).unwrap().unwrap();
        assert_eq!(authenticate(&id.db, login_req(Some(code)), 2), Err(INVALID));
        assert_eq!(authenticate(&id.db, login_req(None), 2), Err(DENIED));
        let access = authenticate(&id.db, login_req(Some(first.clone())), 3).unwrap();
        assert_eq!(
            authenticate(&id.db, login_req(Some(first)), 4),
            Err(INVALID)
        );
        assert!(id.invite(true, 4).unwrap().is_none());
        let mut wrong = login_req(None);
        wrong.credential = "b".repeat(64);
        assert_eq!(authenticate(&id.db, wrong, 5), Err(DENIED));
        let restart = Identity::open(tmp.path()).unwrap();
        let v = restart.verify(&access, 6).await.unwrap();
        assert_eq!(v.email.as_deref(), Some("alex@drive.invalid"));
        assert_eq!(v.issuer, format!("urn:drive:{}", id.salt));
        assert!(v.issued_to(CLIENT_ID));
        assert!(restart.verify(&access, 3 + TOKEN_MS).await.is_err());
        let token = authenticate(&restart.db, login_req(None), 7).unwrap();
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

    #[test]
    fn invite_consumption_is_atomic_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::open(dir.path()).unwrap();
        let code = id.invite(false, 10).unwrap().unwrap();
        authenticate(&id.db, login_req(Some(code)), 11).unwrap();
        let code = id.invite(false, 12).unwrap().unwrap();
        assert_eq!(
            authenticate(&id.db, login_req(Some(code.clone())), 13)
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        let mut other = login_req(Some(code));
        other.username = "bob".into();
        authenticate(&id.db, other, 14).unwrap();
        let expired = id.invite(false, 15).unwrap().unwrap();
        assert_eq!(
            authenticate(&id.db, login_req(Some(expired)), 15 + INVITE_MS),
            Err(INVALID)
        );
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
