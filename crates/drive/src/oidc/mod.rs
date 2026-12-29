//! Browser OIDC sign-in. The code is bound to one browser tab as well as
//! to PKCE, state and nonce. Only the short-lived Drive grant leaves the
//! server. Neither provider tokens nor refresh tokens are stored.
mod provider;
mod shared;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, State},
    http::{StatusCode, request::Parts},
    routing::post,
};
use fsync_server::{
    AppState, Config, Ms, StoreError, Table, WriteTx,
    auth::client_ip,
    ratelimit::Rate,
    store::{run_write, tables},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use crate::{
    Failure,
    host::{self, LoginToken},
    identity::{Identity, TOKEN_MS, digest, token, valid_token},
    sites::{BrowserClient, DRIVE_ID, Sites},
};
pub(crate) use provider::Provider;
use provider::{Challenge, denied};

const MAX_ATTEMPTS: usize = 512;
const FLOW_MS: Ms = 5 * 60_000;
type Denied = (StatusCode, &'static str);
type Reply = Result<Json<Value>, Denied>;
const DISABLED: Denied = (StatusCode::NOT_FOUND, "Single sign-on is disabled.");
const UNAVAILABLE: Denied = (
    StatusCode::SERVICE_UNAVAILABLE,
    "Could not reach or verify the identity provider. Try again later.",
);
const INVALID: Denied = (
    StatusCode::UNAUTHORIZED,
    "Could not verify your sign-in. Start again in the same tab.",
);
const LIMITED: Denied = (
    StatusCode::TOO_MANY_REQUESTS,
    "Too many sign-in attempts. Try again in a minute.",
);
const INVITE: Denied = (
    StatusCode::FORBIDDEN,
    "A valid setup link is required for your first sign-in.",
);
const STORAGE: Denied = (
    StatusCode::SERVICE_UNAVAILABLE,
    "Could not open the account directory.",
);

type Attempts = Mutex<HashMap<[u8; 32], Attempt>>;

struct Attempt {
    created: Ms,
    proof: blake3::Hash,
    invitation: Option<[u8; 32]>,
    challenge: Challenge,
}

pub struct Settings {
    pub local: bool,
    provider: Option<Provider>,
    apps: HashMap<Arc<str>, Provider>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            local: true,
            provider: None,
            apps: HashMap::new(),
        }
    }
}
impl Settings {
    fn browser(&self, client: &BrowserClient) -> Result<&Provider, Denied> {
        if client.0.as_ref() == DRIVE_ID {
            self.provider.as_ref()
        } else {
            self.apps.get(&client.0)
        }
        .ok_or(DISABLED)
    }

    pub fn from_env(cfg: &Config, sites: &Sites) -> Result<Self, Failure> {
        use std::env::{VarError::NotPresent, var};
        let local = match var("FSYNC_LOCAL_LOGIN").as_deref() {
            Ok("true") | Err(NotPresent) => true,
            Ok("false") => false,
            _ => return Err("FSYNC_LOCAL_LOGIN must be true or false".into()),
        };
        let provider = match var("FSYNC_OIDC_ISSUER") {
            Ok(issuer) => Some(Provider::load(cfg, issuer, &sites.drive, "drive")?),
            Err(NotPresent)
                if local
                    && ![
                        "CLIENT_ID",
                        "CLIENT_SECRET_FILE",
                        "NAME",
                        "REGISTRATION",
                        "CA_FILE",
                        "SYNC_CLIENT_IDS",
                    ]
                    .iter()
                    .any(|k| std::env::var_os(format!("FSYNC_OIDC_{k}")).is_some()) =>
            {
                None
            }
            _ => {
                return Err("Set FSYNC_OIDC_ISSUER and FSYNC_OIDC_CLIENT_ID to enable OIDC".into());
            }
        };
        let mut apps = HashMap::new();
        if let Some(drive) = &provider {
            for (origin, id) in &sites.apps {
                if id.as_ref() == DRIVE_ID {
                    continue;
                }
                if drive.native_ids.iter().any(|name| name == id.as_ref()) {
                    return Err("Keep native OIDC audiences separate from browser clients".into());
                }
                apps.insert(
                    id.clone(),
                    Provider::load(cfg, drive.issuer.clone(), origin, "sync")?,
                );
            }
        }
        Ok(Self {
            local,
            provider,
            apps,
        })
    }
    pub fn configure_sync(&self, cfg: &mut Config) {
        if let Some(p) = self.provider.as_ref().filter(|p| !p.native_ids.is_empty()) {
            cfg.oidc.issuers.push(fsync_server::config::OidcIssuer {
                issuer: p.issuer.as_str().to_owned(),
                audiences: Some(p.native_ids.clone()),
            });
        }
    }

    pub async fn native(
        &self,
        db: &host::Db,
        token: &str,
        now: Ms,
    ) -> Result<fsync_server::VerifiedIdentity, fsync_server::auth::IdTokenError> {
        use fsync_server::{auth::IdTokenError, store::run_read};
        let invalid = || IdTokenError::Invalid("Sign in with an authorized Sync app".into());
        let p = self.provider.as_ref().ok_or_else(invalid)?;
        let id = p.native(token, now).await.map_err(|error| {
            if error == UNAVAILABLE {
                IdTokenError::Fetch("Identity provider unavailable".into())
            } else {
                invalid()
            }
        })?;
        let open = p.open;
        let user = LoginToken {
            client_id: None,
            issuer: id.issuer.clone(),
            subject: id.subject.clone(),
            email: None,
            unverified_email: None,
            issued: id.issued_ms,
            expires: id.exp_ms,
        };
        let allowed = run_read(db.clone(), move |tx| {
            if !host::allowed(tx, &user)? {
                return Ok::<_, StoreError>(false);
            }
            let key = tables::identity::key(&user.issuer, &user.subject);
            if open || tables::identity::T.get(tx, &key)?.is_some() {
                return Ok(true);
            }
            let enrollment = format!("oidc/{}", blake3::hash(&key).to_hex());
            Ok(tx.get(Table::Host, enrollment.as_bytes())?.is_some())
        })
        .await
        .map_err(|_| IdTokenError::Fetch("Account directory unavailable".into()))?;
        if !allowed {
            return Err(invalid());
        }
        Ok(id)
    }
    pub fn public(&self) -> Value {
        json!({"local":self.local,"oidc":self.provider.as_ref().map(|p|json!({
            "name":p.name,"issuer":p.issuer.as_str(),"syncClients":p.native_ids.len(),"registration":if p.open{"open"}else{"invite"}
        }))})
    }
    pub fn permits(&self, issuer: &str, local: &str) -> bool {
        (self.local && issuer == local)
            || self
                .provider
                .as_ref()
                .is_some_and(|p| p.issuer.as_str() == issuer)
    }
}

impl Provider {
    pub(crate) async fn begin(
        &self,
        server: &AppState,
        invitation: Option<[u8; 32]>,
        fresh: bool,
        scope: Option<&str>,
    ) -> Reply {
        let (url, state, challenge) = self
            .client
            .begin_with_scope(fresh, scope)
            .await
            .map_err(denied)?;
        let browser = token().map_err(|_| UNAVAILABLE)?;
        let now = server.now_ms();
        let attempt = Attempt {
            created: now,
            proof: blake3::hash(browser.as_bytes()),
            invitation,
            challenge,
        };
        if server.cfg.cluster {
            shared::save(server, &self.binding, &state, &browser, attempt).await?;
        } else {
            self.save(&state, attempt, now)?;
        }
        Ok(Json(
            json!({"url":url.as_str(),"state":state,"browser":browser}),
        ))
    }

    fn save(&self, state: &str, attempt: Attempt, now: Ms) -> Result<(), Denied> {
        let mut attempts = self.attempts.lock().map_err(|_| UNAVAILABLE)?;
        attempts.retain(|_, v| v.created + FLOW_MS > now);
        if attempts.len() >= MAX_ATTEMPTS {
            return Err(LIMITED);
        }
        attempts.insert(digest(state), attempt);
        Ok(())
    }

    pub(crate) async fn complete(
        &self,
        server: &AppState,
        input: Finish,
    ) -> Result<(fsync_oidc::Grant, Option<[u8; 32]>), Denied> {
        if input.code.is_empty()
            || !valid_token(&input.browser)
            || input
                .iss
                .as_ref()
                .is_some_and(|issuer| issuer != self.issuer.as_str())
        {
            return Err(INVALID);
        }
        let attempt = if server.cfg.cluster {
            shared::consume(server, self, &input.state, &input.browser).await?
        } else {
            self.remove(&input.state, &input.browser, server.now_ms())?
        };
        let grant = self
            .client
            .exchange(
                attempt.challenge,
                input.code,
                attempt.created,
                server.now_ms(),
            )
            .await
            .map_err(denied)?;
        let issued = server.now_ms();
        if issued >= attempt.created + FLOW_MS || issued >= grant.identity.exp_ms {
            return Err(INVALID);
        }

        Ok((grant, attempt.invitation))
    }

    fn remove(&self, state: &str, proof: &str, now: Ms) -> Result<Attempt, Denied> {
        let mut attempts = self.attempts.lock().map_err(|_| UNAVAILABLE)?;
        let key = digest(state);
        let attempt = attempts.get(&key).ok_or(INVALID)?;
        if attempt.proof != blake3::hash(proof.as_bytes()) {
            return Err(INVALID);
        }
        attempts
            .remove(&key)
            .filter(|a| a.created + FLOW_MS > now)
            .ok_or(INVALID)
    }
}

pub fn router() -> Router<Arc<Identity>> {
    Router::new()
        .route("/oidc/start", post(start))
        .route("/oidc/finish", post(finish))
        .layer(DefaultBodyLimit::max(16 * 1024))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    invite: Option<String>,
    /// Have the provider ask who is signing in, even with an open session.
    #[serde(default)]
    fresh: bool,
}

async fn start(
    State(id): State<Arc<Identity>>,
    Extension(server): Extension<AppState>,
    Extension(client): Extension<BrowserClient>,
    parts: Parts,
    Json(input): Json<Start>,
) -> Reply {
    let p = id.login.browser(&client)?;
    let ip = client_ip(&server, &parts.headers, &parts.extensions);
    id.limiter.sweep_idle();
    id.limiter
        .requests(&server)
        .check(&format!("oidc:{ip}"), Rate::per(30., 60., 30.))
        .await
        .map_err(|err| {
            if err.status() == StatusCode::TOO_MANY_REQUESTS {
                LIMITED
            } else {
                UNAVAILABLE
            }
        })?;
    let invitation = match input.invite {
        Some(code) if valid_token(&code) => Some(digest(&code)),
        Some(_) if !p.open => return Err(INVITE),
        _ => None,
    };
    p.begin(&server, invitation, input.fresh, None).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Finish {
    code: String,
    state: String,
    browser: String,
    iss: Option<String>,
}

/// Consume a usable invitation. Open registration doesn't depend on one, so
/// an old setup link must not turn away somebody who could join without it.
fn admit(
    tx: &mut dyn WriteTx,
    invitation: Option<[u8; 32]>,
    open: bool,
    now: Ms,
) -> Result<bool, StoreError> {
    if let Some(hash) = invitation
        && host::INVITES
            .get(tx, &host::invite_key(&hash))?
            .is_some_and(|invite| invite.expires > now)
    {
        host::remove_invite(tx, &hash)?;
        return Ok(true);
    }
    Ok(open)
}

async fn finish(
    State(id): State<Arc<Identity>>,
    Extension(server): Extension<AppState>,
    Extension(client): Extension<BrowserClient>,
    Json(input): Json<Finish>,
) -> Reply {
    let p = id.login.browser(&client)?;
    let (grant, invitation) = p.complete(&server, input).await?;
    let principal = provider::identity(grant.identity);
    let issued = server.now_ms();
    let issuer = p.issuer.as_str().to_owned();
    // Separate the local replica namespace from every allowed local username.
    // Only issuer/subject identify this account. An email change is harmless.
    let key = tables::identity::key(&issuer, &principal.subject);
    let fingerprint = blake3::hash(&key).to_hex();
    let replica = format!("oidc:{fingerprint}");
    let unverified = principal.unverified_email.is_some();
    let name = principal
        .email
        .clone()
        .or_else(|| principal.unverified_email.clone())
        .unwrap_or_else(|| format!("SSO {}", &fingerprint[..10]));
    let open = p.open;
    let row = LoginToken {
        client_id: Some(client.0.to_string()),
        issuer,
        subject: principal.subject,
        email: principal.email,
        unverified_email: principal.unverified_email,
        issued,
        expires: issued + TOKEN_MS,
    };
    let access = token().map_err(|_| UNAVAILABLE)?;
    let access_hash = digest(&access);
    let enrollment = format!("oidc/{fingerprint}");
    let outcome = run_write(id.db.clone(), move |tx| {
        if !host::allowed(tx, &row)? {
            return Ok::<_, StoreError>(Err((StatusCode::FORBIDDEN, "This account is suspended.")));
        }
        // Preserve admission across a lost response or an interrupted recovery
        // ceremony. Consume an invitation only for a genuinely new identity.
        let known = tables::identity::T.get(tx, &key)?.is_some()
            || tx.get(Table::Host, enrollment.as_bytes())?.is_some();
        if !known {
            if !admit(tx, invitation, open, issued)? {
                return Ok(Err(INVITE));
            }
            tx.put(Table::Host, enrollment.as_bytes(), &[])?;
            host::clear_bootstrap(tx)?;
        }
        host::save_token(tx, &access_hash, &row)?;
        Ok(Ok(()))
    })
    .await
    .map_err(|_| STORAGE)?;
    outcome?;
    Ok(Json(
        json!({"token":access,"lifetime":TOKEN_MS,"replica":replica,"username":name,"provider":p.name,"emailUnverified":unverified}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_server::SqliteStore;

    #[tokio::test]
    async fn open_registration_ignores_unusable_invitations_and_consumes_valid_ones() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteStore::open(dir.path().join("test.db")).unwrap());
        run_write::<_, StoreError, _>(db, |tx| {
            const NOW: Ms = 1000;
            for open in [true, false] {
                let [valid, expired, unknown] = [1, 2, 3].map(|n| [n; 32]);
                for (hash, expires) in [(valid, NOW + 1), (expired, NOW)] {
                    let row = host::Registration {
                        issued: 0,
                        expires,
                        bootstrap: false,
                        label: String::new(),
                    };
                    host::save_invite(tx, &hash, &row)?;
                }
                for invitation in [None, Some(expired), Some(unknown)] {
                    assert_eq!(admit(tx, invitation, open, NOW)?, open);
                }
                assert!(admit(tx, Some(valid), open, NOW)?);
                assert!(!host::INVITES.exists(tx, &host::invite_key(&valid))?);
                // The link works once. After that only the policy counts.
                assert_eq!(admit(tx, Some(valid), open, NOW)?, open);
            }
            Ok(())
        })
        .await
        .unwrap();
    }
}
