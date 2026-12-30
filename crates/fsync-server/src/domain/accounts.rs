//! Accounts and recovery (API Accounts; server.md S-9.10, S-10.3): account creation,
//! chain reads and appends with their side effects, enrollments, the master blob and the
//! 7-day reset, plus the `Resets` worker.

use fsync_crypto::kem::KemPublicKey;
use fsync_crypto::sig::SigPublicKey;
use fsync_proto::api::{
    AccountCreateResponse, AccountKind as ApiAccountKind, ChainAppendResponse, Enrollment,
    EnrollmentCreateRequest, EnrollmentCreateResponse, EnrollmentStatus, KeyChoice, MasterBlob, Me,
    Page, ResetInfo, ResetResponse,
};
use fsync_proto::chain::state::{AccountState, ChainError};
use fsync_proto::chain::{ChainBody, ChainEntry, ChainKind, Signer};
use fsync_proto::ids::{self, AccountId, DeviceId, EntryHash};
use fsync_proto::json::B64;
use fsync_proto::{ErrorCode, Problem};

use crate::auth::session::delete_sessions_of;
use crate::auth::{Principal, SessionCtx, VerifiedIdentity};
use crate::clock::{DAY, Ms};
use crate::config::is_valid_namespace;
use crate::domain::state::{ChainCache, mark_space_tree_deleted, space_tree, wire_time};
use crate::error::{ApiError, ApiResult};
use crate::http::Pagination;
use crate::hub::{KillSelector, NotifyKind, SpaceEvent};
use crate::ids::{self as sids, IdPrefix};
use crate::mail::messages;
use crate::state::{AppState, Effect};
use crate::store::tables::{
    self, AccountKind, AccountRow, AccountStatus, DeviceSigninRow, EnrollmentRow, IdentityResetRow,
    IdentityRow,
};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, WriteTx, run_read, run_write};

/// Largest master blob (S-10.3.1, S-10.3.10).
pub const MAX_MASTER_BLOB: usize = 16_384;
/// Enrollment lifetime (S-15.2).
pub const ENROLLMENT_TTL_MS: Ms = 15 * 60_000;
/// Reset delay (spec 14.2).
pub const RESET_DELAY_MS: Ms = 7 * DAY;
/// Spaces of a reset account are deleted this long after the reset (API, SI-34).
pub const RESET_SPACES_AFTER_MS: Ms = 30 * DAY;
/// Most chain entries per `GET .../chain` response (S-10.3.3).
pub const MAX_CHAIN_READ: usize = 10_000;
/// Byte cap of a `GET /v1/accounts/{id}/chain` response (at least one entry; DOS-1).
pub const MAX_CHAIN_RESPONSE: usize = 16 << 20;

fn chain_error(e: ChainError) -> ApiError {
    match e {
        ChainError::Stale { .. } => ApiError::new(ErrorCode::ChainConflict),
        ChainError::Unauthorized => {
            ApiError::unauthorized().detail("signer may not sign this entry, or bad signature")
        }
        ChainError::Malformed(d) => ApiError::invalid(format!("chain entry: {d}")),
        ChainError::Suite => ApiError::invalid("unsupported suite"),
        ChainError::Rule(r) => ApiError::invalid(format!("chain rule: {r}")),
    }
}

/// The account an identity is bound to.
pub fn bound_account(
    tx: &mut (impl ReadTx + ?Sized),
    id: &VerifiedIdentity,
) -> ApiResult<Option<[u8; 32]>> {
    Ok(tables::identity::T
        .get(tx, &tables::identity::key(&id.issuer, &id.subject))?
        .map(|r| r.account_id))
}

/// The active account an identity is bound to, else `not_found`.
fn bound_active(
    tx: &mut (impl ReadTx + ?Sized),
    id: &VerifiedIdentity,
) -> ApiResult<([u8; 32], AccountRow)> {
    let a = bound_account(tx, id)?.ok_or_else(ApiError::not_found)?;
    let row = tables::account::T
        .get(tx, &tables::account::key(&a))?
        .filter(|r| r.status == AccountStatus::Active)
        .ok_or_else(ApiError::not_found)?;
    Ok((a, row))
}

/// Requires the session device to hold the account's primary key (SI-36: else
/// `unauthorized`).
pub fn require_primary_holder(
    chains: &ChainCache,
    tx: &mut (impl ReadTx + ?Sized),
    ctx: &SessionCtx,
) -> ApiResult<std::sync::Arc<AccountState>> {
    let chain = chains
        .load(tx, &ctx.account_id)?
        .ok_or_else(ApiError::unauthorized)?;
    if !chain.is_primary_holder(&DeviceId(ctx.device_id)) {
        return Err(ApiError::unauthorized().detail("the device does not hold the primary key"));
    }
    Ok(chain)
}

fn verified_email(row: &AccountRow) -> Option<String> {
    (row.email_verified && !row.email.is_empty()).then(|| row.email.clone())
}

// ---------------------------------------------------------------------------------------
// POST /v1/accounts (S-10.3.1)
// ---------------------------------------------------------------------------------------

fn decode_genesis(entry: &[u8]) -> ApiResult<(AccountState, ChainEntry)> {
    let e: ChainEntry = fsync_proto::from_slice(entry)
        .map_err(|d| ApiError::invalid(format!("chain entry: {d}")))?;
    if e.kind() != ChainKind::Create || e.n != 0 {
        return Err(ApiError::invalid("entry 0 must be of kind create"));
    }
    let (st, _) = AccountState::genesis(entry).map_err(|err| match err {
        ChainError::Suite => ApiError::new(ErrorCode::SuiteRejected),
        // S-10.3.1: every other genesis failure (including its signature) is a
        // malformed entry.
        ChainError::Unauthorized => ApiError::invalid("entry 0 is not signed by its first device"),
        other => chain_error(other),
    })?;
    if e.suite != 1 {
        return Err(ApiError::new(ErrorCode::SuiteRejected));
    }
    Ok((st, e))
}

/// Person form (Auth: ID token in the body).
pub async fn create_person(
    state: &AppState,
    id: VerifiedIdentity,
    entry: Vec<u8>,
    master_blob: Vec<u8>,
) -> ApiResult<[u8; 32]> {
    if master_blob.is_empty() || master_blob.len() > MAX_MASTER_BLOB {
        return Err(ApiError::invalid(format!(
            "master_blob must be 1..={MAX_MASTER_BLOB} bytes"
        )));
    }
    let (st_genesis, e) = decode_genesis(&entry)?;
    if st_genesis.machine_owner().is_some() {
        return Err(ApiError::invalid(
            "a person's entry 0 must not name a machine owner",
        ));
    }
    let account = st_genesis.account_id().0;
    let receipt = crate::idempotency::receipt();
    let st = state.clone();
    let first_device = match &e.body {
        ChainBody::Create(c) => c.device.device_id.0,
        _ => return Err(ApiError::invalid("entry 0 must be of kind create")),
    };
    run_write(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let idk = tables::identity::key(&id.issuer, &id.subject);
        if let Some(bound) = tables::identity::T.get(tx, &idk)? {
            let same = bound.account_id == account
                && tables::chain::T
                    .get(tx, &tables::chain::key(&account, 0))?
                    .is_some_and(|b| b == entry);
            if same {
                receipt.json(
                    tx,
                    &AccountCreateResponse {
                        account_id: AccountId(account),
                    },
                )?;
                return Ok(account); // idempotent
            }
            return Err(
                ApiError::invalid("identity already has an account").account_id(bound.account_id)
            );
        }
        if tables::account::T.exists(tx, &tables::account::key(&account))? {
            return Err(ApiError::invalid("account already exists"));
        }
        let prior_reset_ms = tables::identity_reset::T
            .get(tx, &idk)?
            .map(|r| r.effective_ms);
        let plan = st.cfg.plans.default.clone();
        let row = AccountRow {
            kind: AccountKind::Person,
            owner: None,
            issuer: id.issuer.clone(),
            subject: id.subject.clone(),
            email: id.email.clone().unwrap_or_default(),
            email_verified: id.email.is_some(),
            unverified_email: id.unverified_email.clone(),
            plan,
            created_ms: now,
            status: AccountStatus::Active,
            reset_requested_ms: None,
            reset_effective_ms: None,
            prior_reset_ms,
            master_blob: master_blob.clone(),
            master_blob_updated_ms: now,
            quota_override: None,
        };
        tables::account::T.put(tx, &tables::account::key(&account), &row)?;
        tables::identity::T.put(
            tx,
            &idk,
            &IdentityRow {
                account_id: account,
            },
        )?;
        tables::chain::T.put(tx, &tables::chain::key(&account, 0), &entry)?;
        st.chains.store(tx, &st_genesis)?;
        tables::device_signin::T.put(
            tx,
            &tables::device_signin::key(&account, &first_device),
            &DeviceSigninRow {
                last_id_token_ms: now,
            },
        )?;
        if let Some(email) = &id.email {
            tables::email_index::T.put(
                tx,
                &tables::email_index::key(&email.to_ascii_lowercase(), &account),
                &tables::Empty {},
            )?;
        }
        receipt.json(
            tx,
            &AccountCreateResponse {
                account_id: AccountId(account),
            },
        )?;
        Ok(account)
    })
    .await
}

/// Machine form (Auth: Session, primary-key holder of the owner; SI-9).
pub async fn create_machine(
    state: &AppState,
    ctx: &SessionCtx,
    entry: Vec<u8>,
) -> ApiResult<[u8; 32]> {
    let (st_genesis, _) = decode_genesis(&entry)?;
    let owner = ctx.account_id;
    if st_genesis.machine_owner() != Some(AccountId(owner)) {
        return Err(ApiError::invalid(
            "entry 0 must name the session account as machine owner",
        ));
    }
    let account = st_genesis.account_id().0;
    let receipt = crate::idempotency::receipt();
    let st = state.clone();
    let ctx = ctx.clone();
    run_write(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let owner_chain = require_primary_holder(&st.chains, tx, &ctx)?;
        if !owner_chain.machine_registered(&AccountId(account)) {
            return Err(ApiError::invalid(
                "the owner's chain does not register this machine account (or revoked it)",
            ));
        }
        if st_genesis
            .devices()
            .any(|d| owner_chain.device(&d.device_id).is_some())
        {
            return Err(ApiError::invalid("a service must use its own device keys"));
        }
        let ak = tables::account::key(&account);
        if let Some(existing) = tables::account::T.get(tx, &ak)? {
            let same = existing.owner == Some(owner)
                && tables::chain::T
                    .get(tx, &tables::chain::key(&account, 0))?
                    .is_some_and(|b| b == entry);
            return if same {
                receipt.json(
                    tx,
                    &AccountCreateResponse {
                        account_id: AccountId(account),
                    },
                )?;
                Ok(account)
            } else {
                Err(ApiError::invalid("account already exists"))
            };
        }
        let row = AccountRow {
            kind: AccountKind::Machine,
            owner: Some(owner),
            issuer: String::new(),
            subject: String::new(),
            email: String::new(),
            email_verified: false,
            unverified_email: None,
            plan: st.cfg.plans.default.clone(),
            created_ms: now,
            status: AccountStatus::Active,
            reset_requested_ms: None,
            reset_effective_ms: None,
            prior_reset_ms: None,
            master_blob: Vec::new(),
            master_blob_updated_ms: now,
            quota_override: None,
        };
        tables::account::T.put(tx, &ak, &row)?;
        tables::chain::T.put(tx, &tables::chain::key(&account, 0), &entry)?;
        st.chains.store(tx, &st_genesis)?;
        receipt.json(
            tx,
            &AccountCreateResponse {
                account_id: AccountId(account),
            },
        )?;
        Ok(account)
    })
    .await
}

// ---------------------------------------------------------------------------------------
// GET /v1/me (S-10.3.2)
// ---------------------------------------------------------------------------------------

pub async fn me(state: &AppState, ctx: &SessionCtx) -> ApiResult<Me> {
    let a = ctx.account_id;
    let row = run_read(state.meta.clone(), move |tx| {
        Ok::<_, ApiError>(tables::account::T.get(tx, &tables::account::key(&a))?)
    })
    .await?
    .ok_or_else(ApiError::unauthorized)?;
    let reset = match (row.reset_requested_ms, row.reset_effective_ms) {
        (Some(r), Some(e)) => Some(ResetInfo {
            requested_at: wire_time(r),
            effective_at: wire_time(e),
        }),
        _ => None,
    };
    Ok(Me {
        account_id: AccountId(a),
        issuer: row.issuer,
        subject: row.subject,
        email: row.email,
        plan: row.plan,
        created_at: wire_time(row.created_ms),
        reset,
        kind: match row.kind {
            AccountKind::Person => ApiAccountKind::Person,
            AccountKind::Machine => ApiAccountKind::Machine,
        },
        owner: row.owner.map(AccountId),
    })
}

// ---------------------------------------------------------------------------------------
// Chains (S-10.3.3, S-10.3.4, S-9.10.1)
// ---------------------------------------------------------------------------------------

/// `GET /v1/accounts/{id}/chain`: raw entries `n > after` (from 0 when absent), at most
/// 10,000, concatenated as a CBOR sequence.
pub async fn chain_get(
    state: &AppState,
    p: &Principal,
    account: [u8; 32],
    after: Option<u32>,
) -> ApiResult<Vec<u8>> {
    let p = p.clone();
    run_read(state.meta.clone(), move |tx| {
        if !tables::account::T.exists(tx, &tables::account::key(&account))? {
            return Err(ApiError::not_found());
        }
        match &p {
            Principal::Session { .. } | Principal::Link { .. } => {}
            Principal::IdToken { identity, .. } => {
                if bound_account(tx, identity)? != Some(account) {
                    let refused = ApiError::unauthorized();
                    // S-9.10.2: a device deletes its keys on this answer. `Reset` is final,
                    // unlike a pending reset, a suspension or a failed sign-in.
                    let reset = tables::account::T
                        .get(tx, &tables::account::key(&account))?
                        .is_some_and(|row| {
                            row.status == AccountStatus::Reset
                                && row.issuer == identity.issuer
                                && row.subject == identity.subject
                        });
                    return Err(if reset {
                        refused.kind(Problem::ACCOUNT_RESET)
                    } else {
                        refused
                    });
                }
            }
            Principal::Public { .. } => return Err(ApiError::unauthorized()),
        }
        let start = match after {
            None => 0u32,
            Some(a) => match a.checked_add(1) {
                Some(s) => s,
                None => return Ok(Vec::new()),
            },
        };
        let from = tables::chain::key(&account, start);
        let prefix = tables::chain::prefix1(&account);
        let mut buf = Vec::new();
        let r = KeyRange::prefix(&prefix, &mut buf)
            .with_start(std::ops::Bound::Included(from.as_slice()));
        // DOS-1: at most MAX_CHAIN_READ entries or MAX_CHAIN_RESPONSE bytes (at least
        // one entry); the client repeats with `after`.
        let mut out = Vec::new();
        let mut cursor: Option<Vec<u8>> = None;
        let mut taken = 0usize;
        loop {
            let rr = match &cursor {
                Some(c) => r.with_start(std::ops::Bound::Excluded(c.as_slice())),
                None => r,
            };
            let want = (MAX_CHAIN_READ - taken).min(256);
            let rows = tables::chain::T.scan(tx, rr, want, Dir::Asc)?;
            let n = rows.len();
            for (k, v) in rows {
                if !out.is_empty() && out.len() + v.len() > MAX_CHAIN_RESPONSE {
                    return Ok(out);
                }
                out.extend_from_slice(&v);
                taken += 1;
                cursor = Some(k);
            }
            if n < want || taken >= MAX_CHAIN_READ {
                return Ok(out);
            }
        }
    })
    .await
}

/// How an append is authorized (S-9.10.1 step 2).
enum Appender {
    Session(SessionCtx),
    IdToken(VerifiedIdentity),
}

/// `POST /v1/accounts/{id}/chain` (S-9.10.1).
pub async fn chain_append(
    state: &AppState,
    p: &Principal,
    account: [u8; 32],
    entry_bytes: Vec<u8>,
) -> ApiResult<ChainAppendResponse> {
    // Step 1: canonical decoding.
    let entry: ChainEntry = fsync_proto::from_slice(&entry_bytes)
        .map_err(|d| ApiError::invalid(format!("chain entry: {d}")))?;
    let who = match p {
        Principal::Session { session, .. } => Appender::Session(session.clone()),
        Principal::IdToken { identity, .. } => Appender::IdToken(identity.clone()),
        _ => return Err(ApiError::unauthorized()),
    };
    let st = state.clone();
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            let now = st.now_ms();
            let acct = tables::account::T
                .get(tx, &tables::account::key(&account))?
                .ok_or_else(ApiError::not_found)?;
            let chain = st
                .chains
                .load(tx, &account)?
                .ok_or_else(|| ApiError::internal("account without chain"))?;
            // Step 2: authorization.
            match &who {
                Appender::Session(s) => {
                    if s.account_id != account {
                        return Err(ApiError::unauthorized());
                    }
                }
                Appender::IdToken(id) => {
                    if bound_account(tx, id)? != Some(account) {
                        return Err(ApiError::unauthorized());
                    }
                    let allowed = match (&entry.body, entry.signer) {
                        // (a) self-enrollment: no grants, signed by the new device itself.
                        (ChainBody::EnrollDevice(b), Signer::Device(d)) => {
                            b.grants.is_empty() && d == b.device.device_id
                        }
                        // (b) recovery: enroll-device signed by the master key.
                        (ChainBody::EnrollDevice(_), Signer::Master) => true,
                        // (c) the self-enrolled device's own add-key, right after (a).
                        (ChainBody::AddKey(_), Signer::Device(d)) => entry
                            .n
                            .checked_sub(1)
                            .and_then(|prev| chain.entry(prev))
                            .is_some_and(|s| s.self_enrollment && s.enrolled == Some(d)),
                        _ => false,
                    };
                    if !allowed {
                        return Err(ApiError::unauthorized().detail(
                        "an ID token may append only a self-enrollment, its add-key, or a recovery",
                    ));
                    }
                }
            }
            if acct.status != AccountStatus::Active {
                return Err(ApiError::unauthorized());
            }
            // Step 3: position, with byte-identical re-sends idempotent.
            if entry.n != chain.len() || entry.prev.0 != chain.head_hash().0 {
                if let Some(stored) =
                    tables::chain::T.get(tx, &tables::chain::key(&account, entry.n))?
                    && stored == entry_bytes
                {
                    let resp = ChainAppendResponse {
                        n: entry.n,
                        hash: ids::chain_entry_hash(&stored),
                    };
                    receipt.json(tx, &resp)?;
                    return Ok((resp, Vec::new()));
                }
                return Err(ApiError::new(ErrorCode::ChainConflict));
            }
            // Step 4: verification through the shared state machine.
            super::plaintext::check_external_entry(&chain, &entry)?;
            let mut next = (*chain).clone();
            let applied = next.apply(&entry_bytes).map_err(chain_error)?;
            // Step 5: store and side effects.
            tables::chain::T.put(tx, &tables::chain::key(&account, applied.n), &entry_bytes)?;
            st.chains.store(tx, &next)?;
            let mut effects = Vec::new();
            match &applied.body {
                ChainBody::EnrollDevice(b) => {
                    let dev = b.device.device_id.0;
                    // Spec 7.9. Never turn a scoped service into its owner's device,
                    // or enroll an owner's device in the service after creation.
                    let mut related = st_chain_machines(&st.chains, tx, &account)?;
                    related.extend(acct.owner);
                    for other in related {
                        if st
                            .chains
                            .load(tx, &other)?
                            .is_some_and(|c| c.device(&b.device.device_id).is_some())
                        {
                            return Err(ApiError::invalid(
                                "a service must use its own device keys",
                            ));
                        }
                    }
                    approve_enrollments(tx, &account, &dev, now)?;
                    if matches!(who, Appender::IdToken(_)) {
                        tables::device_signin::T.put(
                            tx,
                            &tables::device_signin::key(&account, &dev),
                            &DeviceSigninRow {
                                last_id_token_ms: now,
                            },
                        )?;
                    }
                }
                ChainBody::GrantKey(b) if b.key_id == next.primary_key_id() => {
                    // An already enrolled readable-only device can ask its
                    // primary device to approve a vault upgrade in place.
                    approve_enrollments(tx, &account, &b.device_id.0, now)?;
                }
                ChainBody::RemoveDevice(b) => {
                    let dev = b.device_id.0;
                    delete_sessions_of(tx, &account, Some(&dev))?;
                    effects.push(Effect::Kill(KillSelector::Device(account, dev)));
                }
                ChainBody::RegisterMachine(b) => {
                    // A registration normally precedes the account's creation.
                    // If it already exists, only its actual owner can register it.
                    if let Some(row) =
                        tables::account::T.get(tx, &tables::account::key(&b.account_id.0))?
                        && (row.kind != AccountKind::Machine || row.owner != Some(account))
                    {
                        return Err(ApiError::invalid("not this account's service"));
                    }
                }
                ChainBody::RevokeMachine(b) => {
                    let m = b.account_id.0;
                    // Only the service's own signed genesis binds its owner.
                    if owned_machine(tx, &account, &m)? {
                        delete_sessions_of(tx, &m, None)?;
                        effects.push(Effect::Kill(KillSelector::Account(m)));
                    }
                }
                _ => {}
            }
            // Spec 14.2: which keys the account's devices hold may have changed (add-key,
            // grant-key, rotate-key, ...); its realtime connections re-authorize their
            // subscriptions (AUTHZ-2).
            effects.push(Effect::Reauth(KillSelector::Account(account)));
            let response = ChainAppendResponse {
                n: applied.n,
                hash: EntryHash(applied.hash.0),
            };
            receipt.json(tx, &response)?;
            Ok((response, effects))
        })
        .await
}

fn approve_enrollments(
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    device: &[u8; 16],
    now: Ms,
) -> ApiResult<()> {
    let prefix = tables::enrollment_by_account::prefix1(account);
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let keys = tables::enrollment_by_account::T.scan_keys(tx, r, 1000, Dir::Asc)?;
        for k in &keys {
            let id = tables::enrollment_by_account::decode_key(k)?.enrollment_id;
            let ek = tables::enrollment::key(&id);
            if let Some(mut e) = tables::enrollment::T.get(tx, &ek)?
                && e.device_id == *device
                && e.status == "pending"
                && e.expires_ms > now
            {
                e.status = "approved".into();
                tables::enrollment::T.put(tx, &ek, &e)?;
            }
        }
        if keys.len() < 1000 {
            return Ok(());
        }
        after = keys.last().cloned();
    }
}

// ---------------------------------------------------------------------------------------
// Enrollments (S-10.3.5 to S-10.3.8)
// ---------------------------------------------------------------------------------------

fn key_choice_str(k: KeyChoice) -> &'static str {
    match k {
        KeyChoice::Own => "own",
        KeyChoice::Primary => "primary",
    }
}

fn enrollment_view(id: &str, e: &EnrollmentRow) -> ApiResult<Enrollment> {
    Ok(Enrollment {
        enrollment_id: id.to_string(),
        device_id: DeviceId(e.device_id),
        dkem_public: B64(e.dkem_public.clone()),
        dsig_public: B64(e.dsig_public.clone()),
        client_id: e.client_id.clone(),
        namespace: e.namespace.clone(),
        requested_key: if e.requested_key == "primary" {
            KeyChoice::Primary
        } else {
            KeyChoice::Own
        },
        device_label: e.device_label.clone(),
        code: e.code.clone(),
        status: match e.status.as_str() {
            "approved" => EnrollmentStatus::Approved,
            "declined" => EnrollmentStatus::Declined,
            "pending" => EnrollmentStatus::Pending,
            other => return Err(ApiError::internal(format!("enrollment status {other}"))),
        },
        created_at: wire_time(e.created_ms),
        expires_at: wire_time(e.expires_ms),
        account_id: Some(AccountId(e.account_id)),
    })
}

/// `POST /v1/enrollments` (S-10.3.5).
pub async fn enrollment_create(
    state: &AppState,
    id: VerifiedIdentity,
    req: EnrollmentCreateRequest,
) -> ApiResult<EnrollmentCreateResponse> {
    state
        .limits()
        .check(
            &format!("enroll:{}|{}", id.issuer, id.subject),
            crate::ratelimit::enrollment_rate(),
        )
        .await?;
    if KemPublicKey::from_bytes(&req.dkem_public.0).is_err()
        || SigPublicKey::from_bytes(&req.dsig_public.0).is_err()
    {
        return Err(ApiError::invalid("dkem_public / dsig_public do not parse"));
    }
    if ids::device_id(&req.dsig_public.0, &req.dkem_public.0) != req.device_id {
        return Err(ApiError::invalid(
            "device_id is not derived from the device keys (encoding.md E-4)",
        ));
    }
    if !is_valid_namespace(&req.namespace) {
        return Err(ApiError::invalid(
            "namespace is not a valid reverse-DNS name",
        ));
    }
    // Spec 4.2 preselection relies on the application's identity (spec 14.2: "its OAuth
    // client ID and namespace"): the claimed client_id must be one the ID token was
    // issued to (SPEC-3, implementation note server-review-1).
    if !id.issued_to(&req.client_id) {
        return Err(ApiError::invalid(
            "client_id is not an audience of the ID token",
        ));
    }
    let enrollment_id = sids::mint_id(IdPrefix::Enrollment)?;
    let code = sids::enrollment_code()?;
    let st = state.clone();
    let eid = enrollment_id;
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            let now = st.now_ms();
            let (account, _) = bound_active(tx, &id)?;
            let chain = st
                .chains
                .load(tx, &account)?
                .ok_or_else(ApiError::not_found)?;
            if chain.device_current(&req.device_id) {
                let upgrade = req.requested_key == KeyChoice::Primary
                    && !chain.is_primary_holder(&req.device_id)
                    && !chain.plaintext_issuer(&req.device_id)
                    && chain
                        .keys()
                        .any(|k| k.plaintext_only() && chain.holds_key(&req.device_id, &k.key_id));
                if !upgrade {
                    return Err(ApiError::invalid("the device is already enrolled"));
                }
            }
            let expires_ms = now + ENROLLMENT_TTL_MS;
            let row = EnrollmentRow {
                account_id: account,
                device_id: req.device_id.0,
                dkem_public: req.dkem_public.0.clone(),
                dsig_public: req.dsig_public.0.clone(),
                client_id: req.client_id.clone(),
                namespace: req.namespace.clone(),
                requested_key: key_choice_str(req.requested_key).to_string(),
                device_label: req.device_label.clone(),
                code: code.clone(),
                status: "pending".into(),
                created_ms: now,
                expires_ms,
            };
            tables::enrollment::T.put(tx, &tables::enrollment::key(&eid), &row)?;
            tables::enrollment_by_account::T.put(
                tx,
                &tables::enrollment_by_account::key(&account, &eid),
                &tables::Empty {},
            )?;
            let response = EnrollmentCreateResponse {
                enrollment_id: eid.clone(),
                code: code.clone(),
                expires_at: wire_time(expires_ms),
                account_id: Some(AccountId(account)),
            };
            receipt.json(tx, &response)?;
            Ok::<_, ApiError>((
                response,
                vec![Effect::notify(
                    account,
                    NotifyKind::EnrollmentRequested,
                    eid.clone(),
                )],
            ))
        })
        .await
}

/// `GET /v1/enrollments` (S-10.3.6): unexpired enrollments of the account, any status,
/// by `enrollment_id`.
pub async fn enrollment_list(
    state: &AppState,
    ctx: &SessionCtx,
    page: Pagination,
) -> ApiResult<Page<Enrollment>> {
    let st = state.clone();
    let a = ctx.account_id;
    run_read(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let prefix = tables::enrollment_by_account::prefix1(&a);
        let mut cursor = page
            .after
            .as_ref()
            .map(|after| tables::enrollment_by_account::key(&a, after));
        let mut items = Vec::new();
        while items.len() <= page.limit {
            let mut buf = Vec::new();
            let mut r = KeyRange::prefix(&prefix, &mut buf);
            if let Some(c) = &cursor {
                r = r.with_start(std::ops::Bound::Excluded(c.as_slice()));
            }
            let keys = tables::enrollment_by_account::T.scan_keys(tx, r, 1000, Dir::Asc)?;
            for k in &keys {
                let id = tables::enrollment_by_account::decode_key(k)?.enrollment_id;
                if let Some(e) = tables::enrollment::T
                    .get(tx, &tables::enrollment::key(&id))?
                    .filter(|e| e.expires_ms > now)
                {
                    items.push((id.clone(), enrollment_view(&id, &e)?));
                    if items.len() > page.limit {
                        break;
                    }
                }
            }
            if keys.len() < 1000 {
                break;
            }
            cursor = keys.last().cloned();
        }
        Ok(page.page(items))
    })
    .await
}

/// `GET /v1/enrollments/{id}` (S-10.3.7): the identity's own, unexpired enrollment.
pub async fn enrollment_get(
    state: &AppState,
    id: &VerifiedIdentity,
    eid: String,
) -> ApiResult<Enrollment> {
    let st = state.clone();
    let id = id.clone();
    run_read(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let account = bound_account(tx, &id)?.ok_or_else(ApiError::not_found)?;
        let e = tables::enrollment::T
            .get(tx, &tables::enrollment::key(&eid))?
            .filter(|e| e.account_id == account && e.expires_ms > now)
            .ok_or_else(ApiError::not_found)?;
        enrollment_view(&eid, &e)
    })
    .await
}

/// `DELETE /v1/enrollments/{id}` (S-10.3.8).
pub async fn enrollment_decline(state: &AppState, ctx: &SessionCtx, eid: String) -> ApiResult<()> {
    let st = state.clone();
    let ctx = ctx.clone();
    let receipt = crate::idempotency::receipt();
    run_write(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        ctx.require_current(&st, tx, now)?;
        let k = tables::enrollment::key(&eid);
        let request = tables::enrollment::T.get(tx, &k)?;
        // Only the requesting session can withdraw its own in-place upgrade.
        // All other declines retain the existing primary-holder requirement.
        let own_upgrade = request.as_ref().is_some_and(|e| {
            e.account_id == ctx.account_id
                && e.device_id == ctx.device_id
                && e.requested_key == "primary"
        }) && st.chains.load(tx, &ctx.account_id)?.is_some_and(|c| {
            let id = DeviceId(ctx.device_id);
            c.device_current(&id)
                && !c.plaintext_issuer(&id)
                && c.keys()
                    .any(|k| k.plaintext_only() && c.holds_key(&id, &k.key_id))
        });
        if !own_upgrade {
            require_primary_holder(&st.chains, tx, &ctx)?;
        }
        let mut e = request
            .filter(|e| e.account_id == ctx.account_id && e.expires_ms > now)
            .ok_or_else(ApiError::not_found)?;
        match e.status.as_str() {
            "declined" => {}
            "pending" => {
                e.status = "declined".into();
                tables::enrollment::T.put(tx, &k, &e)?;
            }
            _ => return Err(ApiError::not_found()),
        }
        receipt.empty(tx, 204)?;
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------
// Master blob (S-10.3.9, S-10.3.10)
// ---------------------------------------------------------------------------------------

/// `POST /v1/recovery/master-blob`: notifies the account's devices and its email.
pub async fn recovery_blob(state: &AppState, id: &VerifiedIdentity) -> ApiResult<MasterBlob> {
    let id2 = id.clone();
    let (account, row) = run_read(state.meta.clone(), move |tx| bound_active(tx, &id2)).await?;
    state
        .limits()
        .check(
            &format!("mb:{}", hex::encode(account)),
            crate::ratelimit::master_blob_rate(),
        )
        .await?;
    let now = state.now_ms();
    let mut effects = vec![Effect::notify(
        account,
        NotifyKind::MasterBlobFetched,
        hex::encode(account),
    )];
    if let Some(to) = verified_email(&row) {
        let at = crate::ids::format_time(now);
        effects.push(Effect::Mail(messages::master_blob_fetched(&to, &at)));
    }
    let response = MasterBlob {
        blob: B64(row.master_blob),
        updated_at: wire_time(row.master_blob_updated_ms),
        account_id: Some(AccountId(account)),
    };
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            receipt.json(tx, &response)?;
            Ok((response.clone(), effects.clone()))
        })
        .await
}

/// `PUT /v1/me/master-blob` (primary-key holder).
pub async fn put_blob(state: &AppState, ctx: &SessionCtx, blob: Vec<u8>) -> ApiResult<()> {
    if blob.is_empty() || blob.len() > MAX_MASTER_BLOB {
        return Err(ApiError::invalid(format!(
            "blob must be 1..={MAX_MASTER_BLOB} bytes"
        )));
    }
    let st = state.clone();
    let ctx = ctx.clone();
    run_write(state.meta.clone(), move |tx| {
        require_primary_holder(&st.chains, tx, &ctx)?;
        let k = tables::account::key(&ctx.account_id);
        let mut row = tables::account::T
            .get(tx, &k)?
            .ok_or_else(ApiError::unauthorized)?;
        row.master_blob = blob.clone();
        row.master_blob_updated_ms = st.now_ms();
        tables::account::T.put(tx, &k, &row)?;
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------
// Reset (S-9.10.2, S-10.3.11, S-10.3.12)
// ---------------------------------------------------------------------------------------

fn reset_notices(account: [u8; 32], row: &AccountRow, effective: Ms) -> Vec<Effect> {
    let mut effects = vec![Effect::notify(
        account,
        NotifyKind::ResetStarted,
        hex::encode(account),
    )];
    if let Some(to) = verified_email(row) {
        effects.push(Effect::Mail(messages::reset_started(
            &to,
            &crate::ids::format_time(effective),
        )));
    }
    effects
}

/// Restore access only for a suspended account. The caller must save the row
/// in the same transaction and dispatch the returned effects after commit.
/// A suspended owner could not sign in to cancel a reset. Give them the full
/// cancellation window again, without changing when the request was made.
pub fn restore_suspended(account: [u8; 32], row: &mut AccountRow, now: Ms) -> Option<Vec<Effect>> {
    if row.status != AccountStatus::Suspended {
        return None;
    }
    row.status = AccountStatus::Active;
    let Some(old) = row.reset_effective_ms else {
        return Some(Vec::new());
    };
    let effective = old.max(now.saturating_add(RESET_DELAY_MS));
    row.reset_effective_ms = Some(effective);
    Some(reset_notices(account, row, effective))
}

/// `POST /v1/me/reset`: idempotent while pending.
pub async fn reset_start(state: &AppState, id: &VerifiedIdentity) -> ApiResult<ResetResponse> {
    let st = state.clone();
    let id2 = id.clone();
    let (account, _) = run_read(state.meta.clone(), move |tx| bound_active(tx, &id2)).await?;
    state
        .limits()
        .check(
            &format!("reset:{}", hex::encode(account)),
            crate::ratelimit::reset_rate(),
        )
        .await?;
    let id2 = id.clone();
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            let now = st.now_ms();
            let (a, mut row) = bound_active(tx, &id2)?;
            if a != account {
                return Err(ApiError::not_found());
            }
            if let (Some(r), Some(e)) = (row.reset_requested_ms, row.reset_effective_ms) {
                let response = ResetResponse {
                    requested_at: wire_time(r),
                    effective_at: wire_time(e),
                };
                receipt.json(tx, &response)?;
                return Ok((response, vec![]));
            }
            let effective = now.saturating_add(RESET_DELAY_MS);
            row.reset_requested_ms = Some(now);
            row.reset_effective_ms = Some(effective);
            tables::account::T.put(tx, &tables::account::key(&account), &row)?;
            let effects = reset_notices(account, &row, effective);
            let response = ResetResponse {
                requested_at: wire_time(now),
                effective_at: wire_time(effective),
            };
            receipt.json(tx, &response)?;
            Ok((response, effects))
        })
        .await
}

/// `DELETE /v1/me/reset` (primary-key holder): 204 also when none is pending. Every device
/// is told to read `/v1/me` again, with the notification that installed clients know.
pub async fn reset_cancel(state: &AppState, ctx: &SessionCtx) -> ApiResult<()> {
    let st = state.clone();
    let ctx = ctx.clone();
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            require_primary_holder(&st.chains, tx, &ctx)?;
            let k = tables::account::key(&ctx.account_id);
            let mut row = tables::account::T
                .get(tx, &k)?
                .ok_or_else(ApiError::unauthorized)?;
            receipt.empty(tx, 204)?;
            if row.reset_effective_ms.is_none() {
                return Ok::<_, ApiError>(((), vec![]));
            }
            row.reset_requested_ms = None;
            row.reset_effective_ms = None;
            tables::account::T.put(tx, &k, &row)?;
            let mut effects = vec![Effect::notify(
                ctx.account_id,
                NotifyKind::ResetStarted,
                hex::encode(ctx.account_id),
            )];
            if let Some(to) = verified_email(&row) {
                effects.push(Effect::Mail(messages::reset_cancelled(&to)));
            }
            Ok(((), effects))
        })
        .await
}

/// Applies a due reset to one account (one transaction). Returns the effects.
fn apply_reset(
    chains: &ChainCache,
    tx: &mut (impl WriteTx + ?Sized),
    account: &[u8; 32],
    now: Ms,
) -> ApiResult<Option<Vec<Effect>>> {
    let k = tables::account::key(account);
    let Some(mut row) = tables::account::T.get(tx, &k)? else {
        return Ok(None);
    };
    let due =
        row.status == AccountStatus::Active && row.reset_effective_ms.is_some_and(|e| e <= now);
    if !due {
        return Ok(None);
    }
    let effective = row.reset_effective_ms.unwrap_or(now);
    let idk = tables::identity::key(&row.issuer, &row.subject);
    if tables::identity::T
        .get(tx, &idk)?
        .is_some_and(|i| i.account_id == *account)
    {
        tables::identity::T.delete(tx, &idk)?;
    }
    tables::identity_reset::T.put(
        tx,
        &idk,
        &IdentityResetRow {
            effective_ms: effective,
        },
    )?;
    if row.email_verified && !row.email.is_empty() {
        tables::email_index::T.delete(
            tx,
            &tables::email_index::key(&row.email.to_ascii_lowercase(), account),
        )?;
    }
    row.status = AccountStatus::Reset;
    tables::account::T.put(tx, &k, &row)?;
    delete_sessions_of(tx, account, None)?;
    let mut effects = vec![Effect::Kill(KillSelector::Account(*account))];
    // Spec 14.2: the owner's machines open sessions only while their owner is active
    // (`machine_ok`), so their sessions and connections end with the reset (AUTHZ-3).
    let machines: Vec<[u8; 32]> = st_chain_machines(chains, tx, account)?;
    for m in machines {
        delete_sessions_of(tx, &m, None)?;
        effects.push(Effect::Kill(KillSelector::Account(m)));
    }
    // Pending enrollments.
    let prefix = tables::enrollment_by_account::prefix1(account);
    loop {
        let mut buf = Vec::new();
        let keys = tables::enrollment_by_account::T.scan_keys(
            tx,
            KeyRange::prefix(&prefix, &mut buf),
            1000,
            Dir::Asc,
        )?;
        for kk in &keys {
            let id = tables::enrollment_by_account::decode_key(kk)?.enrollment_id;
            tables::enrollment::T.delete(tx, &tables::enrollment::key(&id))?;
            tables::enrollment_by_account::T.delete(tx, kk)?;
        }
        if keys.len() < 1000 {
            break;
        }
    }
    Ok(Some(effects))
}

fn owned_machine(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    machine: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(tables::account::T
        .get(tx, &tables::account::key(machine))?
        .is_some_and(|a| a.kind == AccountKind::Machine && a.owner.as_ref() == Some(owner)))
}

/// Existing services of this owner. A registration on its own is not proof
/// of ownership and does not justify terminating sessions during a reset.
fn st_chain_machines(
    chains: &ChainCache,
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
) -> Result<Vec<[u8; 32]>, StoreError> {
    let mut machines = Vec::new();
    if let Some(chain) = chains.load(tx, owner)? {
        for (m, _) in chain.machines() {
            if owned_machine(tx, owner, &m.0)? {
                machines.push(m.0);
            }
        }
    }
    Ok(machines)
}

/// The `Resets` worker (S-12.1, S-9.10.2): due resets take effect; 30 days later the
/// account's spaces are marked deleted (purged 30 days after that, SI-34).
pub async fn run_resets(state: &AppState) -> ApiResult<u64> {
    use crate::store::{Table, deadlines};
    let accounts = tables::account::T;
    deadlines::backfill(&state.meta, accounts).await?;
    let now = state.now_ms();
    deadlines::visit(&state.meta, accounts, now, |entry| async move {
        let mut done = 0;
        let account = tables::account::decode_key(&entry.row)?.account_id;
        let st = state.clone();
        let index = entry.index.clone();
        let (reset, delete_spaces) = state
            .write_effects(move |tx| {
                let row = accounts
                    .get(tx, &entry.row)?
                    .filter(|row| accounts.due(row) == Some(entry.deadline));
                if row
                    .as_ref()
                    .is_some_and(|row| row.status == AccountStatus::Reset)
                {
                    // The multi-transaction deletion must finish before
                    // removing this entry. A stopped worker resumes here.
                    return Ok::<_, ApiError>(((false, true), vec![]));
                }
                tx.delete(Table::Due, &index)?;
                if row.is_none() {
                    return Ok(((false, false), vec![]));
                }
                // Changing status schedules the second deadline atomically.
                let effects = apply_reset(&st.chains, tx, &account, now)?;
                Ok(((effects.is_some(), false), effects.unwrap_or_default()))
            })
            .await?;
        done += u64::from(reset);
        if delete_spaces {
            done += delete_owned_spaces(state, account).await?;
            run_write(state.meta.clone(), move |tx| {
                tx.delete(Table::Due, &entry.index)
            })
            .await?;
        }
        Ok(done)
    })
    .await
}

/// Marks every active space owned by a reset account deleted (with its descendants),
/// under the sequencers of all spaces involved. Returns how many spaces changed.
async fn delete_owned_spaces(state: &AppState, account: [u8; 32]) -> ApiResult<u64> {
    const PAGE: usize = 64;
    let mut after: Option<Vec<u8>> = None;
    let mut n = 0u64;
    loop {
        let start = after.take();
        let rows = run_read(state.meta.clone(), move |tx| {
            let prefix = tables::space_by_owner::prefix1(&account);
            let mut buf = Vec::new();
            let mut range = KeyRange::prefix(&prefix, &mut buf);
            if let Some(k) = &start {
                range = range.with_start(std::ops::Bound::Excluded(k));
            }
            tables::space_by_owner::T.scan_keys(tx, range, PAGE, Dir::Asc)
        })
        .await?;
        let full = rows.len() == PAGE;
        after = rows.last().cloned();
        for k in rows {
            let root = tables::space_by_owner::decode_key(&k)?.space_id;
            let Some(tree) = run_read(state.meta.clone(), move |tx| {
                if !tables::space::T
                    .get(tx, &tables::space::key(&root))?
                    .is_some_and(|r| r.status == "active" && r.owner == account)
                {
                    return Ok::<_, ApiError>(None);
                }
                Ok(Some(space_tree(tx, root)?))
            })
            .await?
            else {
                continue;
            };
            let guard = state.hub.lock_spaces(&tree).await;
            let now = state.now_ms();
            n += state
                .write_effects_locked(guard, move |tx| {
                    let changed = mark_space_tree_deleted(tx, root, now)?;
                    let count = changed.len() as u64;
                    let effects = changed
                        .into_iter()
                        .map(|s| Effect::Space(s, SpaceEvent::Deleted))
                        .collect();
                    Ok::<_, ApiError>((count, effects))
                })
                .await?;
        }
        if !full {
            return Ok(n);
        }
    }
}
