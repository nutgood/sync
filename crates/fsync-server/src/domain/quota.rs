//! Reservations and over-quota rules (server.md S-9.5.2-S-9.5.4; spec 11.2, 11.4, 14.5).
//! The usage accessors of S-9.5.1 are in [`super::usage`].
//!
//! Entry points for other components:
//! - [`batch_quota`] + [`record_batch_quota`]: S-9.2 step 11 and the allowance part of
//!   step 14 (the batch commit path);
//! - [`reserve`], [`release_reservation`], [`upload_reservation`]: the storage calls and
//!   the reservation worker.

use fsync_proto::ErrorCode;
use fsync_proto::api::Reservation;
use fsync_proto::codec::Encode;
use fsync_proto::log::Batch;
use fsync_proto::op::OpKind;

use crate::auth::Principal;
use crate::clock::{DAY, Ms};
use crate::domain::manifests::{add_u64, counter_u64, sub_clamped};
use crate::domain::state::{Need, authorize_space, wire_time};
use crate::domain::usage::{
    account_reserved, account_used, metered, ns_cap, over_quota, plan_of, policy, quota_of,
};
use crate::error::{ApiError, ApiResult};
use crate::ids::{IdPrefix, mint_id};
use crate::state::AppState;
use crate::store::tables::{self, Empty, ReservationRow, SpaceRow};
use crate::store::{ReadTx, StoreError, WriteTx, run_read, run_write};

/// Largest reservation and per-writer outstanding cap: 1 GiB (spec 11.2 step 3, 15.1).
pub const MAX_RESERVATION: u64 = 1 << 30;
/// Reservation lifetime: 24 hours (spec 11.2 step 2).
pub const RESERVATION_TTL_MS: Ms = DAY;
/// Retry delay of a writer whose outstanding reservations fill the cap. Room returns when
/// an upload finishes or an abandoned reservation expires, so there is no exact time.
pub const RESERVATION_RETRY_SECS: u64 = 60;
/// Over-quota allowance per space per UTC day (spec 11.4).
pub const OVERQUOTA_DAILY_BYTES: u64 = 1_048_576;
/// Ops at or above this canonical size are never accepted over quota (spec 11.4).
pub const SMALL_OP_BYTES: usize = 4_096;
/// The padded `ct` of a tree delete (prolly-tree.md PT-7.4; S-9.5.4).
pub const TREE_DELETE_CT_LEN: usize = 256;

fn quota_exceeded(what: &str) -> ApiError {
    ApiError::with_detail(ErrorCode::QuotaExceeded, what.to_string())
}

/// Quotas shared by the native importer and the reservation path. The
/// importer can check a whole file here. The per-writer outstanding cap
/// applies only to reservations, not the total size of a streamed file.
pub(crate) struct Upload<'a> {
    pub owner: [u8; 32],
    pub ns: &'a str,
    pub space: [u8; 16],
    pub writer: [u8; 32],
    pub limit: Option<u64>,
}

pub(crate) struct Capacity {
    /// Bytes available before this upload across all applicable quotas.
    pub remaining: u64,
    writer_reserved: u64,
}

impl Capacity {
    fn bound(
        &mut self,
        cap: u64,
        used: u64,
        reserved: u64,
        bytes: u64,
        reason: &str,
    ) -> ApiResult<()> {
        // Adding the counters can saturate at the cap itself when a plan
        // sets u64::MAX. Subtract first so a full quota never admits more.
        let room = cap
            .checked_sub(used)
            .and_then(|n| n.checked_sub(reserved))
            .filter(|&n| bytes <= n)
            .ok_or_else(|| quota_exceeded(reason))?;
        self.remaining = self.remaining.min(room);
        Ok(())
    }
}

impl Upload<'_> {
    /// Return the current counters if the upload fits.
    pub(crate) fn check(
        self,
        state: &AppState,
        tx: &mut (impl ReadTx + ?Sized),
        bytes: u64,
        now: Ms,
    ) -> ApiResult<Capacity> {
        let mut capacity = Capacity {
            remaining: u64::MAX,
            writer_reserved: 0,
        };
        let Self {
            owner,
            ns,
            space,
            writer,
            limit,
        } = self;
        let acct = tables::account::T
            .get(tx, &tables::account::key(&owner))?
            .ok_or_else(|| quota_exceeded("the space owner has no account"))?;
        let pol = policy(&state.metering, tx, ns, now)?;
        // 1. Owner's account quota (metered namespaces only, spec 14.5).
        if metered(&pol) {
            let used = account_used(&state.metering, tx, &owner, now)?;
            let reserved = account_reserved(&state.metering, tx, &owner, now)?;
            let cap = quota_of(&state.cfg, &acct);
            capacity.bound(
                cap,
                used,
                reserved,
                bytes,
                "the owner's account quota is exhausted",
            )?;
        }
        // 2. Namespace cap (spec 14.5 "A manifest quota adds a per-namespace cap").
        if let Some(cap) = ns_cap(plan_of(&state.cfg, &acct), ns, &pol) {
            let used = counter_u64(tables::ns_used::T.get(tx, &tables::ns_used::key(&owner, ns))?);
            let reserved =
                counter_u64(tables::ns_reserved::T.get(tx, &tables::ns_reserved::key(&owner, ns))?);
            capacity.bound(
                cap,
                used,
                reserved,
                bytes,
                "the namespace quota is exhausted",
            )?;
        }
        // 3. Writer limit (spec 11.3).
        let w_used = counter_u64(
            tables::writer_used::T.get(tx, &tables::writer_used::key(&space, &writer))?,
        );
        let w_reserved = counter_u64(
            tables::writer_reserved::T.get(tx, &tables::writer_reserved::key(&space, &writer))?,
        );
        if let Some(l) = limit {
            capacity.bound(
                l,
                w_used,
                w_reserved,
                bytes,
                "the writer limit is exhausted",
            )?;
        }
        capacity.writer_reserved = w_reserved;
        Ok(capacity)
    }
}

/// The S-9.5.2 checks and inserts, in one transaction. `id` is minted by the caller
/// (closures may be retried, S-2.3).
pub fn reserve_tx(
    state: &AppState,
    tx: &mut (impl WriteTx + ?Sized),
    p: &Principal,
    space: [u8; 16],
    bytes: u64,
    id: &str,
    now: Ms,
) -> Result<Reservation, ApiError> {
    if !(1..=MAX_RESERVATION).contains(&bytes) {
        return Err(ApiError::invalid(format!(
            "bytes must be in 1..={MAX_RESERVATION}"
        )));
    }
    let auth = authorize_space(&state.chains, tx, p, space, Need::Write, now)?;
    let Principal::Session { session, .. } = p else {
        return Err(ApiError::unauthorized());
    };
    let writer = session.account_id;
    let owner = auth.space.owner;
    let ns = auth.space.namespace.clone();
    let expires_ms = now.saturating_add(RESERVATION_TTL_MS);
    // Fetch the reservation checks in groups. Hints are optional on local
    // stores and scoped to this transaction on remote stores.
    use crate::Table;
    tx.prefetch(
        &mut [
            (Table::Account, tables::account::key(&owner)),
            (Table::NsManifest, tables::ns_manifest::key(&ns)),
            (Table::WriterUsed, tables::writer_used::key(&space, &writer)),
        ]
        .into_iter(),
    )?;
    tx.prefetch_for_update(
        &mut [
            (Table::AcctReserved, tables::acct_reserved::key(&owner)),
            (Table::NsReserved, tables::ns_reserved::key(&owner, &ns)),
            (
                Table::WriterReserved,
                tables::writer_reserved::key(&space, &writer),
            ),
        ]
        .into_iter(),
    )?;
    let w_reserved = Upload {
        owner,
        ns: &ns,
        space,
        writer,
        limit: auth.member.as_ref().and_then(|m| m.writer_limit),
    }
    .check(state, tx, bytes, now)?
    .writer_reserved;
    // 4. Outstanding reservations ≤ 1 GiB (spec 11.2 step 3). Step 3 enforced a lower
    // remaining limit. The request itself fits, so this passes without any change by the
    // client: interrupted uploads hold their bytes until they expire.
    if w_reserved.saturating_add(bytes) > MAX_RESERVATION {
        return Err(ApiError::with_detail(
            ErrorCode::RateLimited,
            "outstanding reservations of this writer in this space would exceed 1 GiB",
        )
        .retry_after(RESERVATION_RETRY_SECS));
    }
    // 5. Record.
    tx.prepare_writes(
        &mut [
            (Table::Reservation, tables::reservation::key(id)),
            (
                Table::ReservationBySpace,
                tables::reservation_by_space::key(&space, id),
            ),
            (
                Table::ReservationExpiry,
                tables::reservation_expiry::key(expires_ms, id),
            ),
        ]
        .into_iter(),
    )?;
    let row = ReservationRow {
        space_id: space,
        owner,
        namespace: ns.clone(),
        writer,
        bytes,
        consumed: 0,
        expires_ms,
    };
    tables::reservation::T.put(tx, &tables::reservation::key(id), &row)?;
    tables::reservation_by_space::T.put(
        tx,
        &tables::reservation_by_space::key(&space, id),
        &Empty {},
    )?;
    tables::reservation_expiry::T.put(
        tx,
        &tables::reservation_expiry::key(expires_ms, id),
        &Empty {},
    )?;
    add_u64(
        tx,
        tables::acct_reserved::T,
        &tables::acct_reserved::key(&owner),
        bytes,
    )?;
    add_u64(
        tx,
        tables::ns_reserved::T,
        &tables::ns_reserved::key(&owner, &ns),
        bytes,
    )?;
    add_u64(
        tx,
        tables::writer_reserved::T,
        &tables::writer_reserved::key(&space, &writer),
        bytes,
    )?;
    Ok(Reservation {
        reservation_id: id.to_string(),
        bytes,
        expires_at: wire_time(expires_ms),
    })
}

/// `POST /v1/spaces/{space_id}/reservations` (S-10.6.1).
pub async fn reserve(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
    bytes: u64,
) -> ApiResult<Reservation> {
    let id = mint_id(IdPrefix::Reservation)?;
    let st = state.clone();
    let p = p.clone();
    let receipt = crate::idempotency::receipt();
    run_write(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let response = reserve_tx(&st, tx, &p, space, bytes, &id, now)?;
        receipt.json(tx, &response)?;
        Ok(response)
    })
    .await
}

/// Releases what is left of a reservation (`bytes - consumed`) from the three reserved
/// counters and deletes it with its expiry index row (S-9.5.2 "Expiry").
pub fn release_reservation(
    tx: &mut (impl WriteTx + ?Sized),
    id: &str,
    row: &ReservationRow,
) -> Result<(), StoreError> {
    let left = row.bytes.saturating_sub(row.consumed);
    sub_clamped(
        tx,
        tables::acct_reserved::T,
        &tables::acct_reserved::key(&row.owner),
        left,
    )?;
    sub_clamped(
        tx,
        tables::ns_reserved::T,
        &tables::ns_reserved::key(&row.owner, &row.namespace),
        left,
    )?;
    sub_clamped(
        tx,
        tables::writer_reserved::T,
        &tables::writer_reserved::key(&row.space_id, &row.writer),
        left,
    )?;
    tables::reservation::T.delete(tx, &tables::reservation::key(id))?;
    tables::reservation_by_space::T
        .delete(tx, &tables::reservation_by_space::key(&row.space_id, id))?;
    tables::reservation_expiry::T.delete(tx, &tables::reservation_expiry::key(row.expires_ms, id))
}

/// End of an upload that verified (S-10.6.3 step 5; API Storage "Bytes not used are
/// released when the upload completes or the reservation expires"): the unused rest
/// (`bytes - consumed`) leaves the three reserved counters and the reservation shrinks to
/// what it consumed. The row stays until it expires, so a resend of the same request
/// (outcome unknown, client.md C-17.1) gets `reservation_exceeded` and re-reserves
/// (C-17.4) instead of an `invalid_request`. A no-op for an unknown, foreign or already
/// finished reservation.
pub fn finish_upload_reservation(
    tx: &mut (impl WriteTx + ?Sized),
    id: &str,
    space: &[u8; 16],
    writer: &[u8; 32],
) -> Result<(), StoreError> {
    let k = tables::reservation::key(id);
    let Some(mut row) = tables::reservation::T.get(tx, &k)? else {
        return Ok(());
    };
    if row.space_id != *space || row.writer != *writer || row.consumed >= row.bytes {
        return Ok(());
    }
    let left = row.bytes - row.consumed;
    sub_clamped(
        tx,
        tables::acct_reserved::T,
        &tables::acct_reserved::key(&row.owner),
        left,
    )?;
    sub_clamped(
        tx,
        tables::ns_reserved::T,
        &tables::ns_reserved::key(&row.owner, &row.namespace),
        left,
    )?;
    sub_clamped(
        tx,
        tables::writer_reserved::T,
        &tables::writer_reserved::key(&row.space_id, &row.writer),
        left,
    )?;
    row.bytes = row.consumed;
    tables::reservation::T.put(tx, &k, &row)
}

/// The reservation of an upload (S-10.6.3 step 1): it must exist, belong to `space` and
/// `writer`, and be unexpired, else `invalid_request`. Returns the remaining budget.
pub async fn upload_reservation(
    state: &AppState,
    id: &str,
    space: [u8; 16],
    writer: [u8; 32],
) -> ApiResult<u64> {
    let id = id.to_string();
    let now = state.now_ms();
    run_read(state.meta.clone(), move |tx| {
        let r = tables::reservation::T
            .get(tx, &tables::reservation::key(&id))?
            .filter(|r| r.space_id == space && r.writer == writer && r.expires_ms > now)
            .ok_or_else(|| ApiError::invalid("unknown or expired reservation"))?;
        Ok::<_, ApiError>(r.bytes.saturating_sub(r.consumed))
    })
    .await
}

/// How a batch is accepted (S-9.5.4).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BatchQuota {
    /// The space is not over quota.
    Normal,
    /// Over quota, but every op is free (tombstones, objections, paired tree deletes).
    Free,
    /// Over quota, accepted under the daily allowance of UTC day `day`.
    Allowance { day: u32 },
}

/// Spec 11.4 / S-9.5.4 "free" batch: every op is a `tombstone`, an `objection`, or a
/// `tree` op with a 256-byte `ct` whose `node_tag` is the `node_tag` of a `tombstone`
/// op in the same batch (the client's delete, SI-62).
pub fn is_free_batch(batch: &Batch) -> bool {
    batch.ops.iter().all(|op| match op.kind() {
        OpKind::Tombstone | OpKind::Objection => true,
        OpKind::Tree => {
            op.ct.0.len() == TREE_DELETE_CT_LEN
                && batch
                    .ops
                    .iter()
                    .any(|t| t.kind() == OpKind::Tombstone && t.node_tag == op.node_tag)
        }
        _ => false,
    })
}

/// Every op's canonical encoding is under 4 KiB (spec 11.4 "other ops under 4 KiB").
pub fn all_ops_small(batch: &Batch) -> bool {
    batch
        .ops
        .iter()
        .all(|op| op.to_cbor().len() < SMALL_OP_BYTES)
}

/// UTC day number of `now`.
pub fn utc_day(now: Ms) -> u32 {
    u32::try_from(now.div_euclid(DAY)).unwrap_or(0)
}

/// S-9.2 step 11 (S-9.5.4; spec 11.4): accept if `over_quota(S, writer)` is false;
/// otherwise accept a free batch, or a batch of small ops within the space's 1 MiB/day
/// allowance; else `quota_exceeded`. Pure check; [`record_batch_quota`] charges the
/// allowance after the commit rules passed.
#[allow(clippy::too_many_arguments)]
pub fn batch_quota(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    space_id: &[u8; 16],
    space: &SpaceRow,
    writer: &[u8; 32],
    batch: &Batch,
    batch_len: usize,
    now: Ms,
) -> Result<BatchQuota, ApiError> {
    if !over_quota(
        state,
        tx,
        &space.owner,
        &space.namespace,
        Some(space_id),
        writer,
        now,
    )? {
        return Ok(BatchQuota::Normal);
    }
    if is_free_batch(batch) {
        return Ok(BatchQuota::Free);
    }
    let day = utc_day(now);
    let spent =
        counter_u64(tables::overquota_day::T.get(tx, &tables::overquota_day::key(space_id, day))?);
    if all_ops_small(batch) && spent.saturating_add(batch_len as u64) <= OVERQUOTA_DAILY_BYTES {
        return Ok(BatchQuota::Allowance { day });
    }
    Err(quota_exceeded("over quota"))
}

/// The allowance charge of S-9.2 step 14: `overquota_day[S, day] += len` for a batch
/// accepted under the allowance (free and normal batches add nothing).
pub fn record_batch_quota(
    tx: &mut (impl WriteTx + ?Sized),
    space_id: &[u8; 16],
    q: BatchQuota,
    batch_len: usize,
) -> Result<(), StoreError> {
    if let BatchQuota::Allowance { day } = q {
        add_u64(
            tx,
            tables::overquota_day::T,
            &tables::overquota_day::key(space_id, day),
            batch_len as u64,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_proto::codec::Bytes as CBytes;
    use fsync_proto::ids::{
        AccountId, DeviceId, EdgesHash, Hash32, Head, ManifestId, NodeTag, SpaceId, VersionId,
    };
    use fsync_proto::op::{ObjectionPlain, OpEnvelope, OpPlain, TombstonePlain, VersionPlain};

    #[test]
    fn available_room_respects_the_tightest_limit_without_saturating() {
        let mut capacity = Capacity {
            remaining: u64::MAX,
            writer_reserved: 0,
        };
        capacity.bound(100, 10, 20, 70, "owner").unwrap();
        capacity.bound(200, 0, 0, 70, "namespace").unwrap();
        assert_eq!(capacity.remaining, 70);
        capacity
            .bound(u64::MAX, u64::MAX - 10, 3, 7, "writer")
            .unwrap();
        assert_eq!(capacity.remaining, 7);
        for (reserved, bytes) in [(3, 8), (11, 0)] {
            let err = capacity
                .bound(u64::MAX, u64::MAX - 10, reserved, bytes, "writer")
                .unwrap_err();
            assert_eq!(err.code(), &ErrorCode::QuotaExceeded);
        }
    }

    fn op(plain: OpPlain, node: u8, ct_len: usize) -> OpEnvelope {
        OpEnvelope {
            ct: CBytes(vec![0xAB; ct_len]),
            epoch: 0,
            nonce: [1; 24],
            plain,
            suite: 1,
            version: 1,
            node_tag: NodeTag([node; 32]),
        }
    }

    fn tombstone(node: u8) -> OpEnvelope {
        op(
            OpPlain::Tombstone(TombstonePlain {
                parents: vec![VersionId([2; 32])],
                version_id: VersionId([3; 32]),
            }),
            node,
            256,
        )
    }

    fn version(node: u8, ct_len: usize) -> OpEnvelope {
        op(
            OpPlain::Version(VersionPlain {
                parents: vec![],
                edges_hash: EdgesHash([4; 32]),
                version_id: VersionId([5; 32]),
                manifest_id: ManifestId([6; 32]),
            }),
            node,
            ct_len,
        )
    }

    fn batch(ops: Vec<OpEnvelope>) -> Batch {
        Batch {
            ops,
            sig: CBytes(vec![]),
            root: Hash32([0; 32]),
            suite: 1,
            seen_seq: 0,
            space_id: SpaceId([0; 16]),
            device_id: DeviceId([0; 16]),
            seen_head: Head([0; 32]),
            account_id: AccountId([0; 32]),
            device_seq: 1,
            keyring_len: 2,
        }
    }

    /// spec 11.4 "tombstones and version removals MUST be accepted" / S-9.5.4, SI-62: a
    /// client delete (tombstone + its 256-byte tree delete) and objections are free.
    #[test]
    fn free_batches_spec_11_4() {
        assert!(is_free_batch(&batch(vec![tombstone(1)])));
        assert!(is_free_batch(&batch(vec![
            tombstone(1),
            op(OpPlain::Tree, 1, TREE_DELETE_CT_LEN)
        ])));
        assert!(is_free_batch(&batch(vec![op(
            OpPlain::Objection(ObjectionPlain { checkpoint_n: 3 }),
            0,
            256
        )])));
        // A tree op of another node, a larger tree op, or any other kind is not free.
        assert!(!is_free_batch(&batch(vec![
            tombstone(1),
            op(OpPlain::Tree, 2, TREE_DELETE_CT_LEN)
        ])));
        assert!(!is_free_batch(&batch(vec![
            tombstone(1),
            op(OpPlain::Tree, 1, 512)
        ])));
        assert!(!is_free_batch(&batch(vec![op(OpPlain::Tree, 1, 256)])));
        assert!(!is_free_batch(&batch(vec![tombstone(1), version(1, 256)])));
        assert!(!is_free_batch(&batch(vec![op(OpPlain::Meta, 1, 256)])));
    }

    /// spec 11.4 "other ops under 4 KiB": the canonical encoding of every op is < 4096.
    #[test]
    fn small_ops_spec_11_4() {
        assert!(all_ops_small(&batch(vec![
            version(1, 256),
            version(2, 3584)
        ])));
        let big = version(1, 4096);
        assert!(big.to_cbor().len() >= SMALL_OP_BYTES);
        assert!(!all_ops_small(&batch(vec![version(2, 256), big])));
    }

    #[test]
    fn utc_days() {
        assert_eq!(utc_day(0), 0);
        assert_eq!(utc_day(DAY - 1), 0);
        assert_eq!(utc_day(DAY), 1);
        assert_eq!(utc_day(-1), 0);
    }
}
