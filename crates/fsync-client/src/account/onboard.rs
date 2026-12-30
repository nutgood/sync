//! Account flows (client.md C-18.1–C-18.4, C-3.2–C-3.4): discovery, sign-up, master key
//! ceremony, enrollment (request, approve, await), self-enrollment, recovery, master key
//! replacement and reset.

use std::collections::BTreeMap;
use std::rc::Rc;

use fsync_crypto::device::DeviceKeys;
use fsync_crypto::kem::{KemKeyPair, KemPublicKey};
use fsync_crypto::master::{MasterBlobHeader, open_blob, seal_blob};
use fsync_crypto::secret::{KeySeed, MasterKey};
use fsync_proto::api::{
    AccountCreateRequest, EnrollmentCreateRequest, EnrollmentStatus, InstanceDocument, Me,
    NamespaceInfo, ResetInfo,
};
use fsync_proto::chain::state::AccountState;
use fsync_proto::codec::{Bytes, Encode, from_slice};
use fsync_proto::ids::{self, AccountId, DeviceId};
use fsync_proto::json::B64;
use fsync_proto::{ErrorCode, Problem};
use zeroize::Zeroizing;

use super::build::{
    EntrySigner, add_own_key_body, append_entry, build_create, chain_device, enroll_body,
    key_grant, master_key_body,
};
use super::chain::{fetch_chain, load_chain};
use super::{
    EnrollmentOutcome, EnrollmentRequest, KeyChoice, MasterKeyCeremony, PendingEnrollment,
    Recovery, SignUpOutcome, ceremony, check_answers, device_from_seeds, devices_of,
    drop_unfinished_keys, install_identity, pairing_fingerprint, pick_groups, put_akey, put_device,
    put_identity, refresh_holdings, wipe_identity,
};
use crate::api::Auth;
use crate::config::{
    BACKOFF_CAP_MS, CHAIN_CONFLICT_RETRIES, DISCOVERY_MAX_AGE_MS, ENROLLMENT_OUTAGE_MS,
    ENROLLMENT_POLL_MS,
};
use crate::error::{Error, TamperCheck, TamperReport};
use crate::host::WriteBatch;
use crate::inner::{Identity, Inner, Wake};
use crate::retry::idempotency_key;
use crate::store::{
    ChainPinRecord, EnrollmentRecord, IdentityRecord, IdentityState, InstanceRecord,
    MasterReplacement, PendingSignup, chain_key, meta_key, put_rec, put_secret, secret_key, table,
};

// ------------------------------------------------------------------ discovery

/// C-3.1 / C-18.1 step 1: discovery from the store unless missing or older than 24 h;
/// requires protocol version `"1"` and suite 1. Never requires network when cached.
pub(crate) async fn ensure_discovery(inner: &Inner) -> Result<(), Error> {
    let cached: Option<InstanceRecord> = inner.db.get_rec(table::META, meta_key::INSTANCE).await?;
    let now = inner.now_ms();
    if let Some(c) = &cached
        && c.origin == inner.config.origin()
        && let Ok(doc) = serde_json::from_slice::<InstanceDocument>(&c.doc)
    {
        *inner.api.discovery.borrow_mut() = Some(Rc::new(doc));
        if now.saturating_sub(c.fetched_ms) < DISCOVERY_MAX_AGE_MS {
            return Ok(());
        }
        // Stale: refresh opportunistically. A server that is unreachable or failing keeps
        // the cached document. One that answers with an unusable document does not.
        return match fetch_discovery(inner).await {
            Err(e) if !e.is_temporary() => Err(e),
            _ => Ok(()),
        };
    }
    fetch_discovery(inner).await
}

async fn fetch_discovery(inner: &Inner) -> Result<(), Error> {
    let raw = inner.api.fetch_discovery().await?;
    let doc: InstanceDocument = serde_json::from_slice(&raw)
        .map_err(|e| Error::Protocol(format!("discovery document: {e}")))?;
    if !doc.versions.iter().any(|v| v == "1") {
        return Err(Error::Protocol(
            "instance does not speak protocol version 1".into(),
        ));
    }
    if !doc.suites.iter().any(|s| s.id == 1) {
        return Err(Error::Protocol("instance does not support suite 1".into()));
    }
    let mut b = WriteBatch::default();
    put_rec(
        &mut b,
        table::META,
        meta_key::INSTANCE,
        &InstanceRecord {
            doc: Bytes(raw),
            origin: inner.config.origin().to_string(),
            fetched_ms: inner.now_ms(),
        },
    );
    inner.db.commit(b).await?;
    *inner.api.discovery.borrow_mut() = Some(Rc::new(doc));
    Ok(())
}

// ------------------------------------------------------------------ sign-up (C-18.1)

/// C-18.1. Resumes a sign-up interrupted after step 6.
pub(crate) async fn sign_up(inner: &Inner) -> Result<SignUpOutcome, Error> {
    let _g = inner.account_lock.lock().await;
    if let Some(rec) = inner.identity_rec.borrow().as_ref()
        && rec.state != IdentityState::PendingEnrollment
    {
        return Err(Error::InvalidArgument(
            "this device already has an account".into(),
        ));
    }
    // Step 2.
    let id_token = inner.api.id_token(false).await?;
    let pending: PendingSignup = match inner.db.secret(secret_key::PENDING_SIGNUP).await? {
        Some(r) => from_slice(&r.data)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("signup: {e}"))))?,
        None => {
            // Step 3.
            let (_, device) = DeviceKeys::generate()?;
            let primary = KemKeyPair::generate()?;
            let master = MasterKey::generate()?;
            let msig = master.signing_key_pair();
            let mkem = master.kem_key_pair();
            // Step 4.
            let entry0 = build_create(
                &device,
                &inner.config.device_label,
                &primary,
                msig.public_key().as_bytes(),
                mkem.public_key().as_bytes(),
            )?;
            let account_id = ids::account_id(&entry0);
            let key_id = ids::key_id(primary.public_key().as_bytes());
            // Step 5.
            let blob = seal_blob(
                mkem.public_key(),
                &MasterBlobHeader {
                    account_id: account_id.0,
                    key_id: key_id.0,
                    generation: 0,
                },
                primary.seed(),
            )?;
            let p = PendingSignup {
                blob: Bytes(blob),
                idem: idempotency_key()?,
                entry: Bytes(entry0.to_cbor()),
                device: super::seeds_of(&device),
                master: master.to_display_string().to_string(),
                primary: *primary.seed().expose_secret(),
            };
            // Step 6.
            let mut b = WriteBatch::default();
            put_secret(
                &mut b,
                secret_key::PENDING_SIGNUP,
                "pending-signup",
                p.to_cbor(),
            );
            inner.db.commit(b).await?;
            p
        }
    };
    let account_id = ids::account_id_of_bytes(&pending.entry);
    // Step 7.
    let req = AccountCreateRequest::Person {
        id_token,
        entry: B64(pending.entry.0.clone()),
        master_blob: B64(pending.blob.0.clone()),
    };
    match inner.api.account_create(&req, &pending.idem).await {
        Ok(r) => {
            if r.account_id != account_id {
                return Err(Error::tamper(TamperReport::account(
                    account_id,
                    TamperCheck::ServerResponse,
                    "POST /v1/accounts returned another account ID",
                )));
            }
        }
        Err(Error::Server { code, problem })
            if code == ErrorCode::InvalidRequest && problem.account_id.is_some() =>
        {
            let mut b = WriteBatch::default();
            b.delete(table::SECRETS, secret_key::PENDING_SIGNUP);
            inner.db.commit(b).await?;
            return Ok(SignUpOutcome::AccountExists {
                account_id: problem.account_id,
            });
        }
        Err(e) => return Err(e),
    }
    // Step 8: one commit.
    let (state, _) = AccountState::genesis(&pending.entry)
        .map_err(|e| Error::Protocol(format!("own entry 0: {e}")))?;
    let device = device_from_seeds(&pending.device);
    let device_id = DeviceId(device.device_id());
    let primary = KemKeyPair::from_seed(&KeySeed::from_bytes(pending.primary));
    let key_id = ids::key_id(primary.public_key().as_bytes());
    let rec = IdentityRecord {
        email: None,
        state: IdentityState::Unconfirmed,
        device_id,
        account_id,
    };
    let mut b = WriteBatch::default();
    put_identity(&mut b, &rec);
    b.put(
        table::CHAIN,
        chain_key(&account_id, 0),
        pending.entry.0.clone(),
    );
    put_rec(
        &mut b,
        table::CHAIN_PIN,
        account_id.0.to_vec(),
        &ChainPinRecord {
            n: 0,
            hash: state.head_hash(),
        },
    );
    put_device(&mut b, &device);
    put_akey(&mut b, &key_id, 0, &primary);
    put_secret(
        &mut b,
        secret_key::MASTER_PENDING,
        "master-pending",
        pending.master.as_bytes().to_vec(),
    );
    b.delete(table::SECRETS, secret_key::PENDING_SIGNUP);
    b.delete(table::META, meta_key::ENROLLMENT);
    inner.db.commit(b).await?;
    inner
        .chains
        .borrow_mut()
        .insert(account_id, std::sync::Arc::new(state));
    let mut akeys = BTreeMap::new();
    akeys.insert((key_id, 0), Rc::new(primary));
    *inner.master_pending.borrow_mut() = Some(Zeroizing::new(pending.master.clone()));
    inner.ceremony_groups.set(None);
    *inner.enrollment.borrow_mut() = None;
    install_identity(inner, rec, device, akeys);
    // Step 9.
    finish_session(inner).await?;
    // Step 10.
    Ok(SignUpOutcome::Created { account_id })
}

fn reset_deadline(reset: &ResetInfo) -> u64 {
    reset.effective_at.0.saturating_mul(1000)
}

fn reset_changed(inner: &Inner, revision: u64, at: Option<u64>) -> bool {
    revision != inner.reset_revision.get() && at != inner.status.borrow().reset_at_ms
}

/// Notify on a newly confirmed deadline, regardless of which request saw it.
/// The live hint may arrive late, more than once, or not at all (C-18.11).
fn remember_reset(inner: &Inner, at: Option<u64>) {
    inner
        .reset_revision
        .set(inner.reset_revision.get().wrapping_add(1));
    if inner.status.borrow().reset_at_ms == at {
        return;
    }
    inner.update_status(|s| s.reset_at_ms = at);
    if let Some(effective_at_ms) = at {
        inner.emit(crate::Event::ResetStarted { effective_at_ms });
    }
}

/// `GET /v1/me`. Every answer replaces the remembered reset (C-18.11), because the
/// notification of its start or cancellation may have been missed.
pub(crate) async fn me(inner: &Inner) -> Result<Me, Error> {
    loop {
        let revision = inner.reset_revision.get();
        let me = inner.api.me().await?;
        if inner
            .identity()
            .is_ok_and(|id| id.account_id() == me.account_id)
        {
            let at = me.reset.as_ref().map(reset_deadline);
            // Conflicting replies can arrive in either order. Get the
            // current deadline before replacing a more recent observation.
            if reset_changed(inner, revision, at) {
                continue;
            }
            remember_reset(inner, at);
        }
        return Ok(me);
    }
}

/// Opens a session and stores the verified email (`GET /v1/me`, C-18.1 step 9).
async fn finish_session(inner: &Inner) -> Result<(), Error> {
    let me = me(inner).await?;
    let mut rec = inner
        .identity_rec
        .borrow()
        .clone()
        .ok_or(Error::NoAccount)?;
    if me.account_id != rec.account_id {
        return Err(Error::tamper(TamperReport::account(
            rec.account_id,
            TamperCheck::ServerResponse,
            "GET /v1/me returned another account",
        )));
    }
    rec.email = Some(me.email);
    let mut b = WriteBatch::default();
    put_identity(&mut b, &rec);
    inner.db.commit(b).await?;
    *inner.identity_rec.borrow_mut() = Some(rec);
    Ok(())
}

/// C-6.8: the pending ceremony, if the master key is not confirmed yet. The two groups
/// are drawn once and asked again on every call until a confirmation fails.
pub(crate) fn master_key_ceremony(inner: &Inner) -> Option<MasterKeyCeremony> {
    let t = inner.master_pending.borrow();
    let t = t.as_ref()?;
    let groups = match inner.ceremony_groups.get() {
        Some(g) => g,
        None => {
            let g = pick_groups().ok()?;
            inner.ceremony_groups.set(Some(g));
            g
        }
    };
    ceremony(t, groups).ok()
}

/// C-6.8: checks re-entered groups; success deletes `"master-pending"` and sets `ready`.
pub(crate) async fn confirm_master_key(
    inner: &Inner,
    answers: &[(u8, String)],
) -> Result<(), Error> {
    let _g = inner.account_lock.lock().await;
    if load_replacement(inner).await?.is_some() {
        return Err(Error::InvalidArgument(
            "a new master key is being issued, sync and save that one".into(),
        ));
    }
    let text = inner
        .master_pending
        .borrow()
        .clone()
        .ok_or_else(|| Error::InvalidArgument("no master key ceremony pending".into()))?;
    let asked = inner
        .ceremony_groups
        .get()
        .ok_or_else(|| Error::InvalidArgument("show the master key ceremony first".into()))?;
    if let Err(e) = check_answers(&text, &asked, answers) {
        // A failed attempt asks for two new groups next time.
        inner.ceremony_groups.set(None);
        return Err(e);
    }
    inner.ceremony_groups.set(None);
    let mut rec = inner
        .identity_rec
        .borrow()
        .clone()
        .ok_or(Error::NoAccount)?;
    rec.state = IdentityState::Ready;
    let mut b = WriteBatch::default();
    b.delete(table::SECRETS, secret_key::MASTER_PENDING);
    put_identity(&mut b, &rec);
    inner.db.commit(b).await?;
    *inner.master_pending.borrow_mut() = None;
    publish_enrollment(inner, rec);
    Ok(())
}

// ------------------------------------------------------------------ enrollment (C-18.2)

async fn stored_device(inner: &Inner) -> Result<Option<DeviceKeys>, Error> {
    let Some(r) = inner.db.secret(secret_key::DEVICE).await? else {
        return Ok(None);
    };
    let seeds = from_slice(&r.data)
        .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("{e}"))))?;
    Ok(Some(device_from_seeds(&seeds)))
}

/// C-18.2 steps 1–3 on the new device. A request for the same key that is still open is
/// returned instead of replaced: another tab may be showing its code.
pub(crate) async fn request_enrollment(
    inner: &Inner,
    want: KeyChoice,
) -> Result<PendingEnrollment, Error> {
    let _g = inner.account_lock.lock().await;
    request_enrollment_locked(inner, want).await
}

/// An offline cancellation forgets the request immediately. Another device
/// may still approve it before the decline arrives. Only try to finish that
/// upgrade when the user explicitly asks for primary access again.
pub(crate) async fn request_primary_access(
    inner: &Inner,
) -> Result<Option<PendingEnrollment>, Error> {
    let _g = inner.account_lock.lock().await;
    let refused = match request_enrollment_locked(inner, KeyChoice::Primary).await {
        Ok(request) => return Ok(Some(request)),
        Err(e) if inner.needs_primary_pairing() && e.code() == Some(&ErrorCode::InvalidRequest) => {
            e
        }
        Err(e) => return Err(e),
    };
    // A device that already has a grant cannot request a second one.
    // A refusal alone says nothing about whether the first one succeeded.
    let id = inner.ready_identity()?;
    let token = inner.api.id_token(false).await?;
    let chain = fetch_chain(inner, &id.account_id(), Auth::IdTokenHeader(token)).await?;
    if !chain.is_primary_holder(&id.device_id()) {
        return Err(refused);
    }
    open_primary_grant(inner, &id, &chain).await?;
    finish_enrollment(inner, IdentityState::Ready).await?;
    Ok(None)
}

async fn request_enrollment_locked(
    inner: &Inner,
    want: KeyChoice,
) -> Result<PendingEnrollment, Error> {
    let upgrade = inner.plaintext_only();
    if upgrade {
        if want != KeyChoice::Primary || inner.master_pending.borrow().is_some() {
            return Err(Error::InvalidArgument(
                "Complete the recovery setup on this device first.".into(),
            ));
        }
        // The last request may have been approved while this device was away. Return it
        // so that `await_enrollment` finishes it: the server refuses another one.
        let en = inner.enrollment.borrow().clone();
        if let Some(en) = en {
            let id = inner.ready_identity()?;
            if own_chain(inner).await?.is_primary_holder(&id.device_id()) {
                return Ok(open_request(&id, en));
            }
        }
    } else if inner
        .identity_rec
        .borrow()
        .as_ref()
        .is_some_and(|r| r.state != IdentityState::PendingEnrollment)
    {
        return Err(Error::InvalidArgument(
            "this device already has an account".into(),
        ));
    }
    let stored = inner.enrollment.borrow().clone();
    if let Some(en) = stored.filter(|en| en.want == wanted(want)) {
        let tok = inner.api.id_token(false).await?;
        match inner.api.enrollment_get(&en.enrollment_id, tok).await {
            Ok(e) if e.status != EnrollmentStatus::Declined => {
                let id = inner.identity()?;
                return Ok(open_request(&id, en));
            }
            // Declined, expired, or made with another sign-in.
            Ok(_)
            | Err(Error::Server {
                code: ErrorCode::NotFound,
                ..
            }) => {}
            Err(e) => return Err(e),
        }
    }
    let id_token = inner.api.id_token(false).await?;
    let mut b = WriteBatch::default();
    // Reuse the keys of an earlier request on this device. The keys of an interrupted
    // self-enrollment may already be in the chain, where they cannot be approved again.
    let interrupted = unfinished(inner) && inner.enrollment.borrow().is_none();
    let device = match stored_device(inner).await? {
        Some(d) if !interrupted => d,
        Some(_) => {
            drop_unfinished_keys(inner, &mut b).await?;
            DeviceKeys::generate()?.1
        }
        None => DeviceKeys::generate()?.1,
    };
    let device_id = DeviceId(device.device_id());
    let dkem = device.kem.public_key().as_bytes().to_vec();
    let dsig = device.sig.public_key().as_bytes().to_vec();
    let req = EnrollmentCreateRequest {
        id_token,
        device_id,
        dkem_public: B64(dkem.clone()),
        dsig_public: B64(dsig.clone()),
        client_id: inner.config.client_id.clone(),
        namespace: inner.config.namespace.clone(),
        requested_key: want,
        device_label: Some(inner.config.device_label.clone()),
    };
    let r = inner
        .api
        .enrollment_create(&req, idempotency_key()?)
        .await?;
    let (_, fingerprint) = pairing_fingerprint(&device_id, &dkem, &dsig);
    let en = EnrollmentRecord {
        code: r.code.clone(),
        want: wanted(want).into(),
        account_id: r.account_id,
        expires_ms: r.expires_at.0 * 1000,
        enrollment_id: r.enrollment_id.clone(),
    };
    let rec = if upgrade {
        let id = inner.ready_identity()?;
        if id.device_id() != device_id || r.account_id != Some(id.account_id()) {
            return Err(Error::Protocol("account changed during approval".into()));
        }
        None
    } else {
        let rec = IdentityRecord {
            email: None,
            state: IdentityState::PendingEnrollment,
            device_id,
            account_id: r.account_id.unwrap_or_default(),
        };
        put_device(&mut b, &device);
        put_identity(&mut b, &rec);
        Some(rec)
    };
    put_rec(&mut b, table::META, meta_key::ENROLLMENT, &en);
    inner.db.commit(b).await?;
    *inner.enrollment.borrow_mut() = Some(en);
    if let Some(rec) = rec {
        install_identity(inner, rec, device, BTreeMap::new());
    }
    Ok(PendingEnrollment {
        enrollment_id: r.enrollment_id,
        code: r.code,
        fingerprint,
        expires_at_ms: r.expires_at.0 * 1000,
    })
}

/// The stored form of the requested key.
fn wanted(want: KeyChoice) -> &'static str {
    match want {
        KeyChoice::Own => "own",
        KeyChoice::Primary => "primary",
    }
}

/// A stored request of this device, as shown for comparison.
fn open_request(id: &Identity, en: EnrollmentRecord) -> PendingEnrollment {
    PendingEnrollment {
        fingerprint: pairing_fingerprint(
            &id.device_id(),
            id.creds.keys.kem.public_key().as_bytes(),
            id.creds.keys.sig.public_key().as_bytes(),
        )
        .1,
        enrollment_id: en.enrollment_id,
        code: en.code,
        expires_at_ms: en.expires_ms,
    }
}

/// C-18.2 steps 4, 8–10 on the new device. The request is kept until every step is done,
/// so a failure or a restart at any point continues here. The server's answer decides when
/// a request is over, never the local clock, and the signed chain decides whether this
/// device was enrolled: an approval can outlive the request.
///
/// Temporary failures do not end the wait until they have lasted for
/// [`ENROLLMENT_OUTAGE_MS`]. The account lock is free between two attempts, so the request
/// can be cancelled at any time.
pub(crate) async fn await_enrollment(inner: &Inner) -> Result<EnrollmentOutcome, Error> {
    let en = inner
        .enrollment
        .borrow()
        .clone()
        .ok_or_else(|| Error::InvalidArgument("no enrollment pending".into()))?;
    // When the current outage began, and how long this call slept since. The clock may be
    // set back, while the sleeps alone would not count requests that time out.
    let mut outage: Option<(u64, u64)> = None;
    loop {
        if !is_pending(inner, &en.enrollment_id) {
            return ended_elsewhere(inner).await;
        }
        let delay = match check_enrollment(inner, &en).await {
            Ok(Some(outcome)) => return Ok(outcome),
            Ok(None) => {
                outage = None;
                ENROLLMENT_POLL_MS
            }
            Err(e) if e.is_temporary() => {
                let now = inner.now_ms();
                let (since, slept) = outage.get_or_insert((now, 0));
                if now.saturating_sub(*since).max(*slept) >= ENROLLMENT_OUTAGE_MS {
                    return Err(e);
                }
                let asked = e.problem().and_then(|p| p.retry_after).unwrap_or(0);
                let delay = asked
                    .saturating_mul(1000)
                    .clamp(ENROLLMENT_POLL_MS, BACKOFF_CAP_MS);
                *slept += delay;
                delay
            }
            Err(e) => return Err(e),
        };
        inner.host.clock.sleep_ms(delay).await;
    }
}

/// The request was completed by another call, such as another tab that waits for the same
/// approval, or it was given up. Report what this device is now.
async fn ended_elsewhere(inner: &Inner) -> Result<EnrollmentOutcome, Error> {
    let state = inner.identity_rec.borrow().as_ref().map(|rec| rec.state);
    Ok(match state {
        Some(IdentityState::Ready) => EnrollmentOutcome::Approved {
            key: match holds_primary(inner).await? {
                true => KeyChoice::Primary,
                false => KeyChoice::Own,
            },
        },
        _ => EnrollmentOutcome::Declined,
    })
}

/// One attempt to finish a request. `None` while the server still has it pending.
async fn check_enrollment(
    inner: &Inner,
    en: &EnrollmentRecord,
) -> Result<Option<EnrollmentOutcome>, Error> {
    let tok = inner.api.id_token(false).await?;
    let answer = match inner.api.enrollment_get(&en.enrollment_id, tok).await {
        Ok(e) if e.status == EnrollmentStatus::Pending => return Ok(None),
        Ok(e) => Some(e),
        Err(Error::Server {
            code: ErrorCode::NotFound,
            ..
        }) => None,
        Err(e) => return Err(e),
    };
    let _g = inner.account_lock.lock().await;
    if !is_pending(inner, &en.enrollment_id) {
        return ended_elsewhere(inner).await.map(Some);
    }
    let ended = match answer.as_ref().map(|e| e.status) {
        Some(EnrollmentStatus::Declined) => Some(EnrollmentOutcome::Declined),
        Some(_) => None,
        None => Some(EnrollmentOutcome::Expired),
    };
    let id = inner.identity()?;
    let device_id = id.device_id();
    let known = Some(id.account_id()).filter(|a| !a.is_zero());
    let Some(account_id) = answer
        .and_then(|e| e.account_id)
        .or(en.account_id)
        .or(known)
    else {
        // Without an account there is no chain to look in.
        let ended = ended
            .ok_or_else(|| Error::Protocol("approved enrollment without account_id".into()))?;
        clear_enrollment(inner).await?;
        return Ok(Some(ended));
    };
    // Step 8: chain from entry 0 with the ID token (C-23.5 item 5).
    let tok = inner.api.id_token(false).await?;
    let chain = match fetch_chain(inner, &account_id, Auth::IdTokenHeader(tok)).await {
        Ok(c) => Some(c),
        Err(Error::Server {
            code: ErrorCode::NotFound,
            ..
        }) if ended.is_some() => None,
        // Unknown whether this device was enrolled: keep its keys.
        Err(e) => return Err(e),
    };
    let upgrade = inner.plaintext_only();
    // An approval response alone is insufficient. An upgrade requires the existing
    // device's new grant on the signed, pinned chain.
    let enrolled = chain.filter(|c| match upgrade {
        true => id.account_id() == account_id && c.is_primary_holder(&device_id),
        false => c.device_current(&device_id),
    });
    let Some(chain) = enrolled else {
        let ended = ended.ok_or_else(|| {
            Error::Protocol(match upgrade {
                true => "missing approved primary grant".into(),
                false => "approved, but this device is not in the account chain".into(),
            })
        })?;
        clear_enrollment(inner).await?;
        return Ok(Some(ended));
    };
    let key = if upgrade {
        open_primary_grant(inner, &id, &chain).await?;
        KeyChoice::Primary
    } else {
        let id = if id.account_id() == account_id {
            id
        } else {
            let rec = IdentityRecord {
                email: None,
                state: IdentityState::PendingEnrollment,
                device_id,
                account_id,
            };
            let mut b = WriteBatch::default();
            put_identity(&mut b, &rec);
            inner.db.commit(b).await?;
            let device = DeviceKeys::from_seeds(id.creds.keys.kem.seed(), id.creds.keys.sig.seed());
            install_identity(inner, rec, device, BTreeMap::new());
            inner.identity()?
        };
        // Steps 9 and 10.
        let key = ensure_key(inner, &id, &chain, Auth::Session).await?;
        finish_session(inner).await?;
        key
    };
    finish_enrollment(inner, IdentityState::Ready).await?;
    Ok(Some(EnrollmentOutcome::Approved { key }))
}

async fn open_primary_grant(
    inner: &Inner,
    id: &Identity,
    chain: &AccountState,
) -> Result<(), Error> {
    refresh_holdings(inner, id, chain).await?;
    let primary = chain.primary_key_id();
    let generation = chain
        .current_generation(&primary)
        .ok_or(Error::KeyUnavailable)?
        .generation;
    if id.akey(&primary, generation).is_none() {
        return Err(Error::KeyUnavailable);
    }
    Ok(())
}

/// The last commit of an enrollment, once the device holds its key: only now does the
/// account become usable and the request go away.
async fn finish_enrollment(inner: &Inner, state: IdentityState) -> Result<(), Error> {
    let mut rec = inner
        .identity_rec
        .borrow()
        .clone()
        .ok_or(Error::NoAccount)?;
    let mut b = WriteBatch::default();
    if rec.state == IdentityState::Plaintext && state == IdentityState::Ready {
        // This browser just acquired its first primary grant by pairing.
        // Never carry a refused removal into the new grant. A browser
        // which created the account finishes its own ceremony separately.
        b.delete(table::META, meta_key::REVOKE_DUTY);
    }
    rec.state = state;
    put_identity(&mut b, &rec);
    b.delete(table::META, meta_key::ENROLLMENT);
    inner.db.commit(b).await?;
    *inner.enrollment.borrow_mut() = None;
    publish_enrollment(inner, rec);
    Ok(())
}

/// A running session can already follow encrypted spaces, even if a
/// replacement key took it through Unconfirmed. When the loop doesn't
/// own the receiver yet, its initial pull will see the new keys.
fn publish_enrollment(inner: &Inner, rec: IdentityRecord) {
    let wake = if rec.state == IdentityState::Ready && inner.wake_rx.borrow().is_none() {
        Wake::Unlocked
    } else {
        Wake::Refresh
    };
    *inner.identity_rec.borrow_mut() = Some(rec);
    inner.wake(wake);
}

/// Unwraps what the chain grants this device and adds a key of its own when there is
/// none. An `add-key` whose reply was lost is found in the chain, not repeated.
async fn ensure_key(
    inner: &Inner,
    id: &Identity,
    chain: &AccountState,
    auth: Auth,
) -> Result<KeyChoice, Error> {
    refresh_holdings(inner, id, chain).await?;
    let me = id.device_id();
    if chain.is_primary_holder(&me) {
        return Ok(KeyChoice::Primary);
    }
    if !chain
        .keys()
        .any(|k| !k.plaintext_only() && chain.holds_key(&me, &k.key_id))
    {
        add_own_key(inner, auth).await?;
    }
    Ok(KeyChoice::Own)
}

fn is_pending(inner: &Inner, id: &str) -> bool {
    inner
        .enrollment
        .borrow()
        .as_ref()
        .is_some_and(|en| en.enrollment_id == id)
}

/// Abandon the local keys and request. Only an already enrolled device can
/// explicitly decline the remote request, which also expires on its own.
pub(crate) async fn cancel_enrollment(inner: &Inner) -> Result<(), Error> {
    let _g = inner.account_lock.lock().await;
    let en = inner.enrollment.borrow().clone();
    // An interrupted self-enrollment has no request, only its local keys. A device with an
    // account has something to cancel only while it waits for the primary key.
    if !unfinished(inner) && (en.is_none() || !inner.plaintext_only()) {
        return Err(Error::InvalidArgument("no enrollment pending".into()));
    }
    if let Some(en) = en
        && inner.plaintext_only()
    {
        // Unlike an initial enrollment this device already has a session
        // and can decline its own pending request on the server.
        inner.api.enrollment_delete(&en.enrollment_id).await?;
    }
    clear_enrollment(inner).await
}

/// Whether this device has keys whose enrollment did not finish.
pub(crate) fn unfinished(inner: &Inner) -> bool {
    inner
        .identity_rec
        .borrow()
        .as_ref()
        .is_some_and(|r| r.state == IdentityState::PendingEnrollment)
}

/// Clear the local request only, so cancelling also works while offline.
pub(crate) async fn withdraw_enrollment(inner: &Inner) -> Result<Option<String>, Error> {
    let _g = inner.account_lock.lock().await;
    let Some(en) = inner.enrollment.borrow().clone() else {
        return Ok(None);
    };
    clear_enrollment(inner).await?;
    Ok(Some(en.enrollment_id))
}

/// Drops the request, and the identity only if it never got past it.
async fn clear_enrollment(inner: &Inner) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    b.delete(table::META, meta_key::ENROLLMENT);
    if !unfinished(inner) {
        inner.db.commit(b).await?;
        *inner.enrollment.borrow_mut() = None;
        return Ok(());
    }
    b.delete(table::META, meta_key::IDENTITY);
    b.delete(table::SECRETS, secret_key::DEVICE);
    drop_unfinished_keys(inner, &mut b).await?;
    inner.db.commit(b).await?;
    *inner.enrollment.borrow_mut() = None;
    *inner.identity_rec.borrow_mut() = None;
    *inner.identity.borrow_mut() = None;
    inner.api.sessions.set_creds(None);
    Ok(())
}

/// `add-key` of a fresh own key held by this device (C-18.2 step 9, C-18.3 step 4).
async fn add_own_key(inner: &Inner, auth: Auth) -> Result<(), Error> {
    let id = inner.identity()?;
    let own = KemKeyPair::generate()?;
    let key_id = ids::key_id(own.public_key().as_bytes());
    let device_id = id.device_id();
    let dkem = id.creds.keys.kem.public_key().clone();
    let label = inner.config.client_id.clone();
    let chain = append_entry(
        inner,
        &id.account_id(),
        auth,
        &EntrySigner::Device(device_id, &id.creds.keys.sig),
        |c| add_own_key_body(c, &own, &label, &device_id, &dkem),
    )
    .await?;
    if !chain.holds_key(&device_id, &key_id) {
        return Err(Error::Protocol("own key missing from the chain".into()));
    }
    let mut b = WriteBatch::default();
    put_akey(&mut b, &key_id, 0, &own);
    inner.db.commit(b).await?;
    id.akeys.borrow_mut().insert((key_id, 0), Rc::new(own));
    Ok(())
}

/// C-18.2 steps 5–6 on an existing device: pending requests with locally computed
/// fingerprints and the spec 4.2 preselection.
pub(crate) async fn pending_enrollments(inner: &Inner) -> Result<Vec<EnrollmentRequest>, Error> {
    inner.ready_identity()?;
    let mut out = Vec::new();
    for e in inner.api.enrollments_list().await? {
        if e.status != EnrollmentStatus::Pending {
            continue;
        }
        let (_, fingerprint) =
            pairing_fingerprint(&e.device_id, &e.dkem_public.0, &e.dsig_public.0);
        let ns: Option<NamespaceInfo> = inner.api.namespace(&e.namespace).await.ok();
        let preselect = if e.requested_key == KeyChoice::Primary
            && ns.as_ref().is_some_and(|i| {
                i.trusted
                    && i.manifest
                        .as_ref()
                        .is_some_and(|m| m.key == Some(KeyChoice::Primary))
            }) {
            KeyChoice::Primary
        } else {
            KeyChoice::Own
        };
        out.push(EnrollmentRequest {
            enrollment_id: e.enrollment_id,
            code: e.code,
            fingerprint,
            requested_key: e.requested_key,
            preselect,
            device_label: e.device_label,
            client_id: e.client_id,
            namespace: e.namespace,
        });
    }
    Ok(out)
}

/// Information compared by the user before the host requested approval.
pub(crate) enum Compared<'a> {
    Values(&'a str, &'a str),
    Request(&'a EnrollmentRequest),
}

/// C-18.2 step 7: approve with `enroll-device` signed by this device.
pub(crate) async fn approve(
    inner: &Inner,
    enrollment_id: &str,
    key: KeyChoice,
    expected: Option<Compared<'_>>,
) -> Result<(), Error> {
    let _g = inner.account_lock.lock().await;
    let id = inner.ready_identity()?;
    if inner.plaintext_only() {
        return Err(Error::KeyUnavailable);
    }
    let req = inner
        .api
        .enrollments_list()
        .await?
        .into_iter()
        .find(|e| e.enrollment_id == enrollment_id)
        .ok_or(Error::NotFound)?;
    let changed = expected.is_some_and(|expected| {
        let (code, fingerprint) = match expected {
            Compared::Values(code, fingerprint) => (code, fingerprint),
            Compared::Request(shown) => {
                if req.client_id != shown.client_id
                    || req.namespace != shown.namespace
                    || req.device_label != shown.device_label
                    || req.requested_key != shown.requested_key
                {
                    return true;
                }
                (shown.code.as_str(), shown.fingerprint.as_str())
            }
        };
        req.code != code
            || pairing_fingerprint(&req.device_id, &req.dkem_public.0, &req.dsig_public.0).1
                != fingerprint
    });
    if req.status != EnrollmentStatus::Pending || changed {
        return Err(Error::InvalidArgument(
            "pairing details changed, compare them again".into(),
        ));
    }
    if req.device_id != ids::device_id(&req.dsig_public.0, &req.dkem_public.0) {
        let _ = inner.api.enrollment_delete(enrollment_id).await;
        return Err(Error::InvalidArgument(
            "the request's device ID does not match its keys; declined".into(),
        ));
    }
    let dkem = KemPublicKey::from_bytes(&req.dkem_public.0)
        .map_err(|_| Error::InvalidArgument("invalid device KEM key".into()))?;
    fsync_crypto::sig::SigPublicKey::from_bytes(&req.dsig_public.0)
        .map_err(|_| Error::InvalidArgument("invalid device signature key".into()))?;
    let account = id.account_id();
    let device = fsync_proto::chain::DeviceKeys {
        label: req
            .device_label
            .clone()
            .unwrap_or_default()
            .chars()
            .take(64)
            .collect(),
        device_id: req.device_id,
        dkem_public: Bytes(req.dkem_public.0.clone()),
        dsig_public: Bytes(req.dsig_public.0.clone()),
    };
    let new_id = req.device_id;
    let client_id = req.client_id.clone();
    append_entry(
        inner,
        &account,
        Auth::Session,
        &EntrySigner::Device(id.device_id(), &id.creds.keys.sig),
        |c| {
            if c.device_current(&new_id) {
                if key != KeyChoice::Primary
                    || req.requested_key != KeyChoice::Primary
                    || c.plaintext_issuer(&new_id)
                    || !c
                        .keys()
                        .any(|k| k.plaintext_only() && c.holds_key(&new_id, &k.key_id))
                    || !c.is_primary_holder(&id.device_id())
                    || c.is_primary_holder(&new_id)
                {
                    return Err(Error::InvalidArgument(
                        "This device is already enrolled.".into(),
                    ));
                }
                let pk = c.primary_key_id();
                let generation = c
                    .current_generation(&pk)
                    .ok_or(Error::KeyUnavailable)?
                    .generation;
                let kp = id.akey(&pk, generation).ok_or(Error::KeyUnavailable)?;
                return super::build::grant_key_body(
                    c,
                    &pk,
                    kp.seed().expose_secret(),
                    &new_id,
                    &dkem,
                );
            }
            let grants = match key {
                KeyChoice::Own => Vec::new(),
                KeyChoice::Primary => {
                    let pk = c.primary_key_id();
                    let g = c
                        .current_generation(&pk)
                        .ok_or_else(|| Error::Protocol("no primary key".into()))?
                        .generation;
                    let kp = id.akey(&pk, g).ok_or_else(|| {
                        Error::InvalidArgument("this device does not hold the primary key".into())
                    })?;
                    vec![key_grant(
                        &account,
                        &pk,
                        g,
                        kp.seed().expose_secret(),
                        &new_id,
                        &dkem,
                    )?]
                }
            };
            if !c.is_primary_holder(&id.device_id()) {
                return Err(Error::InvalidArgument(
                    "only a primary key holder can approve devices".into(),
                ));
            }
            Ok(enroll_body(device.clone(), grants, &client_id))
        },
    )
    .await?;
    Ok(())
}

/// `DELETE /v1/enrollments/{id}`.
pub(crate) async fn decline(inner: &Inner, enrollment_id: &str) -> Result<(), Error> {
    inner.ready_identity()?;
    inner.api.enrollment_delete(enrollment_id).await
}

// ------------------------------------------------------------------ self-enrollment (C-18.3)

/// C-18.3: enroll with a key of its own, no approval. The keys are stored before the
/// first append and the device stays `PendingEnrollment` until it holds a key and has
/// opened a session. After a failure or a restart, calling this again continues with the
/// same device from whatever the chain already shows.
pub(crate) async fn self_enroll(
    inner: &Inner,
    account_id: AccountId,
    state: IdentityState,
) -> Result<(), Error> {
    let _g = inner.account_lock.lock().await;
    if inner.identity_rec.borrow().is_some() && !unfinished(inner) {
        return Err(Error::InvalidArgument(
            "this device already has an account".into(),
        ));
    }
    let tok = inner.api.id_token(false).await?;
    let mut chain = fetch_chain(inner, &account_id, Auth::IdTokenHeader(tok.clone())).await?;
    let same_account = inner
        .identity()
        .is_ok_and(|id| id.account_id() == account_id);
    let mut b = WriteBatch::default();
    let reusable = match stored_device(inner).await? {
        // A device that was removed meanwhile cannot be enrolled again.
        Some(d) if same_account && unfinished(inner) => {
            let id = DeviceId(d.device_id());
            (chain.device(&id).is_none() || chain.device_current(&id)).then_some(d)
        }
        _ => None,
    };
    let (device, akeys) = match reusable {
        Some(d) => (d, inner.identity()?.akeys.borrow().clone()),
        None => {
            drop_unfinished_keys(inner, &mut b).await?;
            (DeviceKeys::generate()?.1, BTreeMap::new())
        }
    };
    let device_id = DeviceId(device.device_id());
    let rec = IdentityRecord {
        email: None,
        state: IdentityState::PendingEnrollment,
        device_id,
        account_id,
    };
    put_device(&mut b, &device);
    put_identity(&mut b, &rec);
    // This replaces a pairing request, which its approver could no longer complete.
    b.delete(table::META, meta_key::ENROLLMENT);
    inner.db.commit(b).await?;
    *inner.enrollment.borrow_mut() = None;
    install_identity(inner, rec, device, akeys);
    let id = inner.identity()?;
    if !chain.device_current(&device_id) {
        let cd = chain_device(&id.creds.keys, &inner.config.device_label);
        let client_id = inner.config.client_id.clone();
        chain = append_entry(
            inner,
            &account_id,
            Auth::IdTokenHeader(tok.clone()),
            &EntrySigner::Device(device_id, &id.creds.keys.sig),
            |_| Ok(enroll_body(cd.clone(), Vec::new(), &client_id)),
        )
        .await?;
    }
    // The ID token covers `add-key` only directly after the self-enrollment. Once
    // another entry follows it, use the session of the enrolled device.
    let adjacent = chain
        .entry(chain.len() - 1)
        .is_some_and(|e| e.self_enrollment && e.enrolled == Some(device_id));
    let auth = match adjacent {
        true => Auth::IdTokenHeader(tok),
        false => Auth::Session,
    };
    let state = match ensure_key(inner, &id, &chain, auth).await? {
        KeyChoice::Own => state,
        KeyChoice::Primary => IdentityState::Ready,
    };
    finish_session(inner).await?;
    finish_enrollment(inner, state).await
}

// ------------------------------------------------------------------ recovery (C-18.4)

/// C-18.4 steps 1–6.
pub(crate) async fn recover(inner: &Inner, master_text: &str) -> Result<Recovery, Error> {
    let _g = inner.account_lock.lock().await;
    if inner.identity_rec.borrow().is_some() && !unfinished(inner) {
        return Err(Error::InvalidArgument(
            "this device already has an account".into(),
        ));
    }
    // Step 1.
    let tok = inner.api.id_token(false).await?;
    let mk = MasterKey::parse(master_text)
        .map_err(|_| Error::InvalidArgument("not a valid master key".into()))?;
    let msig = mk.signing_key_pair();
    let mkem = mk.kem_key_pair();
    // Step 2.
    let blob = inner.api.recovery_master_blob(tok.clone()).await?;
    let account_id = blob
        .account_id
        .ok_or_else(|| Error::Protocol("master blob without account_id".into()))?;
    // Step 3.
    let chain = fetch_chain(inner, &account_id, Auth::IdTokenHeader(tok.clone())).await?;
    if chain.master_public() != Some(msig.public_key())
        || chain.master_kem_public() != Some(mkem.public_key())
    {
        return Err(Error::InvalidArgument("wrong master key".into()));
    }
    // Step 4.
    let (h, seed) = open_blob(&mk, &blob.blob.0)
        .map_err(|_| Error::InvalidArgument("wrong master key".into()))?;
    let pk = chain.primary_key_id();
    let cur = chain
        .current_generation(&pk)
        .ok_or_else(|| Error::Protocol("no primary key".into()))?;
    if h.account_id != account_id.0 || h.key_id != pk.0 || h.generation != cur.generation {
        return Err(Error::Protocol(
            "master blob is not for the current primary key".into(),
        ));
    }
    let primary = KemKeyPair::from_seed(&seed);
    if primary.public_key() != &cur.public {
        return Err(Error::Protocol(
            "master blob seed does not match the primary key".into(),
        ));
    }
    let pgen = cur.generation;
    // Step 5.
    let (_, device) = DeviceKeys::generate()?;
    let device_id = DeviceId(device.device_id());
    let rec = IdentityRecord {
        email: None,
        state: IdentityState::Ready,
        device_id,
        account_id,
    };
    let pending = IdentityRecord {
        state: IdentityState::PendingEnrollment,
        ..rec.clone()
    };
    let cd = chain_device(&device, &inner.config.device_label);
    let client_id = inner.config.client_id.clone();
    let dkem = device.kem.public_key().clone();
    let mut b = WriteBatch::default();
    put_device(&mut b, &device);
    put_identity(&mut b, &pending);
    // This replaces a pairing request, whose device keys are gone from here on.
    b.delete(table::META, meta_key::ENROLLMENT);
    inner.db.commit(b).await?;
    *inner.enrollment.borrow_mut() = None;
    install_identity(inner, pending, device, BTreeMap::new());
    let id = inner.identity()?;
    let chain = append_entry(
        inner,
        &account_id,
        Auth::IdTokenHeader(tok),
        &EntrySigner::Master(&msig),
        |current| {
            if !current
                .current_generation(&pk)
                .is_some_and(|p| p.generation == pgen && p.public == *primary.public_key())
            {
                return Err(Error::Protocol("primary changed during recovery".into()));
            }
            let g = key_grant(
                &account_id,
                &pk,
                pgen,
                primary.seed().expose_secret(),
                &device_id,
                &dkem,
            )?;
            // A primary wrap alone permits reading. The master can also
            // give the replacement device an explicit holder grant, so
            // it can rotate these keys after losing the original devices.
            let mut grants = vec![g];
            for key in current.keys() {
                if let Some(kp) = super::app_key(current, key, &primary) {
                    grants.push(key_grant(
                        &account_id,
                        &key.key_id,
                        key.current().generation,
                        kp.seed().expose_secret(),
                        &device_id,
                        &dkem,
                    )?);
                }
            }
            Ok(enroll_body(cd.clone(), grants, &client_id))
        },
    )
    .await?;
    let mut b = WriteBatch::default();
    put_identity(&mut b, &rec);
    inner.db.commit(b).await?;
    *inner.identity_rec.borrow_mut() = Some(rec);
    refresh_holdings(inner, &id, &chain).await?;
    // Step 6.
    finish_session(inner).await?;
    inner.wake(Wake::Refresh);
    Ok(Recovery {
        unrecoverable: chain
            .keys()
            .filter(|k| k.recoverable && !k.primary && !chain.holds_key(&device_id, &k.key_id))
            .map(|k| k.key_id)
            .collect(),
        other_devices: devices_of(&chain, &id)
            .into_iter()
            // Revoking all other devices does not mean permanently
            // disabling sign-in to server-readable spaces.
            .filter(|d| d.device_id != device_id && !d.is_enrollment_service())
            .collect(),
    })
}

/// `recovery().replace_master_key()` (C-3.4, C-22 SI-17): a `master-key` entry and a new
/// master blob for the current primary key; returns the new ceremony.
pub(crate) async fn replace_master_key(inner: &Inner) -> Result<MasterKeyCeremony, Error> {
    let _g = inner.account_lock.lock().await;
    let id = inner.ready_identity()?;
    let task = prepare_master_key(inner, &id).await?;
    issue_master_key(inner, &id, &task).await
}

/// How far the chain is with a saved replacement.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Issued {
    /// The key it replaces is still current.
    No,
    /// The new key is current.
    Yes,
    /// Another master key was issued since. This one is void.
    Superseded,
}

fn issued(chain: &AccountState, task: &MasterReplacement) -> Result<Issued, Error> {
    let master = MasterKey::parse(&task.master)?;
    Ok(match chain.master_public() {
        Some(p) if p == master.signing_key_pair().public_key() => Issued::Yes,
        Some(p) if p.as_bytes() == task.replaces.as_slice() => Issued::No,
        _ => Issued::Superseded,
    })
}

pub(crate) async fn load_replacement(inner: &Inner) -> Result<Option<MasterReplacement>, Error> {
    let Some(r) = inner.db.secret(secret_key::MASTER_REPLACEMENT).await? else {
        return Ok(None);
    };
    Ok(Some(from_slice(&r.data).map_err(|e| {
        Error::Store(crate::host::StoreError::Corrupt(format!(
            "master-replacement: {e}"
        )))
    })?))
}

pub(crate) async fn drop_replacement(inner: &Inner) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    b.delete(table::SECRETS, secret_key::MASTER_REPLACEMENT);
    inner.db.commit(b).await?;
    Ok(())
}

/// Saves the new master key before anything is sent, under the account lock. An earlier
/// replacement that did not finish is continued with the same key.
pub(crate) async fn prepare_master_key(
    inner: &Inner,
    id: &Identity,
) -> Result<MasterReplacement, Error> {
    if inner.needs_primary_pairing() {
        return Err(Error::InvalidArgument(
            "Finish pairing this device before replacing the master key.".into(),
        ));
    }
    let chain = fetch_chain(inner, &id.account_id(), Auth::Session).await?;
    if let Some(task) = load_replacement(inner).await?
        && issued(&chain, &task)? != Issued::Superseded
    {
        return Ok(task);
    }
    if !chain.is_primary_holder(&id.device_id()) {
        return Err(Error::InvalidArgument(
            "only a primary key holder can replace the master key".into(),
        ));
    }
    let replaces = chain
        .master_public()
        .ok_or_else(|| Error::Protocol("account without a master key".into()))?;
    let task = MasterReplacement {
        master: MasterKey::generate()?.to_display_string().to_string(),
        replaces: Bytes(replaces.as_bytes().to_vec()),
    };
    let mut b = WriteBatch::default();
    put_secret(
        &mut b,
        secret_key::MASTER_REPLACEMENT,
        "master-replacement",
        task.to_cbor(),
    );
    inner.db.commit(b).await?;
    Ok(task)
}

/// The entry, the blob and the ceremony of a saved replacement. Each step is derived from
/// the chain, so running it again finishes what is left. The key is shown only once the
/// server has confirmed both the entry and a blob that it opens.
pub(crate) async fn issue_master_key(
    inner: &Inner,
    id: &Identity,
    task: &MasterReplacement,
) -> Result<MasterKeyCeremony, Error> {
    let account = id.account_id();
    let master = MasterKey::parse(&task.master)?;
    let msig = master.signing_key_pair();
    let mkem = master.kem_key_pair();
    let superseded =
        || Error::InvalidArgument("the master key was replaced on another device".into());
    let mut chain = fetch_chain(inner, &account, Auth::Session).await?;
    if issued(&chain, task)? != Issued::Yes {
        chain = append_entry(
            inner,
            &account,
            Auth::Session,
            &EntrySigner::Device(id.device_id(), &id.creds.keys.sig),
            |c| {
                if !c.is_primary_holder(&id.device_id()) {
                    return Err(Error::InvalidArgument(
                        "only a primary key holder can replace the master key".into(),
                    ));
                }
                if issued(c, task)? != Issued::No {
                    return Err(superseded());
                }
                Ok(master_key_body(
                    msig.public_key().as_bytes(),
                    mkem.public_key().as_bytes(),
                ))
            },
        )
        .await?;
    }
    put_current_blob(inner, id, chain).await?;
    // Uploading the blob reads the chain once more.
    let chain = load_chain(inner, &account).await?.ok_or(Error::Offline)?;
    if issued(&chain, task)? != Issued::Yes {
        drop_replacement(inner).await?;
        return Err(superseded());
    }
    let mut rec = inner
        .identity_rec
        .borrow()
        .clone()
        .ok_or(Error::NoAccount)?;
    rec.state = IdentityState::Unconfirmed;
    let mut b = WriteBatch::default();
    put_secret(
        &mut b,
        secret_key::MASTER_PENDING,
        "master-pending",
        task.master.as_bytes().to_vec(),
    );
    b.delete(table::SECRETS, secret_key::MASTER_REPLACEMENT);
    put_identity(&mut b, &rec);
    inner.db.commit(b).await?;
    *inner.identity_rec.borrow_mut() = Some(rec);
    *inner.master_pending.borrow_mut() = Some(Zeroizing::new(task.master.clone()));
    inner.ceremony_groups.set(None);
    master_key_ceremony(inner)
        .ok_or_else(|| Error::Protocol("master key ceremony unavailable".into()))
}

/// Seals the current primary key to the current master key. The server cannot check the
/// blob, so if either key changed during the upload it is sealed again.
async fn put_current_blob(
    inner: &Inner,
    id: &Identity,
    mut chain: std::sync::Arc<AccountState>,
) -> Result<(), Error> {
    let account = id.account_id();
    let pk = chain.primary_key_id();
    for _ in 0..=CHAIN_CONFLICT_RETRIES {
        let g = chain
            .current_generation(&pk)
            .ok_or_else(|| Error::Protocol("no primary key".into()))?
            .generation;
        let kp = id.akey(&pk, g).ok_or_else(|| {
            Error::InvalidArgument("this device does not hold the primary key".into())
        })?;
        let mkem = chain
            .master_kem_public()
            .ok_or_else(|| Error::Protocol("account without a master KEM key".into()))?;
        let blob = seal_blob(
            mkem,
            &MasterBlobHeader {
                account_id: account.0,
                key_id: pk.0,
                generation: g,
            },
            kp.seed(),
        )?;
        inner.api.master_blob_put(blob).await?;
        let now = fetch_chain(inner, &account, Auth::Session).await?;
        if now.master_kem_public() == chain.master_kem_public()
            && now.current_generation(&pk).map(|x| x.generation) == Some(g)
        {
            return Ok(());
        }
        chain = now;
    }
    Err(Error::Protocol(
        "the account keys keep changing, try again".into(),
    ))
}

/// Resumes a master key replacement left unfinished, from `periodic()` and `flush()`. Only
/// store errors are returned. Entering the ceremony stops all space operations, so an
/// entry that is not in the chain yet waits for an unfinished revocation.
pub(crate) async fn resume_master_key(inner: &Inner) -> Result<(), Error> {
    if inner.ready_identity().is_err() || load_replacement(inner).await?.is_none() {
        return Ok(());
    }
    let _g = inner.account_lock.lock().await;
    let Ok(id) = inner.ready_identity() else {
        return Ok(());
    };
    // A previous build could start a replacement before pairing finished.
    // Keep the saved key, but let enrollment settle the local duties first.
    if inner.needs_primary_pairing() {
        return Ok(());
    }
    let Some(task) = load_replacement(inner).await? else {
        return Ok(());
    };
    let run = async {
        let chain = fetch_chain(inner, &id.account_id(), Auth::Session).await?;
        match issued(&chain, &task)? {
            Issued::Superseded => return drop_replacement(inner).await,
            Issued::No if crate::membership::revocation_pending(inner).await? => return Ok(()),
            _ => {}
        }
        issue_master_key(inner, &id, &task).await?;
        let status = inner.status.borrow().clone();
        inner.emit(crate::Event::StatusChanged(status));
        Ok(())
    };
    match run.await {
        Err(Error::Store(e)) => Err(Error::Store(e)),
        _ => Ok(()),
    }
}

/// A receipt describes a successful write. A concurrent read can already
/// have seen a subsequent change by another device. Resolve that ambiguity
/// without holding up other actions or attributing the receipt to a new user.
async fn reset_receipt(inner: &Inner, owner: Option<AccountId>, revision: u64, at: Option<u64>) {
    let same_owner = || inner.identity().ok().map(|id| id.account_id()) == owner;
    if !same_owner() {
        return;
    }
    if owner.is_some() && reset_changed(inner, revision, at) {
        // A failed refresh cannot resolve the conflict. Keep a pending
        // deadline visible so the regular sync loop will check it again.
        if me(inner).await.is_ok() || !same_owner() || inner.status.borrow().reset_at_ms.is_some() {
            return;
        }
    }
    remember_reset(inner, at);
}

/// `POST /v1/me/reset` (C-18.11).
pub(crate) async fn start_reset(inner: &Inner) -> Result<ResetInfo, Error> {
    let account = inner.identity().ok().map(|id| id.account_id());
    let tok = inner.api.id_token(false).await?;
    if inner.identity().ok().map(|id| id.account_id()) != account {
        return Err(crate::HostError::Cancelled.into());
    }
    let revision = inner.reset_revision.get();
    let r = inner.api.reset_start(tok).await?;
    let info = ResetInfo {
        requested_at: r.requested_at,
        effective_at: r.effective_at,
    };
    reset_receipt(inner, account, revision, Some(reset_deadline(&info))).await;
    Ok(info)
}

/// `DELETE /v1/me/reset` (C-18.11).
pub(crate) async fn cancel_reset(inner: &Inner) -> Result<(), Error> {
    let account = inner.ready_identity()?.account_id();
    let revision = inner.reset_revision.get();
    inner.api.reset_cancel().await?;
    reset_receipt(inner, Some(account), revision, None).await;
    Ok(())
}

/// C-7.1: `unauthorized` when opening a session → re-read the own chain; if this device
/// was removed, wipe secrets and go to `NoAccount`. Only the signed chain or the server's
/// statement that the account was reset prove that. Everything else locks the device and
/// keeps its keys: a suspension, an ended session or an outage can be undone.
pub(crate) async fn check_removed(inner: &Inner) -> Result<(), Error> {
    let Ok(id) = inner.identity() else {
        return Ok(());
    };
    let account = id.account_id();
    // An unauthorized session is different from a request for a fresh
    // login. Do not let an expired login defer the lock, and never infer
    // removal or wipe local data from the session failure alone.
    let unverified = || inner.emit(crate::Event::DeviceVerificationRequired);
    let Some(source) = &inner.host.id_tokens else {
        unverified();
        return Ok(());
    };
    let Ok(Some(tok)) = source.session_id_token().await else {
        unverified();
        return Ok(());
    };
    let chain = match fetch_chain(inner, &account, Auth::IdTokenHeader(tok)).await {
        Ok(c) => c,
        // C-18.11: never infer this from the date of a known reset. It may have been
        // cancelled without this device hearing of it.
        Err(Error::Server {
            code: ErrorCode::Unauthorized,
            problem,
        }) if problem.kind() == Some(Problem::ACCOUNT_RESET) => {
            wipe_identity(inner).await?;
            return Ok(());
        }
        Err(Error::Tamper(_)) | Err(Error::Offline) | Err(Error::Server { .. }) => {
            unverified();
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if !chain.device_current(&id.device_id()) {
        wipe_identity(inner).await?;
    }
    Ok(())
}

/// Check the pinned chain and the unwrapped keys without the network.
pub(crate) async fn holds_primary(inner: &Inner) -> Result<bool, Error> {
    let ready = inner
        .identity_rec
        .borrow()
        .as_ref()
        .is_some_and(|rec| rec.state == IdentityState::Ready);
    if !ready {
        return Ok(false);
    }
    let id = inner.identity()?;
    let Some(chain) = load_chain(inner, &id.account_id()).await? else {
        return Ok(false);
    };
    if !chain.is_primary_holder(&id.device_id()) {
        return Ok(false);
    }
    let primary = chain.primary_key_id();
    let Some(current) = chain.current_generation(&primary) else {
        return Ok(false);
    };
    if id.akey(&primary, current.generation).is_none() {
        // Recovery can stop between saving the identity and its keys. The
        // grant is on the pinned chain, so unwrap it again.
        refresh_holdings(inner, &id, &chain).await?;
    }
    Ok(id.akey(&primary, current.generation).is_some())
}

/// The own chain, fetched and holdings refreshed (C-3.3 `Devices::list`).
pub(crate) async fn own_chain(inner: &Inner) -> Result<std::sync::Arc<AccountState>, Error> {
    let id = inner.identity()?;
    let chain = match fetch_chain(inner, &id.account_id(), Auth::Session).await {
        Ok(c) => c,
        Err(Error::Offline) => load_chain(inner, &id.account_id())
            .await?
            .ok_or(Error::Offline)?,
        Err(e) => return Err(e),
    };
    refresh_holdings(inner, &id, &chain).await?;
    Ok(chain)
}

/// The authority can only add a grant to the current session's device. Neither
/// the unverified response nor the discovery document can select an account
/// key for us. Check the role, issuer and grant on the verified chain.
pub(crate) async fn request_plaintext_access(
    inner: &Inner,
) -> Result<fsync_proto::ids::KeyId, Error> {
    let _guard = inner.account_lock.lock().await;
    let id = inner.identity()?;
    let mut rec = inner
        .identity_rec
        .borrow()
        .clone()
        .ok_or(Error::NoAccount)?;
    if rec.state == IdentityState::PendingEnrollment {
        return Err(Error::NoAccount);
    }
    let access = inner.api.plaintext_access().await?;
    let chain = own_chain(inner).await?;
    let k = access.key_id;
    if access.account_id != id.account_id()
        || access.device_id != id.device_id()
        || access.issuer == id.device_id()
        || !chain.plaintext_issuer(&access.issuer)
        || !chain.device_current(&access.issuer)
        || !chain.device_current(&id.device_id())
        || !chain.holds_key(&access.issuer, &k)
        || !chain.holds_key(&id.device_id(), &k)
        || !chain
            .key(&k)
            .is_some_and(|key| key.plaintext_only() && key.current().generation == 0)
        || id.akey(&k, 0).is_none()
    {
        return Err(Error::tamper(TamperReport::account(
            id.account_id(),
            TamperCheck::ServerResponse,
            "missing or inconsistent plaintext device grant",
        )));
    }
    if rec.state == IdentityState::Unconfirmed {
        // The first device keeps the pending ceremony available for the user
        // to enable a vault later. It has not acknowledged a recovery key.
        rec.state = IdentityState::Plaintext;
        let mut b = WriteBatch::default();
        put_identity(&mut b, &rec);
        inner.db.commit(b).await?;
        *inner.identity_rec.borrow_mut() = Some(rec);
    }
    inner.wake(Wake::Refresh);
    Ok(k)
}

/// Sign-up and self-enrollment both use the host's OIDC identity. No encrypted
/// account key, master secret or recovery blob is requested from the server.
pub(crate) async fn sign_in_plaintext(inner: &Inner) -> Result<AccountId, Error> {
    let status = inner.identity_rec.borrow().as_ref().map(|r| r.state);
    // An interrupted enrollment starts over from the account of the current identity and
    // continues with the stored device when it is the same account.
    let interrupted = unfinished(inner) && inner.enrollment.borrow().is_none();
    match status.filter(|_| !interrupted) {
        None => match sign_up(inner).await? {
            SignUpOutcome::Created { .. } => {}
            SignUpOutcome::AccountExists {
                account_id: Some(account),
            } => {
                self_enroll(inner, account, IdentityState::Plaintext).await?;
            }
            _ => {
                return Err(Error::Protocol(
                    "missing account ID for plaintext enrollment".into(),
                ));
            }
        },
        Some(IdentityState::Unconfirmed | IdentityState::Plaintext | IdentityState::Ready) => {
            finish_session(inner).await?;
        }
        Some(IdentityState::PendingEnrollment) => {
            return Err(Error::InvalidArgument(
                "Finish or cancel the pending enrollment first.".into(),
            ));
        }
    }
    request_plaintext_access(inner).await?;
    Ok(inner.ready_identity()?.account_id())
}
