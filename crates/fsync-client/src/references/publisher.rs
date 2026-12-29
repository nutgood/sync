//! Authorize a signed change, replay its acceptance, then release sealed
//! material. An expired or rejected local change remains separately recoverable.
use super::*;
use fsync_crypto::wrap::{KemWrapAd, sym_wrap};
use keys::Kind;

/// The authorization result is independent of key delivery. An error
/// returned outside this type leaves the outcome unknown. Retain the same
/// staged operation until a definitive result can be obtained.
#[derive(Debug)]
pub enum Publication {
    /// The commit endpoint refused the signed precondition or permission.
    Rejected(Error),
    /// The operation was accepted. A delivery error never rolls it back.
    Committed {
        /// Verified identity and position of this exact request.
        receipt: Receipt,
        /// Retry the same staged operation to finish or repair delivery.
        delivery: Result<(), Error>,
    },
}

/// A confirmed authorization outcome, before any release of keys.
/// Transport or verification failures remain errors with an unknown outcome.
pub enum Admission {
    /// This operation was accepted and proved in the owner's journal.
    Accepted(Receipt),
    /// Its signed precondition or permissions were rejected.
    Rejected(Error),
}

/// A durable outbox item. Only the signed statement is sent for authorization.
pub struct Pending(pub(super) Staged, pub(super) bool);
const MAINTENANCE: &str = "reference-maintenance";
impl Pending {
    /// True for reproducible work such as renewing delivery after a join.
    /// These operations contain no unpublished user edits.
    pub fn is_maintenance(&self) -> bool {
        self.1
    }
    pub(super) fn maintenance(mut self) -> Self {
        self.1 = true;
        self
    }
    /// The retry identifier.
    pub fn id(&self) -> RefId {
        self.0.operation.statement.operation
    }
    /// Digest of the requested change.
    pub fn record(&self) -> Hash32 {
        self.0.operation.statement.digest()
    }
    /// Inspect an offline or rejected change, without releasing keys.
    pub fn statement(&self) -> &Statement {
        &self.0.operation.statement
    }
    /// This operation carries staged keys for a separate delivery step.
    pub fn deliveries(&self) -> bool {
        self.0.wrap.is_some() || !self.0.openings.is_empty()
    }
}

impl Library {
    pub(super) fn prepare(
        &self,
        action: Action,
        wrap: Option<Bytes>,
        openings: Vec<Opening>,
    ) -> Result<Pending, Error> {
        self.prepare_at(self.graph.policy(), action, wrap, openings)
    }

    pub(super) fn prepare_at(
        &self,
        policy: Head,
        action: Action,
        wrap: Option<Bytes>,
        openings: Vec<Opening>,
    ) -> Result<Pending, Error> {
        // A failed or cancelled catch-up can end between the archived
        // membership evidence and its closing event. That partial graph
        // cannot authorize a new operation, even for offline use.
        if !self.graph.historical.is_empty() {
            return Err(changed());
        }
        self.supported(action.needs_grants())?;
        let me = self.inner.ready_identity()?;
        let chain = self
            .inner
            .chain(&me.account_id())
            .ok_or(Error::KeyUnavailable)?;
        if !chain.is_primary_holder(&me.device_id()) {
            return Err(Error::KeyUnavailable);
        }
        let author = Author {
            account: me.account_id(),
            device: me.device_id(),
            chain_length: chain.len(),
            chain_hash: chain.head_hash(),
        };
        let mut expires_ms = self.inner.host.now_ms().saturating_add(7 * 86_400_000);
        if action.releases_content() {
            if let Action::Update(r) = &action {
                if self.graph.deadline() < expires_ms {
                    expires_ms = expires_ms.min(self.graph.object_deadline(&r.object)?);
                }
            } else if matches!(action, Action::Checkpoint(_)) {
                expires_ms = expires_ms.min(self.graph.deadline());
            } else if let Some(e) = action.audience() {
                let view = self.view(e.space)?;
                expires_ms =
                    expires_ms.min(audience_deadline(&view.state, e.length).unwrap_or(u64::MAX));
            }
            if expires_ms <= self.inner.host.now_ms() {
                return Err(changed());
            }
        }
        let statement = Statement {
            minimum: VERSION,
            library: self.scope.library,
            author,
            operation: random_id()?,
            policy,
            expires_ms,
            action,
        };
        if !statement.valid() {
            return Err(Error::InvalidArgument(
                "invalid relation declaration or revision".into(),
            ));
        }
        let operation = statement.sign(&me.creds.keys.sig)?;
        if operation.to_cbor().len() > MAX_SIGNED_BYTES {
            return Err(Error::TxTooLarge);
        }
        Ok(Pending(
            Staged {
                operation,
                wrap,
                openings,
            },
            false,
        ))
    }

    pub(super) fn outbox_key(&self, id: RefId) -> Result<Vec<u8>, Error> {
        Ok([self.local(b'o')?.as_slice(), id.as_ref()].concat())
    }

    /// Read crash-recoverable operations, including locally rejected drafts.
    pub async fn pending(&self) -> Result<Vec<Pending>, Error> {
        let rows = self
            .inner
            .db
            .scan_prefix(table::SECRETS, &self.local(b'o')?)
            .await?;
        rows.into_iter()
            .map(|(key, b)| {
                let row: store::SecretRecord = from_slice(&b).map_err(|_| invalid())?;
                let p = Pending(
                    from_slice(&row.data.0).map_err(|_| invalid())?,
                    row.kind == MAINTENANCE,
                );
                if self.outbox_key(p.id())? != key || p.statement().library != self.scope.library {
                    return Err(invalid());
                }
                Ok(p)
            })
            .collect()
    }

    /// Recover one journaled command by ID without scanning other drafts.
    pub async fn staged(&self, operation: RefId) -> Result<Option<Pending>, Error> {
        let Some(entry) = self.inner.db.secret(&self.outbox_key(operation)?).await? else {
            return Ok(None);
        };
        let pending = Pending(
            from_slice(&entry.data.0).map_err(|_| invalid())?,
            entry.kind == MAINTENANCE,
        );
        if pending.id() != operation
            || pending.statement().library != self.scope.library
            || pending.statement().author.device != self.inner.ready_identity()?.device_id()
        {
            return Err(invalid());
        }
        Ok(Some(pending))
    }

    /// Discard only this local draft after the user has resolved a conflict.
    pub async fn discard(&self, id: RefId) -> Result<(), Error> {
        self.discard_many(&[id]).await
    }

    /// Retire a bounded group of resolved outbox rows in one store commit.
    /// Hosts which compact the secret log on deletion still erase every old
    /// value durably before returning, with a single rewrite for the group.
    pub async fn discard_many(&self, ids: &[RefId]) -> Result<(), Error> {
        if ids.is_empty() {
            return Ok(());
        }
        if ids.len() > 256 {
            return Err(Error::TxTooLarge);
        }
        let mut batch = WriteBatch::default();
        for &id in ids {
            batch.delete(table::SECRETS, self.outbox_key(id)?);
        }
        self.inner.db.commit(batch).await?;
        Ok(())
    }

    /// Persist the operation before the first network request. This standalone
    /// phase allows a foreground client to hand work to its background queue.
    pub async fn stage(&self, p: &Pending) -> Result<(), Error> {
        if p.statement().library != self.scope.library
            || p.statement().author.device != self.inner.ready_identity()?.device_id()
        {
            return Err(invalid());
        }
        let mut batch = WriteBatch::default();
        // A device can enroll a source only once. Serialize the local
        // comparison and write, but never hold the lock over the network.
        let mut _guard = None;
        if let Action::Enroll(plan) = &p.statement().action {
            let sync = Sync {
                inner: self.inner.clone(),
            };
            _guard = Some(self.inner.reference_lock.lock().await);
            if self.scope.enrollment != p.record()
                || sync
                    .reference_enrollment(plan.source.space)
                    .await?
                    .is_some_and(|(_, saved)| saved.record() != p.record())
            {
                return Err(changed());
            }
            store::put_secret(
                &mut batch,
                &sync.enrollment_key(plan.source.space)?,
                "reference-enrollment",
                p.0.to_cbor(),
            );
        }
        if self.queue_outbox(&mut batch, p).await? {
            self.inner.db.commit(batch).await?;
        }
        Ok(())
    }

    pub(super) async fn queue_outbox(
        &self,
        batch: &mut WriteBatch,
        p: &Pending,
    ) -> Result<bool, Error> {
        let key = self.outbox_key(p.id())?;
        let kind = if p.is_maintenance() {
            MAINTENANCE
        } else {
            "reference-outbox"
        };
        let bytes = p.0.to_cbor();
        if !matches!(p.statement().action, Action::Enroll(_))
            && let Some(saved) = self.inner.db.secret(&key).await?
        {
            return if saved.kind == kind && saved.data.0 == bytes {
                Ok(false)
            } else {
                Err(invalid())
            };
        }
        store::put_secret(batch, &key, kind, bytes);
        Ok(true)
    }

    /// Commit the logical change and check its inclusion. Reader wraps stay local.
    pub async fn authorize(&mut self, p: &Pending) -> Result<Receipt, Error> {
        match self.admit(p).await? {
            Admission::Accepted(r) => Ok(r),
            Admission::Rejected(e) => Err(e),
        }
    }

    /// Like [Self::authorize], keeping confirmed rejection distinct from
    /// ambiguous failures. Useful for deferring delivery behind a revocation.
    pub async fn admit(&mut self, p: &Pending) -> Result<Admission, Error> {
        self.stage(p).await?;
        let r: Receipt = match self.request("commit", &p.0.operation).await {
            Ok(r) => r,
            Err(error) => {
                // Only discard a definitive precondition rejection of an
                // internally reproducible record. Timeouts, lost replies and
                // errors verifying a success must keep the signed request.
                if matches!(
                    error.code(),
                    Some(ErrorCode::PolicyChanged | ErrorCode::RevisionConflict | ErrorCode::Gone)
                ) {
                    match &p.statement().action {
                        Action::Enroll(plan) => {
                            let sync = Sync {
                                inner: self.inner.clone(),
                            };
                            let _guard = self.inner.reference_lock.lock().await;
                            if sync
                                .reference_enrollment(plan.source.space)
                                .await?
                                .is_some_and(|(_, saved)| saved.record() == p.record())
                                && self
                                    .inner
                                    .db
                                    .get_rec::<Receipt>(table::META, &self.local(b'p')?)
                                    .await?
                                    .is_none()
                            {
                                let mut batch = WriteBatch::default();
                                batch.delete(
                                    table::SECRETS,
                                    sync.enrollment_key(plan.source.space)?,
                                );
                                batch.delete(table::SECRETS, self.outbox_key(p.id())?);
                                self.inner.db.commit(batch).await?;
                            }
                        }
                        Action::Certify(_) | Action::Checkpoint(_) => self.discard(p.id()).await?,
                        _ if p.is_maintenance() => self.discard(p.id()).await?,
                        _ => {}
                    }
                }
                // Only errors from this exact commit request qualify.
                // A subsequent history read or delivery can return the same
                // policy error after the operation is already durable.
                if matches!(
                    error.code(),
                    Some(
                        ErrorCode::PolicyChanged
                            | ErrorCode::RevisionConflict
                            | ErrorCode::Gone
                            | ErrorCode::NotWriter
                            | ErrorCode::NotAdmin
                            | ErrorCode::NotMember
                    )
                ) {
                    return Ok(Admission::Rejected(error));
                }
                return Err(error);
            }
        };
        self.verify_receipt(p, &r).await?;
        Ok(Admission::Accepted(r))
    }

    /// Undo an uncertain link submission without resending a grant or
    /// delivering any keys. None means a concurrent or delayed admission
    /// can no longer succeed. Some means it committed before withdrawal:
    /// retire the exact link by a signed unlink unless the receipt merely
    /// matched an independent existing association. Keep the outbox item
    /// until the application has durably recorded the result.
    pub async fn withdraw_link(&mut self, p: &Pending) -> Result<Option<Receipt>, Error> {
        let author = self.inner.ready_identity()?;
        if !matches!(p.statement().action, Action::Link(_))
            || p.statement().library != self.scope.library
            || p.statement().author.device != author.device_id()
            || self.scope.owner != author.account_id()
        {
            return Err(invalid());
        }
        let q = WithdrawLink {
            library: self.scope.library,
            operation: p.id(),
            record: p.record(),
        };
        let result: Withdrawal = self.request("withdraw-link", &q).await?;
        if let Some(r) = &result.accepted {
            self.verify_receipt(p, r).await?;
        }
        Ok(result.accepted)
    }

    async fn verify_receipt(&mut self, p: &Pending, r: &Receipt) -> Result<(), Error> {
        if self.inner.ready_identity()?.account_id() == self.scope.owner {
            self.refresh().await?;
        }
        self.verify_record(p, r).await
    }

    pub(super) async fn verify_record(&self, p: &Pending, r: &Receipt) -> Result<(), Error> {
        if r.record != p.record() || r.operation != p.id() || r.cut == 0 {
            return Err(invalid());
        }
        if self.inner.ready_identity()?.account_id() == self.scope.owner {
            if r.cut > self.graph.cut {
                return Err(invalid());
            }
            if let Some(id) = r.existing {
                let Action::Link(l) = &p.statement().action else {
                    return Err(invalid());
                };
                if r.policy != p.statement().policy {
                    return Err(invalid());
                }
                self.verify_duplicate(id, &l.key, r.cut).await?;
            } else {
                let key = [self.local(b'j')?.as_slice(), &r.cut.to_be_bytes()].concat();
                let expected = Change::Operation(Bytes(p.0.operation.to_cbor()));
                let accepted = self.inner.db.get_rec::<Change>(table::META, &key).await?;
                if accepted != Some(expected) {
                    return Err(invalid());
                }
                let policy = if p.statement().action.controls_access() {
                    p.statement()
                        .policy
                        .advance(p.record())
                        .ok_or_else(invalid)?
                } else {
                    p.statement().policy.clone()
                };
                if r.policy != policy {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }

    // A retry can arrive after an acknowledged duplicate was removed. In
    // that case check its lifetime at the receipt cut in the verified journal.
    async fn verify_duplicate(&self, id: RefId, expected: &LinkKey, cut: u64) -> Result<(), Error> {
        let mut key = expected.clone();
        key.id = id;
        if let Some((_, link)) = self.graph.links.get(&id) {
            return (link.key == key).then_some(()).ok_or_else(invalid);
        }
        let prefix = self.local(b'j')?;
        for i in (1..=cut).rev() {
            let k = [prefix.as_slice(), &i.to_be_bytes()].concat();
            let change = self
                .inner
                .db
                .get_rec::<Change>(table::META, &k)
                .await?
                .ok_or_else(invalid)?;
            if let Change::Operation(bytes) = change {
                let op: Signed = from_slice(&bytes.0).map_err(|_| invalid())?;
                match op.statement.action {
                    Action::Unlink(k) if k.id == id => return Err(invalid()),
                    Action::Link(l) if l.key.id == id => {
                        return (l.key == key).then_some(()).ok_or_else(invalid);
                    }
                    _ => {}
                }
            }
        }
        Err(invalid())
    }

    /// Sign an altered copy of a prepared operation, as a client that skips
    /// our own validation could (C-2.12).
    #[cfg(feature = "test-hooks")]
    pub fn resign(&self, p: Pending, edit: impl FnOnce(&mut Statement)) -> Result<Pending, Error> {
        let Pending(mut staged, maintenance) = p;
        let mut statement = staged.operation.statement;
        edit(&mut statement);
        let me = self.inner.ready_identity()?;
        staged.operation = statement.sign(&me.creds.keys.sig)?;
        Ok(Pending(staged, maintenance))
    }

    async fn release(&mut self, p: &Pending, receipt: &Receipt) -> Result<(), Error> {
        if receipt.existing.is_some() || !p.deliveries() {
            return Ok(());
        }
        if self.graph.policy() != receipt.policy
            || p.statement().expires_ms <= self.inner.host.now_ms()
        {
            return Err(changed());
        }
        let action = &p.statement().action;
        let (ep, revision) = match action {
            Action::Update(r) => (&r.object, p.record()),
            Action::Link(l) => (&l.key.object, l.revision),
            Action::Grant(g) => (&g.object, g.revision),
            Action::Refresh(r) => (&r.object, r.revision),
            _ => return Err(invalid()),
        };
        if self.graph.revision(ep)?.digest() != revision {
            return Err(changed());
        }
        let mut d = Delivery {
            library: self.scope.library,
            operation: p.id(),
            record: p.record(),
            wrap: p.0.wrap.clone(),
            opening: None,
        };
        let mut remaining = p.0.openings.as_slice();
        loop {
            let available = remaining.len().min(MAX_DELIVERY_PATHS);
            let mut end = available;
            for item in &remaining[..available] {
                let (object, audience) = self.graph.path(&item.envelope.path)?;
                if object != ep || *audience != item.envelope.audience {
                    return Err(changed());
                }
            }
            d.opening = remaining.first().cloned();
            // Keep single-path deliveries wire-compatible. Long proofs can
            // tighten the byte budget before reaching the per-request limit.
            let ok: Receipt = loop {
                if end <= 1 {
                    break self.request("deliver", &d).await?;
                }
                let batch = DeliveryBatch {
                    first: d.clone(),
                    additional: remaining[1..end].to_vec(),
                };
                if batch.to_cbor().len() <= MAX_SIGNED_BYTES {
                    break self.request("deliver-batch", &batch).await?;
                }
                end /= 2;
            };
            if ok != *receipt {
                return Err(invalid());
            }
            remaining = &remaining[end..];
            if remaining.is_empty() {
                break;
            }
            d.wrap = None;
        }
        // The last acknowledgement is the publication barrier. Until it
        // arrives, the next publisher must produce a complete new generation.
        if matches!(action, Action::Update(_)) {
            if !self.graph.refreshed.contains(&ep.id) {
                self.graph.complete.insert(ep.id);
            }
        } else {
            for opening in &p.0.openings {
                let e = &opening.envelope;
                self.graph
                    .delivered
                    .insert(e.path.order(), (revision, e.audience.clone()));
            }
        }
        Ok(())
    }

    /// Submit or resume a staged mutation. An obsolete delivery is never retried.
    pub async fn submit(&mut self, p: Pending) -> Result<Receipt, Error> {
        let receipt = self.submit_retained(&p).await?;
        self.discard(p.id()).await?;
        Ok(receipt)
    }

    /// Commit and deliver while retaining the outbox row. Projection adapters
    /// can commit the receipt in their own store before calling [Self::discard].
    pub async fn submit_retained(&mut self, p: &Pending) -> Result<Receipt, Error> {
        match self.publish_retained(p).await? {
            Publication::Rejected(error) => Err(error),
            Publication::Committed { receipt, delivery } => delivery.map(|()| receipt),
        }
    }

    /// Commit a staged edit without losing a receipt if delivery stalls.
    /// A caller with a durable outbox can advance the application mapping
    /// now and retain just the delivery job until the next successful retry.
    pub async fn publish_retained(&mut self, p: &Pending) -> Result<Publication, Error> {
        self.publish_retained_except(p, &BTreeSet::new()).await
    }

    /// Hold delivery to collections queued for removal, including links
    /// created by another device that have not reached the local projection.
    /// Each pair identifies the exact collection alias and incarnation.
    /// Admission still returns a receipt. Retry delivery after the removal.
    pub async fn publish_retained_except(
        &mut self,
        p: &Pending,
        held: &BTreeSet<(RefId, u64)>,
    ) -> Result<Publication, Error> {
        match self.admit(p).await? {
            Admission::Rejected(error) => Ok(Publication::Rejected(error)),
            Admission::Accepted(receipt) => {
                let delivery = self.finish_publication(p, &receipt, held).await;
                Ok(Publication::Committed { receipt, delivery })
            }
        }
    }

    fn check_delivery(&self, path: &Path, held: &BTreeSet<(RefId, u64)>) -> Result<(), Error> {
        if !held.is_empty() && path.kind == Recipient::Link {
            let link = &self.graph.links.get(&path.id).ok_or_else(changed)?.1;
            let collection = &link.key.collection;
            if held.contains(&(collection.id, collection.incarnation)) {
                return Err(changed());
            }
        }
        Ok(())
    }

    async fn finish_publication(
        &mut self,
        p: &Pending,
        receipt: &Receipt,
        held: &BTreeSet<(RefId, u64)>,
    ) -> Result<(), Error> {
        if !held.is_empty() && self.graph.policy() == receipt.policy && receipt.existing.is_none() {
            for item in &p.0.openings {
                self.check_delivery(&item.envelope.path, held)?;
            }
        }
        if let Err(e) = self.release(p, receipt).await {
            // Only an operation proven committed above can be repaired. Never
            // rebase or silently re-submit a rejected edit. Re-derive current
            // access from signed history, never from the old delivery batch.
            if !matches!(
                e.code(),
                Some(ErrorCode::PolicyChanged | ErrorCode::Gone | ErrorCode::RevisionConflict)
            ) {
                return Err(e);
            }
            self.refresh().await?;
            let object = match &p.statement().action {
                Action::Link(l) => &l.key.object,
                Action::Grant(g) => &g.object,
                Action::Refresh(r) => &r.object,
                Action::Update(r) => &r.object,
                _ => return Err(e),
            };
            if self.graph.revision(object).is_ok() {
                let mut blocked = false;
                let grants = self.graph.grants(object)?;
                // A policy change may have added a missing path since this
                // operation was admitted. Recheck the refreshed graph before
                // publishing any of the replacement envelopes.
                for (path, _) in &grants {
                    self.check_delivery(path, held)?;
                }
                for (path, epoch) in grants {
                    if self.inspect(&epoch, std::slice::from_ref(&path)).await?[0] {
                        continue;
                    }
                    // A blocked refresh remains a durable operation. Retry only
                    // on the next invocation if policy changes again mid-repair.
                    let view = self.view(epoch.space)?;
                    if audience_deadline(&view.state, epoch.length)
                        .is_some_and(|end| end <= self.inner.host.now_ms())
                    {
                        // The previous delivery is committed. A machine expiry
                        // in one collection must not withhold other approvals.
                        blocked = true;
                        continue;
                    }
                    let pending = self.prepare_refresh(&path).await?.maintenance();
                    let accepted = self.authorize(&pending).await?;
                    self.release(&pending, &accepted).await?;
                    self.discard(pending.id()).await?;
                }
                if blocked {
                    return Err(changed());
                }
            }
        }
        Ok(())
    }

    /// Declare the exact clear integer fields the owner approves. Unmentioned
    /// fields are never indexed. New declarations do not backfill old rows.
    pub async fn declare(&mut self, sharing: Sharing, fields: Vec<Field>) -> Result<RefId, Error> {
        let id = random_id()?;
        let access = match sharing {
            Sharing::IndexOnly => Access::Index,
            Sharing::CurrentAndFutureMembers => Access::ReadCurrent,
        };
        self.action(Action::Declare(Policy { id, access, fields }))
            .await?;
        Ok(id)
    }

    pub(super) async fn action(&mut self, action: Action) -> Result<Receipt, Error> {
        let p = self.prepare(action, None, vec![])?;
        self.submit(p).await
    }

    /// Retire a disclosure. Already observed values cannot be recalled.
    pub async fn withdraw(&mut self, policy: RefId) -> Result<Receipt, Error> {
        self.action(Action::Withdraw(policy)).await
    }

    /// Create a collection under an existing space's independently managed audience.
    pub async fn collection(&mut self, audience: SpaceId, name: &[u8]) -> Result<Endpoint, Error> {
        let p = self.prepare_collection(audience, name).await?;
        let Action::Collect(c) = &p.statement().action else {
            return Err(invalid());
        };
        let endpoint = c.endpoint.clone();
        self.submit(p).await?;
        Ok(endpoint)
    }

    /// Prepare registration without sending the label or approving access.
    pub async fn prepare_collection(
        &self,
        audience: SpaceId,
        name: &[u8],
    ) -> Result<Pending, Error> {
        let audience = self.publication_epoch(audience).await?;
        self.prepare(self.new_collection(audience, name)?, None, vec![])
    }

    pub(super) fn new_collection(&self, audience: Epoch, name: &[u8]) -> Result<Action, Error> {
        let endpoint = Endpoint {
            id: random_id()?,
            incarnation: 1,
        };
        let metadata = if self.readable() {
            Bytes(name.to_vec())
        } else {
            keys::seal(
                &self.audience_secret(&audience)?,
                &self.album_ad(&endpoint, &audience),
                name,
            )?
        };
        Ok(Action::Collect(Collection {
            previous: None,
            endpoint,
            audience,
            metadata,
        }))
    }

    /// Delete the collection without affecting any source object.
    pub async fn delete_collection(&mut self, c: &Endpoint) -> Result<Receipt, Error> {
        let p = self.prepare_delete_collection(c)?;
        self.submit(p).await
    }

    /// Prepare a collection tombstone without cascading to source objects.
    pub fn prepare_delete_collection(&self, c: &Endpoint) -> Result<Pending, Error> {
        self.graph.audience(c)?;
        self.prepare(Action::DeleteCollection(c.clone()), None, vec![])
    }

    // The control head commits to every enrolled membership change. Reuse
    // an already verified epoch only when it matches both local authorities.
    // The server checks this head and the keyring again in the commit.
    pub(super) async fn publication_epoch(&self, space: SpaceId) -> Result<Epoch, Error> {
        if let Some(current) = self.graph.epochs.get(&space)
            && self.view(space).is_ok()
            && self.epoch(space, false).await? == *current
        {
            return Ok(current.clone());
        }
        self.epoch(space, true).await
    }

    /// Issue the current certificate for one authorized audience. This call
    /// never grants access. Missing publication can be resumed by another owner device.
    pub async fn certify(&mut self, space: SpaceId) -> Result<Epoch, Error> {
        let audience = self.epoch(space, true).await?;
        if !self.readable()
            && !self
                .graph
                .certificates
                .get(&space)
                .is_some_and(|(_, c)| c.audience == audience)
        {
            let p = self
                .prepare(Action::Certify(self.issue(audience.clone())?), None, vec![])?
                .maintenance();
            self.authorize(&p).await?;
            self.discard(p.id()).await?;
        }
        Ok(audience)
    }

    fn current_opening(
        &self,
        ep: &Endpoint,
        path: Path,
        e: Epoch,
        head: &Head,
    ) -> Result<(Option<Hash32>, Vec<Opening>), Error> {
        if self.readable() {
            return Ok((None, vec![]));
        }
        let s = self.graph.revision(ep)?;
        let key = self.recover(s, false)?;
        let envelope = self.envelope(ep, path, e, &key, Kind::Current(s.digest()), head)?;
        Ok((
            Some(envelope.digest()),
            vec![Opening {
                envelope,
                branch: Branch {
                    count: 1,
                    index: 0,
                    siblings: vec![],
                },
            }],
        ))
    }

    fn attrs(
        &self,
        key: &LinkKey,
        e: &Epoch,
        data: &[u8],
        public: Vec<Value>,
    ) -> Result<Attributes, Error> {
        let (_, policy) = self
            .graph
            .policies
            .get(&key.policy)
            .ok_or(Error::NotFound)?;
        self.protect_attributes(policy, key, e, data, public)
    }

    pub(super) fn protect_attributes(
        &self,
        policy: &Policy,
        key: &LinkKey,
        e: &Epoch,
        data: &[u8],
        public: Vec<Value>,
    ) -> Result<Attributes, Error> {
        if !policy.accepts(&public) {
            return Err(Error::InvalidArgument("undeclared public field".into()));
        }
        let body = if self.readable() {
            Bytes(data.to_vec())
        } else {
            keys::seal(&self.audience_secret(e)?, &self.attribute_ad(key, e), data)?
        };
        Ok(Attributes { body, public })
    }

    /// Prepare a link against the current graph. A read-current policy means
    /// consent to all current and future audience members. No other access changes.
    pub async fn prepare_link(
        &mut self,
        policy: RefId,
        collection: &Endpoint,
        object: &Endpoint,
        private: &[u8],
        public: Vec<Value>,
    ) -> Result<Pending, Error> {
        let (action, openings) = self
            .new_link(policy, collection, object, private, public, None)
            .await?;
        self.prepare(action, None, openings)
    }

    pub(super) async fn new_link(
        &mut self,
        policy: RefId,
        collection: &Endpoint,
        object: &Endpoint,
        private: &[u8],
        public: Vec<Value>,
        predicted: Option<&Head>,
    ) -> Result<(Action, Vec<Opening>), Error> {
        let (policy_hash, p) = self.graph.policies.get(&policy).ok_or(Error::NotFound)?;
        let (policy_hash, grants) = (*policy_hash, p.access == Access::ReadCurrent);
        let space = self.graph.audience(collection)?.space;
        let audience = self.publication_epoch(space).await?;
        if grants
            && !self.readable()
            && !self
                .graph
                .certificates
                .get(&space)
                .is_some_and(|(_, c)| c.audience == audience)
            && self.certify(space).await? != audience
        {
            return Err(changed());
        }
        let key = LinkKey {
            id: random_id()?,
            policy,
            collection: collection.clone(),
            object: object.clone(),
        };
        let revision = self.graph.revision(object)?.digest();
        let attributes = self.attrs(&key, &audience, private, public)?;
        let (delivery, openings) = if grants {
            self.current_opening(
                object,
                Path {
                    kind: Recipient::Link,
                    id: key.id,
                },
                audience.clone(),
                predicted.unwrap_or(&self.graph.policy()),
            )?
        } else {
            (None, vec![])
        };
        Ok((
            Action::Link(Link {
                key,
                policy_hash,
                audience,
                revision,
                attributes,
                delivery,
            }),
            openings,
        ))
    }

    /// Add an association. Repeating an existing pair returns its original identity.
    pub async fn link(
        &mut self,
        policy: RefId,
        collection: &Endpoint,
        object: &Endpoint,
        private: &[u8],
        public: Vec<Value>,
    ) -> Result<LinkKey, Error> {
        let p = self
            .prepare_link(policy, collection, object, private, public)
            .await?;
        let Action::Link(l) = &p.statement().action else {
            return Err(invalid());
        };
        let mut key = l.key.clone();
        if let Some(id) = self.submit(p).await?.existing {
            key.id = id;
        }
        Ok(key)
    }

    /// Change only this link's caption, order and permitted clear fields.
    pub async fn annotate(
        &mut self,
        k: &LinkKey,
        private: &[u8],
        public: Vec<Value>,
    ) -> Result<Receipt, Error> {
        let p = self.prepare_annotation(k, private, public)?;
        self.submit(p).await
    }

    /// Prepare an owner-authored annotation against the latest verified value.
    pub fn prepare_annotation(
        &self,
        k: &LinkKey,
        private: &[u8],
        public: Vec<Value>,
    ) -> Result<Pending, Error> {
        let audience = self.graph.audience(&k.collection)?.clone();
        let attributes = self.attrs(k, &audience, private, public)?;
        self.annotate_as(k, audience, attributes)
    }

    pub(super) fn annotate_as(
        &self,
        k: &LinkKey,
        audience: Epoch,
        attributes: Attributes,
    ) -> Result<Pending, Error> {
        let previous = *self.graph.attributes.get(&k.id).ok_or(Error::NotFound)?;
        self.prepare(
            Action::Annotate(ChangeAttributes {
                key: k.clone(),
                audience,
                previous,
                attributes,
            }),
            None,
            vec![],
        )
    }

    /// End precisely this association, preserving all independent paths.
    pub async fn unlink(&mut self, k: &LinkKey) -> Result<Receipt, Error> {
        let p = self.prepare_unlink(k)?;
        self.submit(p).await
    }

    /// Prepare an exact-incarnation unlink.
    pub fn prepare_unlink(&self, k: &LinkKey) -> Result<Pending, Error> {
        self.prepare(Action::Unlink(k.clone()), None, vec![])
    }

    /// Add an independent read path to all present and future members of this
    /// named audience, without exposing any album membership.
    pub async fn grant(&mut self, ep: &Endpoint, space: SpaceId) -> Result<Path, Error> {
        let audience = self.certify(space).await?;
        let path = Path {
            kind: Recipient::Direct,
            id: random_id()?,
        };
        let (delivery, openings) =
            self.current_opening(ep, path.clone(), audience.clone(), &self.graph.policy())?;
        let revision = self.graph.revision(ep)?.digest();
        let p = self.prepare(
            Action::Grant(Direct {
                id: path.id,
                object: ep.clone(),
                revision,
                audience,
                delivery,
            }),
            None,
            openings,
        )?;
        self.submit(p).await?;
        Ok(path)
    }

    /// End an independent read path.
    pub async fn revoke(&mut self, path: &Path) -> Result<Receipt, Error> {
        if path.kind != Recipient::Direct {
            return Err(Error::InvalidArgument("use unlink for albums".into()));
        }
        let object = self.graph.path(path)?.0.clone();
        self.action(Action::Revoke(RemoveDirect {
            id: path.id,
            object,
        }))
        .await
    }

    /// Deliver only the current revision after a membership change.
    pub async fn refresh_access(&mut self, path: &Path) -> Result<Receipt, Error> {
        let p = self.prepare_refresh(path).await?;
        self.submit(p).await
    }

    pub(super) async fn prepare_refresh(&mut self, path: &Path) -> Result<Pending, Error> {
        let (o, e) = self.graph.path(path)?;
        let object = o.clone();
        let audience = if self
            .graph
            .certificates
            .get(&e.space)
            .is_some_and(|(_, c)| c.audience == *e)
        {
            e.clone()
        } else {
            self.certify(e.space).await?
        };
        let revision = self.graph.revision(&object)?.digest();
        let (digest, openings) = self.current_opening(
            &object,
            path.clone(),
            audience.clone(),
            &self.graph.policy(),
        )?;
        let delivery =
            digest.ok_or_else(|| Error::InvalidArgument("readable source needs no keys".into()))?;
        self.prepare(
            Action::Refresh(Replacement {
                object,
                path: path.clone(),
                revision,
                audience,
                delivery,
            }),
            None,
            openings,
        )
    }

    pub(super) fn edition(
        &self,
        mut rev: Revision,
        metadata: &[u8],
        file: Option<&[u8; 32]>,
        restore: Option<Hash32>,
    ) -> Result<Pending, Error> {
        let policy = self.graph.policy();
        let mut body = fsync_proto::codec::Encoder::new();
        body.array(2);
        body.bytes(metadata);
        file.encode(&mut body);
        let body = zeroize::Zeroizing::new(body.into_vec());
        let mut wrap = None;
        let mut openings = Vec::new();
        if self.readable() {
            if file.is_some() {
                return Err(invalid());
            }
            rev.descriptor = Bytes(body.to_vec());
        } else {
            let key = AeadKey::generate()?;
            let binding = self.descriptor_ad(&rev, &policy);
            rev.descriptor = keys::seal(&key, &binding, &body)?;
            rev.recovery = self.owner_wrap(&key, KemWrapAd::ReferenceRecovery { binding })?;
            if !rev.previous.is_zero() {
                let old = self.graph.revision(&rev.object)?;
                let prior = old.action.revision().ok_or_else(invalid)?;
                if old.digest() != rev.previous {
                    return Err(service(ErrorCode::RevisionConflict));
                }
                let stable = prior.distribution.as_ref().filter(|_| {
                    old.policy == policy
                        && self.graph.complete.contains(&rev.object.id)
                        && !self.graph.refreshed.contains(&rev.object.id)
                });
                // The common case needs no traversal over the object's albums.
                let distribution = if let Some(d) = stable {
                    Some((self.recover(old, true)?, d.generation, d.root, false))
                } else {
                    let paths = self.graph.grants(&rev.object)?;
                    if paths.is_empty() {
                        None
                    } else {
                        let generation = random_id()?;
                        let dk = AeadKey::generate()?;
                        let envelopes = paths
                            .into_iter()
                            .map(|(path, epoch)| {
                                self.envelope(
                                    &rev.object,
                                    path,
                                    epoch,
                                    &dk,
                                    Kind::Generation(generation),
                                    &policy,
                                )
                            })
                            .collect::<Result<Vec<_>, Error>>()?;
                        let leaves = envelopes.iter().map(Envelope::digest).collect::<Vec<_>>();
                        let (root, proofs) = Branch::prove_all(&leaves).ok_or_else(invalid)?;
                        openings.extend(
                            envelopes
                                .into_iter()
                                .zip(proofs)
                                .map(|(envelope, branch)| Opening { envelope, branch }),
                        );
                        Some((dk, generation, root, true))
                    }
                };
                if let Some((dk, generation, root, rotate)) = distribution {
                    let sealed = sym_wrap(
                        &dk,
                        key.expose_secret(),
                        &self.revision_ad(&rev, &policy, generation),
                    )?;
                    let recovery = self.owner_wrap(
                        &dk,
                        KemWrapAd::ReferenceGenerationRecovery {
                            binding: self.generation_ad(&rev.object, &policy, generation),
                        },
                    )?;
                    rev.distribution = Some(Distribution {
                        generation,
                        root,
                        rotate,
                        recovery,
                        wrap: committed(&sealed),
                    });
                    wrap = Some(Bytes(sealed.to_vec()));
                }
            }
        }
        let action = if let Some(tombstone) = restore {
            Action::Restore(Restore {
                tombstone,
                revision: rev,
            })
        } else if rev.previous.is_zero() {
            Action::Create(rev)
        } else {
            Action::Update(rev)
        };
        self.prepare(action, wrap, openings)
    }

    /// Create an application object with no file. Fields outside this descriptor
    /// stay in the application's private tables.
    pub async fn create(&mut self, metadata: &[u8]) -> Result<Endpoint, Error> {
        let p = self.prepare_create(metadata)?;
        let object = p
            .statement()
            .action
            .revision()
            .ok_or_else(invalid)?
            .object
            .clone();
        self.submit(p).await?;
        Ok(object)
    }

    /// Assign a random alias and prepare a private canonical record.
    pub fn prepare_create(&self, metadata: &[u8]) -> Result<Pending, Error> {
        self.edition(
            blank(Endpoint {
                id: random_id()?,
                incarnation: 1,
            }),
            metadata,
            None,
            None,
        )
    }

    /// Make an offline edit against the last verified current revision.
    pub fn prepare_update(&self, object: &Endpoint, metadata: &[u8]) -> Result<Pending, Error> {
        let previous = self.graph.revision(object)?;
        let mut rev = blank(object.clone());
        rev.previous = previous.digest();
        rev.media = previous
            .action
            .revision()
            .ok_or_else(invalid)?
            .media
            .clone();
        let prior = self.owner_object(previous)?;
        self.edition(
            rev,
            metadata,
            prior.file.as_ref().map(|k| k.expose_secret()),
            None,
        )
    }

    /// Prepare an online edit. A membership change can require fresh
    /// audience certificates even when the object itself has not changed.
    /// Never advance the edit's base while obtaining those certificates.
    pub async fn prepare_current_update(
        &mut self,
        object: &Endpoint,
        metadata: &[u8],
    ) -> Result<Pending, Error> {
        let previous = self.revision(object)?;
        match self.prepare_update(object, metadata) {
            Err(Error::KeyUnavailable) if !self.readable() => (),
            result => return result,
        }
        let mut required = BTreeMap::new();
        for (_, e) in self.graph.grants(object)? {
            if !self
                .graph
                .certificates
                .get(&e.space)
                .is_some_and(|(_, c)| c.audience == e)
            {
                required.insert(e.space, e);
            }
        }
        if required.is_empty() {
            return Err(Error::KeyUnavailable);
        }
        for (space, epoch) in required {
            if self.certify(space).await? != epoch {
                return Err(changed());
            }
        }
        if self.revision(object)? != previous {
            return Err(service(ErrorCode::RevisionConflict));
        }
        self.prepare_update(object, metadata)
    }

    /// A metadata-only edit keeps the existing manifest and media key.
    pub async fn update(&mut self, object: &Endpoint, metadata: &[u8]) -> Result<Receipt, Error> {
        let p = self.prepare_current_update(object, metadata).await?;
        self.submit(p).await
    }

    /// End the whole lifetime with one signed operation, regardless of album count.
    pub async fn trash(&mut self, object: &Endpoint) -> Result<Receipt, Error> {
        let p = self.prepare_trash(object)?;
        self.submit(p).await
    }

    /// Prepare one tombstone for the current object and all its incident links.
    pub fn prepare_trash(&self, object: &Endpoint) -> Result<Pending, Error> {
        let revision = self.graph.revision(object)?.digest();
        self.prepare(
            Action::Trash(Lifecycle {
                object: object.clone(),
                revision,
            }),
            None,
            vec![],
        )
    }
}

pub(super) fn blank(object: Endpoint) -> Revision {
    Revision {
        object,
        previous: Hash32::default(),
        media: None,
        descriptor: Bytes::default(),
        recovery: Bytes::default(),
        distribution: None,
    }
}

impl Library {
    /// Restore the retained descriptor under a fresh lifetime. No grant,
    /// link caption, certificate or distribution key follows the restored object.
    pub async fn restore(&mut self, object: &Endpoint) -> Result<Endpoint, Error> {
        let (_, tombstone, previous) = self
            .graph
            .trash
            .get(&object.id)
            .filter(|(ep, _, _)| ep == object)
            .ok_or_else(|| service(ErrorCode::Gone))?;
        let old = self.owner_object(previous)?;
        let next = Endpoint {
            id: object.id,
            incarnation: object.incarnation.checked_add(1).ok_or_else(invalid)?,
        };
        let mut rev = blank(next.clone());
        rev.media = old.media;
        let p = self.edition(
            rev,
            &old.metadata,
            old.file.as_ref().map(|k| k.expose_secret()),
            Some(*tombstone),
        )?;
        self.submit(p).await?;
        Ok(next)
    }

    /// Irreversibly retire a trashed object after its configured retention interval.
    pub async fn purge(&mut self, object: &Endpoint) -> Result<Receipt, Error> {
        let (_, _, previous) = self
            .graph
            .trash
            .get(&object.id)
            .filter(|(ep, _, _)| ep == object)
            .ok_or_else(|| service(ErrorCode::Gone))?;
        self.action(Action::Purge(Lifecycle {
            object: object.clone(),
            revision: previous.digest(),
        }))
        .await
    }
}
