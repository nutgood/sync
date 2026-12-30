//! Sessions (spec 14.2, API Sessions; server.md S-9.11, S-10.2): create with a KEM
//! encapsulation to the device's `DKem` from the account chain, prove with the device's
//! composite `DSig`, look up for every Session-level request (S-7.3 steps 3 and 5), delete.

use fsync_crypto::kem::KemCiphertext;
use fsync_crypto::secret::{KemSharedSecret, SessionKey};
use fsync_crypto::session::{SessionTranscript, session_key, verify_session};
use fsync_crypto::sig::Signature;
use fsync_proto::ErrorCode;
use fsync_proto::api::{
    SessionCreateRequest, SessionCreateResponse, SessionProveRequest, SessionProveResponse,
};
use fsync_proto::ids::DeviceId;
use fsync_proto::json::B64;

use crate::auth::SessionCtx;
use crate::clock::{DAY, Ms};
use crate::domain::state::{ChainCache, wire_time};
use crate::error::{ApiError, ApiResult};
use crate::hub::KillSelector;
use crate::ids::{self, IdPrefix};
use crate::state::{AppState, Effect};
use crate::store::tables::{
    self, AccountKind, AccountRow, AccountStatus, DeviceSigninRow, PendingSessionRow, SecretKey32,
    SessionRow,
};
use crate::store::{Dir, KeyRange, ReadTx, WriteTx, run_read, run_write};

/// A pending session must be proven within 60 s (S-9.11).
pub const PENDING_TTL_MS: Ms = 60_000;

/// A session found by its token, with its MAC key (S-7.3 steps 3 and 5).
pub struct SessionLookup {
    pub ctx: SessionCtx,
    pub key: SessionKey,
}

// Host policy is deliberately separate from the user's signed device chain.
// The proof step rechecks it to close races with an administrator action.
const REAUTH: tables::MapTable<Ms> = tables::MapTable::new(crate::store::Table::Host);

/// Where [`device_blocked`] looks for a hold. For prefetching several devices.
pub fn hold_key(account: &[u8; 32], device: &[u8; 16]) -> Vec<u8> {
    [b"hold/".as_slice(), account, device].concat()
}

fn device_keys(account: &[u8; 32], device: &[u8; 16]) -> [(crate::store::Table, Vec<u8>); 3] {
    [
        (tables::account::TABLE, tables::account::key(account)),
        (
            tables::chain_state::TABLE,
            tables::chain_state::key(account),
        ),
        (crate::store::Table::Host, hold_key(account, device)),
    ]
}

impl SessionCtx {
    /// Transaction-local prefetch hints only. Lookup still checks the token,
    /// account, device and expiry against the authoritative rows.
    pub(crate) fn check_keys(&self) -> impl Iterator<Item = (crate::store::Table, Vec<u8>)> {
        std::iter::once((
            tables::session::TABLE,
            tables::session::key(&self.token_hash),
        ))
        .chain(device_keys(&self.account_id, &self.device_id))
    }
}

/// A device hold only affects access to this server.
pub fn device_blocked(
    tx: &mut (impl ReadTx + ?Sized),
    account: &[u8; 32],
    device: &[u8; 16],
) -> Result<bool, crate::store::StoreError> {
    Ok(tx
        .get(crate::store::Table::Host, &hold_key(account, device))?
        .is_some())
}

/// Mark an account or device for reauthentication. Delete every matching
/// session and the window that permits a new session without signing in.
/// The caller closes matching live connections after the commit.
pub fn require_signin(
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    device: Option<&[u8; 16]>,
    now: Ms,
) -> Result<(), crate::store::StoreError> {
    delete_sessions_of(tx, account, device)?;
    let mut cutoff = [b"reauth/".as_slice(), account].concat();
    if let Some(d) = device {
        tables::device_signin::T.delete(tx, &tables::device_signin::key(account, d))?;
        cutoff.extend_from_slice(d);
    } else {
        let prefix = tables::device_signin::prefix1(account);
        tables::device_signin::T.delete_range(tx, KeyRange::prefix(&prefix, &mut Vec::new()))?;
    }
    REAUTH.put(tx, &cutoff, &now)
}

pub fn set_device_blocked(
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    device: &[u8; 16],
    blocked: bool,
    now: Ms,
) -> Result<(), crate::store::StoreError> {
    let key = hold_key(account, device);
    if blocked {
        tx.put(crate::store::Table::Host, &key, &[])?;
        require_signin(tx, account, Some(device), now)
    } else {
        tx.delete(crate::store::Table::Host, &key)
    }
}

/// Invalidate outstanding Drive sign-in grants and pending proofs as well
/// as sessions. A zero timestamp represents a legacy sign-in.
pub fn invalidated(
    tx: &mut (impl ReadTx + ?Sized),
    account: &[u8; 32],
    device: Option<&[u8; 16]>,
    issued: Ms,
) -> Result<bool, crate::store::StoreError> {
    let mut key = [b"reauth/".as_slice(), account].concat();
    if REAUTH.get(tx, &key)?.is_some_and(|ms| ms >= issued) {
        return Ok(true);
    }
    if let Some(d) = device {
        key.extend_from_slice(d);
        return Ok(REAUTH.get(tx, &key)?.is_some_and(|ms| ms >= issued));
    }
    Ok(false)
}

/// Whether a machine account is still usable: its owner is active and the owner's chain
/// registers it and has not revoked it (spec 14.2, 7.9).
pub fn machine_ok(
    chains: &ChainCache,
    tx: &mut (impl ReadTx + ?Sized),
    machine: &[u8; 32],
    row: &AccountRow,
) -> ApiResult<bool> {
    let Some(owner) = row.owner else {
        return Ok(false);
    };
    let owner_ok = tables::account::T
        .get(tx, &tables::account::key(&owner))?
        .is_some_and(|o| o.status == AccountStatus::Active);
    if !owner_ok {
        return Ok(false);
    }
    Ok(chains
        .load(tx, &owner)?
        .is_some_and(|c| c.machine_registered(&fsync_proto::ids::AccountId(*machine))))
}

/// S-7.3 step 3 (session exists, unexpired) and step 5 (account active, device current,
/// machine registered and not revoked), in one read transaction.
pub fn lookup_session_tx(
    chains: &ChainCache,
    tx: &mut (impl ReadTx + ?Sized),
    token_hash: &[u8; 32],
    now: Ms,
) -> ApiResult<SessionLookup> {
    let row = tables::session::T
        .get(tx, &tables::session::key(token_hash))?
        .filter(|s| s.expires_ms > now)
        .ok_or_else(ApiError::unauthorized)?;
    tx.prefetch(&mut device_keys(&row.account_id, &row.device_id).into_iter())?;
    let acct = tables::account::T
        .get(tx, &tables::account::key(&row.account_id))?
        .filter(|a| a.status == AccountStatus::Active)
        .ok_or_else(ApiError::unauthorized)?;
    let chain = chains
        .load(tx, &row.account_id)?
        .ok_or_else(ApiError::unauthorized)?;
    if !chain.device_current(&DeviceId(row.device_id))
        || device_blocked(tx, &row.account_id, &row.device_id)?
    {
        return Err(ApiError::unauthorized());
    }
    if acct.kind == AccountKind::Machine && !machine_ok(chains, tx, &row.account_id, &acct)? {
        return Err(ApiError::unauthorized());
    }
    Ok(SessionLookup {
        key: SessionKey::from_bytes(*row.session_key.expose()),
        ctx: SessionCtx {
            session_id: row.session_id.clone(),
            token_hash: *token_hash,
            account_id: row.account_id,
            device_id: row.device_id,
            kind: acct.kind,
            // A stale session cannot keep accepting mail invitations after a
            // newer sign-in changed the address or removed its verified status.
            email: row
                .email
                .clone()
                .filter(|e| acct.email_verified && *e == acct.email),
            expires_ms: row.expires_ms,
        },
    })
}

/// [`lookup_session_tx`] in its own read transaction.
pub async fn lookup_session(state: &AppState, token_hash: [u8; 32]) -> ApiResult<SessionLookup> {
    let st = state.clone();
    let now = state.now_ms();
    run_read(state.meta.clone(), move |tx| {
        lookup_session_tx(&st.chains, tx, &token_hash, now)
    })
    .await
}

/// Deletes every session of `account` (and of `device` only, when given); returns the
/// token hashes deleted. Callers add the matching `Kill` effect.
pub fn delete_sessions_of(
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    device: Option<&[u8; 16]>,
) -> Result<Vec<[u8; 32]>, crate::store::StoreError> {
    let prefix = match device {
        Some(d) => crate::store::K::new().id(account).id(d).into_vec(),
        None => tables::session_by_device::prefix1(account),
    };
    let mut deleted = Vec::new();
    loop {
        let mut buf = Vec::new();
        let keys = tables::session_by_device::T.scan_keys(
            tx,
            KeyRange::prefix(&prefix, &mut buf),
            1000,
            Dir::Asc,
        )?;
        for k in &keys {
            let key = tables::session_by_device::decode_key(k)?;
            tables::session::T.delete(tx, &tables::session::key(&key.token_hash))?;
            tables::session_by_device::T.delete(tx, k)?;
            deleted.push(key.token_hash);
        }
        if keys.len() < 1000 {
            break;
        }
    }
    Ok(deleted)
}

/// `POST /v1/sessions` (S-9.11 Create).
pub async fn create(
    state: &AppState,
    req: SessionCreateRequest,
) -> ApiResult<SessionCreateResponse> {
    let account = req.account_id.0;
    let device = req.device_id.0;
    // Step 1 (read): exists, active; decides whether an ID token is expected.
    let pre = run_read(state.meta.clone(), move |tx| {
        Ok::<_, ApiError>(tables::account::T.get(tx, &tables::account::key(&account))?)
    })
    .await?
    .ok_or_else(ApiError::not_found)?;
    if pre.status != AccountStatus::Active {
        return Err(ApiError::unauthorized());
    }
    // Step 2: ID token (persons only).
    let identity = match (&pre.kind, &req.id_token) {
        (AccountKind::Machine, Some(_)) => {
            return Err(ApiError::invalid(
                "machine accounts open sessions without an ID token",
            ));
        }
        (AccountKind::Person, Some(t)) => Some(crate::auth::verify_id_token(state, t).await?),
        _ => None,
    };
    // Step 4.
    let client_nonce: [u8; 32] = req
        .client_nonce
        .0
        .as_slice()
        .try_into()
        .map_err(|_| ApiError::invalid("client_nonce must be 32 bytes"))?;
    let session_id = ids::mint_id(IdPrefix::Session)?;
    let server_nonce = ids::random_bytes::<32>()?;
    // Step 5 outside the single writer (DOS-2): the device's DKem key from a snapshot of
    // the chain; the transaction re-checks that the device is still current (a device's
    // keys never change: its id is derived from them).
    let st = state.clone();
    let dkem = run_read(state.meta.clone(), move |tx| {
        let chain = st
            .chains
            .load(tx, &account)?
            .ok_or_else(ApiError::unauthorized)?;
        let dev = chain
            .device(&DeviceId(device))
            .filter(|_| !chain.plaintext_issuer(&DeviceId(device)))
            .filter(|_| chain.device_current(&DeviceId(device)))
            .ok_or_else(ApiError::unauthorized)?;
        Ok::<_, ApiError>(dev.dkem_public.clone())
    })
    .await?;
    let (ct, ss) = dkem
        .encapsulate()
        .map_err(|e| ApiError::internal(format!("encapsulation: {e}")))?;
    let ct = ct.as_bytes().to_vec();
    let ss = SecretKey32::new(*ss.expose_secret());
    let st = state.clone();
    let max_age_ms = i64::try_from(state.cfg.session.id_token_max_age_days)
        .unwrap_or(i64::MAX / DAY)
        .saturating_mul(DAY);
    let sid = session_id.clone();
    let ct = run_write(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let ak = tables::account::key(&account);
        let mut acct = tables::account::T
            .get(tx, &ak)?
            .ok_or_else(ApiError::not_found)?;
        if acct.status != AccountStatus::Active || device_blocked(tx, &account, &device)? {
            return Err(ApiError::unauthorized());
        }
        let signin_key = tables::device_signin::key(&account, &device);
        let mut email = None;
        match acct.kind {
            AccountKind::Person => match &identity {
                Some(id) => {
                    let bound = tables::identity::T
                        .get(tx, &tables::identity::key(&id.issuer, &id.subject))?
                        .is_some_and(|r| r.account_id == account);
                    if !bound || invalidated(tx, &account, Some(&device), id.issued_ms)? {
                        return Err(ApiError::unauthorized());
                    }
                    if let Some(e) = &id.email {
                        if !acct.email_verified || acct.email != *e {
                            update_email_index(tx, &account, &acct, e)?;
                            acct.email = e.clone();
                            acct.email_verified = true;
                            acct.unverified_email = None;
                            tables::account::T.put(tx, &ak, &acct)?;
                        }
                        email = Some(e.clone());
                    } else if let Some(display) = &id.unverified_email
                        && (acct.email_verified || acct.unverified_email.as_ref() != Some(display))
                    {
                        // Do not treat omission of the optional email scope as a
                        // change. An explicit unverified address clears routing.
                        remove_email_index(tx, &account, &acct)?;
                        acct.email.clear();
                        acct.email_verified = false;
                        acct.unverified_email = Some(display.clone());
                        tables::account::T.put(tx, &ak, &acct)?;
                    }
                    tables::device_signin::T.put(
                        tx,
                        &signin_key,
                        &DeviceSigninRow {
                            last_id_token_ms: now,
                        },
                    )?;
                }
                None => {
                    let last = tables::device_signin::T.get(tx, &signin_key)?;
                    if !last.is_some_and(|l| l.last_id_token_ms >= now.saturating_sub(max_age_ms)) {
                        return Err(ApiError::new(ErrorCode::SigninRequired));
                    }
                    if acct.email_verified && !acct.email.is_empty() {
                        email = Some(acct.email.clone());
                    }
                }
            },
            AccountKind::Machine => {
                if identity.is_some() {
                    return Err(ApiError::invalid(
                        "machine accounts open sessions without an ID token",
                    ));
                }
                if !machine_ok(&st.chains, tx, &account, &acct)? {
                    return Err(ApiError::unauthorized());
                }
            }
        }
        // Step 3: device current; its DKem from the chain.
        let chain = st
            .chains
            .load(tx, &account)?
            .ok_or_else(ApiError::unauthorized)?;
        let dev = chain
            .device(&DeviceId(device))
            .filter(|_| chain.device_current(&DeviceId(device)))
            .ok_or_else(ApiError::unauthorized)?;
        if dev.dkem_public.as_bytes() != dkem.as_bytes() {
            return Err(ApiError::unauthorized());
        }
        // Step 5: the encapsulation made before the transaction.
        let row = PendingSessionRow {
            account_id: account,
            device_id: device,
            client_nonce,
            server_nonce,
            kem_ciphertext: ct.clone(),
            shared_secret: ss.clone(),
            created_ms: now,
            email,
        };
        tables::pending_session::T.put(tx, &tables::pending_session::key(&sid), &row)?;
        Ok(ct.clone())
    })
    .await?;
    Ok(SessionCreateResponse {
        session_id,
        server_nonce: B64(server_nonce.to_vec()),
        kem_ciphertext: B64(ct),
    })
}

/// Keeps `email_index` in step with the account's verified email.
pub fn update_email_index(
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    old: &AccountRow,
    new_email: &str,
) -> Result<(), crate::store::StoreError> {
    remove_email_index(tx, account, old)?;
    tables::email_index::T.put(
        tx,
        &tables::email_index::key(&new_email.to_ascii_lowercase(), account),
        &tables::Empty {},
    )
}

fn remove_email_index(
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    old: &AccountRow,
) -> Result<(), crate::store::StoreError> {
    if old.email_verified && !old.email.is_empty() {
        tables::email_index::T.delete(
            tx,
            &tables::email_index::key(&old.email.to_ascii_lowercase(), account),
        )?;
    }
    Ok(())
}

enum ProveOutcome {
    Ok(String, Ms),
    Fail,
}

/// `POST /v1/sessions/{id}/prove` (S-9.11 Prove). The pending session is single use: it
/// is deleted on success and on failure.
pub async fn prove(
    state: &AppState,
    session_id: String,
    req: SessionProveRequest,
) -> ApiResult<SessionProveResponse> {
    let st = state.clone();
    let ttl_ms = i64::try_from(state.cfg.session.ttl_secs)
        .unwrap_or(i64::MAX / 1000)
        .saturating_mul(1000);
    let out = run_write(state.meta.clone(), move |tx| -> ApiResult<ProveOutcome> {
        let now = st.now_ms();
        let pk = tables::pending_session::key(&session_id);
        let Some(p) = tables::pending_session::T.get(tx, &pk)? else {
            return Ok(ProveOutcome::Fail);
        };
        // The challenge is single use. Leave expiry work only for clients
        // that never returned to finish signing in.
        crate::store::deadlines::delete_indexed(tx, tables::pending_session::T, &pk, &p)?;
        if now - p.created_ms > PENDING_TTL_MS || now < p.created_ms - PENDING_TTL_MS {
            return Ok(ProveOutcome::Fail);
        }
        let Some(chain) = st.chains.load(tx, &p.account_id)? else {
            return Ok(ProveOutcome::Fail);
        };
        let Some(dev) = chain
            .device(&DeviceId(p.device_id))
            .filter(|_| chain.device_current(&DeviceId(p.device_id)))
        else {
            return Ok(ProveOutcome::Fail);
        };
        let Some(acct) = tables::account::T.get(tx, &tables::account::key(&p.account_id))? else {
            return Ok(ProveOutcome::Fail);
        };
        if acct.status != AccountStatus::Active
            || device_blocked(tx, &p.account_id, &p.device_id)?
            || invalidated(tx, &p.account_id, Some(&p.device_id), p.created_ms)?
            || (acct.kind == AccountKind::Machine
                && !machine_ok(&st.chains, tx, &p.account_id, &acct)?)
        {
            return Ok(ProveOutcome::Fail);
        }
        let (Ok(ct), Ok(sig)) = (
            KemCiphertext::from_bytes(&p.kem_ciphertext),
            Signature::from_bytes(&req.sig.0),
        ) else {
            return Ok(ProveOutcome::Fail);
        };
        let t = SessionTranscript {
            api: &st.cfg.public_url,
            account_id: p.account_id,
            device_id: p.device_id,
            kem_ciphertext: &ct,
            client_nonce: p.client_nonce,
            server_nonce: p.server_nonce,
        };
        if verify_session(&dev.dsig_public, &t, &sig).is_err() {
            return Ok(ProveOutcome::Fail);
        }
        let ss = KemSharedSecret::from_bytes(*p.shared_secret.expose());
        let key = session_key(
            &ss,
            &p.account_id,
            &p.device_id,
            &p.client_nonce,
            &p.server_nonce,
        );
        let (token, token_hash) = ids::new_session_token()?;
        let expires_ms = now.saturating_add(ttl_ms);
        let row = SessionRow {
            session_id: session_id.clone(),
            account_id: p.account_id,
            device_id: p.device_id,
            session_key: SecretKey32::new(*key.expose_secret()),
            created_ms: now,
            expires_ms,
            email: p.email.clone(),
        };
        tables::session::T.put(tx, &tables::session::key(&token_hash), &row)?;
        tables::session_by_device::T.put(
            tx,
            &tables::session_by_device::key(&p.account_id, &p.device_id, &token_hash),
            &tables::Empty {},
        )?;
        Ok(ProveOutcome::Ok(token, expires_ms))
    })
    .await?;
    match out {
        ProveOutcome::Ok(session_token, exp) => Ok(SessionProveResponse {
            session_token,
            expires_at: wire_time(exp),
        }),
        ProveOutcome::Fail => Err(ApiError::unauthorized()),
    }
}

impl SessionCtx {
    /// A live connection may race a revocation committed on a second
    /// replica. Check the session in the transaction that accepts the write
    /// or reads a backlog, even if the ordered close event is still in flight.
    pub(crate) fn require_current(
        &self,
        state: &AppState,
        tx: &mut (impl ReadTx + ?Sized),
        now: Ms,
    ) -> ApiResult<()> {
        if state.cfg.cluster {
            tx.prefetch(&mut self.check_keys())?;
            lookup_session_tx(&state.chains, tx, &self.token_hash, now)?;
        } else if now >= self.expires_ms {
            // It may have expired while this waited for its turn.
            return Err(ApiError::unauthorized());
        }
        Ok(())
    }
}

/// `DELETE /v1/sessions/current` (S-10.2.3): the token stops working at once; realtime
/// connections opened under it are closed (4401).
pub async fn delete_current(state: &AppState, ctx: &SessionCtx) -> ApiResult<()> {
    let th = ctx.token_hash;
    let (a, d) = (ctx.account_id, ctx.device_id);
    state
        .write_effects(move |tx| {
            tables::session::T.delete(tx, &tables::session::key(&th))?;
            tables::session_by_device::T
                .delete(tx, &tables::session_by_device::key(&a, &d, &th))?;
            Ok(((), vec![Effect::Kill(KillSelector::Session(th))]))
        })
        .await
}
