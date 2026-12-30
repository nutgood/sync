//! Typed local projection for application databases. Only one relation is bound
//! to each join table. Other paths still count for the effective read decision.
use super::{feed::Protected, *};
use std::borrow::Cow;

/// One projected row. Inputs remain opaque bytes until decoded by the local
/// adapter. A missing value means access is preparing, never a deletion.
pub enum Row<'a> {
    /// One independently owned asset, possibly also carrying a file.
    Object {
        /// Endpoint and incarnation.
        object: &'a Endpoint,
        /// Signed canonical revision.
        revision: Hash32,
        /// Shared payload only.
        metadata: Option<Cow<'a, [u8]>>,
    },
    /// Album, even if empty.
    Collection {
        /// Public alias and lifetime.
        collection: &'a Endpoint,
        /// Membership space.
        audience: SpaceId,
        /// Signed metadata head.
        revision: Hash32,
        /// Protected label.
        metadata: Option<Cow<'a, [u8]>>,
    },
    /// Link under the bound declaration.
    Link {
        /// Both endpoints, policy and fresh link identity.
        key: &'a LinkKey,
        /// Signed attribute head.
        revision: Hash32,
        /// For a reader, the signed predecessor of an owner annotation
        /// under a later audience. Check old and new attributes for exact
        /// equality before carrying a pending edit forward.
        previous: Option<Hash32>,
        /// Protected local fields.
        attributes: Option<Cow<'a, [u8]>>,
        /// The signed fields cannot be opened by anyone in this audience.
        /// The association itself is valid. Annotate or unlink to repair it.
        malformed: bool,
        /// Only fields the policy discloses.
        public: &'a [Value],
    },
}

impl<'a> Row<'a> {
    fn object(v: &'a SharedItem) -> Self {
        Self::Object {
            object: &v.object,
            revision: v.revision,
            metadata: v
                .content
                .as_ref()
                .map(|c| Cow::Borrowed(c.metadata.as_slice())),
        }
    }

    fn collection(a: &'a SharedCollection) -> Self {
        Self::Collection {
            collection: &a.endpoint,
            audience: a.space,
            revision: a.revision(),
            metadata: a.metadata.as_deref().map(Cow::Borrowed),
        }
    }

    fn link(l: &'a SharedLink) -> Self {
        Self::Link {
            key: &l.key,
            revision: l.revision,
            previous: l.previous.as_deref().copied(),
            attributes: l.attributes.as_deref().map(Cow::Borrowed),
            malformed: l.malformed,
            public: &l.public,
        }
    }

    /// The protected fields are available for this particular revision.
    /// Malformed fields are final, not awaiting a key.
    pub fn available(&self) -> bool {
        match self {
            Self::Object { metadata, .. } | Self::Collection { metadata, .. } => metadata.is_some(),
            Self::Link {
                attributes,
                malformed,
                ..
            } => attributes.is_some() || *malformed,
        }
    }
}

impl Catalog {
    /// One of each accessible object, all albums, then the selected association
    /// table. The application can materialize this sequence with immediate FKs.
    pub fn rows(&self, policy: RefId) -> impl Iterator<Item = Row<'_>> {
        let objects = self.objects.values().map(Row::object);
        let albums = self.collections.values().map(Row::collection);
        let links = self
            .links
            .values()
            .filter(move |l| l.key.policy == policy)
            .map(Row::link);
        objects.chain(albums).chain(links)
    }
}

impl Applied<'_> {
    /// Changes relative to the previous complete projection, in dependency
    /// order. Use only when the previous projection is intact. None means
    /// this page is incomplete or the consumer must replace the entire view.
    /// An [Applied::added_links] page can introduce new objects and links.
    /// If any [Row::available] check fails or a prior row was withheld,
    /// rebuild from [Catalog::rows] and withhold each unavailable endpoint
    /// and its joins together. A late key can restore a photo without
    /// changing any links. When a preparing endpoint is redelivered,
    /// this method returns None so the rebuild includes those links.
    pub fn changed_rows(&self, policy: RefId) -> Option<impl Iterator<Item = Row<'_>> + Clone> {
        let catalog = self.catalog?;
        let changes = self.changes?;
        let objects = changes
            .objects
            .iter()
            .map(|id| Row::object(&catalog.objects[id]));
        let albums = changes
            .collections
            .iter()
            .map(|id| Row::collection(&catalog.collections[id]));
        let links = changes
            .links
            .iter()
            .map(|id| &catalog.links[id])
            .filter(move |l| l.key.policy == policy)
            .map(Row::link);
        Some(objects.chain(albums).chain(links))
    }
}

impl Library {
    /// Local key prefix scoped to this account, device, library and enrollment.
    /// Projection stores must not reuse a reader's rows under a different user.
    pub fn projection_id(&self) -> Result<Hash32, Error> {
        Ok(Hash32(hash::hash(
            ctx::REF_RECORD,
            &[
                b"projection",
                &self.local(b's')?,
                self.scope.enrollment.as_ref(),
            ],
        )))
    }

    /// Number of accepted events in the publisher's verified journal.
    pub fn position(&self) -> u64 {
        self.graph.cut
    }

    /// The local account's role in a verified audience. Use for local edit
    /// affordances. Sending still requires the current epoch and a fresh
    /// authorization check on the server.
    pub fn audience_role(&self, space: SpaceId) -> Result<crate::Role, Error> {
        let view = self.view(space)?;
        let member = MemberId::from(self.inner.ready_identity()?.account_id());
        view.local_member(&self.inner, &member)
            .map(|m| m.role)
            .ok_or(Error::KeyUnavailable)
    }

    /// Verified enrollment, including the owner's signed migration digest.
    pub fn enrollment(&self) -> Option<&Enrollment> {
        self.graph.enrollment.as_ref()
    }

    /// Look up an active declaration after [Self::refresh].
    pub fn policy(&self, id: RefId) -> Option<&Policy> {
        self.graph.policies.get(&id).map(|(_, p)| p)
    }

    /// The audience for this live incarnation. Relabeling or renewing its
    /// keys never changes which space a link would grant access to.
    pub fn collection_audience(&self, c: &Endpoint) -> Result<SpaceId, Error> {
        Ok(self.graph.audience(c)?.space)
    }

    /// Latest signed label. Required for rebasing an offline application edit.
    pub fn collection_revision(&self, c: &Endpoint) -> Result<Hash32, Error> {
        self.graph.audience(c)?;
        Ok(self.graph.albums.get(&c.id).ok_or(Error::NotFound)?.0)
    }

    /// Latest live association, including any current caption update.
    pub fn link_revision(&self, key: &LinkKey) -> Result<Hash32, Error> {
        self.graph.audience(&key.collection)?;
        self.graph.revision(&key.object)?;
        if self.policy(key.policy).is_none()
            || self
                .graph
                .links
                .get(&key.id)
                .is_none_or(|(_, l)| l.key != *key)
        {
            return Err(Error::NotFound);
        }
        self.graph
            .attributes
            .get(&key.id)
            .copied()
            .ok_or(Error::NotFound)
    }

    /// Read the current protected attributes of a live association from
    /// the owner's verified graph. Useful for reconciling a duplicate add.
    /// Returns None while the key is unavailable, and for the malformed
    /// fields reported by [Self::malformed_link].
    pub fn link_attributes(&self, key: &LinkKey) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.current_attributes(key)?.open())
    }

    /// Whether a contributor signed attributes that cannot be opened. They
    /// affect only this association. Annotate or unlink it to repair it.
    pub fn malformed_link(&self, key: &LinkKey) -> Result<bool, Error> {
        Ok(self.current_attributes(key)? == Protected::Malformed)
    }

    fn current_attributes(&self, key: &LinkKey) -> Result<Protected, Error> {
        self.link_revision(key)?;
        let link = &self.graph.links.get(&key.id).ok_or(Error::NotFound)?.1;
        self.protected(key, &link.audience, &link.attributes.body)
    }

    /// Project the publisher's verified journal, including private objects,
    /// without reading the reader feed or issuing per-album requests.
    pub fn rows(
        &self,
        policy: RefId,
    ) -> Result<impl Iterator<Item = Result<Row<'_>, Error>>, Error> {
        if !self.graph.initialized
            || !self.graph.historical.is_empty()
            || self.policy(policy).is_none()
            || self.inner.ready_identity()?.account_id() != self.scope.owner
        {
            return Err(Error::NotFound);
        }
        let objects = self.graph.objects.values().map(|s| {
            let r = s.action.revision().ok_or_else(invalid)?;
            Ok(Row::Object {
                object: &r.object,
                revision: s.digest(),
                metadata: Some(Cow::Owned(self.owner_object(s)?.metadata)),
            })
        });
        let albums = self
            .graph
            .albums
            .values()
            .filter(|(_, a)| !self.graph.closed.contains(&a.audience.space))
            .map(|(revision, a)| {
                let data = self.project(
                    &a.audience,
                    &self.album_ad(&a.endpoint, &a.audience),
                    &a.metadata,
                )?;
                Ok(Row::Collection {
                    collection: &a.endpoint,
                    audience: a.audience.space,
                    revision: *revision,
                    metadata: data.map(Cow::Owned),
                })
            });
        let links = self
            .graph
            .links
            .values()
            .filter(move |(_, l)| {
                l.key.policy == policy
                    && self.graph.audience(&l.key.collection).is_ok()
                    && self.graph.revision(&l.key.object).is_ok()
            })
            .map(|(_, l)| {
                let revision = self
                    .graph
                    .attributes
                    .get(&l.key.id)
                    .copied()
                    .ok_or_else(invalid)?;
                let data = self.protected(&l.key, &l.audience, &l.attributes.body)?;
                Ok(Row::Link {
                    key: &l.key,
                    revision,
                    previous: None,
                    malformed: data == Protected::Malformed,
                    attributes: data.open().map(Cow::Owned),
                    public: &l.attributes.public,
                })
            });
        Ok(objects.chain(albums).chain(links))
    }
}
