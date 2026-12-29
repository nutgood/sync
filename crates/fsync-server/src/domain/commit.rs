//! Batch commit (server.md S-9.2; spec 6.4, 10.4 step 3, 11.4, 7.9, 6.7).
//!
//! [`commit_batch_tx`] is the one implementation of the S-9.2 steps, shared by
//! `POST /v1/spaces/{id}/log` ([`append`]), realtime `APPEND`, the batches of a
//! `KeyringAppend` (S-9.3 step 9) and `testing::commit_batch` ([`commit_batch_in_process`],
//! S-16.1). The caller holds the space's sequencer (S-2.3) and runs it inside one
//! `run_write`; effects are published after the commit, before the sequencer is released.

pub(crate) mod compact;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};

use bytes::Bytes;
use fsync_proto::ErrorCode;
use fsync_proto::api::LogAppendResponse;
use fsync_proto::ids::{AccountId, DeviceId, Head, MemberId, SpaceId};
use fsync_proto::keyring::state::{CurrentDevices, KeyringState, SignerError, SignerLookup};
use fsync_proto::log::{
    Batch, BatchError, LogCheckError, MAX_BATCH_BYTES, check_device_seq, check_epoch,
    check_keyring_current, check_seen, log_head, verify_batch_static,
};
use fsync_proto::op::OpKind;
use fsync_proto::plain::server_view;

use crate::auth::{Principal, SessionCtx};
use crate::clock::Ms;
use crate::domain::manifests::{check_manifest_ref, ref_manifest, unref_manifest};
use crate::domain::quota::{BatchQuota, TREE_DELETE_CT_LEN, batch_quota, record_batch_quota};
use crate::domain::refs::{self, NewVersion};
use crate::domain::retention::{is_versions_none, prune_node_versions_none, space_retention};
use crate::domain::state::{Need, authorize_space};
pub use crate::domain::truncation::record_position;
use crate::error::{ApiError, ApiResult};
use crate::hub::{NotifyKind, SpaceEvent};
use crate::state::{AppState, Effect};
use crate::store::tables::{self, AccountKind, DevbatchRow, DevseqRow, LogHeadRow, LogRow};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, WriteTx};
use crate::workers::Worker;

/// The caller of a commit (S-9.2 step 3: always a session, possibly synthetic, S-16.1).
#[derive(Clone, Debug)]
pub struct Caller {
    pub principal: Principal,
}

impl Caller {
    /// A session principal.
    pub fn session(ip: IpAddr, session: SessionCtx) -> Caller {
        Caller {
            principal: Principal::Session { ip, session },
        }
    }

    /// The session (always present by construction).
    pub fn ctx(&self) -> ApiResult<&SessionCtx> {
        match &self.principal {
            Principal::Session { session, .. } => Ok(session),
            _ => Err(ApiError::unauthorized()),
        }
    }
}

/// Committed records `(seq, head, raw batch)` per space, in commit order.
pub type RecordsBySpace = BTreeMap<[u8; 16], Vec<(u64, [u8; 32], Bytes)>>;

/// Post-commit effects accumulated over one transaction (S-2.3).
#[derive(Debug, Default)]
pub struct CommitEffects {
    /// Committed records per space, in commit order.
    pub batches: RecordsBySpace,
    /// Notifications (`checkpoint_objection`).
    pub notifies: Vec<Effect>,
    /// A manifest drop was queued.
    pub kick_drops: bool,
}

impl CommitEffects {
    /// The effects in S-9.3 step 11 order for spaces without keyring events.
    pub fn into_effects(self) -> Vec<Effect> {
        let mut out: Vec<Effect> = self
            .batches
            .into_iter()
            .map(|(s, records)| Effect::Space(s, SpaceEvent::Batches { records }))
            .collect();
        out.extend(self.notifies);
        if self.kick_drops {
            out.push(Effect::Kick(Worker::ManifestDrops));
        }
        out
    }
}

/// Where `versions: none` pruning runs (S-9.2 step 12): at once, or deferred to the end
/// of a `KeyringAppend` (S-9.3 step 9, SI-50).
pub enum Pruning<'a> {
    Now,
    /// Owner-requested deletion of the versions under new tombstones.
    Discard,
    Deferred(&'a mut BTreeMap<[u8; 16], BTreeSet<[u8; 32]>>),
}

/// Each target has one sealed marker and at most one tree deletion and
/// one tombstone. The encrypted bodies fit in the smallest padding bucket
/// (parents are outside the ciphertext). Never grant free oversized writes.
fn check_discard(batch: &Batch, session: &SessionCtx) -> ApiResult<()> {
    if session.kind != AccountKind::Person || batch.device_id.0 != session.device_id {
        return Err(ApiError::new(ErrorCode::NotAdmin));
    }
    let mut nodes = BTreeMap::new();
    if batch.ops.is_empty() || batch.ops.len() > 3 * 64 {
        return Err(ApiError::invalid("expected 1..=64 trash targets"));
    }
    for op in &batch.ops {
        if op.ct.0.len() != TREE_DELETE_CT_LEN {
            return Err(ApiError::invalid("unexpected trash operation size"));
        }
        let bit = match op.kind() {
            OpKind::Meta => 1u8,
            OpKind::Tree => 2,
            OpKind::Tombstone => 4,
            _ => return Err(ApiError::invalid("unexpected operation in trash batch")),
        };
        let seen = nodes.entry(op.node_tag.0).or_insert(0);
        if *seen & bit != 0 {
            return Err(ApiError::invalid("duplicate trash operation"));
        }
        *seen |= bit;
    }
    if nodes.len() > 64 || nodes.values().any(|mask| mask & 1 == 0) {
        return Err(ApiError::invalid("one marker required per trash target"));
    }
    Ok(())
}

/// A committed (or replayed) batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed {
    pub space: [u8; 16],
    pub seq: u64,
    pub head: [u8; 32],
    /// An idempotent replay (SI-16): nothing was written.
    pub replay: bool,
    /// An inline receipt skips the summary read that normally requests this.
    inventory_at: Option<u64>,
}

/// Server codes of proto's shared spec 6.4 checks (S-9.2 steps 7-10).
fn map_log_check(e: LogCheckError) -> ApiError {
    match e {
        LogCheckError::StaleKeyring { expected } => {
            ApiError::new(ErrorCode::StaleKeyring).keyring_n(expected)
        }
        LogCheckError::DeviceSeq { last } => ApiError::new(ErrorCode::BadDeviceSeq).seq(last),
        LogCheckError::Epoch => ApiError::invalid("every op must use the newest epoch (spec 4.4)"),
        LogCheckError::SeenHead => {
            ApiError::invalid("seen_seq/seen_head do not name a position of the log (spec 6.4)")
        }
        other => ApiError::invalid(format!("batch: {other}")),
    }
}

fn map_batch_error(e: BatchError) -> ApiError {
    match e {
        BatchError::TooLarge => ApiError::new(ErrorCode::BatchTooLarge),
        BatchError::Suite => ApiError::new(ErrorCode::SuiteRejected),
        BatchError::BadSignature => ApiError::unauthorized().detail("bad batch signature"),
        BatchError::Signer(SignerError::KeyNotHeld) => ApiError::new(ErrorCode::KeyNotHeld)
            .detail("batch device does not hold the account key the membership names"),
        BatchError::Signer(s) => ApiError::unauthorized().detail(format!("batch signer: {s}")),
        BatchError::NotWriter => ApiError::new(ErrorCode::NotWriter),
        BatchError::KeyringAhead { keyring_len } => ApiError::invalid(format!(
            "batch keyring_len {keyring_len} is beyond the keyring"
        )),
        BatchError::WrongSpace => ApiError::invalid("batch names another space"),
        BatchError::Malformed(d) => ApiError::invalid(format!("batch: {d}")),
    }
}

/// `ceil((expires - now) / 1000)`, at least 1.
pub fn retry_secs(expires_ms: Ms, now: Ms) -> u64 {
    let d = (expires_ms - now).max(1);
    u64::try_from((d + 999) / 1000).unwrap_or(1).max(1)
}

/// S-9.2 step 5 / S-9.3 step 4: a live lease held by another device → `lease_held`.
/// Returns the live lease held by the caller's device, if any.
pub fn check_lease(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    session: &SessionCtx,
    now: Ms,
) -> ApiResult<Option<tables::LeaseRow>> {
    let Some(l) = tables::lease::T
        .get(tx, &tables::lease::key(space))?
        .filter(|l| l.expires_ms > now)
    else {
        return Ok(None);
    };
    if l.account_id == session.account_id && l.device_id == session.device_id {
        return Ok(Some(l));
    }
    Err(ApiError::new(ErrorCode::LeaseHeld).retry_after(retry_secs(l.expires_ms, now)))
}

/// Every person/machine member account of `space` (for notifications).
pub fn member_accounts(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
) -> Result<Vec<[u8; 32]>, StoreError> {
    let prefix = tables::member::prefix1(space);
    let mut out = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::member::T.scan(tx, r, 1000, Dir::Asc)?;
        for (k, m) in &rows {
            if matches!(m.kind.as_str(), "person" | "machine") {
                out.push(tables::member::decode_key(k)?.subject_id);
            }
        }
        if rows.len() < 1000 {
            break;
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
    Ok(out)
}

/// S-9.2 steps 1-16 for `batch_bytes` appended to `space`, inside `tx`.
///
/// `keyring` is the space's keyring state as of this transaction (after any entries of
/// the same `KeyringAppend`), `expected_len` its length (S-9.3 step 9, SI-6).
#[allow(clippy::too_many_arguments)]
pub fn commit_batch_tx(
    state: &AppState,
    tx: &mut (impl WriteTx + ?Sized),
    caller: &Caller,
    space: [u8; 16],
    batch_bytes: &Bytes,
    keyring: &KeyringState,
    expected_len: u32,
    pruning: Pruning<'_>,
    fx: &mut CommitEffects,
    now: Ms,
) -> ApiResult<Committed> {
    let checked = check_batch_tx(
        state,
        tx,
        caller,
        space,
        batch_bytes,
        &parse_batch(batch_bytes, space)?,
        keyring,
        expected_len,
        matches!(pruning, Pruning::Discard),
        false,
        None,
        now,
    )?;
    match checked {
        Checked::Replay(c) => Ok(c),
        Checked::New(batch) => apply_batch_tx(
            state,
            tx,
            caller,
            space,
            batch_bytes,
            batch,
            pruning,
            fx,
            now,
        ),
    }
}

fn parse_batch(batch_bytes: &Bytes, space: [u8; 16]) -> ApiResult<Batch> {
    // Step 1.
    if batch_bytes.len() > MAX_BATCH_BYTES {
        return Err(ApiError::new(ErrorCode::BatchTooLarge));
    }
    // Step 2: canonical decoding (the full checklist runs at step 6).
    let batch: Batch = fsync_proto::from_slice(batch_bytes)
        .map_err(|d| ApiError::invalid(format!("batch: {d}")))?;
    if batch.space_id != SpaceId(space) {
        return Err(ApiError::invalid("batch names another space"));
    }
    Ok(batch)
}

/// Within one request the immutable verification can be reused after
/// file I/O only if both authenticated histories and the exact batch
/// bytes are unchanged. All transaction-dependent checks still run.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SignatureCheck {
    batch_hash: [u8; 32],
    chain: fsync_proto::ids::EntryHash,
    keyring: fsync_proto::ids::EntryHash,
}

struct NewBatch {
    signature: SignatureCheck,
    auth: super::state::SpaceAuth,
    head: tables::HeadRow,
    verified: Batch,
}

enum Checked {
    Replay(Committed),
    New(Box<NewBatch>),
}

// Steps 1–10. The compact route runs these before writing any object and
// again in the publication transaction. No authorization survives file I/O.
#[allow(clippy::too_many_arguments)]
fn check_batch_tx(
    state: &AppState,
    tx: &mut (impl WriteTx + ?Sized),
    caller: &Caller,
    space: [u8; 16],
    batch_bytes: &Bytes,
    batch: &Batch,
    keyring: &KeyringState,
    expected_len: u32,
    discard: bool,
    at_head: bool,
    prior: Option<SignatureCheck>,
    now: Ms,
) -> ApiResult<Checked> {
    let session = caller.ctx()?;
    // Step 3.
    if batch.account_id.0 != session.account_id {
        return Err(
            ApiError::unauthorized().detail("a batch must be signed by the session's account")
        );
    }
    if discard {
        check_discard(batch, session)?;
    }
    let batch_hash = *blake3::hash(batch_bytes).as_bytes();
    if let Some(prev) = tables::devbatch::T.get(
        tx,
        &tables::devbatch::key(&space, &batch.device_id.0, batch.device_seq),
    )? && prev.batch_hash == batch_hash
    {
        // Idempotent replay (SI-16): no state change, no event. The space must still be
        // visible to the caller.
        let need = if discard { Need::Owner } else { Need::Read };
        let auth = authorize_space(&state.chains, tx, &caller.principal, space, need, now)?;
        // If the first response was lost, the writer may still owe an
        // inventory. Never ask for a stale position or one already covered.
        #[cfg(not(target_arch = "wasm32"))]
        let inventory_at = if at_head
            && state.pools.enabled()
            && let Some(head) = auth.head.as_ref().filter(|h| h.seq == prev.seq)
        {
            crate::pools::native::protected::requested(tx, &auth, head)?
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let inventory_at = {
            let _ = auth;
            None
        };
        return Ok(Checked::Replay(Committed {
            inventory_at,
            space,
            seq: prev.seq,
            head: prev.head,
            replay: true,
        }));
    }
    // Step 4.
    let auth = authorize_space(
        &state.chains,
        tx,
        &caller.principal,
        space,
        if discard { Need::Owner } else { Need::Write },
        now,
    )?;
    let head_row = auth
        .head
        .clone()
        .ok_or_else(|| ApiError::internal("space without head row"))?;
    // Step 5.
    check_lease(tx, &space, session, now)?;
    // Step 6.
    let chain = state
        .chains
        .load(tx, &session.account_id)?
        .ok_or_else(ApiError::unauthorized)?;
    if !chain.device_current(&batch.device_id) {
        return Err(
            ApiError::unauthorized().detail("batch device is not current in the account chain")
        );
    }
    if auth.member.as_ref().is_some_and(|m| m.kind == "server")
        && !chain.server_share_holder(&batch.device_id)
    {
        return Err(ApiError::new(ErrorCode::KeyNotHeld));
    }
    let me = AccountId(session.account_id);
    let signature = SignatureCheck {
        batch_hash,
        chain: chain.head_hash(),
        keyring: keyring.head_hash(),
    };
    let verified = if prior == Some(signature) {
        batch.clone()
    } else {
        verify_batch_static(
            batch_bytes,
            &SpaceId(space),
            keyring.min_suite(),
            |a: &AccountId, d: &DeviceId, len| {
                if *a != me || !chain.device_current(d) {
                    return Err(BatchError::Signer(SignerError::DeviceNotValid));
                }
                // The signing device holds the key its member record at `keyring_len` names
                // (spec 6.5 step 2, spec 4.2 "Authority"; encoding.md note proto-3), as every
                // client checks; the session's device was checked by `authorize_space`, the
                // batch may name another device of the account. A non-member is `not_writer`.
                if len <= keyring.len()
                    && let Some((key_id, key_gen)) = keyring.key_at(len, &MemberId::from(*a))
                {
                    let c = chain.clone();
                    CurrentDevices(move |x: &AccountId| (*x == me).then(|| c.clone()))
                        .check_key_held(a, d, &key_id, key_gen, 0)
                        .map_err(BatchError::Signer)?;
                }
                chain
                    .device(d)
                    .map(|i| i.dsig_public.clone())
                    .ok_or(BatchError::Signer(SignerError::DeviceNotValid))
            },
        )
        .map_err(map_batch_error)?
    };
    keyring
        .check_batch_author_for(&verified, &chain)
        .map_err(map_batch_error)?;
    // Step 8 runs before step 7 (note server-spaces-2): a batch signed against an older
    // keyring is `stale_keyring` (spec 6.4 step 2) even when an epoch rotation since then
    // makes its ops' epoch outdated, so the client re-signs instead of giving up.
    // The spec 6.4 checks are proto's shared ones (architecture.md: "the 6.5 batch checks
    // ... used by server and client"; INT-3).
    check_keyring_current(&verified, expected_len).map_err(map_log_check)?;
    // Step 7: every op under the newest epoch at the batch's own prefix (spec 4.4), which
    // after step 8 is the current epoch.
    check_epoch(keyring, &verified).map_err(map_log_check)?;
    // Step 9.
    let dk = tables::devseq::key(&space, &verified.device_id.0);
    let last = tables::devseq::T.get(tx, &dk)?.map(|r| r.device_seq);
    check_device_seq(&verified, last, false).map_err(map_log_check)?;
    // Step 10: `log_head` rows are kept until purge, so a position within the log has
    // one; a missing row is rejected rather than skipped (proto skips unknown positions
    // for checkpoint-bootstrapped clients).
    let seen_head = if verified.seen_seq >= 1 && verified.seen_seq <= head_row.seq {
        match tables::log_head::T.get(tx, &tables::log_head::key(&space, verified.seen_seq))? {
            Some(h) => Some(Head(h.head)),
            None => return Err(map_log_check(LogCheckError::SeenHead)),
        }
    } else {
        None
    };
    check_seen(&verified, head_row.seq + 1, |_| seen_head).map_err(map_log_check)?;
    // Never rebase a destructive decision over a concurrent restore or move.
    // The head and sequence are part of the signed batch. Replays returned
    // above before this check, even if the response was lost.
    if (discard || at_head)
        && (verified.seen_seq != head_row.seq || verified.seen_head.0 != head_row.head)
    {
        return Err(ApiError::new(ErrorCode::HeadConflict).seq(head_row.seq));
    }
    Ok(Checked::New(Box::new(NewBatch {
        signature,
        auth,
        head: head_row,
        verified,
    })))
}

// Steps 11–16 must run in the transaction that returned this checked batch.
#[allow(clippy::too_many_arguments)]
fn apply_batch_tx(
    state: &AppState,
    tx: &mut (impl WriteTx + ?Sized),
    caller: &Caller,
    space: [u8; 16],
    batch_bytes: &Bytes,
    batch: Box<NewBatch>,
    pruning: Pruning<'_>,
    fx: &mut CommitEffects,
    now: Ms,
) -> ApiResult<Committed> {
    let session = caller.ctx()?;
    let NewBatch {
        auth,
        head: mut head_row,
        verified,
        signature: SignatureCheck { batch_hash, .. },
    } = *batch;
    let dk = tables::devseq::key(&space, &verified.device_id.0);
    let discard = matches!(pruning, Pruning::Discard);
    // Step 11 (S-9.5.4, spec 11.4).
    let owner = auth.space.owner;
    let ns = auth.space.namespace.clone();
    // Version removal must remain possible with zero allowance. Only this
    // owner-only, size-checked endpoint exempts the accompanying markers.
    let quota = if discard {
        BatchQuota::Free
    } else {
        batch_quota(
            state,
            tx,
            &space,
            &auth.space,
            &session.account_id,
            &verified,
            batch_bytes.len(),
            now,
        )?
    };
    // Steps 12-13.
    let seq = head_row.seq + 1;
    let mut touched: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut objected: BTreeSet<u32> = BTreeSet::new();
    let mut notify_objection = false;
    for (i, op) in verified.ops.iter().enumerate() {
        let v = server_view(op).map_err(|d| ApiError::invalid(format!("op plain: {d}")))?;
        let op_index = u16::try_from(i).map_err(|_| ApiError::invalid("too many ops"))?;
        if let Some((m, eh)) = &v.manifest {
            check_manifest_ref(
                tx,
                &owner,
                &space,
                &m.0,
                Some(&eh.0),
                &session.account_id,
                now,
            )?;
        }
        for (m, eh) in &v.other_manifest_refs {
            check_manifest_ref(
                tx,
                &owner,
                &space,
                &m.0,
                Some(&eh.0),
                &session.account_id,
                now,
            )?;
            ref_manifest(tx, &owner, &space, &m.0)?;
        }
        let kind = match v.kind {
            OpKind::Version => Some("version"),
            OpKind::Tombstone => Some("tombstone"),
            OpKind::Moved => Some("moved"),
            _ => None,
        };
        if let (Some(kind), Some(vid)) = (kind, v.version_id) {
            let nv = NewVersion {
                kind,
                node_tag: v.node_tag.0,
                version_id: vid.0,
                parents: v.parents.iter().map(|p| p.0).collect(),
                manifest_id: v.manifest.as_ref().map(|(m, _)| m.0),
                author: session.account_id,
            };
            refs::insert_version(tx, &space, seq, op_index, &nv, now)?;
            if let Some(m) = &nv.manifest_id {
                ref_manifest(tx, &owner, &space, m)?;
            }
            touched.insert(v.node_tag.0);
        }
        if let Some(n) = v.checkpoint_n
            && objected.insert(n)
            && tables::checkpoint::T.exists(tx, &tables::checkpoint::key(&space, n))?
        {
            tables::objection::T.put(
                tx,
                &tables::objection::key(&space, n, seq, &session.account_id),
                &tables::Empty {},
            )?;
            notify_objection = true;
        }
    }
    // One `checkpoint_objection` per member account per batch, however many objection
    // ops it carries (DOS-3).
    if notify_objection {
        for a in member_accounts(tx, &space)? {
            fx.notifies.push(Effect::notify(
                a,
                NotifyKind::CheckpointObjection,
                hex::encode(space),
            ));
        }
    }
    if discard {
        // A marker-only target can also be backed by versions. Include it
        // in the live-head check and release any already tombstoned history.
        touched.extend(verified.ops.iter().map(|op| op.node_tag.0));
        for node in &touched {
            let rows = super::retention::node_records(tx, &space, node)?;
            // Even an otherwise well-formed batch must cover every live
            // branch. Roll the whole commit back if it missed one.
            if rows
                .iter()
                .any(|r| !r.row.superseded && r.row.kind != "tombstone")
            {
                return Err(ApiError::new(ErrorCode::HeadConflict).seq(head_row.seq));
            }
            for row in &rows {
                super::retention::remove_record(tx, &owner, &space, node, row, now)?;
            }
            fx.kick_drops |= !rows.is_empty();
        }
    } else if !touched.is_empty()
        && is_versions_none(&space_retention(state, tx, &auth.space, now)?)
    {
        match pruning {
            Pruning::Now => {
                fx.kick_drops |= prune_versions_none(tx, &owner, &space, &touched, now)? > 0;
            }
            Pruning::Deferred(d) => d.entry(space).or_default().extend(touched),
            Pruning::Discard => unreachable!(),
        }
    }
    let new_head: Head = log_head(&Head(head_row.head), batch_bytes);
    // Step 14.
    tables::log::T.put(
        tx,
        &tables::log::key(&space, seq),
        &LogRow {
            head: new_head.0,
            committed_ms: now,
            account_id: session.account_id,
            device_id: verified.device_id.0,
            batch: batch_bytes.to_vec(),
        },
    )?;
    tables::log_head::T.put(
        tx,
        &tables::log_head::key(&space, seq),
        &LogHeadRow { head: new_head.0 },
    )?;
    tables::devseq::T.put(
        tx,
        &dk,
        &DevseqRow {
            device_seq: verified.device_seq,
        },
    )?;
    tables::devbatch::T.put(
        tx,
        &tables::devbatch::key(&space, &verified.device_id.0, verified.device_seq),
        &DevbatchRow {
            seq,
            head: new_head.0,
            batch_hash,
        },
    )?;
    head_row.seq = seq;
    head_row.head = new_head.0;
    tables::space_head::T.put(tx, &tables::space_head::key(&space), &head_row)?;
    #[cfg(not(target_arch = "wasm32"))]
    let inventory_at = if !state.pools.enabled() {
        None
    } else if auth.space.confidentiality == fsync_proto::Confidentiality::E2ee {
        // The protected publisher cannot run against the previous inventory.
        // Accepting the final page queues it with the new head.
        crate::pools::native::protected::requested(tx, &auth, &head_row)?
    } else {
        if crate::pools::native::wake(tx, &space, now)? {
            fx.notifies.push(Effect::Kick(Worker::NativeFiles));
        }
        None
    };
    #[cfg(target_arch = "wasm32")]
    let inventory_at = None;
    let len = i64::try_from(batch_bytes.len()).unwrap_or(i64::MAX);
    tables::ns_used::T.add(tx, &tables::ns_used::key(&owner, &ns), len)?;
    tables::writer_used::T.add(
        tx,
        &tables::writer_used::key(&space, &session.account_id),
        len,
    )?;
    record_batch_quota(tx, &space, quota, batch_bytes.len())?;
    // Step 15.
    record_position(
        tx,
        &space,
        &session.account_id,
        &session.device_id,
        verified.seen_seq,
        now,
    )?;
    // Step 16.
    fx.batches
        .entry(space)
        .or_default()
        .push((seq, new_head.0, batch_bytes.clone()));
    Ok(Committed {
        space,
        seq,
        head: new_head.0,
        replay: false,
        inventory_at,
    })
}

/// `versions: none` pruning of the touched nodes (spec 8.5, S-9.2 step 12); returns the
/// number of records removed.
pub fn prune_versions_none(
    tx: &mut (impl WriteTx + ?Sized),
    owner: &[u8; 32],
    space: &[u8; 16],
    nodes: &BTreeSet<[u8; 32]>,
    now: Ms,
) -> Result<u64, StoreError> {
    let mut n = 0;
    for node in nodes {
        n += prune_node_versions_none(tx, owner, space, node, now)?;
    }
    Ok(n)
}

/// Loads the space's keyring state inside `tx` (`not_found` when the space has none).
pub fn load_keyring(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
) -> ApiResult<std::sync::Arc<KeyringState>> {
    state
        .keyrings
        .load(tx, space)?
        .ok_or_else(ApiError::not_found)
}

/// `POST /v1/spaces/{id}/log` and realtime `APPEND` (S-10.5.7, S-11.4): sequencer, S-9.2
/// in one transaction, effects, then the guard is released.
pub async fn append(
    state: &AppState,
    caller: Caller,
    space: [u8; 16],
    batch_bytes: Bytes,
) -> ApiResult<LogAppendResponse> {
    append_inner(state, caller, space, batch_bytes, Append::Regular).await
}

pub async fn discard(
    state: &AppState,
    caller: Caller,
    space: [u8; 16],
    batch_bytes: Bytes,
) -> ApiResult<LogAppendResponse> {
    append_inner(state, caller, space, batch_bytes, Append::Discard).await
}

#[derive(Clone, Copy)]
enum Append {
    Regular,
    Discard,
    Derived(Attachment),
}

/// Two replaceable application objects per source version. The host sees
/// the association and slot number, but never the stream name or payload.
#[derive(Clone, Copy)]
pub(crate) struct Attachment {
    pub tag: [u8; 32],
    pub source: [u8; 32],
    pub slot: u8,
}

impl Attachment {
    /// The normal commit path already acquired a reference to the snapshot.
    /// Tie it to this exact version or roll back the entire append. A replay
    /// must not replace a more recently published attachment.
    fn bind(
        self,
        tx: &mut dyn WriteTx,
        owner: &[u8; 32],
        batch: &Batch,
        now: Ms,
    ) -> ApiResult<bool> {
        use fsync_proto::op::OpPlain;
        let [marker, object] = batch.ops.as_slice() else {
            return Err(ApiError::invalid("expected one marker and one attachment"));
        };
        let OpPlain::Snapshot(snapshot) = &object.plain else {
            return Err(ApiError::invalid("expected an application snapshot"));
        };
        if self.slot > 1 || marker.kind() != OpKind::Meta || !object.node_tag.is_zero() {
            return Err(ApiError::invalid("invalid derivative slot or attachment"));
        }
        let space = &batch.space_id.0;
        let stale = || ApiError::new(ErrorCode::HeadConflict);
        let at = tables::version_id::T
            .get(tx, &tables::version_id::key(space, &self.tag, &self.source))?
            .ok_or_else(stale)?;
        let key = tables::version::key(space, &self.tag, at.seq, at.op);
        let mut version = tables::version::T
            .get(tx, &key)?
            .filter(|v| !v.superseded && v.kind == "version" && v.version_id == self.source)
            .ok_or_else(stale)?;
        // Truncation removes the log row while the version is still current.
        // Only rows of older servers depend on it. If both are gone, no
        // refresh can help: this must not look like a conflict.
        let author = match version.author {
            Some(author) => author,
            None => tables::log::T
                .get(tx, &tables::log::key(space, at.seq))?
                .map(|row| row.account_id)
                .ok_or_else(|| {
                    ApiError::with_detail(
                        ErrorCode::Gone,
                        "the author of this version is no longer recorded",
                    )
                })?,
        };
        if author != batch.account_id.0 {
            return Err(ApiError::new(ErrorCode::NotWriter));
        }
        let old = version.derivatives.iter().position(|d| d.slot == self.slot);
        if let Some(i) = old {
            unref_manifest(
                tx,
                owner,
                space,
                &version.derivatives.remove(i).manifest_id,
                now,
            )?;
        }
        version.derivatives.push(tables::DerivativeRow {
            slot: self.slot,
            manifest_id: snapshot.manifest_id.0,
        });
        tables::version::T.put(tx, &key, &version)?;
        Ok(old.is_some())
    }
}

pub(crate) async fn attach(
    state: &AppState,
    caller: Caller,
    space: [u8; 16],
    batch_bytes: Bytes,
    target: Attachment,
) -> ApiResult<LogAppendResponse> {
    append_inner(state, caller, space, batch_bytes, Append::Derived(target)).await
}

async fn append_inner(
    state: &AppState,
    caller: Caller,
    space: [u8; 16],
    batch_bytes: Bytes,
    action: Append,
) -> ApiResult<LogAppendResponse> {
    if batch_bytes.len() > MAX_BATCH_BYTES {
        return Err(ApiError::new(ErrorCode::BatchTooLarge));
    }
    // S-9.2 step 2 before anything that depends on the space.
    let b: Batch = fsync_proto::from_slice(&batch_bytes)
        .map_err(|d| ApiError::invalid(format!("batch: {d}")))?;
    if b.space_id != SpaceId(space) {
        return Err(ApiError::invalid("batch names another space"));
    }
    let guard = state.hub.lock_spaces(&[space]).await;
    let st = state.clone();
    let c = state
        .write_effects_locked(guard, move |tx| {
            let now = st.now_ms();
            caller.ctx()?.require_current(&st, tx, now)?;
            // A missing or deleted space is `not_found` before anything else (S-8 step 1).
            let k = match st.keyrings.load(tx, &space)? {
                Some(k) => k,
                None => return Err(ApiError::not_found()),
            };
            if !matches!(action, Append::Regular)
                && k.min_engine_at(b.keyring_len, fsync_proto::op::TREE_ENGINE) < 2
            {
                return Err(ApiError::invalid("this operation requires tree engine 2"));
            }
            let mut fx = CommitEffects::default();
            let c = commit_batch_tx(
                &st,
                tx,
                &caller,
                space,
                &batch_bytes,
                &k,
                k.len(),
                if matches!(action, Append::Discard) {
                    Pruning::Discard
                } else {
                    Pruning::Now
                },
                &mut fx,
                now,
            )?;
            if !c.replay
                && let Append::Derived(target) = action
            {
                fx.kick_drops |= target.bind(tx, &k.owner().0, &b, now)?;
            }
            Ok::<_, ApiError>((c, fx.into_effects()))
        })
        .await?;
    Ok(LogAppendResponse {
        seq: c.seq,
        head: Head(c.head),
    })
}

/// Commits `batch_bytes` (the space is named inside the batch) for a synthetic session of
/// (`account`, `device`): sequencer, S-9.2 in one `run_write`, effects (S-16.1). The
/// device must be current in the account chain and the account a writer of the space.
pub async fn commit_batch_in_process(
    state: &AppState,
    account: [u8; 32],
    device: [u8; 16],
    batch_bytes: &[u8],
) -> ApiResult<LogAppendResponse> {
    let batch: Batch = fsync_proto::from_slice(batch_bytes)
        .map_err(|d| ApiError::invalid(format!("batch: {d}")))?;
    let kind = crate::store::run_read(state.meta.clone(), move |tx| {
        Ok::<_, ApiError>(
            tables::account::T
                .get(tx, &tables::account::key(&account))?
                .map(|a| a.kind),
        )
    })
    .await?
    .ok_or_else(ApiError::unauthorized)?;
    let session = SessionCtx {
        session_id: "s_in-process".into(),
        token_hash: [0; 32],
        account_id: account,
        device_id: device,
        kind: if kind == AccountKind::Machine {
            AccountKind::Machine
        } else {
            AccountKind::Person
        },
        email: None,
        expires_ms: i64::MAX,
    };
    append(
        state,
        Caller::session(IpAddr::V4(Ipv4Addr::LOCALHOST), session),
        batch.space_id.0,
        Bytes::copy_from_slice(batch_bytes),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_secs_rounds_up() {
        assert_eq!(retry_secs(5_000, 0), 5);
        assert_eq!(retry_secs(4_001, 0), 5);
        assert_eq!(retry_secs(1, 0), 1);
        assert_eq!(retry_secs(0, 10), 1);
    }
}
