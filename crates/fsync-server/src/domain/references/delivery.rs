//! Two-phase publication. Mutations carry only commitments to reader keys.
//! Validation before the second write includes the current policy, exact
//! approved path, certificate, revision and generation, even for a retry.
use super::mutate::{active_path, live_album, live_object, relation};
use super::*;
use crate::domain::manifests::{ReadChunk, plan_chunks};
use crate::store::K;
use fsync_crypto::wrap::{KEM_WRAP_LEN, SYM_WRAP_LEN};

// A generation opening outlives its first descriptor. Single-revision
// openings expire together on the next edit. Prefixes include the unique
// journal position so delayed cleanup cannot touch a later incarnation.
fn opening_key(id: LibraryId, obj: &Object, event: u64, path: &Path) -> K {
    let prefix = if obj.distributed_by == event {
        key(GENERATION_DELIVERY, id).u64(event)
    } else {
        key(DELIVERY, id).u64(obj.event).u64(event)
    };
    prefix.id(&[path.kind as u8]).id(&path.id.0)
}
fn wrap_key(id: LibraryId, event: u64) -> K {
    key(WRAP, id).u64(event)
}

pub(super) fn retire(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    event: u64,
    old: &Object,
    keep: u64,
) -> DbResult<()> {
    if old.distribution.is_some() {
        tx.delete(T, wrap_key(id, old.event).as_slice())?;
        if old.distributed_by != keep {
            cleanup::schedule(
                tx,
                id,
                event,
                key(GENERATION_DELIVERY, id).u64(old.distributed_by),
            )?;
        }
    }
    if old.individual {
        cleanup::schedule(tx, id, event, key(DELIVERY, id).u64(old.event))?;
    }
    Ok(())
}

pub(super) enum PathChange {
    Refresh,
    Remove,
}

pub(super) fn retire_path(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    ep: &Endpoint,
    path: Path,
    row: &Association,
    change: PathChange,
) -> DbResult<()> {
    let Some(obj) = load::<Object>(tx, alias(OBJECT, id, ep.id))?.filter(|o| o.live(ep)) else {
        // The lifetime ended. Its entire prefix was already queued.
        return Ok(());
    };
    // Refresh only supersedes single-revision openings. A concurrent
    // publisher may already have prepared an edit for this generation.
    // Material is still restricted to the current membership epoch, and
    // a rotation or a revoked path retires its generation opening too.
    let generation = match change {
        PathChange::Remove => obj.distribution.map(|_| obj.distributed_by),
        PathChange::Refresh => None,
    };
    for event in [Some(row.event), row.refresh, generation]
        .into_iter()
        .flatten()
    {
        tx.delete(T, opening_key(id, &obj, event, &path).as_slice())?;
    }
    Ok(())
}

fn commit_once<V: Encode>(tx: &mut dyn WriteTx, k: K, v: &V) -> ApiResult<bool> {
    let bytes = v.to_cbor();
    if let Some(old) = tx.get(T, k.as_slice())? {
        if old != bytes {
            return Err(conflict());
        }
        return Ok(false);
    }
    tx.put(T, k.as_slice(), &bytes)?;
    Ok(true)
}

/// Release a previously committed envelope. Never accepts a body for a rejected
/// operation. The recipient still needs a valid path at the time of every read.
pub fn deliver(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    d: &Delivery,
) -> ApiResult<Receipt> {
    deliver_group(state, tx, p, d, &[], None)
}

/// Release one bounded group of generation openings. The caller commits
/// the transaction only after every opening has passed the single-path checks.
pub fn deliver_batch(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    batch: &DeliveryBatch,
) -> ApiResult<Receipt> {
    if batch.additional.is_empty()
        || batch.additional.len() >= MAX_DELIVERY_PATHS
        || batch.first.opening.is_none()
    {
        return Err(ApiError::invalid("invalid delivery batch size"));
    }
    deliver_group(state, tx, p, &batch.first, &batch.additional, None)
}

/// Release the encrypted openings of a run of link additions. Verify the
/// authority chain backwards from the current head. Every step must be a
/// live link whose exact signed predecessor is the next required head.
/// A gap, revocation or membership change aborts all writes.
pub fn deliver_links(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    links: &[Delivery],
) -> ApiResult<Vec<Receipt>> {
    if !state.cfg.shared_ref_grants {
        return Err(ApiError::not_found());
    }
    if !(2..=usize::from(MAX_IMPORT_ROWS)).contains(&links.len()) {
        return Err(ApiError::invalid("invalid association delivery size"));
    }
    let id = links[0].library;
    let mut required = Request {
        state,
        principal: p,
        id,
        now: state.now_ms(),
    }
    .library(tx)?
    .head();
    let mut saved = Vec::with_capacity(links.len());
    for d in links.iter().rev() {
        if d.library != id || d.opening.is_none() || d.wrap.is_some() {
            return Err(ApiError::invalid(
                "expected association openings for one library",
            ));
        }
        saved.push(deliver_group(state, tx, p, d, &[], Some(&mut required))?);
    }
    saved.reverse();
    Ok(saved)
}

fn deliver_group(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    d: &Delivery,
    additional: &[Opening],
    suffix: Option<&mut Head>,
) -> ApiResult<Receipt> {
    let req = Request {
        state,
        principal: p,
        id: d.library,
        now: state.now_ms(),
    };
    if !state.cfg.shared_ref_grants || (d.opening.is_none() && d.wrap.is_none()) {
        return Err(ApiError::not_found());
    }
    let id = d.library;
    let mut lib = req.library(tx)?;
    req.owner(tx, &lib)?;
    if lib.readable {
        return Err(ApiError::invalid("no envelopes for a readable source"));
    }
    let receipt = cbor::<Receipt>(tx, key(RECEIPT, id).id(&lib.owner.0).id(&d.operation.0))?
        .ok_or_else(ApiError::not_found)?;
    if receipt.cut == 0
        || receipt.existing.is_some()
        || d.record != receipt.record
        || receipt.policy != suffix.as_deref().cloned().unwrap_or_else(|| lib.head())
    {
        return Err(changed());
    }
    let event = receipt.cut;
    let s = signed(tx, id, event)?.statement;
    // The signed expiry was bounded to the affected audiences at commit.
    // A later membership change invalidates the receipt's policy above.
    if s.expires_ms <= req.now.max(0) as u64 {
        return Err(changed());
    }
    if s.digest() != d.record || s.operation != d.operation {
        return Err(conflict());
    }
    if let Some(previous) = suffix {
        if !matches!(s.action, Action::Link(_))
            || s.policy.advance(d.record).as_ref() != Some(&receipt.policy)
        {
            return Err(changed());
        }
        *previous = s.policy.clone();
    }
    let mut posted = false;
    if let Some(wrap) = &d.wrap {
        let Action::Update(rev) = &s.action else {
            return Err(changed());
        };
        let o = live_object(tx, id, &rev.object)?;
        if o.event != event
            || wrap.0.len() != SYM_WRAP_LEN
            || rev.distribution.as_ref().map(|d| d.wrap) != Some(committed(&wrap.0))
        {
            return Err(conflict());
        }
        posted |= commit_once(tx, wrap_key(id, event), wrap)?;
    }
    if !additional.is_empty() && !matches!(s.action, Action::Update(_)) {
        return Err(ApiError::invalid("batch requires a generation update"));
    }
    let mut epochs = std::collections::BTreeMap::new();
    let mut previous = None;
    for opening in d.opening.iter().chain(additional) {
        let e = &opening.envelope;
        if previous.is_some_and(|last| last >= e.path.order()) {
            return Err(ApiError::invalid("unordered delivery batch"));
        }
        previous = Some(e.path.order());
        let (_, row, object, space) = active_path(tx, id, &e.path)?;
        if e.sealed.0.len() != KEM_WRAP_LEN || space != e.audience.space {
            return Err(changed());
        }
        // A batch shares one transaction snapshot. Check each distinct
        // audience once, and compare every opening to that exact epoch.
        if let std::collections::btree_map::Entry::Vacant(slot) = epochs.entry(space) {
            let epoch = req.owner_epoch(tx, space)?;
            let certificate = req.certificate(tx, &epoch)?.statement.digest();
            slot.insert((epoch, certificate));
        }
        let (epoch, certificate) = epochs.get(&space).ok_or_else(bad)?;
        if epoch != &e.audience || *certificate != e.certificate {
            return Err(changed());
        }
        let mut current = live_object(tx, id, &object)?;
        if row.refresh.is_some_and(|later| later > event) {
            return Err(changed());
        }
        let expected = match &s.action {
            Action::Link(l) if row.event == event && l.revision == current.revision => l.delivery,
            Action::Grant(g) if row.event == event && g.revision == current.revision => g.delivery,
            Action::Refresh(r) if row.refresh == Some(event) && r.revision == current.revision => {
                Some(r.delivery)
            }
            Action::Update(r) if current.distributed_by == event && r.object == object => {
                r.distribution.as_ref().filter(|d| d.rotate).map(|d| d.root)
            }
            _ => None,
        }
        .ok_or_else(changed)?;
        if !opening.branch.verifies(e.digest(), expected) {
            return Err(conflict());
        }
        posted |= commit_once(tx, opening_key(id, &current, event, &e.path), opening)?;
        if current.distributed_by != event && !current.individual {
            current.individual = true;
            put(tx, alias(OBJECT, id, object.id), &current)?;
        }
    }
    if posted {
        let object = match &s.action {
            Action::Link(l) => l.key.object.id,
            Action::Grant(g) => g.object.id,
            Action::Refresh(r) => r.object.id,
            Action::Update(r) => r.object.id,
            _ => return Err(bad().into()),
        };
        feed::publish(tx, id, &mut lib, Some(object))?;
    }
    Ok(receipt)
}

impl Request<'_> {
    pub(super) fn material(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        obj: &Object,
        row: &Association,
        path: &Path,
        audience: &Epoch,
    ) -> ApiResult<Option<Material>> {
        // A replacement or a new link conveys only its approved current revision.
        // A generation commitment covers subsequent edits until the next rotation.
        let id = self.id;
        let mut candidates = vec![];
        if let Some(n) = row.refresh {
            candidates.push(n);
        }
        candidates.push(row.event);
        if obj.distribution.is_some() {
            candidates.push(obj.distributed_by);
        }
        for event in candidates {
            let Some(opening) = cbor::<Opening>(tx, opening_key(id, obj, event, path))? else {
                continue;
            };
            if opening.envelope.audience != *audience {
                continue;
            }
            let certificate = self.certificate(tx, audience)?;
            if certificate.statement.digest() != opening.envelope.certificate {
                continue;
            }
            let mut replacement = None;
            let mut wrap = None;
            if event == obj.distributed_by {
                wrap = cbor::<Bytes>(tx, wrap_key(id, obj.event))?;
                if wrap.is_none() {
                    continue;
                }
            } else {
                let command = signed(tx, id, event)?;
                let revision = match &command.statement.action {
                    Action::Link(l) => l.revision,
                    Action::Grant(g) => g.revision,
                    Action::Refresh(r) => r.revision,
                    _ => return Err(bad().into()),
                };
                if revision != obj.revision {
                    continue;
                }
                if row.refresh == Some(event) {
                    replacement = Some(command);
                }
            }
            return Ok(Some(Material {
                certificate,
                replacement,
                opening,
                wrap,
            }));
        }
        Ok(None)
    }

    pub(super) fn access(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        lib: &Library,
        target: &Endpoint,
        revision: Hash32,
        path: Option<&Path>,
    ) -> ApiResult<(Object, Option<(Association, Epoch)>)> {
        let approved = if let Some(path) = path {
            if !self.state.cfg.shared_ref_grants {
                return Err(ApiError::not_found());
            }
            let (_, row, ep, audience) = active_path(tx, self.id, path)?;
            if ep != *target {
                return Err(ApiError::not_found());
            }
            let auth = self.auth(tx, audience, Need::Read)?;
            Some((row, self.space_epoch(tx, &auth)?))
        } else {
            self.owner(tx, lib)?;
            None
        };
        let obj = live_object(tx, self.id, target)?;
        if revision != obj.revision {
            return Err(conflict());
        }
        Ok((obj, approved))
    }

    pub(super) fn evidence(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        lib: &Library,
        obj: &Object,
        row: &Association,
        path: &Path,
        audience: Epoch,
    ) -> ApiResult<Evidence> {
        let approval = signed(tx, self.id, row.event)?;
        let (policy, collection) = if let Action::Link(l) = &approval.statement.action {
            let policy = relation(tx, self.id, l.key.policy)?;
            let album = live_album(tx, self.id, &l.key.collection)?;
            (
                Some(signed(tx, self.id, policy.event)?),
                Some(signed(tx, self.id, album.event)?),
            )
        } else {
            (None, None)
        };
        let material = if lib.readable {
            None
        } else {
            self.material(tx, obj, row, path, &audience)?
        };
        Ok(Evidence {
            approval,
            policy,
            collection,
            audience,
            material,
        })
    }
}

pub(super) fn conceal(e: ApiError) -> ApiError {
    match e.code() {
        ErrorCode::NotMember
        | ErrorCode::KeyNotHeld
        | ErrorCode::NotAdmin
        | ErrorCode::Gone
        | ErrorCode::NotFound => ApiError::not_found(),
        _ => e,
    }
}

/// Return a single current revision and proof of the requested path. An indexed
/// association alone can never satisfy this call.
pub fn current(
    state: &AppState,
    tx: &mut dyn ReadTx,
    p: &Principal,
    q: &ReadCurrent,
) -> ApiResult<Current> {
    let req = Request {
        state,
        principal: p,
        id: q.library,
        now: state.now_ms(),
    };
    let lib = req.library(tx)?;
    let (obj, approved) = req
        .access(tx, &lib, &q.object, q.revision, q.path.as_ref())
        .map_err(conceal)?;
    let path = match (approved, q.path.as_ref()) {
        (Some((row, epoch)), Some(path)) => Some(req.evidence(tx, &lib, &obj, &row, path, epoch)?),
        _ => None,
    };
    Ok(Current {
        revision: signed(tx, q.library, obj.event)?,
        path,
    })
}

/// Resolve exactly one reachable container in the current revision. Do not
/// call the space-wide reachability search, even for a known manifest ID.
pub fn fetch(
    state: &AppState,
    tx: &mut dyn ReadTx,
    p: &Principal,
    q: &Fetch,
) -> ApiResult<ReadChunk> {
    let req = Request {
        state,
        principal: p,
        id: q.library,
        now: state.now_ms(),
    };
    let lib = req.library(tx)?;
    let (obj, _) = req
        .access(tx, &lib, &q.object, q.revision, q.path.as_ref())
        .map_err(conceal)?;
    let command = signed(tx, q.library, obj.event)?;
    let revision = command.statement.action.revision().ok_or_else(bad)?;
    let media = revision.media.as_ref().ok_or_else(ApiError::not_found)?;
    if q.via.len() > 64 {
        return Err(ApiError::invalid("reference submanifest depth"));
    }
    let mut parent = media.manifest.0;
    for child in &q.via {
        if tables::medge_set::T.get(tx, &tables::medge_set::key(&lib.owner.0, &parent, &child.0))?
            <= 0
        {
            return Err(ApiError::not_found());
        }
        parent = child.0;
    }
    let mut plan = plan_chunks(
        state,
        tx,
        lib.owner.0,
        std::iter::once((&parent, &q.chunk.0)),
    )
    .map_err(conceal)?;
    plan.chunks.pop().ok_or_else(ApiError::not_found)
}

/// Inspect service availability separately from signed approvals. An owner
/// losing a device between the two phases can repair the missing deliveries.
pub fn inspect(
    state: &AppState,
    tx: &mut dyn ReadTx,
    principal: &Principal,
    q: &Inspection,
) -> ApiResult<Readiness> {
    if !state.cfg.shared_refs || !state.cfg.shared_ref_grants {
        return Err(ApiError::not_found());
    }
    if q.paths.is_empty() || q.paths.len() > 64 {
        return Err(ApiError::invalid("invalid number of paths"));
    }
    let req = Request {
        state,
        principal,
        id: q.library,
        now: state.now_ms(),
    };
    let lib = req.library(tx)?;
    req.owner(tx, &lib)?;
    if lib.cut != q.cut || req.owner_epoch(tx, q.audience.space)? != q.audience {
        return Err(changed());
    }
    let mut ready = Vec::with_capacity(q.paths.len());
    for path in &q.paths {
        let (_, row, object, space) = active_path(tx, req.id, path)?;
        if space != q.audience.space {
            return Err(changed());
        }
        let current = live_object(tx, req.id, &object)?;
        ready.push(
            lib.readable
                || req
                    .material(tx, &current, &row, path, &q.audience)?
                    .is_some(),
        );
    }
    Ok(Readiness {
        cut: lib.cut,
        ready,
    })
}
