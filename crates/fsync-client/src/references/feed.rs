//! Stream an entire library without polling albums. Cursors resume network I/O,
//! never stand in for verified state. Signed records are checked before their
//! plaintext is projected. Snapshot/delta rows stay hidden until END.
use super::*;
use fsync_proto::references::Scope as Proof;
use std::sync::{
    Weak,
    atomic::{AtomicBool, Ordering},
};

// Servers from the first v3 rollout advertised 3 in the original field.
// Always require support for additions and request only a version we know.
fn follow_version(additions: Option<u16>, preparing: Option<u16>) -> u16 {
    match additions {
        Some(v) if v >= FollowWithReferences::ADDITIONS => v
            .max(preparing.unwrap_or_default())
            .min(FollowWithReferences::PREPARING),
        _ => VERSION,
    }
}

/// Readers that replay the same SDK journal share its validity. Revocation
/// must hide every open copy without invalidating unrelated subscriptions.
/// No handles are kept alive by the registry.
#[derive(Default)]
pub(crate) struct FeedHandles(BTreeMap<Vec<u8>, Weak<AtomicBool>>);

impl FeedHandles {
    fn attach(&mut self, marker: &[u8]) -> Arc<AtomicBool> {
        if let Some(live) = self.0.get(marker).and_then(Weak::upgrade) {
            return live;
        }
        self.0.retain(|_, view| view.strong_count() != 0);
        let live = Arc::new(AtomicBool::new(true));
        self.0.insert(marker.to_vec(), Arc::downgrade(&live));
        live
    }

    fn includes(&self, marker: &[u8], sub: &Subscription) -> bool {
        self.0
            .get(marker)
            .and_then(Weak::upgrade)
            .zip(sub.live.as_ref())
            .is_some_and(|(token, live)| Arc::ptr_eq(&token, live))
    }

    fn rotate(&mut self, marker: &[u8]) -> Arc<AtomicBool> {
        if let Some(previous) = self.0.remove(marker).and_then(|w| w.upgrade()) {
            previous.store(false, Ordering::Release);
        }
        self.attach(marker)
    }
}

/// One collection the current reader can see.
#[derive(Clone)]
pub struct SharedCollection {
    /// Collection incarnation.
    pub endpoint: Endpoint,
    /// Audience whose membership grants access to the collection.
    pub space: SpaceId,
    /// Protected label, unavailable until a no-history join is provisioned.
    pub metadata: Option<Vec<u8>>,
    signed: Signed,
}

/// An approved association. The caption never becomes part of the object.
#[derive(Clone)]
pub struct SharedLink {
    /// Exact link identity, policy and both endpoint incarnations.
    pub key: LinkKey,
    /// Protected position, caption, or other application fields.
    /// None while the key is unavailable, or if they are malformed.
    pub attributes: Option<Vec<u8>>,
    /// A contributor signed fields which nobody in this audience can open.
    /// Everything else about the link is valid. A new annotation repairs it.
    pub malformed: bool,
    /// Explicitly disclosed integer fields.
    pub public: Vec<Value>,
    /// Digest for compare-and-set updates of these attributes.
    pub revision: Hash32,
    approval: Hash32,
    // The reader only gets the latest annotation. It can prove one
    // adjacent owner update, never continuity across a missing revision.
    pub(super) previous: Option<Box<Hash32>>,
    policy: (Hash32, Policy),
}

impl SharedLink {
    /// Declaration authenticated by this link's approval.
    pub fn declaration(&self) -> &Policy {
        &self.policy.1
    }
}

/// Distinct live object. An independent usable path wins over a preparing path.
#[derive(Clone)]
pub struct SharedItem {
    /// Stable object and lifetime.
    pub object: Endpoint,
    /// Digest of the signed current revision.
    pub revision: Hash32,
    /// Absent until an authorized publisher releases the appropriate wrap.
    pub content: Option<Arc<SharedObject>>,
    signed: Signed,
}

/// Independent read grant. No collection or caption is implied.
#[derive(Clone)]
pub struct DirectRead {
    /// Canonical object.
    pub object: Endpoint,
    /// Audience approved for this grant.
    pub space: SpaceId,
    approval: Hash32,
}

/// The last complete projection. Every row is signed. A complete window does
/// not itself prove that a service returned all the rows for your audiences.
// Copy-on-write maps let an interrupted delta retain its prior complete
// projection without copying every row in large libraries.
#[derive(Clone, Default)]
pub struct Catalog {
    /// Includes empty collections.
    pub collections: imbl::OrdMap<RefId, SharedCollection>,
    /// Indexed by unique association, not by object.
    pub links: imbl::OrdMap<RefId, SharedLink>,
    pub(super) index: query::LinkIndex,
    /// Independent grants, indexed by grant ID.
    pub direct: imbl::OrdMap<RefId, DirectRead>,
    /// Current object heads, once each.
    pub objects: imbl::OrdMap<RefId, SharedItem>,
    /// Precisely the audiences verified at the same signed checkpoint.
    pub verified: BTreeSet<SpaceId>,
}

/// The state after durably applying a feed page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Event position, not an assertion of global freshness.
    pub cut: u64,
    /// Zero-based part.
    pub part: u32,
    /// All pages received.
    pub complete: bool,
    /// No new changes at the server.
    pub idle: bool,
    /// Distinct object revisions delivered on this page.
    pub items: usize,
    /// Number of paths delivered on this page.
    pub paths: usize,
    /// Actual FS-CBOR response bytes.
    pub bytes: usize,
    /// All expected and returned audiences have matching signed coverage.
    pub verified: bool,
}

// A single complete page may introduce links. Every change to the
// authority head has to be explained by one of those signed approvals.
struct LinkBatch {
    before: Head,
    after: Head,
    approvals: BTreeMap<u64, (Hash32, Hash32)>,
}

impl LinkBatch {
    fn start(sub: &Subscription, page: &Page) -> Result<Option<Self>, Error> {
        if page.kind != FeedKind::AddedLinks {
            return Ok(None);
        }
        let steps = page.policy.sequence.saturating_sub(sub.policy.sequence);
        let span = page.cut.saturating_sub(sub.progress.cut);
        if !sub.progress.complete
            || sub.restart
            || page.part != 0
            || !page.done
            || !(1..=u64::from(MAX_IMPORT_ROWS)).contains(&steps)
            || span < steps + u64::from(page.checkpoint.is_some())
            || span > 2 * u64::from(MAX_IMPORT_ROWS) + 1
        {
            return Err(invalid());
        }
        // A checkpoint may bring new proofs for the same audience keys.
        // Check before begin() clears the old map.
        for frame in &page.frames {
            match frame {
                Frame::Collection(_) => return Err(invalid()),
                Frame::Audience(m)
                    if sub
                        .audience
                        .get(&m.audience.space)
                        .is_none_or(|(epoch, _)| *epoch != m.audience) =>
                {
                    return Err(invalid());
                }
                _ => {}
            }
        }
        Ok(Some(Self {
            before: sub.policy.clone(),
            after: page.policy.clone(),
            approvals: BTreeMap::new(),
        }))
    }

    fn record(
        &mut self,
        catalog: &Catalog,
        row: &FeedPath,
        require_material: bool,
    ) -> Result<(), Error> {
        let s = &row.approval.statement;
        let Action::Link(link) = &s.action else {
            return Err(invalid());
        };
        if row.item.is_none()
            || row.attributes.is_some()
            || link.audience != row.audience
            || (require_material && row.material.is_none())
            || catalog.links.contains_key(&link.key.id)
            || catalog.objects.get(&row.object.id).is_some_and(|old| {
                old.object != row.object
                    || old.revision != row.revision
                    || Some(&old.signed) != row.item.as_ref()
            })
            || !(self.before.sequence..self.after.sequence).contains(&s.policy.sequence)
        {
            return Err(invalid());
        }
        if self
            .approvals
            .insert(s.policy.sequence, (s.policy.digest, s.digest()))
            .is_some()
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn finish(self) -> Result<(), Error> {
        // Paths are sorted by object, independent of approval order.
        let mut head = self.before;
        for (sequence, (prior, record)) in self.approvals {
            if (head.sequence, head.digest) != (sequence, prior) {
                return Err(invalid());
            }
            head = head.advance(record).ok_or_else(invalid)?;
        }
        if head != self.after {
            return Err(invalid());
        }
        Ok(())
    }
}

// Data deltas and proven link additions can update a projection in place.
// Keep the changed identities across parts, including replay after restart.
#[derive(Default)]
pub(super) struct Changes {
    pub objects: BTreeSet<RefId>,
    pub collections: BTreeSet<RefId>,
    pub links: BTreeSet<RefId>,
}

/// Commit these together with any local projection. Unless `retained` is
/// present suspend prior results before the last part. Never turn absent
/// entries in an incomplete result into source tombstones.
pub struct Applied<'a> {
    /// Deterministic signed feed records, including the next cursor.
    pub page: &'a [u8],
    /// First page of a replacement snapshot.
    pub replace: bool,
    /// A complete batch of links to existing collections. Changed objects
    /// may have no local row yet. Existing revisions cannot change here.
    pub added_links: bool,
    /// Position in the local journal.
    pub sequence: u64,
    /// New projection, only on the final page.
    pub catalog: Option<&'a Catalog>,
    pub(super) changes: Option<&'a Changes>,
    /// An authorized previous cut while a replacement or same-policy
    /// delta is staged. Keep its pages until the final page commits.
    pub retained: Option<Progress>,
    /// Receipt for this page.
    pub progress: Progress,
}

/// One local consumer and its immutable subscription filter. Use
/// [Library::subscribe] for the SDK store or [Self::new] with [Self::poll_guarded]
/// when application tables and the cursor must commit in the same transaction.
pub struct Subscription {
    scope: Scope,
    filter: Option<RefId>,
    expected: BTreeSet<SpaceId>,
    pages: u64,
    snapshot_pages: u64,
    retained: Option<(Progress, Catalog)>,
    journal: Option<Journal>,
    live: Option<Arc<AtomicBool>>,
    // Application-managed subscriptions have no SDK journal handle. Bind
    // them to the device that verifies their pages, including local replay.
    device: Option<(AccountId, fsync_proto::ids::DeviceId)>,
    applying: bool,
    suspend: bool,
    cursor: Option<Bytes>,
    catalog: Catalog,
    changes: Option<Changes>,
    progress: Progress,
    policy: Head,
    published: u64,
    kind: FeedKind,
    base: u64,
    checkpoint: Option<Signed>,
    audience: BTreeMap<SpaceId, (Epoch, Option<Proof>)>,
    previous: BTreeSet<SpaceId>,
    seen: BTreeSet<(u8, RefId)>,
    last_object: Option<RefId>,
    restart: bool,
    catch_up: bool,
}

impl Subscription {
    /// `expected` is pinned by the client, never supplied by the feed itself.
    /// An unknown audience set or a collection filter always stays provisional.
    pub fn new(
        scope: Scope,
        filter: Option<RefId>,
        expected: impl IntoIterator<Item = SpaceId>,
    ) -> Self {
        Self {
            scope,
            filter,
            expected: expected.into_iter().collect(),
            pages: 0,
            snapshot_pages: 0,
            retained: None,
            journal: None,
            live: None,
            device: None,
            applying: false,
            suspend: false,
            cursor: None,
            catalog: Catalog::default(),
            changes: None,
            progress: Progress::default(),
            policy: Head::ZERO,
            published: 0,
            kind: FeedKind::Snapshot,
            base: 0,
            checkpoint: None,
            audience: BTreeMap::new(),
            previous: BTreeSet::new(),
            seen: BTreeSet::new(),
            last_object: None,
            restart: false,
            catch_up: false,
        }
    }

    /// Keep the last complete cut during a same-policy delta or compaction.
    /// Access invalidation and incomplete initial views stay hidden.
    pub fn catalog(&self) -> Option<&Catalog> {
        if self.needs_snapshot() {
            return None;
        }
        if self.progress.complete {
            Some(&self.catalog)
        } else {
            self.retained.as_ref().map(|(_, catalog)| catalog)
        }
    }

    /// The previous cut still readable while staging a new one.
    pub fn retained(&self) -> Option<Progress> {
        if self.needs_snapshot() {
            return None;
        }
        self.retained.as_ref().map(|(p, _)| *p)
    }

    /// Whether the last page or access check invalidated the continuation.
    /// An interrupted transport or lost acknowledgement alone does not.
    pub fn needs_snapshot(&self) -> bool {
        self.restart || self.applying || self.superseded()
    }

    fn superseded(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| !live.load(Ordering::Acquire))
    }

    /// If a requested replacement failed before commit, distinguish an
    /// actual loss of authority from a transient verification failure. In
    /// the latter case reload the previous durable journal.
    pub fn must_suspend(&self) -> bool {
        self.suspend
    }

    /// An access decision or invalid evidence requires a replacement view.
    /// A temporary storage or transport failure preserves the durable cursor.
    pub fn invalidates_view(error: &Error) -> bool {
        matches!(
            error,
            Error::NotFound
                | Error::KeyUnavailable
                | Error::Protocol(_)
                | Error::Tamper(_)
                | Error::SpaceFaulted(_)
        ) || matches!(
            error.code(),
            Some(
                ErrorCode::NotMember
                    | ErrorCode::KeyNotHeld
                    | ErrorCode::Gone
                    | ErrorCode::NotFound
                    | ErrorCode::CursorExpired
                    | ErrorCode::PolicyChanged
            )
        )
    }

    /// Immutable pages required to reopen the current local projection.
    pub fn stored_pages(&self) -> u64 {
        self.pages
    }

    fn compact(&self) -> bool {
        // Amortize replacement snapshots over at least one snapshot's worth
        // of deltas. Never abandon an incomplete delivery window.
        self.progress.complete
            && self.pages.saturating_sub(self.snapshot_pages) >= self.snapshot_pages.max(64)
    }

    fn check_device(
        &self,
        lib: &Library,
    ) -> Result<(AccountId, fsync_proto::ids::DeviceId), Error> {
        let id = lib.inner.ready_identity()?;
        let device = (id.account_id(), id.device_id());
        if self.scope != lib.scope || self.device.is_some_and(|d| d != device) {
            return Err(changed());
        }
        Ok(device)
    }

    pub(super) async fn query_catalog(
        &self,
        lib: &Library,
        c: &Endpoint,
    ) -> Result<&Catalog, Error> {
        self.check_device(lib)?;
        let marker = lib.feed_key(self.filter, b'F')?;
        if self.live.is_some()
            && !lib
                .inner
                .reference_lock
                .lock()
                .await
                .includes(&marker, self)
        {
            return Err(changed());
        }
        let catalog = self
            .catalog()
            .filter(|_| self.progress().complete)
            .ok_or_else(changed)?;
        let album = catalog
            .collections
            .get(&c.id)
            .filter(|a| a.endpoint == *c)
            .ok_or(Error::NotFound)?;
        if !self.expected.contains(&album.space) || !catalog.verified.contains(&album.space) {
            return Err(changed());
        }
        Ok(catalog)
    }

    /// Most recent applied position and coverage status.
    pub fn progress(&self) -> Progress {
        let mut progress = self.progress;
        if self.superseded() {
            progress.complete = false;
            progress.verified = false;
        }
        progress
    }

    /// Suspend local results. The next poll requests exactly one replacement
    /// snapshot. Retain the previous cut as a lower bound, including on failure.
    pub fn invalidate(&mut self) {
        self.suspend = true;
        self.reset();
    }

    fn reset(&mut self) {
        self.applying = false;
        self.restart = true;
        self.changes = None;
        self.retained = None;
        self.catch_up = false;
        self.progress.complete = false;
        self.progress.verified = false;
        self.cursor = None;
    }

    fn begin(&mut self, page: &Page) -> Result<(), Error> {
        if page.cut < self.progress.cut
            || page.published < self.published
            || page.policy.sequence < self.policy.sequence
            || (page.policy.sequence == self.policy.sequence && page.policy != self.policy)
            || page.cut < page.policy.sequence
            || page.cut == 0
        {
            return Err(invalid());
        }
        if page.part == 0 {
            match page.kind {
                FeedKind::Snapshot if page.base == 0 => {
                    self.changes = None;
                    let previous = std::mem::take(&mut self.catalog);
                    self.retained = (self.compact()
                        && !self.restart
                        && self.policy == page.policy
                        && !page.done)
                        .then_some((self.progress, previous));
                    self.previous.clear();
                }
                FeedKind::Delta | FeedKind::AddedLinks
                    if ((self.progress.complete && !self.restart) || self.catch_up)
                        // A control change confined to other audiences may
                        // advance the policy. It never carries completeness
                        // forward. A fresh signed proof is still required.
                        && (self.policy == page.policy || page.cut > self.progress.cut)
                        && page.base == self.progress.cut =>
                {
                    // Preserve the previous rows. A link batch also needs
                    // to account for every policy transition in this window.
                    if self.progress.complete {
                        if !page.done {
                            self.retained = Some((self.progress, self.catalog.clone()));
                        }
                        self.changes = Some(Changes::default());
                    }
                    self.previous = self.audience.keys().copied().collect();
                    self.catalog.verified.clear();
                }
                _ => return Err(invalid()),
            }
            if page.kind == FeedKind::Snapshot || page.checkpoint.is_some() {
                self.audience.clear();
            } else {
                for (_, proof) in self.audience.values_mut() {
                    *proof = None;
                }
            }
            self.seen.clear();
            self.last_object = None;
            self.checkpoint = page.checkpoint.clone();
            self.base = page.base;
            self.kind = page.kind;
            self.policy = page.policy.clone();
            self.published = page.published;
            self.restart = false;
        } else if self.restart
            || self.catch_up
            || self.progress.complete
            || self.kind != page.kind
            || page.base != self.base
            || self.progress.cut != page.cut
            || self.policy != page.policy
            || self.published != page.published
            || page.checkpoint.is_some()
            || self.progress.part.checked_add(1) != Some(page.part)
        {
            return Err(invalid());
        }
        Ok(())
    }

    async fn membership(&mut self, lib: &Library, m: Membership) -> Result<(), Error> {
        let epoch = m.audience;
        let id = epoch.space;
        // One fetch only on a newly discovered or changed keyring. Collections
        // sharing the same audience reuse the verified local keyring.
        if lib.epoch(id, false).await? != epoch && lib.epoch(id, true).await? != epoch {
            return Err(changed());
        }
        if m.proof.is_some() && (self.checkpoint.is_none() || self.filter.is_some()) {
            return Err(invalid());
        }
        if self.audience.insert(id, (epoch, m.proof)).is_some() {
            return Err(invalid());
        }
        Ok(())
    }

    async fn collection(&mut self, lib: &Library, signed: Signed) -> Result<(), Error> {
        lib.verify(&signed, true).await?;
        let Action::Collect(c) = &signed.statement.action else {
            return Err(invalid());
        };
        if !self.audience.contains_key(&c.audience.space)
            || self.filter.is_some_and(|id| id != c.endpoint.id)
        {
            return Err(invalid());
        }
        lib.check_epoch(&c.audience)?;
        let metadata = lib.project(
            &c.audience,
            &lib.album_ad(&c.endpoint, &c.audience),
            &c.metadata,
        )?;
        let album = SharedCollection {
            endpoint: c.endpoint.clone(),
            space: c.audience.space,
            metadata,
            signed,
        };
        match (self.kind, self.catalog.collections.get(&album.endpoint.id)) {
            (FeedKind::Snapshot, None) => {}
            (FeedKind::Delta, Some(old))
                if old.endpoint == album.endpoint && old.space == album.space =>
            {
                // Links withheld with this album may not appear in the delta.
                if old.metadata.is_none() {
                    self.changes = None;
                }
            }
            _ => return Err(invalid()),
        }
        if let Some(changes) = &mut self.changes {
            changes.collections.insert(album.endpoint.id);
        }
        self.catalog.collections.insert(album.endpoint.id, album);
        Ok(())
    }

    async fn path(
        &mut self,
        lib: &Library,
        row: FeedPath,
        stats: &mut Progress,
        checks: &mut reader::PageChecks,
    ) -> Result<(), Error> {
        let FeedPath {
            object,
            revision,
            item,
            approval,
            policy,
            attributes,
            audience,
            material,
        } = row;
        if self.audience.get(&audience.space).map(|x| &x.0) != Some(&audience) {
            return Err(invalid());
        }
        let (path, album) = match &approval.statement.action {
            Action::Link(l) => {
                let album = self
                    .catalog
                    .collections
                    .get(&l.key.collection.id)
                    .ok_or_else(invalid)?;
                if album.space != audience.space
                    || self.filter.is_some_and(|id| id != album.endpoint.id)
                {
                    return Err(invalid());
                }
                (
                    Path {
                        kind: Recipient::Link,
                        id: l.key.id,
                    },
                    Some(album.signed.clone()),
                )
            }
            Action::Grant(g) if self.filter.is_none() && attributes.is_none() => (
                Path {
                    kind: Recipient::Direct,
                    id: g.id,
                },
                None,
            ),
            _ => return Err(invalid()),
        };
        if !self.seen.insert(path.order()) {
            return Err(invalid());
        }
        let evidence = Evidence {
            approval,
            policy,
            collection: album,
            audience,
            material,
        };
        let id = object.id;
        // A new signed revision may arrive between pages for one object
        // with many paths. Require the new descriptor exactly once and keep
        // the projection hidden until a closing delta has rechecked all paths.
        let new_revision = self.last_object == Some(id)
            && stats.paths == 0
            && self
                .catalog
                .objects
                .get(&id)
                .is_some_and(|s| s.revision != revision);
        let first = self.last_object != Some(id) || new_revision;
        if self.last_object.is_some_and(|last| last > id) || item.is_some() != first {
            return Err(invalid());
        }
        self.last_object = Some(id);
        if let Some(signed) = item {
            if self.kind == FeedKind::Delta
                && self
                    .catalog
                    .objects
                    .get(&id)
                    .is_none_or(|old| old.object != object)
            {
                return Err(invalid());
            }
            // A caption-only delta may arrive through a path whose keys
            // are still preparing. Keep an independently verified path for
            // this exact revision. A new revision never inherits old bytes.
            let prior = self.catalog.objects.get_mut(&id);
            if prior.as_ref().is_some_and(|old| old.content.is_none()) {
                // A late key can make unchanged links visible again. A list
                // of just the changed rows cannot restore those joins.
                self.changes = None;
            }
            let content = prior
                .filter(|prior| prior.revision == revision && prior.signed == signed)
                .and_then(|prior| prior.content.take());
            if content.is_none()
                && let Some(changes) = &mut self.changes
            {
                changes.objects.insert(id);
            }
            self.catalog.objects.insert(
                id,
                SharedItem {
                    object: object.clone(),
                    revision,
                    content,
                    signed,
                },
            );
            stats.items += 1;
        }
        let shared = self.catalog.objects.get_mut(&id).ok_or_else(invalid)?;
        if shared.revision != revision || shared.object != object {
            return Err(invalid());
        }
        let q = ReadCurrent {
            library: self.scope.library,
            object: object.clone(),
            revision,
            path: Some(path.clone()),
        };
        let current = Current {
            revision: shared.signed.clone(),
            path: Some(evidence.clone()),
        };
        let content = lib.open_current(&q, current, checks).await?;
        if shared.content.is_none()
            && let ReadState::Available(item) = content
        {
            shared.content = Some(item.into());
            if let Some(changes) = &mut self.changes {
                changes.objects.insert(id);
            }
        }
        let approval = evidence.approval.statement.digest();
        match &evidence.approval.statement.action {
            Action::Link(l) => {
                let policy = evidence.policy.as_ref().ok_or_else(invalid)?;
                let Action::Declare(p) = &policy.statement.action else {
                    return Err(invalid());
                };
                let mut version = approval;
                let mut previous = None;
                let mut attrs = &l.attributes;
                let mut epoch = &l.audience;
                if let Some(signed) = attributes.as_ref() {
                    let Action::Annotate(a) = &signed.statement.action else {
                        return Err(invalid());
                    };
                    if a.key != l.key
                        || a.audience.space != l.audience.space
                        || a.audience.length < l.audience.length
                        || a.audience.length > evidence.audience.length
                    {
                        return Err(invalid());
                    }
                    lib.verify_annotation(signed, &a.audience).await?;
                    version = signed.statement.digest();
                    if signed.statement.author.account == self.scope.owner
                        && a.audience != l.audience
                    {
                        previous = Some(Box::new(a.previous));
                    }
                    attrs = &a.attributes;
                    epoch = &a.audience;
                }
                if !p.accepts(&attrs.public) {
                    return Err(invalid());
                }
                let data = lib.protected(&l.key, epoch, &attrs.body)?;
                let malformed = data == Protected::Malformed;
                let link = SharedLink {
                    key: l.key.clone(),
                    attributes: data.open(),
                    malformed,
                    public: attrs.public.clone(),
                    revision: version,
                    previous,
                    approval,
                    policy: (l.policy_hash, p.clone()),
                };
                if self.kind == FeedKind::Delta
                    && self
                        .catalog
                        .links
                        .get(&path.id)
                        .is_none_or(|old| old.approval != approval)
                {
                    return Err(invalid());
                }
                if let Some(changes) = &mut self.changes
                    && self.catalog.links.get(&path.id).is_none_or(|old| {
                        old.revision != link.revision
                            || old.attributes != link.attributes
                            || old.malformed != link.malformed
                    })
                {
                    changes.links.insert(path.id);
                }
                self.catalog.index.add(&link.key);
                self.catalog.links.insert(path.id, link);
            }
            Action::Grant(g) => {
                if self.kind == FeedKind::Delta
                    && self
                        .catalog
                        .direct
                        .get(&path.id)
                        .is_none_or(|old| old.approval != approval)
                {
                    return Err(invalid());
                }
                self.catalog.direct.insert(
                    path.id,
                    DirectRead {
                        object,
                        space: g.audience.space,
                        approval,
                    },
                );
            }
            _ => return Err(invalid()),
        }
        stats.paths += 1;
        Ok(())
    }

    fn coverage(&mut self, stats: &mut Progress) -> Result<(), Error> {
        if self.kind != FeedKind::Snapshot && !self.previous.iter().eq(self.audience.keys()) {
            return Err(invalid());
        }
        let Some(checkpoint) = &self.checkpoint else {
            return Ok(());
        };
        let Action::Checkpoint(c) = &checkpoint.statement.action else {
            return Err(invalid());
        };
        let mut scopes: BTreeMap<_, _> = self
            .audience
            .keys()
            .map(|id| (*id, Coverage::default()))
            .collect();
        for (id, album) in &self.catalog.collections {
            let entries = scopes.get_mut(&album.space).ok_or_else(invalid)?;
            if !entries.collection(*id, album.signed.statement.digest()) {
                return Err(invalid());
            }
        }
        for (id, link) in &self.catalog.links {
            let space = self
                .catalog
                .collections
                .get(&link.key.collection.id)
                .ok_or_else(invalid)?
                .space;
            let entries = scopes.get_mut(&space).ok_or_else(invalid)?;
            let item = self
                .catalog
                .objects
                .get(&link.key.object.id)
                .ok_or_else(invalid)?;
            if !entries.link(*id, link.approval, link.policy.0, link.revision)
                || !entries.object(item.object.id, item.revision)
            {
                return Err(invalid());
            }
        }
        for (id, g) in &self.catalog.direct {
            let entries = scopes.get_mut(&g.space).ok_or_else(invalid)?;
            let item = self.catalog.objects.get(&g.object.id).ok_or_else(invalid)?;
            if !entries.direct(*id, g.approval) || !entries.object(item.object.id, item.revision) {
                return Err(invalid());
            }
        }
        for (id, entries) in scopes {
            let (epoch, proof) = self.audience.get(&id).ok_or_else(invalid)?;
            if let Some(proof) = proof {
                if !entries.verifies(epoch, proof, c) {
                    return Err(invalid());
                }
                self.catalog.verified.insert(id);
            }
        }
        stats.verified = self.filter.is_none()
            && !self.expected.is_empty()
            && self.catalog.verified.is_superset(&self.expected)
            && self.catalog.verified.len() == self.audience.len();
        Ok(())
    }

    async fn apply(
        &mut self,
        lib: &Library,
        page: Page,
        size: usize,
        require_ready: bool,
    ) -> Result<Progress, Error> {
        self.device = Some(self.check_device(lib)?);
        if page.library != self.scope.library
            || page.cursor.0.len() != 40
            || (page.done && page.catch_up)
        {
            return Err(invalid());
        }
        if page.kind == FeedKind::Idle {
            if !self.progress.complete
                || page.cut != self.progress.cut
                || page.published != self.published
                || page.policy != self.policy
                || self.cursor.as_ref() != Some(&page.cursor)
                || !page.frames.is_empty()
                || !page.done
                || page.checkpoint.is_some()
                || page.part != self.progress.part
                || page.base != page.cut
            {
                return Err(invalid());
            }
            return Ok(Progress {
                items: 0,
                paths: 0,
                bytes: size,
                idle: true,
                ..self.progress
            });
        }
        let mut additions = LinkBatch::start(self, &page)?;
        self.begin(&page)?;
        if page.kind == FeedKind::Snapshot {
            self.snapshot_pages = u64::from(page.part) + 1;
        }
        if let Some(signed) = &page.checkpoint {
            lib.verify(signed, true).await?;
            if signed.statement.policy != page.policy
                || self.filter.is_some()
                || !matches!(&signed.statement.action,Action::Checkpoint(c) if c.cut.checked_add(1)==Some(page.cut))
            {
                return Err(invalid());
            }
        }
        let mut stats = Progress {
            cut: page.cut,
            part: page.part,
            complete: page.done,
            bytes: size,
            ..Default::default()
        };
        let mut records = PageRecords::default();
        let mut checks = reader::PageChecks::default();
        for frame in page.frames {
            match frame {
                Frame::Audience(m) => self.membership(lib, m).await?,
                Frame::Collection(b) => {
                    self.collection(lib, from_slice(&b.0).map_err(|_| invalid())?)
                        .await?
                }
                Frame::Path(_) | Frame::Repeated(_) => {
                    let row = records.decode_path(&frame).ok_or_else(invalid)?;
                    if let Some(batch) = &mut additions {
                        batch.record(&self.catalog, &row, require_ready && !lib.readable())?;
                    }
                    self.path(lib, row, &mut stats, &mut checks).await?
                }
            }
        }
        if let Some(batch) = additions {
            batch.finish()?;
        }
        if page.done {
            self.retained = None;
            self.coverage(&mut stats)?;
            self.seen.clear();
        }
        self.catch_up = page.catch_up;
        self.progress = stats;
        self.cursor = Some(page.cursor);
        Ok(stats)
    }

    /// Persist the next verified page with its projection, then acknowledge it.
    /// The callback is synchronous so it cannot suspend an open SQL transaction.
    /// If it fails reload the subscription from the last committed rows.
    /// Applications with a durable offline view must use [Self::poll_guarded]
    /// to persist invalidation even when page verification is cancelled.
    pub async fn poll_with<E: From<Error>>(
        &mut self,
        lib: &Library,
        budget: u32,
        commit: impl FnOnce(Applied<'_>) -> Result<(), E>,
    ) -> Result<Progress, E> {
        self.poll_guarded(lib, budget, || Ok(()), commit).await
    }

    /// Like [Self::poll_with], but call `suspend` as soon as the old view
    /// loses authority, before requesting or verifying its replacement.
    /// Record this independently of the page transaction. On cancellation
    /// or failure, keep the offline view hidden until a new snapshot commits.
    pub async fn poll_guarded<E: From<Error>>(
        &mut self,
        lib: &Library,
        budget: u32,
        mut suspend: impl FnMut() -> Result<(), E>,
        commit: impl FnOnce(Applied<'_>) -> Result<(), E>,
    ) -> Result<Progress, E> {
        let received = self.receive(lib, budget, async |_| suspend()).await?;
        let stats = received.stats;
        if !stats.idle {
            let sequence = if received.replace { 0 } else { self.pages };
            let result = commit(Applied {
                page: &received.bytes,
                replace: received.replace,
                added_links: self.kind == FeedKind::AddedLinks,
                sequence,
                catalog: stats.complete.then_some(&self.catalog),
                changes: self.changes.as_ref(),
                retained: self.retained(),
                progress: stats,
            });
            if let Err(err) = result {
                self.invalidate();
                return Err(err);
            }
            self.pages = sequence + 1;
            self.suspend = false;
            if received.ack_now {
                self.acknowledge(lib).await?;
            }
        }
        Ok(stats)
    }

    /// Reconstruct a consumer from the application's immutable, ordered page
    /// records before sending FOLLOW. Never supply a cursor in isolation.
    pub async fn replay(
        &mut self,
        lib: &Library,
        sequence: u64,
        bytes: &[u8],
    ) -> Result<Progress, Error> {
        let staging = sequence == 0 && self.pages != 0 && self.compact();
        if self.applying || (self.pages != sequence && !staging) {
            self.invalidate();
            return Err(invalid());
        }
        let page: Page = from_slice(bytes).map_err(|_| {
            self.invalidate();
            invalid()
        })?;
        if staging
            && (page.kind != FeedKind::Snapshot
                || page.part != 0
                || page.policy != self.policy
                || page.done)
        {
            self.invalidate();
            return Err(invalid());
        }
        self.applying = true;
        // A saved page may have arrived while the publisher was still
        // sending keys. Replay the full chain even after a server rollback.
        let result = self.apply(lib, page, bytes.len(), false).await;
        self.applying = false;
        let stats = match result {
            Ok(s) if !s.idle => s,
            Ok(_) => {
                self.invalidate();
                return Err(invalid());
            }
            Err(e) => {
                self.invalidate();
                return Err(e);
            }
        };
        self.pages = sequence.checked_add(1).ok_or_else(invalid)?;
        Ok(stats)
    }

    async fn receive<E: From<Error>>(
        &mut self,
        lib: &Library,
        budget: u32,
        mut suspend: impl AsyncFnMut(&mut Self) -> Result<(), E>,
    ) -> Result<Received, E> {
        self.check_device(lib)?;
        lib.supported(true)?;
        if self.applying {
            self.invalidate();
        }
        let mut q = Follow {
            library: self.scope.library,
            minimum: VERSION,
            filter: self.filter,
            cursor: self.cursor.clone(),
            budget,
        };
        let mut compact = self.compact();
        let reuse = lib.page_references()?;
        let mut version = if reuse && self.progress.complete && !self.restart {
            let limits = &lib.inner.api.instance()?.limits;
            follow_version(limits.shared_ref_additions, limits.shared_ref_preparing)
        } else {
            VERSION
        };
        let result = loop {
            let method = if compact { "compact" } else { "follow" };
            let response = if reuse {
                lib.request::<_, Page>(
                    method,
                    &FollowWithReferences {
                        version: if compact { VERSION } else { version },
                        request: q.clone(),
                    },
                )
                .await
            } else {
                lib.request::<_, Page>(method, &q).await
            };
            match response {
                Err(e)
                    if version != VERSION
                        && !compact
                        && e.code() == Some(&ErrorCode::InvalidRequest) =>
                {
                    // Discovery and follow can reach different API versions
                    // during a rollout. Retry the same cursor once on v1.
                    version = VERSION;
                }
                Err(e) if e.code() == Some(&ErrorCode::CursorExpired) && q.cursor.is_some() => {
                    // Compaction requires a matching global control head.
                    // The ordinary feed can still advance past changes
                    // affecting only unrelated audiences.
                    if compact {
                        compact = false;
                        continue;
                    }
                    self.invalidate();
                    suspend(self).await?;
                    q.cursor = None;
                    version = VERSION;
                }
                result => break result,
            }
        };
        let page = result.inspect_err(|e| {
            if Self::invalidates_view(e) {
                self.invalidate();
            }
        })?;
        let bytes = page.to_cbor();
        if bytes.len() > budget as usize
            || bytes.len() > 1_048_576
            || (page.kind == FeedKind::AddedLinks && (version == VERSION || compact))
            || (!reuse && page.frames.iter().any(|f| matches!(f, Frame::Repeated(_))))
        {
            self.invalidate();
            return Err(invalid().into());
        }
        let replace = page.kind == FeedKind::Snapshot && page.part == 0;
        if compact && (!replace || page.policy != self.policy) {
            self.invalidate();
            return Err(invalid().into());
        }
        if replace && !compact && self.cursor.is_some() {
            self.invalidate();
            suspend(self).await?;
        }
        // Cancellation during verification must not expose partial data
        // through catalog() or reuse an uncommitted cursor.
        self.applying = true;
        let result = self
            .apply(
                lib,
                page,
                bytes.len(),
                version == FollowWithReferences::ADDITIONS,
            )
            .await;
        self.applying = false;
        let stats = result.inspect_err(|e| {
            self.suspend |= Self::invalidates_view(e);
            self.reset();
        })?;
        Ok(Received {
            // Confirm the initial durable checkpoint and every complete
            // window immediately. In a negotiated stream the next follow
            // also acknowledges the preceding committed continuation.
            ack_now: !reuse || stats.complete || stats.part == 0,
            stats,
            bytes,
            replace,
        })
    }

    /// Whether the next poll will acknowledge the current durable cursor.
    /// Call after committing or replaying a page to decide whether a lost
    /// acknowledgement needs a separate retry. Compaction starts a new
    /// window and older servers require an explicit receipt.
    pub fn acknowledges_on_follow(&self, lib: &Library) -> Result<bool, Error> {
        self.check_device(lib)?;
        Ok(!self.applying && self.cursor.is_some() && !self.compact() && lib.page_references()?)
    }

    /// Re-send an acknowledgement after a lost response. No operation is
    /// applied twice if the ACK itself is interrupted.
    pub async fn acknowledge(&self, lib: &Library) -> Result<(), Error> {
        self.check_device(lib)?;
        let q = Acknowledge {
            library: self.scope.library,
            cursor: self.cursor.clone().ok_or_else(invalid)?,
        };
        let ack: Acknowledged = lib.request("acknowledge", &q).await?;
        if ack.cut != self.progress.cut || ack.part != self.progress.part {
            return Err(invalid());
        }
        Ok(())
    }
}

// Ordered SDK pages occupy [start,end). A compaction appends at base,
// leaving [start,base) readable until a single commit swaps the view. The
// cursor distinguishes two subscribers that raced at the same position.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Journal {
    cut: u64,
    head: Option<Head>,
    published: u64,
    end: u64,
    base: u64,
    start: u64,
    cursor: Bytes,
}
store::cbor_record!(Journal {
    cut: "cut",
    end: "end",
    base: "base",
    head: "head",
    start: "start",
    cursor: "cursor",
    published: "published"
});

/// Link attributes under a verified signature.
#[derive(PartialEq, Eq)]
pub(super) enum Protected {
    Open(Vec<u8>),
    Preparing,
    Malformed,
}

impl Protected {
    pub fn open(self) -> Option<Vec<u8>> {
        match self {
            Self::Open(data) => Some(data),
            _ => None,
        }
    }
}

struct Received {
    ack_now: bool,
    stats: Progress,
    bytes: Vec<u8>,
    replace: bool,
}

impl Library {
    fn page_references(&self) -> Result<bool, Error> {
        Ok(self.inner.api.instance()?.limits.shared_ref_pages == Some(VERSION))
    }

    pub(super) fn project(
        &self,
        e: &Epoch,
        ad: &[u8; 32],
        body: &Bytes,
    ) -> Result<Option<Vec<u8>>, Error> {
        if self.readable() || body.0.is_empty() {
            return Ok(Some(body.0.clone()));
        }
        match self.audience_secret(e) {
            Ok(key) => Ok(Some(keys::open(&key, ad, body)?.to_vec())),
            Err(Error::KeyUnavailable) => Ok(None),
            Err(e) => Err(e),
        }
    }
    /// Any contributor to an album signs its link attributes, and neither the
    /// service nor the signature proves that the body opens. Contain a bad
    /// body to its own link. A key we don't hold yet still means preparing.
    pub(super) fn protected(
        &self,
        key: &LinkKey,
        e: &Epoch,
        body: &Bytes,
    ) -> Result<Protected, Error> {
        if self.readable() || body.0.is_empty() {
            return Ok(Protected::Open(body.0.clone()));
        }
        Ok(match self.audience_secret(e) {
            Ok(secret) => match keys::open(&secret, &self.attribute_ad(key, e), body) {
                Ok(data) => Protected::Open(data.to_vec()),
                Err(_) => Protected::Malformed,
            },
            Err(Error::KeyUnavailable) => Protected::Preparing,
            Err(e) => return Err(e),
        })
    }

    async fn verify_annotation(&self, op: &Signed, e: &Epoch) -> Result<(), Error> {
        self.verify(op, false).await?;
        self.check_epoch(e)?;
        let a = &op.statement.author;
        let v = self.view(e.space)?;
        let m = v
            .state
            .member_at(e.length, &MemberId::from(a.account))
            .ok_or_else(invalid)?;
        if !m.role.can_write()
            || a.chain_length < m.chain_len
            || !self
                .chain(a.account, a.chain_length)
                .await?
                .device_held_key(&a.device, &m.key_id, m.key_gen)
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn feed_key(&self, filter: Option<RefId>, kind: u8) -> Result<Vec<u8>, Error> {
        Ok([
            self.local(kind)?,
            self.scope.enrollment.as_ref().to_vec(),
            filter.to_cbor(),
        ]
        .concat())
    }

    /// Load an SDK-backed consumer. The persisted signed snapshot and deltas
    /// are replayed in order. An expired epoch needs a replacement snapshot,
    /// not access to any old audience's keys.
    pub async fn subscribe(
        &self,
        filter: Option<RefId>,
        expected: impl IntoIterator<Item = SpaceId>,
    ) -> Result<Subscription, Error> {
        self.supported(true)?;
        let mut sub = Subscription::new(self.scope, filter, expected);
        let prefix = self.feed_key(filter, b'f')?;
        let marker = self.feed_key(filter, b'F')?;
        {
            let mut handles = self.inner.reference_lock.lock().await;
            sub.journal = self.inner.db.get_rec(table::META, &marker).await?;
            sub.live = Some(handles.attach(&marker));
        }
        let j = sub.journal.clone().unwrap_or_default();
        if sub.journal.is_some() && j.end == 0 {
            sub.invalidate();
            sub.progress.cut = j.cut;
            sub.published = j.published;
            sub.policy = j.head.ok_or_else(invalid)?;
            return Ok(sub);
        }
        if j.start > j.base || j.base > j.end || (j.base == j.end && j.end != 0) {
            return Err(invalid());
        }
        let end = store::prefix_end(&prefix);
        let mut next = j.start;
        loop {
            let start = [prefix.as_slice(), &next.to_be_bytes()].concat();
            let rows = self
                .inner
                .db
                .scan(table::META, &start, end.as_deref(), 8)
                .await?;
            if rows.is_empty() {
                break;
            }
            for (key, page) in rows {
                if key != [prefix.as_slice(), &next.to_be_bytes()].concat() {
                    return Err(invalid());
                }
                let seq = next - if next < j.base { j.start } else { j.base };
                if let Err(error) = sub.replay(self, seq, &page).await {
                    if !Subscription::invalidates_view(&error) {
                        return Err(error);
                    }
                    sub.invalidate();
                    self.suspend_journal(&mut sub).await?;
                    return Ok(sub);
                }
                next = next.checked_add(1).ok_or_else(invalid)?;
            }
        }
        if sub.journal.is_some()
            && (next != j.end
                || sub.cursor.as_ref() != Some(&j.cursor)
                || j.cut != sub.progress.cut
                || j.published != sub.published
                || j.head.as_ref() != Some(&sub.policy)
                // Deltas use the same journal prefix. A staged snapshot
                // alone requires two disjoint page ranges.
                || (j.start < j.base && sub.retained.is_none())
                || (j.start == j.base && sub.retained.is_some() && sub.kind != FeedKind::Delta))
        {
            return Err(invalid());
        }
        Ok(sub)
    }

    /// Follow a single page, persisting verified records and its cursor together
    /// in the SDK database. Repeat until [Progress::complete] is set.
    pub async fn follow(&self, sub: &mut Subscription, budget: u32) -> Result<Progress, Error> {
        if sub.scope != self.scope {
            return Err(invalid());
        }
        // The previous future may have been cancelled after the store
        // committed but before the in-memory journal marker advanced.
        if sub.needs_snapshot()
            && sub.must_suspend()
            && sub.journal.as_ref().is_none_or(|j| j.end != 0)
        {
            // Cancellation may also interrupt the store write itself.
            // Invalidate the same marker, never a concurrent replacement.
            sub.invalidate();
            if let Err(error) = self.suspend_journal(sub).await {
                if error.code() != Some(&ErrorCode::PolicyChanged) {
                    return Err(error);
                }
                sub.suspend = false;
            }
        }
        if sub.superseded() || sub.applying || (sub.restart && !sub.must_suspend()) {
            *sub = self
                .subscribe(sub.filter, sub.expected.iter().copied())
                .await?;
        }
        let prefix = self.feed_key(sub.filter, b'f')?;
        let marker = self.feed_key(sub.filter, b'F')?;
        let received = match sub
            .receive(self, budget, async |s| self.suspend_journal(s).await)
            .await
        {
            Err(e) if sub.needs_snapshot() => {
                if sub.must_suspend() {
                    self.suspend_journal(sub).await?;
                } else {
                    *sub = self
                        .subscribe(sub.filter, sub.expected.iter().copied())
                        .await?;
                }
                return Err(e);
            }
            result => result?,
        };
        if !received.stats.idle {
            sub.applying = true;
            let result = self
                .persist_page(sub, &prefix, marker, received.replace, received.bytes)
                .await;
            if let Err(e) = result {
                sub.reset();
                if e.code() == Some(&ErrorCode::PolicyChanged) {
                    // A different handle advanced the same store while
                    // this page was in flight. Always reload its marker.
                    sub.suspend = false;
                } else if sub.must_suspend() {
                    self.suspend_journal(sub).await?;
                }
                return Err(e);
            }
            sub.applying = false;
            sub.suspend = false;
            if received.ack_now
                && let Err(e) = sub.acknowledge(self).await
            {
                if Subscription::invalidates_view(&e) {
                    sub.invalidate();
                    self.suspend_journal(sub).await?;
                }
                return Err(e);
            }
        }
        Ok(received.stats)
    }

    // A client may go offline between a cursor invalidation and page one
    // of the replacement. Persist that invalidation too. Retain the signed
    // floor, never a readable fallback to pages from the former authority.
    async fn suspend_journal(&self, sub: &mut Subscription) -> Result<(), Error> {
        let prefix = self.feed_key(sub.filter, b'f')?;
        let marker = self.feed_key(sub.filter, b'F')?;
        let mut handles = self.inner.reference_lock.lock().await;
        let stored = self
            .inner
            .db
            .get_rec::<Journal>(table::META, &marker)
            .await?;
        // Deltas, including control changes in hidden albums, belong
        // to the same live view. Suspend the latest cut of that view.
        // A real replacement rotates the handles even if the policy
        // did not change. Never let a failed retry erase its successor.
        if stored != sub.journal
            && !(sub.journal.as_ref().is_some_and(|j| j.end > 0)
                && stored.as_ref().is_some_and(|j| j.end > 0)
                && handles.includes(&marker, sub))
        {
            return Err(changed());
        }
        let suspended = stored.as_ref().is_some_and(|j| j.end == 0);
        let mut journal = stored.unwrap_or_else(|| Journal {
            cut: sub.progress.cut,
            head: Some(sub.policy.clone()),
            published: sub.published,
            ..Default::default()
        });
        sub.progress.cut = journal.cut;
        sub.policy = journal.head.clone().ok_or_else(invalid)?;
        sub.published = journal.published;
        if suspended {
            sub.live = Some(handles.attach(&marker));
            sub.pages = 0;
            sub.journal = Some(journal);
            return Ok(());
        }
        journal.start = 0;
        journal.base = 0;
        journal.end = 0;
        journal.cursor = Bytes::default();
        let mut batch = WriteBatch::default();
        batch.delete_range(
            table::META,
            prefix.clone(),
            store::prefix_end(&prefix).ok_or_else(invalid)?,
        );
        sub.live = Some(handles.rotate(&marker));
        store::put_rec(&mut batch, table::META, marker, &journal);
        self.inner.db.commit(batch).await?;
        sub.pages = 0;
        sub.journal = Some(journal);
        Ok(())
    }

    async fn persist_page(
        &self,
        sub: &mut Subscription,
        prefix: &[u8],
        marker: Vec<u8>,
        replace: bool,
        bytes: Vec<u8>,
    ) -> Result<(), Error> {
        let mut handles = self.inner.reference_lock.lock().await;
        if self
            .inner
            .db
            .get_rec::<Journal>(table::META, &marker)
            .await?
            != sub.journal
        {
            return Err(changed());
        }
        let key = |seq: u64| [prefix, &seq.to_be_bytes()].concat();
        let mut batch = WriteBatch::default();
        // Pre-marker SDK journals used sequential keys starting at zero.
        let mut journal = sub.journal.clone().unwrap_or_else(|| Journal {
            end: sub.pages,
            ..Default::default()
        });
        if replace && sub.retained.is_some() {
            journal.base = journal.end;
        } else if replace {
            batch.delete_range(
                table::META,
                prefix.to_vec(),
                store::prefix_end(prefix).ok_or_else(invalid)?,
            );
            journal = Journal::default();
        } else if sub.retained.is_none() && journal.start < journal.base {
            batch.delete_range(table::META, key(journal.start), key(journal.base));
            journal.start = journal.base;
        }
        batch.put(table::META, key(journal.end), bytes);
        journal.end = journal.end.checked_add(1).ok_or_else(invalid)?;
        journal.cut = sub.progress.cut;
        journal.head = Some(sub.policy.clone());
        journal.published = sub.published;
        journal.cursor = sub.cursor.clone().ok_or_else(invalid)?;
        // Siblings opened while suspended must reload the replacement,
        // including when its policy matches the expired one. Compaction
        // keeps the same authority and needs no generation change.
        sub.live = Some(
            if replace && sub.journal.as_ref().is_some_and(|j| j.end == 0) {
                handles.rotate(&marker)
            } else {
                handles.attach(&marker)
            },
        );
        store::put_rec(&mut batch, table::META, marker, &journal);
        self.inner.db.commit(batch).await?;
        sub.pages = journal.end - journal.base;
        sub.journal = Some(journal);
        Ok(())
    }
}

impl Subscription {
    fn collection_write<'a>(
        &'a self,
        lib: &Library,
        id: RefId,
        admin: bool,
    ) -> Result<(&'a SharedLink, &'a Epoch), Error> {
        self.check_device(lib)?;
        if !self.progress.complete {
            return Err(changed());
        }
        let catalog = self.catalog().ok_or_else(changed)?;
        let link = catalog.links.get(&id).ok_or(Error::NotFound)?;
        let space = catalog
            .collections
            .get(&link.key.collection.id)
            .ok_or_else(invalid)?
            .space;
        let epoch = &self.audience.get(&space).ok_or_else(invalid)?.0;
        let view = lib.view(space)?;
        if Epoch::at(&view.state, view.state.len()).as_ref() != Some(epoch) {
            return Err(changed());
        }
        let me = lib.inner.ready_identity()?;
        let role = view
            .local_member(&lib.inner, &MemberId::from(me.account_id()))
            .map(|m| m.role)
            .ok_or_else(|| service(ErrorCode::NotMember))?;
        if admin && !role.is_admin() {
            return Err(service(ErrorCode::NotAdmin));
        }
        if !role.can_write() {
            return Err(service(ErrorCode::NotWriter));
        }
        Ok((link, epoch))
    }

    /// Prepare a caption or position update with the collection writer's
    /// authority. This grants no access to the owner's object history. Use
    /// [Library::stage] to retain offline work, [Library::submit] to send it.
    pub fn prepare_annotation(
        &self,
        lib: &Library,
        link: RefId,
        private: &[u8],
        public: Vec<Value>,
    ) -> Result<Pending, Error> {
        let (link, e) = self.collection_write(lib, link, false)?;
        let attributes = lib.protect_attributes(&link.policy.1, &link.key, e, private, public)?;
        let action = Action::Annotate(ChangeAttributes {
            key: link.key.clone(),
            audience: e.clone(),
            previous: link.revision,
            attributes,
        });
        lib.prepare_at(self.policy.clone(), action, None, vec![])
    }

    /// Remove a link as an administrator. This cannot delete the original.
    pub fn prepare_removal(&self, lib: &Library, link: RefId) -> Result<Pending, Error> {
        let (link, _) = self.collection_write(lib, link, true)?;
        lib.prepare_at(
            self.policy.clone(),
            Action::Unlink(link.key.clone()),
            None,
            vec![],
        )
    }
}

impl SharedCollection {
    /// Signed metadata head for local compare-and-set.
    pub fn revision(&self) -> Hash32 {
        self.signed.statement.digest()
    }
}

#[test]
fn follow_version_requires_additions_and_caps_future_servers() {
    for (additions, preparing, expected) in [
        (None, None, 1),
        (None, Some(3), 1),
        (Some(1), Some(3), 1),
        (Some(2), None, 2),
        (Some(2), Some(3), 3),
        (Some(3), None, 3),
        (Some(2), Some(4), 3),
        (Some(4), None, 3),
    ] {
        assert_eq!(follow_version(additions, preparing), expected);
    }
}
