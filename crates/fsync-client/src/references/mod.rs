//! Opt-in shared object references. Ordinary SQLite bindings remain private.
//!
//! An owner approves the migration, relation aliases, clear fields and whether a
//! new link can include future members. Readers must obtain the library identity
//! from a trusted invitation, not from search results or an untrusted data row.
mod checkpoint;
mod feed;
mod journal;
mod keys;
mod media;
mod projection;
mod provision;
mod publisher;
mod reader;

use crate::{
    Error, Space, Sync,
    api::{Auth, Req},
    host::{Method, WriteBatch},
    inner::{Inner, KeyringView},
    keyring::keys::Deriver,
    store::{self, table},
};
pub use feed::{
    Applied, Catalog, DirectRead, Progress, SharedCollection, SharedItem, SharedLink, Subscription,
};
use fsync_crypto::{
    ctx, hash,
    kem::{KemKeyPair, KemPublicKey},
    rng,
    secret::{AeadKey, KeySeed},
};
use fsync_proto::{
    Bytes, Decode, Encode, ErrorCode,
    chain::state::AccountState,
    from_slice,
    ids::{AccountId, Hash32, MemberId, SpaceId},
    keyring::Confidentiality,
    references::*,
};
pub use fsync_proto::{
    ids::{LibraryId, RefId},
    references::{
        Access, Comparison, Endpoint, Field, Head, LinkKey, Path, Receipt, Recipient, Value,
    },
};
use journal::Graph;
pub use projection::Row;
pub use provision::Provisioned;
pub use publisher::Pending;
pub use reader::{ReadState, SharedObject};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
};

fn invalid() -> Error {
    Error::Protocol("inconsistent shared reference history or proof".into())
}

fn changed() -> Error {
    service(ErrorCode::PolicyChanged)
}
fn service(code: ErrorCode) -> Error {
    let problem = fsync_proto::Problem::new(code.clone(), "Shared reference precondition failed");
    Error::Server {
        code,
        problem: Box::new(problem),
    }
}

/// Generate a library-local alias. Do not derive it from application data.
pub fn random_id() -> Result<RefId, Error> {
    let mut id = RefId::default();
    rng::fill(&mut id.0)?;
    Ok(id)
}

/// Immutable identity passed from a publisher to a reader through a trusted channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    /// The approved account, trusted independently of the graph server.
    pub owner: AccountId,
    /// Opaque library identifier.
    pub library: LibraryId,
    /// Digest of the approved enrollment.
    pub enrollment: Hash32,
    /// Must match the consented storage profile of the receiving space.
    pub confidentiality: Confidentiality,
}

/// Explicit owner decision. Compute the digest from the checked migration
/// inventory and policy draft. Empty and unknown migration plans are rejected.
#[derive(Clone, Copy, Debug)]
pub struct Approval {
    /// Digest of the local, verified migration.
    pub migration: Hash32,
    /// Exact expected disclosure to the storage operator.
    pub confidentiality: Confidentiality,
    /// Owner recovery interval after source deletion.
    pub retention_ms: u64,
}

/// Permission to extend this grant to all present and future members.
#[derive(Clone, Copy, Debug)]
pub enum Sharing {
    /// No grant. Both endpoints require independent access.
    IndexOnly,
    /// Share this revision and future revisions with current and future members.
    CurrentAndFutureMembers,
}

/// A single publisher or reader. Mutations require exclusive use of the handle.
pub struct Library {
    inner: Rc<Inner>,
    scope: Scope,
    graph: Graph,
}

impl Sync {
    /// Enroll without uploading existing application rows. Retrying on this
    /// device with the same approval returns the original library, even if
    /// the response was lost after the server committed the enrollment.
    pub async fn create_reference_library(
        &self,
        source: &Space,
        approval: Approval,
    ) -> Result<Library, Error> {
        let (mut lib, pending) = self.prepare_reference_library(source, approval).await?;
        lib.submit(pending).await?;
        Ok(lib)
    }

    fn enrollment_key(&self, source: SpaceId) -> Result<Vec<u8>, Error> {
        let id = self.inner.ready_identity()?;
        Ok([
            b"reference/1/enrollment/".as_slice(),
            &id.account_id().0,
            &id.device_id().0,
            &source.0,
        ]
        .concat())
    }

    /// Recover a device's original signed enrollment by source. This is a
    /// local lookup and cannot grant access to new spaces or policies.
    pub async fn reference_enrollment(
        &self,
        source: SpaceId,
    ) -> Result<Option<(Library, Pending)>, Error> {
        let Some(row) = self.inner.db.secret(&self.enrollment_key(source)?).await? else {
            return Ok(None);
        };
        let pending = Pending(from_slice(&row.data.0).map_err(|_| invalid())?);
        let s = pending.statement();
        let Action::Enroll(e) = &s.action else {
            return Err(invalid());
        };
        let id = self.inner.ready_identity()?;
        if s.author.account != id.account_id()
            || s.author.device != id.device_id()
            || e.source.space != source
            || e.namespace != self.inner.config.namespace
            || e.instance != self.inner.api.api_base()?
        {
            return Err(invalid());
        }
        let lib = self.reference_library(Scope {
            owner: s.author.account,
            library: s.library,
            enrollment: pending.record(),
            confidentiality: if e.readable {
                Confidentiality::Plaintext
            } else {
                Confidentiality::E2ee
            },
        })?;
        Ok(Some((lib, pending)))
    }

    /// Build an enrollment without disclosing it. Save the returned scope
    /// alongside the approval, then call [`Library::submit`]. No application
    /// row is inspected. An interrupted enrollment keeps its operation ID.
    pub async fn prepare_reference_library(
        &self,
        source: &Space,
        approval: Approval,
    ) -> Result<(Library, Pending), Error> {
        if !Rc::ptr_eq(&self.inner, &source.inner)
            || source.confidentiality()? != approval.confidentiality
            || approval.migration.is_zero()
        {
            return Err(Error::InvalidArgument(
                "verify the migration and source profile first".into(),
            ));
        }
        if let Some((lib, pending)) = self.reference_enrollment(source.id()).await? {
            let Action::Enroll(e) = &pending.statement().action else {
                return Err(invalid());
            };
            if e.retention_ms != approval.retention_ms
                || e.migration != approval.migration
                || lib.scope.confidentiality != approval.confidentiality
            {
                return Err(changed());
            }
            return Ok((lib, pending));
        }
        let owner = self.inner.ready_identity()?.account_id();
        let mut lib = self.reference_library(Scope {
            owner,
            library: LibraryId(random_id()?.0),
            enrollment: Hash32::default(),
            confidentiality: approval.confidentiality,
        })?;
        let source = lib.epoch(source.id(), true).await?;
        let enrollment = Enrollment {
            instance: self.inner.api.api_base()?,
            namespace: self.inner.config.namespace.clone(),
            source,
            readable: lib.readable(),
            retention_ms: approval.retention_ms,
            migration: approval.migration,
        };
        let pending = lib.prepare(Action::Enroll(enrollment), None, vec![])?;
        lib.scope.enrollment = pending.record();
        Ok((lib, pending))
    }

    /// Open a trusted scope. This operation never enrolls a space or discloses a row.
    pub fn reference_library(&self, scope: Scope) -> Result<Library, Error> {
        self.inner.ready_identity()?;
        if scope.library.is_zero() || scope.owner.is_zero() {
            return Err(invalid());
        }
        let lib = Library {
            inner: self.inner.clone(),
            scope,
            graph: Graph::default(),
        };
        lib.supported(false)?;
        Ok(lib)
    }
}

impl Library {
    /// Stable identity to include in an encrypted invitation.
    pub fn scope(&self) -> Scope {
        self.scope
    }

    fn readable(&self) -> bool {
        self.scope.confidentiality == Confidentiality::Plaintext
    }

    fn supported(&self, grant: bool) -> Result<(), Error> {
        let limits = self.inner.api.instance()?.limits;
        if limits.shared_refs != Some(VERSION)
            || (grant && limits.shared_ref_grants != Some(VERSION))
        {
            return Err(Error::UnsupportedEngine);
        }
        if self.inner.plaintext_only() && !self.readable() {
            return Err(Error::KeyUnavailable);
        }
        Ok(())
    }

    async fn request<Q: Encode, O: Decode>(&self, route: &str, q: &Q) -> Result<O, Error> {
        let req = Req::new(Method::Post, format!("/v1/references/{route}")).cbor(q.to_cbor());
        let resp = self.inner.api.send(req).await?;
        from_slice(&resp.body).map_err(|_| invalid())
    }

    fn local(&self, kind: u8) -> Result<Vec<u8>, Error> {
        let id = self.inner.ready_identity()?;
        Ok([
            b"reference/1/".as_slice(),
            &[kind],
            &id.account_id().0,
            &id.device_id().0,
            &self.scope.owner.0,
            &self.scope.library.0,
        ]
        .concat())
    }

    fn view(&self, space: SpaceId) -> Result<Rc<KeyringView>, Error> {
        let view = self
            .inner
            .space_cell(&space)
            .and_then(|c| c.view())
            .ok_or(Error::KeyUnavailable)?;
        if view.state.owner() != self.scope.owner
            || view.state.namespace() != self.inner.config.namespace
            || view.state.confidentiality() != self.scope.confidentiality
        {
            return Err(invalid());
        }
        Ok(view)
    }

    async fn epoch(&self, space: SpaceId, refresh: bool) -> Result<Epoch, Error> {
        if refresh
            || self
                .inner
                .space_cell(&space)
                .and_then(|c| c.view())
                .is_none()
        {
            let sync = Sync {
                inner: self.inner.clone(),
            };
            let cell = sync.space_by_id(space).await?.cell()?;
            cell.check_not_faulted()?;
            crate::keyring::fetch_keyring(&self.inner, &cell).await?;
            crate::keyring::load_epoch_keys(&self.inner, &cell).await?;
        }
        let v = self.view(space)?;
        if v.state
            .member_at(
                v.state.len(),
                &MemberId::from(self.inner.ready_identity()?.account_id()),
            )
            .is_none()
        {
            return Err(Error::KeyUnavailable);
        }
        Ok(Epoch {
            space,
            length: v.state.len(),
            hash: Hash32(v.state.head_hash().0),
            epoch: v.state.current_epoch().ok_or(Error::KeyUnavailable)?,
        })
    }

    fn check_epoch(&self, epoch: &Epoch) -> Result<(), Error> {
        let v = self.view(epoch.space)?;
        if epoch.length == 0
            || epoch.length > v.state.len()
            || v.state.hash_at(epoch.length - 1).0 != epoch.hash.0
            || v.state.epoch_at(epoch.length).map(|x| x.0) != Some(epoch.epoch)
        {
            return Err(invalid());
        }
        Ok(())
    }

    async fn chain(&self, a: AccountId, min: u32) -> Result<Arc<AccountState>, Error> {
        if let Some(c) = self.inner.chain(&a).filter(|c| c.len() >= min) {
            return Ok(c);
        }
        crate::account::chain::fetch_chain(&self.inner, &a, Auth::Session).await
    }

    async fn verify(&self, op: &Signed, owner: bool) -> Result<(), Error> {
        let s = &op.statement;
        let a = &s.author;
        if s.minimum != VERSION {
            return Err(Error::UnsupportedEngine);
        }
        if s.library != self.scope.library || (owner && a.account != self.scope.owner) {
            return Err(invalid());
        }
        let chain = self.chain(a.account, a.chain_length).await?;
        if !op.verify_author(&chain) {
            return Err(invalid());
        }
        Ok(())
    }
}
