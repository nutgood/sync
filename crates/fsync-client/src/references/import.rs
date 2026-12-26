//! Group independently replayable signed rows during initial publication.
//! Never extrapolate an authority decision past another writer's operation.
use super::*;

/// One requested insertion. Updates, removals and audience changes stay
/// outside an import so they can be resolved on their own preconditions.
pub enum NewRow {
    /// New owner-only object with application metadata.
    Object(Vec<u8>),
    /// New collection with a confirmed audience and a label.
    Collection(SpaceId, Vec<u8>),
    /// New edge under a previously approved policy and two live endpoints.
    Link {
        /// Approved relation.
        policy: RefId,
        /// Album lifetime.
        collection: Endpoint,
        /// Object lifetime.
        object: Endpoint,
        /// Protected fields.
        attributes: Vec<u8>,
        /// Explicitly disclosed policy fields.
        public: Vec<Value>,
    },
}

/// A bounded sequence signed by the same device. Record each ID in the
/// application's durable outbox before sending the group.
pub struct Import(Vec<Pending>);

impl Import {
    /// Requests in the same order as the input prefix.
    pub fn operations(&self) -> &[Pending] {
        &self.0
    }
}

/// Every admission has been verified. A delivery failure leaves the
/// operations staged for independent recovery.
pub struct Imported {
    /// One receipt per input, in input order.
    pub receipts: Vec<Receipt>,
    /// Result of releasing the committed openings, if required.
    pub delivery: Result<(), Error>,
}

fn opening(p: &Pending) -> Option<Delivery> {
    Some(Delivery {
        library: p.statement().library,
        operation: p.id(),
        record: p.record(),
        wrap: None,
        opening: Some(p.0.openings.first()?.clone()),
    })
}

impl Library {
    /// Maximum number of rows in one request. Zero selects single-row
    /// publication on servers without the optional extension.
    pub fn import_limit(&self) -> usize {
        self.inner
            .api
            .instance()
            .ok()
            .and_then(|i| i.limits.shared_ref_batch)
            .unwrap_or(0)
            .min(MAX_IMPORT_ROWS)
            .into()
    }

    /// Sign a same-kind prefix that fits both the admission and delivery
    /// requests. None means the caller should use the single-row path.
    /// Collection labels and link fields use the ordinary single-row codecs.
    pub async fn prepare_import(&mut self, rows: &[NewRow]) -> Result<Option<Import>, Error> {
        let limit = rows.len().min(self.import_limit());
        if limit < 2 {
            return Ok(None);
        }
        let mut entries = Vec::with_capacity(limit);
        // At most a one-byte tag plus a u16 count per array.
        let (mut signed, mut delivery) = (3, 3);
        let mut start = None;
        let mut audiences = BTreeMap::new();
        let mut head = self.graph.policy();
        let first = &rows[0];
        for row in &rows[..limit] {
            if std::mem::discriminant(row) != std::mem::discriminant(first) {
                break;
            }
            let p = match row {
                NewRow::Object(data) => self.prepare_create(data)?,
                NewRow::Collection(space, name) => {
                    let epoch = match audiences.entry(*space) {
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert(self.publication_epoch(*space).await?)
                        }
                        std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
                    };
                    let action = self.new_collection(epoch.clone(), name)?;
                    self.prepare_at(head.clone(), action, None, vec![])?
                }
                NewRow::Link {
                    policy,
                    collection,
                    object,
                    attributes,
                    public,
                } => {
                    let (action, openings) = self
                        .new_link(
                            *policy,
                            collection,
                            object,
                            attributes,
                            public.clone(),
                            start.as_ref().map(|_| &head),
                        )
                        .await?;
                    // Certifying a new audience can itself append a signed
                    // control event. Do not splice it into an existing plan.
                    let current = self.graph.policy();
                    if let Some(base) = &start {
                        if *base != current {
                            return Ok(None);
                        }
                    } else {
                        head = current.clone();
                        start = Some(current);
                    }
                    self.prepare_at(head.clone(), action, None, openings)?
                }
            };
            signed += p.0.operation.to_cbor().len();
            let needs_delivery = !p.0.openings.is_empty();
            if let Some(item) = opening(&p) {
                delivery += item.to_cbor().len();
            }
            if signed > MAX_SIGNED_BYTES
                || delivery > MAX_SIGNED_BYTES
                || entries
                    .first()
                    .is_some_and(|first: &Pending| first.deliveries() != needs_delivery)
            {
                break;
            }
            if p.statement().action.controls_access() {
                head = head.advance(p.record()).ok_or_else(invalid)?;
            }
            entries.push(p);
        }
        Ok((entries.len() > 1).then_some(Import(entries)))
    }

    /// Stage every request before marking any of them dispatched. Retrying
    /// this step after a partial application crash is idempotent.
    pub async fn stage_import(&self, group: &Import) -> Result<(), Error> {
        if self.inner.ready_identity()?.account_id() != self.scope.owner {
            return Err(Error::KeyUnavailable);
        }
        let signer = self.inner.ready_identity()?.device_id();
        let mut dirty = false;
        let mut batch = WriteBatch::default();
        for p in &group.0 {
            if p.statement().library != self.scope.library || p.statement().author.device != signer
            {
                return Err(invalid());
            }
            dirty |= self.queue_outbox(&mut batch, p).await?;
        }
        if dirty {
            self.inner.db.commit(batch).await?;
        }
        Ok(())
    }

    /// Publish a previously prepared import without retiring its individual
    /// IDs. On a definite batch rejection, None lets the caller resolve
    /// conflicts one at a time with the exact same signed requests.
    /// On any ambiguous error retain every ID, even if no receipt arrived.
    pub async fn publish_import(&mut self, group: &Import) -> Result<Option<Imported>, Error> {
        self.stage_import(group).await?;
        if group.0.len() > self.import_limit() {
            return Ok(None);
        }
        let ops: Vec<_> = group.0.iter().map(|p| p.0.operation.clone()).collect();
        let receipts: Vec<Receipt> = match self.request("commit-batch", &ops).await {
            Ok(v) => v,
            Err(e)
                if matches!(
                    e.code(),
                    Some(
                        ErrorCode::PolicyChanged
                            | ErrorCode::RevisionConflict
                            | ErrorCode::Gone
                            | ErrorCode::NotWriter
                            | ErrorCode::NotAdmin
                            | ErrorCode::NotMember
                            | ErrorCode::BatchTooLarge
                    )
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if receipts.len() != ops.len() || receipts.iter().any(|r| r.existing.is_some()) {
            return Err(invalid());
        }
        self.refresh().await?;
        for (p, r) in group.0.iter().zip(&receipts) {
            self.verify_record(p, r).await?;
        }
        let delivery = self.release_import(group, &receipts).await;
        Ok(Some(Imported { receipts, delivery }))
    }

    async fn release_import(&mut self, group: &Import, receipts: &[Receipt]) -> Result<(), Error> {
        if group.0.iter().all(|p| p.0.openings.is_empty()) {
            return Ok(());
        }
        // Only an unbroken suffix of verified additions may share this
        // publication barrier. Check every revision, epoch and deadline
        // before posting any ciphertext. Single-row repair handles churn.
        let mut head = self.graph.policy();
        let mut items = Vec::with_capacity(receipts.len());
        for (p, r) in group.0.iter().zip(receipts).rev() {
            let Action::Link(l) = &p.statement().action else {
                return Err(invalid());
            };
            let [item] = p.0.openings.as_slice() else {
                return Err(invalid());
            };
            if head != r.policy || p.statement().expires_ms <= self.inner.host.now_ms() {
                return Err(changed());
            }
            // The batch is already committed. A concurrent removal is a
            // policy change for delivery, not a failed import.
            let (object, audience) = self.graph.path(&item.envelope.path).map_err(|e| match e {
                Error::NotFound => changed(),
                other => other,
            })?;
            if object != &l.key.object
                || self.graph.revision(object)?.digest() != l.revision
                || audience != &item.envelope.audience
            {
                return Err(changed());
            }
            head = p.statement().policy.clone();
            items.push(opening(p).ok_or_else(invalid)?);
        }
        items.reverse();
        let ack: Vec<Receipt> = self.request("deliver-links", &items).await?;
        if ack != receipts {
            return Err(invalid());
        }
        for p in &group.0 {
            let Action::Link(l) = &p.statement().action else {
                return Err(invalid());
            };
            let e = &p.0.openings[0].envelope;
            self.graph
                .delivered
                .insert(e.path.order(), (l.revision, e.audience.clone()));
        }
        Ok(())
    }
}
