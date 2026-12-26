//! Confirm the exact reader path before opening a descriptor or fetching media.
use super::*;
use fsync_crypto::{
    secret::FileKey,
    wrap::{kem_unwrap, sym_unwrap},
};
use keys::Kind;
use zeroize::Zeroizing;

/// A verified current object. The private file key is scoped to this edition.
pub struct SharedObject {
    /// The exact object lifetime.
    pub object: Endpoint,
    /// Signed statement digest.
    pub revision: Hash32,
    /// Shared metadata, excluding the owner's private fields.
    pub metadata: Vec<u8>,
    /// Current media, if any.
    pub media: Option<Media>,
    pub(super) file: Option<FileKey>,
    /// Verified grant. Absent only for the owner.
    pub path: Option<Path>,
}

/// Having permission and having a usable current key are separate states.
pub enum ReadState {
    /// The current audience is authorized but its publisher has not supplied a key yet.
    Preparing,
    /// This edition can be used.
    Available(Box<SharedObject>),
}

// Repeated approval paths on one page often refer to precisely the
// same signed revision, policy and audience certificate. Reuse only
// successful checks for identical records (including signature bytes).
// The page owns these slots. No state crosses a page or request boundary.
#[derive(Default)]
pub(super) struct PageChecks {
    revision: Option<Box<Signed>>,
    policy: Option<Box<Signed>>,
    certificate: Option<(Box<Signed>, KemKeyPair)>,
}

async fn verify_once(
    lib: &Library,
    slot: &mut Option<Box<Signed>>,
    op: &Signed,
) -> Result<(), Error> {
    if slot.as_deref() != Some(op) {
        lib.verify(op, true).await?;
        *slot = Some(Box::new(op.clone()));
    }
    Ok(())
}

impl Library {
    pub(super) fn owner_object(&self, s: &Statement) -> Result<SharedObject, Error> {
        let key = if self.readable() {
            None
        } else {
            Some(self.recover(s, false)?)
        };
        self.decode_object(s, key, None)
    }

    fn decode_object(
        &self,
        s: &Statement,
        key: Option<AeadKey>,
        path: Option<Path>,
    ) -> Result<SharedObject, Error> {
        let r = s.action.revision().ok_or_else(invalid)?;
        if !r.matches_profile(self.readable()) {
            return Err(invalid());
        }
        let body = match key {
            Some(key) => keys::open(&key, &self.descriptor_ad(r, &s.policy), &r.descriptor)?,
            None if self.readable() => Zeroizing::new(r.descriptor.0.clone()),
            None => return Err(Error::KeyUnavailable),
        };
        let mut d = fsync_proto::codec::Decoder::new(&body);
        d.array_of(2).map_err(|_| invalid())?;
        let metadata = d.bytes().map_err(|_| invalid())?.to_vec();
        let file = d
            .decode::<Option<[u8; 32]>>()
            .map_err(|_| invalid())?
            .map(FileKey::from_bytes);
        d.finish().map_err(|_| invalid())?;
        if (r.media.is_some() && !self.readable()) != file.is_some() {
            return Err(invalid());
        }
        Ok(SharedObject {
            object: r.object.clone(),
            revision: s.digest(),
            metadata,
            media: r.media.clone(),
            file,
            path,
        })
    }

    /// Digest to use for an exact current read from this publisher's verified history.
    pub fn revision(&self, object: &Endpoint) -> Result<Hash32, Error> {
        Ok(self.graph.revision(object)?.digest())
    }

    /// Resolve a path using the current membership of the device. A digest or
    /// known object ID alone is insufficient. The owner can omit the path.
    pub async fn read(
        &self,
        object: &Endpoint,
        revision: Hash32,
        path: Option<&Path>,
    ) -> Result<ReadState, Error> {
        self.supported(path.is_some())?;
        let q = ReadCurrent {
            library: self.scope.library,
            object: object.clone(),
            revision,
            path: path.cloned(),
        };
        let result: Current = self.request("current", &q).await?;
        if let Some(e) = &result.path
            && self.epoch(e.audience.space, true).await? != e.audience
        {
            return Err(changed());
        }
        self.open_current(&q, result, &mut PageChecks::default())
            .await
    }

    async fn verify_approval(
        &self,
        path: &Path,
        object: &Endpoint,
        e: &Evidence,
        checks: &mut PageChecks,
    ) -> Result<(), Error> {
        self.verify(&e.approval, true).await?;
        match (&e.approval.statement.action, &e.policy, &e.collection) {
            (Action::Link(l), Some(policy), Some(collection)) if path.kind == Recipient::Link => {
                verify_once(self, &mut checks.policy, policy).await?;
                self.verify(collection, true).await?;
                let Action::Declare(p) = &policy.statement.action else {
                    return Err(invalid());
                };
                let Action::Collect(c) = &collection.statement.action else {
                    return Err(invalid());
                };
                if p.id != l.key.policy
                    || p.access != Access::ReadCurrent
                    || policy.statement.digest() != l.policy_hash
                    || c.endpoint != l.key.collection
                    || c.audience.space != e.audience.space
                    || l.audience.space != e.audience.space
                    || l.key.id != path.id
                    || l.key.object != *object
                {
                    return Err(invalid());
                }
                self.check_epoch(&l.audience)?;
                self.check_epoch(&c.audience)?;
            }
            (Action::Grant(g), None, None)
                if path.kind == Recipient::Direct
                    && g.id == path.id
                    && g.object == *object
                    && g.audience.space == e.audience.space =>
            {
                self.check_epoch(&g.audience)?;
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    pub(super) async fn open_current(
        &self,
        q: &ReadCurrent,
        result: Current,
        checks: &mut PageChecks,
    ) -> Result<ReadState, Error> {
        let s = &result.revision.statement;
        verify_once(self, &mut checks.revision, &result.revision).await?;
        let rev = s.action.revision().ok_or_else(invalid)?;
        if s.digest() != q.revision || rev.object != q.object || q.library != self.scope.library {
            return Err(invalid());
        }
        let Some(path) = &q.path else {
            if result.path.is_some()
                || self.inner.ready_identity()?.account_id() != self.scope.owner
            {
                return Err(invalid());
            }
            return self.owner_object(s).map(Box::new).map(ReadState::Available);
        };
        let e = result.path.as_ref().ok_or_else(invalid)?;
        self.verify_approval(path, &q.object, e, checks).await?;
        if self.epoch(e.audience.space, false).await? != e.audience {
            return Err(changed());
        }
        let key = if self.readable() {
            if e.material.is_some() {
                return Err(invalid());
            }
            None
        } else {
            let Some(m) = &e.material else {
                return Ok(ReadState::Preparing);
            };
            Some(self.open_material(q, s, path, e, m, checks).await?)
        };
        self.decode_object(s, key, Some(path.clone()))
            .map(Box::new)
            .map(ReadState::Available)
    }

    async fn open_material(
        &self,
        q: &ReadCurrent,
        s: &Statement,
        path: &Path,
        e: &Evidence,
        m: &Material,
        checks: &mut PageChecks,
    ) -> Result<AeadKey, Error> {
        let Action::Certify(c) = &m.certificate.statement.action else {
            return Err(invalid());
        };
        let envelope = &m.opening.envelope;
        if c.audience != e.audience
            || envelope.audience != e.audience
            || envelope.path != *path
            || m.certificate.statement.digest() != envelope.certificate
        {
            return Err(invalid());
        }
        // Current membership is checked for every path, including a hit.
        if checks
            .certificate
            .as_ref()
            .is_none_or(|(signed, _)| **signed != m.certificate)
        {
            self.verify(&m.certificate, true).await?;
            checks.certificate = Some((Box::new(m.certificate.clone()), self.certified_key(c)?));
        }
        let (_, audience) = checks.certificate.as_ref().ok_or_else(invalid)?;
        if let Some(wrap) = &m.wrap {
            let r = s.action.revision().ok_or_else(invalid)?;
            let d = r.distribution.as_ref().ok_or_else(invalid)?;
            if m.replacement.is_some()
                || !m.opening.branch.verifies(envelope.digest(), d.root)
                || committed(&wrap.0) != d.wrap
            {
                return Err(invalid());
            }
            let ad = self.recipient_ad(
                envelope,
                &q.object,
                &s.policy,
                Kind::Generation(d.generation),
            );
            let key = kem_unwrap(audience, &envelope.sealed.0, &ad)?;
            let secret = sym_unwrap(
                &AeadKey::from_bytes(*key),
                &wrap.0,
                &self.revision_ad(r, &s.policy, d.generation),
            )?;
            Ok(AeadKey::from_bytes(*secret))
        } else {
            let approved = if let Some(replacement) = &m.replacement {
                self.verify(replacement, true).await?;
                let Action::Refresh(r) = &replacement.statement.action else {
                    return Err(invalid());
                };
                if r.path != *path
                    || r.object != q.object
                    || r.audience != e.audience
                    || r.revision != q.revision
                    || r.delivery != envelope.digest()
                {
                    return Err(invalid());
                }
                &replacement.statement
            } else {
                let op = &e.approval.statement;
                let (revision, expected, epoch) = match &op.action {
                    Action::Link(l) => (l.revision, l.delivery, &l.audience),
                    Action::Grant(g) => (g.revision, g.delivery, &g.audience),
                    _ => return Err(invalid()),
                };
                if revision != q.revision
                    || expected != Some(envelope.digest())
                    || epoch != &e.audience
                {
                    return Err(invalid());
                }
                op
            };
            if !m
                .opening
                .branch
                .verifies(envelope.digest(), envelope.digest())
            {
                return Err(invalid());
            }
            let ad = self.recipient_ad(
                envelope,
                &q.object,
                &approved.policy,
                Kind::Current(q.revision),
            );
            Ok(AeadKey::from_bytes(*kem_unwrap(
                audience,
                &envelope.sealed.0,
                &ad,
            )?))
        }
    }
}
