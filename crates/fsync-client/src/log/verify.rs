//! Spec 6.5 batch verification (client.md C-9.2), one `LogRecord` at a time.

use std::collections::BTreeMap;
use std::sync::Arc;

use fsync_proto::chain::state::AccountState;
use fsync_proto::codec::{DecodeError, from_slice};
use fsync_proto::ids::{AccountId, DeviceId, HEAD_0, Head, MemberId, SpaceId};
use fsync_proto::keyring::state::{AtMinChainLen, SignerError};
use fsync_proto::log::{
    Batch, BatchError, LogCheckError, check_anchors, check_device_seq, check_epoch, check_seen,
    next_head, verify_batch_static,
};

use crate::account::chain::{Validity, device_validity, fetch_chain};
use crate::api::Auth;
use crate::error::{Error, TamperCheck, TamperReport};
use crate::inner::{Inner, KeyringView};
use crate::keyring::verified_head;
use crate::store::{
    IntentState, OwnBatch, SignedBatch, SpaceRecord, dev_seq_key, own_batch_key, table,
};

/// Why verification of a space stops without a tamper report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// `keyring_len` beyond the verified keyring (C-9.2 step 2).
    KeyringAhead,
    /// The record is beyond `seq + 1` (gap): refetch from `space.seq` (C-9.2 step 0).
    Gap,
    /// An op's epoch key is not obtainable (C-9.3 step 0).
    KeyUnavailable,
    /// The policy needs a newer tree engine (C-9.3 step 1a).
    UnsupportedEngine,
    /// The current device is waiting for the server to settle this sequence.
    AwaitingAppend,
}

/// A record that passed C-9.2.
#[derive(Debug)]
pub(crate) struct VerifiedRecord {
    pub seq: u64,
    pub head: Head,
    pub batch: Batch,
    pub bytes: Vec<u8>,
    /// The intent this batch commits (C-9.2 step 8).
    pub own_intent: Option<u64>,
    /// An exact match for a timed-out promotion consumes its whole range
    /// and can displace the next ordinary outbox signature at that head.
    pub promotion: Option<Box<crate::store::Promotion>>,
    pub displaced_intent: Option<u64>,
    /// `anchor_check` rows satisfied by this record (C-9.2 step 7).
    pub anchors_done: Vec<Vec<u8>>,
}

/// Outcome for one record.
#[derive(Debug)]
pub(crate) enum Outcome {
    Verified(Box<VerifiedRecord>),
    /// Already verified with the same head (C-9.2 step 0).
    Skip,
    Stop(Stop),
}

/// The running position while a group of records is verified before its commit.
pub(crate) struct GroupCtx {
    pub space: SpaceId,
    pub rec: SpaceRecord,
    pub me: Option<DeviceId>,
    /// Heads of records verified in this group, not yet committed.
    pub heads: BTreeMap<u64, Head>,
    /// `dev_seq` values changed in this group.
    pub dev_seqs: BTreeMap<DeviceId, u64>,
}

impl GroupCtx {
    pub(crate) fn new(space: SpaceId, rec: SpaceRecord, me: Option<DeviceId>) -> Self {
        GroupCtx {
            space,
            rec,
            me,
            heads: BTreeMap::new(),
            dev_seqs: BTreeMap::new(),
        }
    }

    async fn head_at(&self, inner: &Inner, seq: u64) -> Result<Option<Head>, Error> {
        if seq == 0 {
            return Ok(Some(HEAD_0));
        }
        if let Some(h) = self.heads.get(&seq) {
            return Ok(Some(*h));
        }
        verified_head(inner, &self.space, &self.rec, seq).await
    }

    async fn dev_seq(&self, inner: &Inner, d: &DeviceId) -> Result<Option<u64>, Error> {
        if let Some(v) = self.dev_seqs.get(d) {
            return Ok(Some(*v));
        }
        match inner
            .db
            .get(table::DEV_SEQ, &dev_seq_key(&self.space, d))
            .await?
        {
            None => Ok(None),
            Some(v) => {
                let a: [u8; 8] = v.as_slice().try_into().map_err(|_| {
                    Error::Store(crate::host::StoreError::Corrupt("dev_seq".into()))
                })?;
                Ok(Some(u64::from_be_bytes(a)))
            }
        }
    }

    /// Moves the running position past `v` (C-9.2): called only when `v` joins the group
    /// that is committed, i.e. after its ops decoded (C-9.3 step 0/1a).
    pub(crate) fn advance(&mut self, v: &VerifiedRecord) {
        if Some(v.batch.device_id) == self.me && v.own_intent.is_none() {
            // Own batch without an `own_batch` row: local store restored from a backup.
            self.rec.device_seq = self.rec.device_seq.max(v.batch.device_seq);
        }
        // All candidates require the same parent head. The first record
        // past it determines the outcome, even for a multi-page append.
        self.rec.pending_promotion = None;
        if let Some(promotion) = &v.promotion {
            self.rec.device_seq = self.rec.device_seq.max(promotion.through);
        }
        self.dev_seqs.insert(v.batch.device_id, v.batch.device_seq);
        self.heads.insert(v.seq, v.head);
        self.rec.seq = v.seq;
        self.rec.head = v.head;
    }

    fn tamper(&self, seq: u64, check: TamperCheck, detail: impl Into<String>) -> Error {
        Error::tamper(TamperReport::space(self.space, check, detail).at_seq(seq))
    }
}

fn batch_error_check(e: &BatchError) -> TamperCheck {
    match e {
        BatchError::Malformed(DecodeError::Invalid(m)) if m.contains("Merkle root") => {
            TamperCheck::MerkleRoot
        }
        BatchError::Malformed(_) | BatchError::TooLarge | BatchError::Suite => {
            TamperCheck::NonCanonical
        }
        BatchError::WrongSpace => TamperCheck::WrongSpace,
        BatchError::BadSignature => TamperCheck::BatchSignature,
        BatchError::Signer(_) => TamperCheck::DeviceNotValid,
        BatchError::KeyringAhead { .. } => TamperCheck::KeyringRule,
        BatchError::NotWriter => TamperCheck::RoleAtKeyring,
    }
}

/// Spec 6.5 step 2 for a member signer: device validity at `L` and key holding under the
/// client policy (C-6.7, proto `AtMinChainLen`), evaluated over `chain`.
fn member_key_held(
    view: &KeyringView,
    pre: &Batch,
    chain: &Arc<AccountState>,
) -> Result<(), SignerError> {
    let a = pre.account_id;
    let look = AtMinChainLen(|x: &AccountId| (*x == a).then(|| chain.clone()));
    view.state
        .member_signer_key(pre.keyring_len, &a, &pre.device_id, &look)
        .map(|_| ())
}

/// A sequence row alone cannot establish an unresolved or refused write.
/// Require a live outbox entry and its exact signature as well.
async fn pending_signature(
    inner: &Inner,
    space: SpaceId,
    own: &OwnBatch,
    device_seq: u64,
) -> Result<Option<(IntentState, SignedBatch)>, Error> {
    use crate::store::{Intent, outbox_key};
    let intent = inner
        .db
        .get_rec::<Intent>(table::OUTBOX, &outbox_key(&space, own.intent_id))
        .await?;
    Ok(intent
        .filter(|i| {
            i.id == own.intent_id
                && (i.state == IntentState::Sent
                    || (i.state == IntentState::Blocked && i.blocked.is_some()))
        })
        .and_then(|i| Some((i.state, i.signed?)))
        .filter(|(_, s)| {
            s.device_seq == device_seq && fsync_proto::ids::batch_id(&s.bytes.0) == own.batch_id
        }))
}

/// C-9.2 steps 0–8 for the record `(seq, head, bytes)`.
pub(crate) async fn verify_record(
    inner: &Inner,
    ctx: &mut GroupCtx,
    view: &KeyringView,
    seq: u64,
    head: Head,
    bytes: &[u8],
) -> Result<Outcome, Error> {
    // Step 0: order.
    if seq <= ctx.rec.seq {
        if seq < ctx.rec.base_seq {
            return Ok(Outcome::Skip);
        }
        let known = ctx.head_at(inner, seq).await?;
        return if known == Some(head) {
            Ok(Outcome::Skip)
        } else {
            Err(ctx.tamper(
                seq,
                TamperCheck::NotExtending,
                "record differs from the verified log at this position",
            ))
        };
    }
    if seq > ctx.rec.seq + 1 {
        return Ok(Outcome::Stop(Stop::Gap));
    }
    // Step 1 (decoding, L1) — before anything else uses the batch.
    let pre: Batch = match from_slice(bytes) {
        Ok(b) => b,
        Err(e) => {
            let be = BatchError::Malformed(e);
            return Err(ctx.tamper(seq, batch_error_check(&be), be.to_string()));
        }
    };
    if pre.space_id != ctx.space {
        return Err(ctx.tamper(seq, TamperCheck::WrongSpace, "batch names another space"));
    }
    // Step 2, keyring part: `keyring_len > K_v` → fetch the keyring and retry.
    let k_v = view.state.len();
    if pre.keyring_len > k_v {
        return Ok(Outcome::Stop(Stop::KeyringAhead));
    }
    // Device validity (C-6.7) at k = keyring_len; chains are fetched before the
    // synchronous signature check.
    let l = view.state.min_chain_len(&pre.account_id, pre.keyring_len);
    let chain = match device_validity(inner, &pre.account_id, &pre.device_id, l).await? {
        Validity::Valid(c) => c,
        Validity::ChainTooShort => {
            return Err(ctx.tamper(
                seq,
                TamperCheck::KeyringRule,
                "chain shorter than the keyring requires",
            ));
        }
        Validity::NotValid => {
            return Err(ctx.tamper(
                seq,
                TamperCheck::DeviceNotValid,
                "device not valid at the batch's keyring prefix",
            ));
        }
    };
    // Key holding (spec 6.5 step 2, spec 4.2 "Authority"; encoding.md note proto-3): the
    // device must hold the account key its member record at `keyring_len` names. A
    // non-member names no key and is rejected by step 3 (`RoleAtKeyring`). The pinned
    // chain may predate the `grant-key`: refetch it once before deciding.
    let mut chain = chain;
    if view
        .state
        .key_at(pre.keyring_len, &MemberId::from(pre.account_id))
        .is_some()
    {
        let mut held = member_key_held(view, &pre, &chain);
        if held == Err(SignerError::KeyNotHeld) {
            chain = fetch_chain(inner, &pre.account_id, Auth::Session).await?;
            held = member_key_held(view, &pre, &chain);
        }
        match held {
            Ok(()) => {}
            Err(SignerError::ChainTooShort { .. }) => {
                return Err(ctx.tamper(
                    seq,
                    TamperCheck::KeyringRule,
                    "chain shorter than the keyring requires",
                ));
            }
            Err(_) => {
                return Err(ctx.tamper(
                    seq,
                    TamperCheck::DeviceNotValid,
                    "device does not hold the account key its membership names",
                ));
            }
        }
    }
    // A device may have enrolled after its account chain was cached.
    if view
        .state
        .member_at(pre.keyring_len, &MemberId::from(pre.account_id))
        .is_none()
        && view.state.server_access_at(pre.keyring_len).is_some()
        && !chain.held_server_share_key(&pre.device_id)
    {
        chain = fetch_chain(inner, &pre.account_id, Auth::Session).await?;
    }
    let batch = verify_batch_static(bytes, &ctx.space, view.state.min_suite(), |_, d, _| {
        chain
            .device(d)
            .map(|x| x.dsig_public.clone())
            .ok_or(BatchError::Signer(SignerError::DeviceNotValid))
    })
    .map_err(|e| ctx.tamper(seq, batch_error_check(&e), e.to_string()))?;
    // Step 1: head chain.
    let h = next_head(&ctx.rec.head, &batch.id());
    if h != head {
        return Err(ctx.tamper(
            seq,
            TamperCheck::HeadChain,
            "head does not chain from the verified head",
        ));
    }
    // Step 3: role at keyring_len (writer, admin or owner; machines are never admins).
    view.state
        .check_batch_author_for(&batch, &chain)
        .map_err(|e| ctx.tamper(seq, batch_error_check(&e), e.to_string()))?;
    // Step 3a: every op in the newest epoch at keyring_len.
    check_epoch(&view.state, &batch).map_err(|_| {
        ctx.tamper(
            seq,
            TamperCheck::EpochAtKeyring,
            "an op's epoch is not the newest epoch at keyring_len",
        )
    })?;
    // Step 4: exact anchoring.
    check_anchors(&view.state, &batch, seq)
        .map_err(|_| ctx.tamper(seq, TamperCheck::KeyringAnchor, "keyring anchor violated"))?;
    // Step 5: device_seq.
    let last = ctx.dev_seq(inner, &batch.device_id).await?;
    check_device_seq(&batch, last, ctx.rec.base_seq > 0).map_err(|e| match e {
        LogCheckError::DeviceSeq { last } => ctx.tamper(
            seq,
            TamperCheck::DeviceSeq,
            format!("device_seq {} does not follow {last}", batch.device_seq),
        ),
        _ => ctx.tamper(seq, TamperCheck::DeviceSeq, "device_seq"),
    })?;
    // Step 6: seen position.
    let seen_head = if batch.seen_seq >= seq || batch.seen_seq < ctx.rec.base_seq {
        if batch.seen_seq < ctx.rec.base_seq && batch.seen_seq < seq {
            inner.seen_skips.set(inner.seen_skips.get() + 1);
        }
        None
    } else {
        ctx.head_at(inner, batch.seen_seq).await?
    };
    check_seen(&batch, seq, |_| seen_head)
        .map_err(|_| ctx.tamper(seq, TamperCheck::SeenHead, "seen_seq/seen_head mismatch"))?;
    // Step 7: anchor checks recorded by keyring entries ahead of the log.
    let mut anchors_done = Vec::new();
    let prefix = {
        let mut p = ctx.space.0.to_vec();
        p.extend_from_slice(&seq.to_be_bytes());
        p
    };
    for (k, v) in inner.db.scan_prefix(table::ANCHOR_CHECK, &prefix).await? {
        if v.as_slice() != h.0.as_slice() {
            let n = (k.len() == 28).then(|| u32::from_be_bytes([k[24], k[25], k[26], k[27]]));
            let mut r = TamperReport::space(
                ctx.space,
                TamperCheck::KeyringFork,
                "keyring entry anchored at this seq names another head",
            )
            .at_seq(seq);
            r.keyring_n = n;
            return Err(Error::tamper(r));
        }
        anchors_done.push(k);
    }
    // Step 8: own batches.
    let mut own_intent = None;
    let mut displaced_intent = None;
    let mut promotion = None;
    if Some(batch.device_id) == ctx.me {
        if let Some(pending) = &ctx.rec.pending_promotion {
            let first = batch.id();
            promotion = pending
                .iter()
                .find(|p| p.base == ctx.rec.seq && p.first == first)
                .cloned()
                .map(Box::new);
        }
        let row: Option<OwnBatch> = inner
            .db
            .get_rec(
                table::OWN_BATCH,
                &own_batch_key(&ctx.space, batch.device_seq),
            )
            .await?;
        match row {
            Some(o) if o.batch_id == batch.id() => own_intent = Some(o.intent_id),
            Some(o) if promotion.is_some() => displaced_intent = Some(o.intent_id),
            Some(o) => {
                use crate::outbox::AppendReply;
                let reply = inner
                    .space_cell(&ctx.space)
                    .and_then(|c| c.append.get())
                    .filter(|a| a.device_seq == batch.device_seq && a.intent == o.intent_id)
                    .map(|a| a.reply);
                if reply == Some(AppendReply::Waiting) {
                    return Ok(Outcome::Stop(Stop::AwaitingAppend));
                }
                let signed = pending_signature(inner, ctx.space, &o, batch.device_seq).await?;
                match (reply, signed) {
                    // A refusal can be durable before the log has caught up.
                    // A matching batch above still confirms the original append.
                    (None, Some((IntentState::Blocked, _))) => {}
                    // A cancelled request, a lost reply or a restart leaves
                    // no guard. Wait for the outbox to retry the exact bytes.
                    (None, Some(_)) => return Ok(Outcome::Stop(Stop::AwaitingAppend)),
                    (Some(AppendReply::Occupied), Some(_)) => {}
                    // A stale keyring refusal precedes the server's
                    // sequence check. Wait for the verified new keyring.
                    (Some(AppendReply::StaleKeyring), Some((_, s))) => {
                        if view.state.len() <= s.keyring_len {
                            return Ok(Outcome::Stop(Stop::AwaitingAppend));
                        }
                    }
                    _ => {
                        return Err(ctx.tamper(
                            seq,
                            TamperCheck::DeviceSeqCollision,
                            "a batch this device did not sign uses its device_seq",
                        ));
                    }
                }
                displaced_intent = Some(o.intent_id);
            }
            None => {
                // Local store restored from a backup: `GroupCtx::advance` raises
                // `device_seq` once the record joins the group.
            }
        }
    }
    // The running position is advanced by `GroupCtx::advance` only once the record's ops
    // have decoded and it joins the group (a later C-9.3 stop must not commit it).
    Ok(Outcome::Verified(Box::new(VerifiedRecord {
        seq,
        head: h,
        batch,
        bytes: bytes.to_vec(),
        own_intent,
        promotion,
        displaced_intent,
        anchors_done,
    })))
}
