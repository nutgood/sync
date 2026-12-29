//! Authority, exact-incarnation compares and dual-index mutations.
use super::*;
use crate::domain::manifests::{check_manifest_ref, ref_manifest};
use crate::store::K;

fn fresh(tx: &mut dyn WriteTx, k: K) -> ApiResult<()> {
    if tx.get(T, k.as_slice())?.is_some() {
        Err(conflict())
    } else {
        Ok(())
    }
}

pub(super) fn live_object(
    tx: &mut (impl ReadTx + ?Sized),
    id: LibraryId,
    ep: &Endpoint,
) -> ApiResult<Object> {
    load::<Object>(tx, alias(OBJECT, id, ep.id))?
        .filter(|o| o.live(ep))
        .ok_or_else(gone)
}

pub(super) fn live_album(
    tx: &mut (impl ReadTx + ?Sized),
    id: LibraryId,
    ep: &Endpoint,
) -> ApiResult<Album> {
    load::<Album>(tx, alias(ALBUM, id, ep.id))?
        .filter(|a| !a.closed && a.generation == ep.incarnation)
        .ok_or_else(gone)
}

pub(super) fn relation(
    tx: &mut (impl ReadTx + ?Sized),
    id: LibraryId,
    policy: RefId,
) -> ApiResult<Relation> {
    load::<Relation>(tx, alias(RELATION, id, policy))?
        .filter(|r| !r.closed)
        .ok_or_else(gone)
}

fn check_version(obj: &Object, revision: Hash32) -> ApiResult<()> {
    if obj.revision != revision {
        return Err(conflict());
    }
    Ok(())
}

type PublicFields = Vec<(RefId, i64)>;

fn fields(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    lib: &Library,
    k: &LinkKey,
    attrs: &Attributes,
) -> ApiResult<(Hash32, Option<PublicFields>)> {
    let rel = relation(tx, id, k.policy)?;
    let record = signed(tx, id, rel.event)?.statement;
    let Action::Declare(p) = &record.action else {
        return Err(bad().into());
    };
    if !p.accepts(&attrs.public)
        || (!lib.readable && !attrs.body.0.is_empty() && attrs.body.0.len() < 40)
    {
        return Err(ApiError::invalid(
            "attributes do not match the approved disclosure",
        ));
    }
    let public =
        (!p.fields.is_empty()).then(|| attrs.public.iter().map(|v| (v.field, v.value)).collect());
    Ok((record.digest(), public))
}

fn association(event: u64, hash: Hash32) -> Association {
    Association {
        event,
        attributes: event,
        attribute_hash: hash,
        public: None,
        refresh: None,
        closed: false,
    }
}

// Replicas' clocks can disagree, and a clock can be stepped back. A deletion
// that appears to lie in the future has not aged at all: its owner can still
// restore it, and nothing may purge it yet.
fn trashed_for(now: Ms, at: Ms) -> u64 {
    now.saturating_sub(at).max(0) as u64
}

impl Request<'_> {
    pub(super) fn collection_rights(
        &self,
        tx: &mut dyn WriteTx,
        lib: &Library,
        author: &Author,
        action: &Action,
    ) -> ApiResult<()> {
        let (k, need) = match action {
            Action::Unlink(_) if self.account()? == lib.owner => return self.owner(tx, lib),
            Action::Unlink(k) => (k, Need::Admin),
            Action::Annotate(a) => (&a.key, Need::Write),
            _ => return Err(ApiError::unauthorized()),
        };
        let album = live_album(tx, self.id, &k.collection)?;
        let auth = match self.auth(tx, album.audience, need) {
            // After a deleted audience's terminal record, an exact replay has
            // already had its receipt checked. Tell a writer the operation
            // was rejected even if physical cleanup has not reached this album.
            Err(e)
                if e.code() == &ErrorCode::NotFound
                    && tx
                        .get(T, key(CLOSED, self.id).id(&album.audience.0).as_slice())?
                        .is_some() =>
            {
                return Err(gone());
            }
            outcome => outcome?,
        };
        if let Action::Annotate(a) = action
            && self.space_epoch(tx, &auth)? != a.audience
        {
            return Err(changed());
        }
        if self.account()? != lib.owner {
            self.contributor(tx, &auth, author)?;
            if matches!(action, Action::Annotate(_)) {
                // Index-only associations require independent access to both endpoints.
                let rel = relation(tx, self.id, k.policy)?;
                if !rel.grants {
                    return Err(ApiError::not_found());
                }
            }
        }
        Ok(())
    }

    // The owner's journal and every reader check a contributor's signature
    // against the membership record. Hold admission to the same evidence, or
    // one durable record that nobody can verify would block them all.
    fn contributor(
        &self,
        tx: &mut dyn WriteTx,
        auth: &SpaceAuth,
        author: &Author,
    ) -> ApiResult<()> {
        let view = self
            .state
            .keyrings
            .load(tx, &auth.space_id)?
            .ok_or_else(changed)?;
        let member = view
            .member_at(view.len(), &MemberId::from(author.account))
            .ok_or_else(changed)?;
        let chain = self
            .state
            .chains
            .load(tx, &author.account.0)?
            .ok_or_else(ApiError::unauthorized)?;
        if author.chain_length < member.chain_len
            || !chain.device_held_key(&author.device, &member.key_id, member.key_gen)
        {
            return Err(changed());
        }
        Ok(())
    }

    fn publish(
        &self,
        tx: &mut dyn WriteTx,
        lib: &Library,
        rev: &Revision,
        prior: Option<&Object>,
        event: u64,
        hash: Hash32,
    ) -> ApiResult<()> {
        if !rev.matches_profile(lib.readable) {
            return Err(ApiError::invalid("descriptor profile"));
        }
        let mut next = Object {
            generation: rev.object.incarnation,
            revision: hash,
            event,
            trashed: None,
            purged: false,
            distribution: None,
            distributed_at: 0,
            distributed_by: 0,
            generation_root: None,
            individual: false,
            deadline: prior.and_then(|o| o.deadline),
        };
        if let Some(d) = &rev.distribution {
            if !self.state.cfg.shared_ref_grants {
                return Err(ApiError::not_found());
            }
            next.distribution = Some(d.generation);
            next.distributed_at = lib.sequence;
            next.generation_root = Some(d.root);
            if d.rotate {
                // A generation can never be reintroduced, even after remove + re-add.
                let k = alias(GENERATION, self.id, d.generation);
                fresh(tx, k.clone())?;
                put_cbor(tx, k, &event)?;
                next.distributed_by = event;
            } else {
                let old = prior
                    .filter(|o| {
                        o.distribution == Some(d.generation)
                            && o.distributed_at == lib.sequence
                            && o.generation_root == Some(d.root)
                    })
                    .ok_or_else(changed)?;
                next.distributed_by = old.distributed_by;
            }
        }
        if let Some(m) = &rev.media {
            let (owner, source, manifest) = (&lib.owner.0, &lib.source.0, &m.manifest.0);
            check_manifest_ref(
                tx,
                owner,
                source,
                manifest,
                Some(&m.edges.0),
                owner,
                self.now,
            )?;
            // One retained storage reference per object/manifest, even across many
            // metadata-only edits and restores. A purge drains this index in pages.
            let k = alias(MEDIA, self.id, rev.object.id).id(manifest);
            if tx.get(T, k.as_slice())?.is_none() {
                ref_manifest(tx, owner, source, manifest)?;
                put_cbor(tx, k, &m.manifest)?;
            }
        }
        if let Some(old) = prior {
            delivery::retire(tx, self.id, event, old, next.distributed_by)?;
        }
        put(tx, alias(OBJECT, self.id, rev.object.id), &next)?;
        Ok(())
    }

    fn approve(
        &self,
        tx: &mut dyn WriteTx,
        lib: &Library,
        ep: &Endpoint,
        rev: Hash32,
        audience: &Epoch,
        delivery: Option<Hash32>,
    ) -> ApiResult<()> {
        if !self.state.cfg.shared_ref_grants {
            return Err(ApiError::not_found());
        }
        self.bind(tx, lib, audience)?;
        check_version(&live_object(tx, self.id, ep)?, rev)?;
        if lib.readable != delivery.is_none() || delivery.is_some_and(|h| h.is_zero()) {
            return Err(ApiError::invalid("current delivery commitment"));
        }
        if !lib.readable {
            self.certificate(tx, audience)?;
        }
        Ok(())
    }

    pub(super) fn certificate(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        audience: &Epoch,
    ) -> ApiResult<Signed> {
        let event = cbor::<u64>(tx, key(CERTIFICATE, self.id).id(&audience.space.0))?
            .ok_or_else(changed)?;
        let record = signed(tx, self.id, event)?;
        if !matches!(&record.statement.action, Action::Certify(c) if &c.audience == audience) {
            return Err(changed());
        }
        Ok(record)
    }

    fn add(
        &self,
        tx: &mut dyn WriteTx,
        lib: &Library,
        l: &Link,
        event: u64,
        hash: Hash32,
    ) -> ApiResult<Option<RefId>> {
        let (id, k) = (self.id, &l.key);
        let album = live_album(tx, id, &k.collection)?;
        let (declaration, public) = fields(tx, id, lib, k, &l.attributes)?;
        if l.audience.space != album.audience || declaration != l.policy_hash {
            return Err(changed());
        }
        let rel = relation(tx, id, k.policy)?;
        if rel.grants {
            self.approve(tx, lib, &k.object, l.revision, &l.audience, l.delivery)?;
        } else {
            if l.delivery.is_some() {
                return Err(ApiError::invalid("indexed links carry no grant"));
            }
            self.bind(tx, lib, &l.audience)?;
            check_version(&live_object(tx, id, &k.object)?, l.revision)?;
        }
        insert_association(tx, id, k, event, hash, rel.grants, public)
    }

    fn edit_link(
        &self,
        tx: &mut dyn WriteTx,
        lib: &Library,
        k: &LinkKey,
        edit: Option<&ChangeAttributes>,
        event: u64,
        hash: Hash32,
    ) -> ApiResult<()> {
        let id = self.id;
        live_object(tx, id, &k.object)?;
        live_album(tx, id, &k.collection)?;
        relation(tx, id, k.policy)?;
        let mut row: Association = load::<Association>(tx, alias(LINK, id, k.id))?
            .filter(|r| !r.closed)
            .ok_or_else(gone)?;
        if link(tx, id, row.event)?.key != *k {
            return Err(gone());
        }
        if let Some(a) = edit {
            if row.attribute_hash != a.previous {
                return Err(conflict());
            }
            let public = fields(tx, id, lib, k, &a.attributes)?.1;
            if row.public != public {
                row.public = public;
                put_cbor(tx, last_annotation(id, &k.collection, k.policy), &event)?;
            }
            row.attributes = event;
            row.attribute_hash = hash;
            put(tx, alias(LINK, id, k.id), &row)?;
        } else {
            cleanup::unlink(tx, id, k, row)?;
        }
        Ok(())
    }

    pub(super) fn apply(
        &self,
        tx: &mut dyn WriteTx,
        lib: &mut Library,
        a: &Action,
        hash: Hash32,
    ) -> ApiResult<Option<RefId>> {
        let id = self.id;
        let event = lib.cut.checked_add(1).ok_or(StoreError::TooLarge)?;
        match a {
            Action::Enroll(_) => (),
            Action::Declare(p) => {
                fresh(tx, alias(RELATION, id, p.id))?;
                put(
                    tx,
                    alias(RELATION, id, p.id),
                    &Relation {
                        event,
                        grants: p.access == Access::ReadCurrent,
                        closed: false,
                    },
                )?;
            }
            Action::Withdraw(policy) => {
                let mut rel = relation(tx, id, *policy)?;
                rel.closed = true;
                put(tx, alias(RELATION, id, *policy), &rel)?;
                cleanup::schedule(tx, id, event, alias(BY_POLICY, id, *policy))?;
            }
            Action::Collect(c) => {
                self.bind(tx, lib, &c.audience)?;
                if !lib.readable && !c.metadata.0.is_empty() && c.metadata.0.len() < 40 {
                    return Err(ApiError::invalid("unprotected collection metadata"));
                }
                if let Some(previous) = c.previous {
                    let album = live_album(tx, id, &c.endpoint)?;
                    if album.audience != c.audience.space
                        || signed(tx, id, album.event)?.statement.digest() != previous
                    {
                        return Err(conflict());
                    }
                } else {
                    fresh(tx, alias(ALBUM, id, c.endpoint.id))?;
                }
                put(
                    tx,
                    alias(ALBUM, id, c.endpoint.id),
                    &Album {
                        generation: c.endpoint.incarnation,
                        event,
                        audience: c.audience.space,
                        closed: false,
                    },
                )?;
                put_cbor(
                    tx,
                    key(BY_AUDIENCE, id)
                        .id(&c.audience.space.0)
                        .id(&c.endpoint.id.0),
                    &c.endpoint,
                )?;
            }
            Action::DeleteCollection(c) => {
                let mut album = live_album(tx, id, c)?;
                album.closed = true;
                put(tx, alias(ALBUM, id, c.id), &album)?;
                tx.delete(
                    T,
                    key(BY_AUDIENCE, id)
                        .id(&album.audience.0)
                        .id(&c.id.0)
                        .as_slice(),
                )?;
                cleanup::schedule(tx, id, event, endpoint(BY_ALBUM, id, c))?;
            }
            Action::Create(rev) => {
                fresh(tx, alias(OBJECT, id, rev.object.id))?;
                self.publish(tx, lib, rev, None, event, hash)?;
            }
            Action::Update(rev) => {
                let obj = live_object(tx, id, &rev.object)?;
                check_version(&obj, rev.previous)?;
                self.publish(tx, lib, rev, Some(&obj), event, hash)?;
            }
            Action::Trash(t) => {
                trash(tx, id, t, event, hash, self.now)?;
            }
            Action::Restore(r) => {
                let ep = &r.revision.object;
                let obj = load::<Object>(tx, alias(OBJECT, id, ep.id))?.ok_or_else(gone)?;
                let (at, tombstone) = obj.trashed.ok_or_else(gone)?;
                if obj.purged
                    || obj.generation.checked_add(1) != Some(ep.incarnation)
                    || tombstone != r.tombstone
                    || trashed_for(self.now, at) >= lib.retention
                {
                    return Err(gone());
                }
                self.publish(tx, lib, &r.revision, None, event, hash)?;
            }
            Action::Purge(t) => {
                let mut obj =
                    load::<Object>(tx, alias(OBJECT, id, t.object.id))?.ok_or_else(gone)?;
                let (at, _) = obj.trashed.ok_or_else(gone)?;
                if obj.purged || obj.generation != t.object.incarnation {
                    return Err(gone());
                }
                check_version(&obj, t.revision)?;
                if trashed_for(self.now, at) < lib.retention {
                    return Err(ApiError::invalid("object is within the recovery interval"));
                }
                obj.purged = true;
                put(tx, alias(OBJECT, id, t.object.id), &obj)?;
                cleanup::schedule(tx, id, event, alias(MEDIA, id, t.object.id))?;
            }
            Action::Link(l) => return self.add(tx, lib, l, event, hash),
            Action::Unlink(k) => self.edit_link(tx, lib, k, None, event, hash)?,
            Action::Annotate(v) => self.edit_link(tx, lib, &v.key, Some(v), event, hash)?,
            Action::Certify(c) => {
                if lib.readable {
                    return Err(ApiError::invalid("readable audience needs no key"));
                }
                self.bind(tx, lib, &c.audience)?;
                let k = key(CERTIFICATE, id).id(&c.audience.space.0);
                if let Some(prev) = cbor::<u64>(tx, k.clone())? {
                    let Action::Certify(old) = signed(tx, id, prev)?.statement.action else {
                        return Err(bad().into());
                    };
                    if old.audience == c.audience || old.public == c.public {
                        return Err(changed());
                    }
                }
                put_cbor(tx, k, &event)?;
            }
            Action::Grant(g) => {
                self.approve(tx, lib, &g.object, g.revision, &g.audience, g.delivery)?;
                fresh(tx, alias(DIRECT, id, g.id))?;
                fresh(
                    tx,
                    endpoint(DIRECT_OBJECT, id, &g.object).id(&g.audience.space.0),
                )?;
                put(tx, alias(DIRECT, id, g.id), &association(event, hash))?;
                put_cbor(
                    tx,
                    path_key(id, g.object.id, Recipient::Direct, g.id),
                    &Path {
                        kind: Recipient::Direct,
                        id: g.id,
                    },
                )?;
                put_cbor(
                    tx,
                    endpoint(DIRECT_OBJECT, id, &g.object).id(&g.audience.space.0),
                    &g.id,
                )?;
                put_cbor(
                    tx,
                    key(DIRECT_AUDIENCE, id).id(&g.audience.space.0).id(&g.id.0),
                    &g.id,
                )?;
            }
            Action::Revoke(r) => {
                let current = load::<Association>(tx, alias(DIRECT, id, r.id))?
                    .filter(|r| !r.closed)
                    .ok_or_else(gone)?;
                let g = grant(tx, id, current.event)?;
                if g.object != r.object {
                    return Err(gone());
                }
                cleanup::revoke(tx, id, &g, current)?;
            }
            Action::Refresh(r) => {
                if lib.readable {
                    return Err(changed());
                }
                self.approve(
                    tx,
                    lib,
                    &r.object,
                    r.revision,
                    &r.audience,
                    Some(r.delivery),
                )?;
                let (kind, mut row, ep, space) = active_path(tx, id, &r.path)?;
                if ep != r.object || space != r.audience.space {
                    return Err(gone());
                }
                delivery::retire_path(
                    tx,
                    id,
                    &ep,
                    r.path.clone(),
                    &row,
                    delivery::PathChange::Refresh,
                )?;
                row.refresh = Some(event);
                put(tx, alias(kind, id, r.path.id), &row)?;
            }
            Action::Checkpoint(c) => {
                if c.cut != lib.cut {
                    return Err(conflict());
                }
                lib.checkpoint = Some(event);
            }
        }
        Ok(None)
    }
}

// Called only after checking both endpoint lifetimes and the signed grant.
pub(super) fn insert_association(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    k: &LinkKey,
    event: u64,
    hash: Hash32,
    grants: bool,
    public: Option<PublicFields>,
) -> ApiResult<Option<RefId>> {
    if let Some(original) = cbor::<RefId>(tx, by_album(id, k))? {
        if cbor::<RefId>(tx, by_object(id, k))? != Some(original) {
            return Err(bad().into());
        }
        return Ok(Some(original));
    }
    fresh(tx, alias(LINK, id, k.id))?;
    let mut row = association(event, hash);
    row.public = public;
    put(tx, alias(LINK, id, k.id), &row)?;
    if grants {
        put_cbor(
            tx,
            path_key(id, k.object.id, Recipient::Link, k.id),
            &Path {
                kind: Recipient::Link,
                id: k.id,
            },
        )?;
    }
    for index in [by_object(id, k), by_album(id, k), by_policy(id, k)] {
        put_cbor(tx, index, &k.id)?;
    }
    Ok(None)
}

pub(super) fn trash(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    t: &Lifecycle,
    event: u64,
    hash: Hash32,
    now: Ms,
) -> ApiResult<()> {
    let mut obj = live_object(tx, id, &t.object)?;
    check_version(&obj, t.revision)?;
    delivery::retire(tx, id, event, &obj, 0)?;
    obj.trashed = Some((now, hash));
    put(tx, alias(OBJECT, id, t.object.id), &obj)?;
    cleanup::schedule(tx, id, event, endpoint(BY_OBJECT, id, &t.object))?;
    cleanup::schedule(tx, id, event, endpoint(DIRECT_OBJECT, id, &t.object))?;
    Ok(())
}

// Resolve the signed add and both live endpoints. A delayed reverse-index
// cleanup, or a retired policy, cannot make an old grant effective.
pub(super) fn active_path(
    tx: &mut (impl ReadTx + ?Sized),
    id: LibraryId,
    path: &Path,
) -> ApiResult<(u8, Association, Endpoint, SpaceId)> {
    let kind = match path.kind {
        Recipient::Link => LINK,
        Recipient::Direct => DIRECT,
    };
    let row = load::<Association>(tx, alias(kind, id, path.id))?
        .filter(|r| !r.closed)
        .ok_or_else(gone)?;
    let (ep, audience) = match path.kind {
        Recipient::Direct => {
            let g = grant(tx, id, row.event)?;
            if g.id != path.id {
                return Err(bad().into());
            }
            (g.object, g.audience.space)
        }
        Recipient::Link => {
            let k = link(tx, id, row.event)?.key;
            if k.id != path.id {
                return Err(bad().into());
            }
            if !relation(tx, id, k.policy)?.grants {
                return Err(ApiError::not_found());
            }
            let album = live_album(tx, id, &k.collection)?;
            (k.object, album.audience)
        }
    };
    live_object(tx, id, &ep)?;
    Ok((kind, row, ep, audience))
}
