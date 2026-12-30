//! Opt-in, server-visible relationships. The index is a projection of signed
//! commands. An obsolete index entry is never an authorization decision.
mod archive;
mod cleanup;
mod db;
mod delivery;
mod feed;
mod mutate;
mod query;
mod removals;
#[cfg(test)]
mod workload;
pub use archive::archive;
pub(crate) use archive::retain_entry;
pub use cleanup::page as cleanup_page;
pub(crate) use cleanup::{maintain, purge_source};
pub use delivery::{current, deliver, deliver_batch, deliver_links, fetch, inspect};
pub(crate) use feed::follow_additions;
pub use feed::{acknowledge, attest, compact, expire_cursors, follow};
pub(crate) use query::cursor_key;
pub use query::query;

/// Prefixes read by the external reference benchmark. Keep the storage
/// layout private to this module in production builds.
#[cfg(feature = "testing")]
pub mod measurement {
    /// Index rows left for path maintenance.
    pub const PATHS: [u8; 1] = [super::db::PATHS];
    /// Pending cleanup jobs.
    pub const CLEANUP: [u8; 1] = [super::db::CLEANUP];
    /// Retained media references.
    pub const MEDIA: [u8; 1] = [super::db::MEDIA];
    /// Delivery rows for one generation of a reference.
    pub const GENERATION_DELIVERY: [u8; 1] = [super::db::GENERATION_DELIVERY];
}

use self::db::*;
use super::state::{Need, SpaceAuth, authorize_space};
use crate::{
    auth::Principal,
    clock::Ms,
    error::{ApiError, ApiResult},
    state::AppState,
    store::{Dir, KeyRange, ReadTx, StoreError, WriteTx, tables},
};
use fsync_proto::{
    Bytes, Decode, Encode, ErrorCode,
    ids::{AccountId, Hash32, LibraryId, MemberId, RefId, SpaceId},
    references::*,
};

fn gone() -> ApiError {
    ApiError::new(ErrorCode::Gone)
}
fn changed() -> ApiError {
    ApiError::new(ErrorCode::PolicyChanged)
}
fn conflict() -> ApiError {
    ApiError::new(ErrorCode::RevisionConflict)
}

/// Called even when a serving process temporarily disables new shared requests.
/// A membership write can never bypass the control log for an enrolled audience.
pub(crate) fn keyring_changed(
    tx: &mut (impl WriteTx + ?Sized),
    space: [u8; 16],
    h: Option<(&tables::HeadRow, &fsync_proto::keyring::state::KeyringState)>,
) -> DbResult<()> {
    let space = SpaceId(space);
    let Some(id) = cbor::<LibraryId>(tx, origin(space))? else {
        return Ok(());
    };
    let mut lib: Library = load(tx, key(LIBRARY, id))?.ok_or_else(bad)?;
    // Active audience spaces can outlive a deleted source. Never append
    // keyring history into a library being reclaimed by the purge worker.
    if lib.source != space
        && !tables::space::T
            .get(tx, &tables::space::key(&lib.source.0))?
            .is_some_and(|s| s.status == "active")
    {
        return Ok(());
    }
    set_deadline(
        tx,
        id,
        space,
        h.and_then(|(_, state)| audience_deadline(state, state.len())),
    )?;
    let (change, hash) = match h {
        Some((row, state)) => {
            let epoch = Epoch::at(state, row.keyring_len).ok_or_else(bad)?;
            let previous = cbor::<Epoch>(tx, audience_key(id, space))?.ok_or_else(bad)?;
            if previous == epoch {
                return Ok(());
            }
            if previous.space != space || epoch.space != space || previous.length >= epoch.length {
                return Err(bad());
            }
            put_cbor(tx, audience_key(id, space), &epoch)?;
            let digest = epoch.digest();
            (Change::Keyring(epoch), digest)
        }
        None => {
            if lib.source != space {
                archive::close(
                    tx,
                    id,
                    space,
                    lib.cut.checked_add(1).ok_or(StoreError::TooLarge)?,
                )?;
            }
            (Change::Closed(space), Change::closed_digest(space))
        }
    };
    // A user who just lost access will no longer be a current member.
    // Never skip a membership or closure event based on today's membership.
    feed::control(tx, id, &mut lib, None)?;
    lib.append(tx, id, change, Some(hash))
}

struct Request<'a> {
    state: &'a AppState,
    principal: &'a Principal,
    id: LibraryId,
    now: Ms,
}

impl Request<'_> {
    fn account(&self) -> ApiResult<AccountId> {
        match self.principal {
            Principal::Session { session, .. } if session.expires_ms > self.now => {
                Ok(AccountId(session.account_id))
            }
            _ => Err(ApiError::unauthorized()),
        }
    }

    fn auth(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        space: SpaceId,
        need: Need,
    ) -> ApiResult<SpaceAuth> {
        self.account()?;
        authorize_space(
            &self.state.chains,
            tx,
            self.principal,
            space.0,
            need,
            self.now,
        )
    }

    fn space_epoch(&self, tx: &mut (impl ReadTx + ?Sized), auth: &SpaceAuth) -> ApiResult<Epoch> {
        let view = self
            .state
            .keyrings
            .load(tx, &auth.space_id)?
            .ok_or_else(changed)?;
        Epoch::at(&view, view.len()).ok_or_else(changed)
    }

    fn owner_epoch(&self, tx: &mut (impl ReadTx + ?Sized), space: SpaceId) -> ApiResult<Epoch> {
        let auth = self.auth(tx, space, Need::Owner)?;
        self.space_epoch(tx, &auth)
    }

    fn library(&self, tx: &mut (impl ReadTx + ?Sized)) -> ApiResult<Library> {
        let lib: Library = load(tx, key(LIBRARY, self.id))?.ok_or_else(ApiError::not_found)?;
        let row = tables::space::T
            .get(tx, &tables::space::key(&lib.source.0))?
            .filter(|s| s.status == "active")
            .ok_or_else(ApiError::not_found)?;
        if row.owner != lib.owner.0
            || row.namespace != lib.namespace
            || lib.readable != (row.confidentiality == fsync_proto::Confidentiality::Plaintext)
        {
            return Err(changed());
        }
        Ok(lib)
    }

    fn owner(&self, tx: &mut (impl ReadTx + ?Sized), lib: &Library) -> ApiResult<()> {
        if self.account()? != lib.owner {
            return Err(ApiError::not_found());
        }
        self.auth(tx, lib.source, Need::Owner)?;
        Ok(())
    }

    fn enroll(&self, tx: &mut dyn WriteTx, plan: &Enrollment) -> ApiResult<Library> {
        if tx.get(T, key(LIBRARY, self.id).as_slice())?.is_some()
            || tx.get(T, origin(plan.source.space).as_slice())?.is_some()
        {
            return Err(conflict());
        }
        let source = self.auth(tx, plan.source.space, Need::Owner)?;
        if plan.instance != self.state.cfg.public_url
            || plan.namespace != source.space.namespace
            || plan.readable
                != (source.space.confidentiality == fsync_proto::Confidentiality::Plaintext)
            || plan.source != self.space_epoch(tx, &source)?
        {
            return Err(changed());
        }
        self.first_deadline(tx, plan.source.space)?;
        put_cbor(tx, origin(plan.source.space), &self.id)?;
        put_cbor(tx, audience_key(self.id, plan.source.space), &plan.source)?;
        Ok(Library {
            owner: self.account()?,
            source: plan.source.space,
            namespace: plan.namespace.clone(),
            readable: plan.readable,
            retention: plan.retention_ms,
            sequence: 0,
            digest: Hash32::default(),
            cut: 0,
            query_floor: 0,
            checkpoint: None,
            published: 0,
        })
    }

    // A v1 library has one common administrative owner. One current device must
    // hold both grants. Never infer share authority from object write access.
    fn first_deadline(&self, tx: &mut dyn WriteTx, space: SpaceId) -> ApiResult<()> {
        let view = self
            .state
            .keyrings
            .load(tx, &space.0)?
            .ok_or_else(changed)?;
        set_deadline(tx, self.id, space, audience_deadline(&view, view.len()))?;
        Ok(())
    }
    fn bind(&self, tx: &mut dyn WriteTx, lib: &Library, expected: &Epoch) -> ApiResult<()> {
        let auth = match self.auth(tx, expected.space, Need::Owner) {
            // The signed epoch was read from this space's keyring, so it did
            // exist. The caller already proved ownership of this library. Say
            // that the audience has ended, so a queued grant is not retried.
            Err(e) if e.code() == &ErrorCode::NotFound => return Err(gone()),
            outcome => outcome?,
        };
        if auth.space.owner != lib.owner.0
            || auth.space.namespace != lib.namespace
            || (auth.space.confidentiality == fsync_proto::Confidentiality::Plaintext)
                != lib.readable
            || self.space_epoch(tx, &auth)? != *expected
        {
            return Err(changed());
        }
        match cbor::<LibraryId>(tx, origin(expected.space))? {
            None => {
                self.first_deadline(tx, expected.space)?;
                put_cbor(tx, origin(expected.space), &self.id)?;
                put_cbor(tx, audience_key(self.id, expected.space), expected)?;
            }
            Some(id) if id != self.id => return Err(conflict()),
            _ => (),
        }
        Ok(())
    }

    fn verify(&self, tx: &mut (impl ReadTx + ?Sized), op: &Signed) -> ApiResult<()> {
        let account = self.account()?;
        let author = &op.statement.author;
        if author.account != account
            || !matches!(self.principal, Principal::Session{session,..} if session.device_id == author.device.0)
        {
            return Err(ApiError::unauthorized());
        }
        let chain = self
            .state
            .chains
            .load(tx, &account.0)?
            .ok_or_else(ApiError::unauthorized)?;
        if !chain.is_primary_holder(&author.device) || !op.verify_author(&chain) {
            return Err(ApiError::invalid("invalid shared reference statement"));
        }
        Ok(())
    }
}

/// Serialize an undo with admission of the uncertain request. A zero cut
/// reserves a previously unused deduplication slot. It is never a receipt
/// on the wire, a history event, or evidence authorizing key delivery.
pub fn withdraw_link(
    state: &AppState,
    tx: &mut dyn WriteTx,
    principal: &Principal,
    q: &WithdrawLink,
) -> ApiResult<Withdrawal> {
    if !state.cfg.shared_refs {
        return Err(ApiError::not_found());
    }
    let req = Request {
        state,
        principal,
        id: q.library,
        now: state.now_ms(),
    };
    let lib = req.library(tx)?;
    req.owner(tx, &lib)?;
    if q.operation.is_zero() || q.record.is_zero() {
        return Err(ApiError::invalid("invalid withdrawal"));
    }
    let at = key(RECEIPT, q.library).id(&lib.owner.0).id(&q.operation.0);
    if let Some(r) = cbor::<Receipt>(tx, at.clone())? {
        if r.record != q.record {
            return Err(conflict());
        }
        return Ok(Withdrawal {
            accepted: (r.cut != 0).then_some(r),
        });
    }
    put_cbor(
        tx,
        at,
        &Receipt {
            operation: q.operation,
            record: q.record,
            policy: Head::ZERO,
            cut: 0,
            existing: None,
        },
    )?;
    Ok(Withdrawal { accepted: None })
}

/// Admit a bounded run of new objects, collections or associations in
/// order. A failed precondition aborts the whole transaction. Each member
/// also remains independently replayable through the original endpoint.
pub fn commit_batch(
    state: &AppState,
    tx: &mut dyn WriteTx,
    principal: &Principal,
    ops: &[Signed],
) -> ApiResult<Vec<Receipt>> {
    if !(2..=usize::from(MAX_IMPORT_ROWS)).contains(&ops.len()) {
        return Err(ApiError::invalid("invalid import size"));
    }
    let first = &ops[0].statement;
    let mut ids = std::collections::BTreeSet::new();
    let mut saved = Vec::with_capacity(ops.len());
    for op in ops {
        let s = &op.statement;
        if s.library != first.library
            || s.author != first.author
            || std::mem::discriminant(&s.action) != std::mem::discriminant(&first.action)
            || !matches!(
                s.action,
                Action::Create(_)
                    | Action::Collect(Collection { previous: None, .. })
                    | Action::Link(_)
            )
            || !ids.insert(s.operation)
        {
            return Err(ApiError::invalid(
                "expected independent rows of the same kind",
            ));
        }
        let r = commit(state, tx, principal, op)?;
        if r.existing.is_some() {
            // A duplicate has no event, so later predicted control heads
            // cannot be valid. Resolve duplicates one at a time.
            return Err(conflict());
        }
        saved.push(r);
    }
    Ok(saved)
}

/// Replays return only the original receipt, never cached payload or keys.
pub fn commit(
    state: &AppState,
    tx: &mut dyn WriteTx,
    principal: &Principal,
    op: &Signed,
) -> ApiResult<Receipt> {
    let s = &op.statement;
    let id = s.library;
    let req = Request {
        state,
        principal,
        id,
        now: state.now_ms(),
    };
    if !state.cfg.shared_refs || (s.action.needs_grants() && !state.cfg.shared_ref_grants) {
        return Err(ApiError::not_found());
    }
    req.verify(tx, op)?;
    let dedup = key(RECEIPT, id).id(&s.author.account.0).id(&s.operation.0);
    let record = s.digest();
    if let Some(saved) = cbor::<Receipt>(tx, dedup.clone())? {
        return if saved.cut == 0 {
            Err(gone())
        } else if record == saved.record {
            Ok(saved)
        } else {
            Err(conflict())
        };
    }
    if s.expires_ms <= req.now.max(0) as u64 {
        return Err(changed());
    }
    let mut lib = match &s.action {
        Action::Enroll(e) => req.enroll(tx, e)?,
        _ => req.library(tx)?,
    };
    // A collection writer may annotate and an admin may unlink. All other actions
    // require the source owner, with separate audience approval on every grant.
    if !matches!(s.action, Action::Annotate(_) | Action::Unlink(_)) {
        req.owner(tx, &lib)?;
    } else {
        req.collection_rights(tx, &lib, &s.author, &s.action)?;
    }
    if lib.head() != s.policy {
        return Err(changed());
    }
    let existing = req.apply(tx, &mut lib, &s.action, record)?;
    if s.action.releases_content() {
        check_deadline(tx, &lib, s)?;
    }
    if existing.is_none() {
        feed::record_change(tx, id, &mut lib, &s.action)?;
        lib.append(
            tx,
            id,
            Change::Operation(Bytes(op.to_cbor())),
            s.action.controls_access().then_some(record),
        )?;
    }
    let result = Receipt {
        operation: s.operation,
        record,
        policy: lib.head(),
        cut: lib.cut,
        existing,
    };
    put_cbor(tx, dedup, &result)?;
    Ok(result)
}

/// Recover the original owner-approved scope from its source. Check the
/// current source owner even when the system has no enrollment to return.
pub fn locate(
    state: &AppState,
    tx: &mut dyn ReadTx,
    principal: &Principal,
    q: &Locate,
) -> ApiResult<Option<Signed>> {
    if !state.cfg.shared_refs || q.minimum != VERSION || q.source.is_zero() {
        return Err(ApiError::not_found());
    }
    let mut req = Request {
        state,
        principal,
        id: LibraryId::default(),
        now: state.now_ms(),
    };
    req.auth(tx, q.source, Need::Owner)?;
    let Some(id) = cbor::<LibraryId>(tx, origin(q.source))? else {
        return Ok(None);
    };
    req.id = id;
    let lib = req.library(tx)?;
    if lib.source != q.source {
        return Err(conflict());
    }
    req.owner(tx, &lib)?;
    let first = signed(tx, id, 1)?;
    if !matches!(&first.statement.action,Action::Enroll(e) if e.source.space==q.source) {
        return Err(bad().into());
    }
    Ok(Some(first))
}

/// Full signed history belongs to the owner. A filtered reader uses the feed.
pub fn history(
    state: &AppState,
    tx: &mut dyn ReadTx,
    principal: &Principal,
    q: &History,
) -> ApiResult<Journal> {
    if !state.cfg.shared_refs {
        return Err(ApiError::not_found());
    }
    let req = Request {
        state,
        principal,
        id: q.library,
        now: state.now_ms(),
    };
    let lib = req.library(tx)?;
    req.owner(tx, &lib)?;
    if q.after > lib.cut || q.budget < 256 {
        return Err(ApiError::invalid("invalid reference history range"));
    }
    let prefix = key(EVENT, q.library);
    let start = event_key(q.library, q.after);
    let mut upper = Vec::new();
    let range = KeyRange::prefix(prefix.as_slice(), &mut upper)
        .with_start(std::ops::Bound::Excluded(start.as_slice()));
    let budget = (q.budget as usize).min(1_048_576) - 128;
    let rows = tx.scan_capped(T, range, 256, Dir::Asc, budget)?;
    let mut changes = Vec::new();
    let mut bytes = 0;
    for (key, value) in rows {
        if bytes + value.len() > budget {
            break;
        }
        if key != event_key(q.library, q.after + changes.len() as u64 + 1).as_slice() {
            return Err(bad().into());
        }
        bytes += value.len();
        changes.push(decode(&value)?);
    }
    if changes.is_empty() && q.after != lib.cut {
        return Err(ApiError::new(ErrorCode::BatchTooLarge));
    }
    Ok(Journal {
        cut: lib.cut,
        policy: lib.head(),
        changes,
    })
}
