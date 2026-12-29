//! Owner replay. A server list of recipients never authorizes key release.
//! Apply signed mutations in order and compare keyring changes with independently
//! verified Sync state. Commit events and the local pin as one durable batch.
use super::{feed::Protected, *};
use fsync_proto::keyring::state::KeyringState;

use imbl::{OrdMap, OrdSet};

// A refresh can be cancelled at any storage, keyring or transport await.
// Fork the verified graph in constant time. Only changed tree nodes are
// copied, and an incomplete page can never replace the last good prefix.
#[derive(Clone, Default)]
pub(super) struct Graph {
    pub cut: u64,
    pub initialized: bool,
    deadlines: OrdSet<(u64, SpaceId)>,
    by_deadline: OrdMap<SpaceId, u64>,
    object_deadlines: std::cell::RefCell<OrdMap<RefId, (u64, u64)>>,
    pub refreshed: OrdSet<RefId>,
    // Only complete, acknowledged publications by this handle can reuse a
    // generation. A control record alone cannot prove keys were delivered.
    pub complete: OrdSet<RefId>,
    pub delivered: OrdMap<(u8, RefId), (Hash32, Epoch)>,
    pub approved_epochs: OrdMap<(u8, RefId), Epoch>,
    pub replacements: OrdMap<(u8, RefId), (Hash32, Epoch)>,
    pub head: Option<Head>,
    pub enrollment: Option<Enrollment>,
    pub epochs: OrdMap<SpaceId, Epoch>,
    pub closed: OrdSet<SpaceId>,
    pub(super) historical: OrdMap<SpaceId, KeyringState>,
    pub policies: OrdMap<RefId, (Hash32, Policy)>,
    pub albums: OrdMap<RefId, (Hash32, Collection)>,
    pub objects: OrdMap<RefId, Statement>,
    pub links: OrdMap<RefId, (Hash32, Link)>,
    pub index: query::LinkIndex,
    pub attributes: OrdMap<RefId, Hash32>,
    // Only verified, content-preserving key renewals need this extra
    // predecessor. Ordinary edits and initial imports add no entries.
    renewals: OrdMap<Hash32, Hash32>,
    // Ordered exactly like Path::order. No scan of unrelated objects when
    // rotating a popular object or checking a replacement distribution.
    by_object: OrdMap<RefId, OrdSet<(u8, RefId)>>,
    pub direct: OrdMap<RefId, (Hash32, Direct)>,
    pub certificates: OrdMap<SpaceId, (Hash32, Certificate)>,
    pub trash: OrdMap<RefId, (Endpoint, Hash32, Statement)>,
    pub retired: OrdSet<(u8, RefId)>,
}

impl Graph {
    pub fn deadline(&self) -> u64 {
        self.deadlines.get_min().map_or(u64::MAX, |row| row.0)
    }
    pub fn object_deadline(&self, object: &Endpoint) -> Result<u64, Error> {
        self.revision(object)?;
        let seq = self.policy().sequence;
        if let Some((at, bound)) = self.object_deadlines.borrow().get(&object.id)
            && *at == seq
        {
            return Ok(*bound);
        }
        let earliest = self
            .grants(object)?
            .iter()
            .filter_map(|(_, e)| self.by_deadline.get(&e.space).copied())
            .min()
            .unwrap_or(u64::MAX);
        self.object_deadlines
            .borrow_mut()
            .insert(object.id, (seq, earliest));
        Ok(earliest)
    }
    fn set_deadline(&mut self, space: SpaceId, deadline: Option<u64>) {
        if let Some(old) = self.by_deadline.remove(&space) {
            self.deadlines.remove(&(old, space));
        }
        if let Some(n) = deadline {
            self.deadlines.insert((n, space));
            self.by_deadline.insert(space, n);
        }
    }
    pub fn policy(&self) -> Head {
        self.head.clone().unwrap_or(Head::ZERO)
    }
    pub fn revision(&self, object: &Endpoint) -> Result<&Statement, Error> {
        if self.enrollment.is_none() {
            return Err(Error::KeyUnavailable);
        }
        self.objects
            .get(&object.id)
            .filter(|s| s.action.revision().is_some_and(|r| r.object == *object))
            .ok_or_else(|| service(ErrorCode::Gone))
    }
    pub fn audience(&self, collection: &Endpoint) -> Result<&Epoch, Error> {
        if self.enrollment.is_none() {
            return Err(Error::KeyUnavailable);
        }
        let album = self
            .albums
            .get(&collection.id)
            .filter(|(_, a)| a.endpoint == *collection && !self.closed.contains(&a.audience.space))
            .ok_or_else(|| service(ErrorCode::Gone))?;
        self.epochs.get(&album.1.audience.space).ok_or_else(changed)
    }
    pub fn path(&self, path: &Path) -> Result<(&Endpoint, &Epoch), Error> {
        match path.kind {
            Recipient::Link => {
                let (_, l) = self.links.get(&path.id).ok_or(Error::NotFound)?;
                let (_, p) = self.policies.get(&l.key.policy).ok_or(Error::NotFound)?;
                if p.access != Access::ReadCurrent {
                    return Err(Error::NotFound);
                }
                Ok((&l.key.object, self.audience(&l.key.collection)?))
            }
            Recipient::Direct => {
                let (_, d) = self.direct.get(&path.id).ok_or(Error::NotFound)?;
                Ok((
                    &d.object,
                    self.epochs.get(&d.audience.space).ok_or_else(changed)?,
                ))
            }
        }
    }
    pub fn grants(&self, object: &Endpoint) -> Result<Vec<(Path, Epoch)>, Error> {
        let mut paths = Vec::new();
        for &(kind, id) in self.by_object.get(&object.id).into_iter().flatten() {
            let path = if kind == Recipient::Link as u8 {
                let l = &self.links.get(&id).ok_or_else(invalid)?.1;
                if self.closed.contains(&l.audience.space)
                    || l.key.object != *object
                    || !self.albums.contains_key(&l.key.collection.id)
                    || !self
                        .policies
                        .get(&l.key.policy)
                        .is_some_and(|(_, p)| p.access == Access::ReadCurrent)
                {
                    continue;
                }
                Path {
                    kind: Recipient::Link,
                    id,
                }
            } else {
                let direct = self.direct.get(&id).ok_or_else(invalid)?;
                if self.closed.contains(&direct.1.audience.space) {
                    continue;
                }
                Path {
                    kind: Recipient::Direct,
                    id,
                }
            };
            let (bound, epoch) = self.path(&path)?;
            if *bound == *object {
                paths.push((path, epoch.clone()));
            }
        }
        Ok(paths)
    }
    fn bind(&mut self, e: &Epoch) -> Result<(), Error> {
        if self.closed.contains(&e.space) {
            return Err(invalid());
        }
        if self
            .epochs
            .insert(e.space, e.clone())
            .is_some_and(|prior| prior != *e)
        {
            return Err(invalid());
        }
        Ok(())
    }
    fn fresh(&mut self, kind: u8, id: RefId) -> Result<(), Error> {
        if self.retired.insert((kind, id)).is_some() {
            return Err(invalid());
        }
        Ok(())
    }
    fn apply(&mut self, s: Statement) -> Result<(), Error> {
        let hash = s.digest();
        if s.policy != self.policy() || (self.cut == 0) != matches!(s.action, Action::Enroll(_)) {
            return Err(invalid());
        }
        match &s.action {
            Action::Enroll(e) => {
                self.bind(&e.source)?;
                self.enrollment = Some(e.clone());
            }
            Action::Declare(p) => {
                self.fresh(1, p.id)?;
                self.policies.insert(p.id, (hash, p.clone()));
            }
            Action::Withdraw(id) => {
                self.policies.remove(id).ok_or_else(invalid)?;
            }
            Action::Collect(c) => {
                if let Some(previous) = c.previous {
                    let (hash, old) = self.albums.get(&c.endpoint.id).ok_or_else(invalid)?;
                    if *hash != previous
                        || old.endpoint != c.endpoint
                        || old.audience.space != c.audience.space
                    {
                        return Err(invalid());
                    }
                } else {
                    self.fresh(2, c.endpoint.id)?;
                }
                self.bind(&c.audience)?;
                self.albums.insert(c.endpoint.id, (hash, c.clone()));
            }
            Action::DeleteCollection(c) => {
                let (_, a) = self.albums.remove(&c.id).ok_or_else(invalid)?;
                if a.endpoint != *c {
                    return Err(invalid());
                }
            }
            Action::Create(r) => {
                self.fresh(3, r.object.id)?;
                self.objects.insert(r.object.id, s.clone());
            }
            Action::Update(r) => {
                let old = self.revision(&r.object)?;
                if old.digest() != r.previous {
                    return Err(invalid());
                }
                if let Some(d) = &r.distribution {
                    if !d.rotate {
                        let prev = old
                            .action
                            .revision()
                            .and_then(|v| v.distribution.as_ref())
                            .ok_or_else(invalid)?;
                        if prev.generation != d.generation
                            || prev.root != d.root
                            || old.policy != s.policy
                        {
                            return Err(invalid());
                        }
                    } else {
                        self.fresh(6, d.generation)?;
                    }
                }
                self.complete.remove(&r.object.id);
                // A non-rotating edit can race a repair from a different
                // publisher. Never treat that edit as a full replacement.
                if r.distribution.as_ref().is_none_or(|d| d.rotate) {
                    self.refreshed.remove(&r.object.id);
                }
                self.objects.insert(r.object.id, s.clone());
            }
            Action::Trash(t) => {
                if self.revision(&t.object)?.digest() != t.revision {
                    return Err(invalid());
                }
                let revision = self.objects.remove(&t.object.id).ok_or_else(invalid)?;
                self.by_object.remove(&t.object.id);
                self.object_deadlines.get_mut().remove(&t.object.id);
                self.complete.remove(&t.object.id);
                self.refreshed.remove(&t.object.id);
                self.trash
                    .insert(t.object.id, (t.object.clone(), hash, revision));
            }
            Action::Restore(r) => {
                let id = r.revision.object.id;
                let (ep, trash, _) = self.trash.remove(&id).ok_or_else(invalid)?;
                if trash != r.tombstone
                    || ep.incarnation.checked_add(1) != Some(r.revision.object.incarnation)
                {
                    return Err(invalid());
                }
                self.objects.insert(id, s.clone());
            }
            Action::Purge(t) => {
                if self
                    .trash
                    .remove(&t.object.id)
                    .is_none_or(|(ep, _, rev)| ep != t.object || rev.digest() != t.revision)
                {
                    return Err(invalid());
                }
            }
            Action::Link(l) => {
                self.fresh(4, l.key.id)?;
                let (digest, p) = self.policies.get(&l.key.policy).ok_or_else(invalid)?;
                if *digest != l.policy_hash
                    || self.revision(&l.key.object)?.digest() != l.revision
                    || self.audience(&l.key.collection)? != &l.audience
                    || !p.accepts(&l.attributes.public)
                {
                    return Err(invalid());
                }
                self.by_object
                    .entry(l.key.object.id)
                    .or_default()
                    .insert((Recipient::Link as u8, l.key.id));
                self.approved_epochs
                    .insert((Recipient::Link as u8, l.key.id), l.audience.clone());
                self.index.add(&l.key);
                self.links.insert(l.key.id, (hash, l.clone()));
                self.attributes.insert(l.key.id, hash);
            }
            Action::Unlink(k) => {
                let (_, l) = self.links.remove(&k.id).ok_or_else(invalid)?;
                if l.key != *k {
                    return Err(invalid());
                }
                self.by_object
                    .entry(k.object.id)
                    .or_default()
                    .remove(&(Recipient::Link as u8, k.id));
                self.approved_epochs.remove(&(Recipient::Link as u8, k.id));
                self.replacements.remove(&(Recipient::Link as u8, k.id));
                self.delivered.remove(&(Recipient::Link as u8, k.id));
                self.index.remove(k);
                self.attributes.remove(&k.id);
            }
            Action::Annotate(a) => {
                let (_, l) = self.links.get_mut(&a.key.id).ok_or_else(invalid)?;
                if l.key != a.key
                    || self.attributes.insert(a.key.id, hash) != Some(a.previous)
                    || !self
                        .policies
                        .get(&a.key.policy)
                        .is_some_and(|(_, p)| p.accepts(&a.attributes.public))
                {
                    return Err(invalid());
                }
                if l.audience.space != a.audience.space
                    || self.epochs.get(&a.audience.space) != Some(&a.audience)
                {
                    return Err(invalid());
                }
                l.attributes = a.attributes.clone();
                l.audience = a.audience.clone();
            }
            Action::Grant(g) => {
                self.fresh(5, g.id)?;
                self.bind(&g.audience)?;
                if self.revision(&g.object)?.digest() != g.revision {
                    return Err(invalid());
                }
                self.by_object
                    .entry(g.object.id)
                    .or_default()
                    .insert((Recipient::Direct as u8, g.id));
                self.approved_epochs
                    .insert((Recipient::Direct as u8, g.id), g.audience.clone());
                self.direct.insert(g.id, (hash, g.clone()));
            }
            Action::Revoke(r) => {
                let (_, d) = self.direct.remove(&r.id).ok_or_else(invalid)?;
                self.by_object
                    .entry(r.object.id)
                    .or_default()
                    .remove(&(Recipient::Direct as u8, r.id));
                self.approved_epochs
                    .remove(&(Recipient::Direct as u8, r.id));
                self.replacements.remove(&(Recipient::Direct as u8, r.id));
                self.delivered.remove(&(Recipient::Direct as u8, r.id));
                if d.object != r.object {
                    return Err(invalid());
                }
            }
            Action::Certify(c) => {
                self.bind(&c.audience)?;
                self.certificates
                    .insert(c.audience.space, (hash, c.clone()));
            }
            Action::Refresh(r) => {
                let (object, e) = self.path(&r.path)?;
                if object != &r.object
                    || e != &r.audience
                    || self.revision(object)?.digest() != r.revision
                {
                    return Err(invalid());
                }
                self.approved_epochs
                    .insert(r.path.order(), r.audience.clone());
                self.delivered.remove(&r.path.order());
                self.complete.remove(&r.object.id);
                self.refreshed.insert(r.object.id);
                self.replacements
                    .insert(r.path.order(), (r.revision, r.audience.clone()));
            }
            Action::Checkpoint(c) => {
                if c.cut != self.cut {
                    return Err(invalid());
                }
            }
        }
        if s.action.controls_access() {
            self.head = Some(s.policy.advance(hash).ok_or_else(invalid)?);
        }
        Ok(())
    }
}

impl Library {
    /// Find a live association between these exact lifetimes in the
    /// owner's verified journal. A later add can have a different identity
    /// even when the object's application keys have not changed.
    pub fn association(
        &self,
        policy: RefId,
        collection: &Endpoint,
        object: &Endpoint,
    ) -> Option<&LinkKey> {
        self.graph
            .by_object
            .get(&object.id)?
            .iter()
            .find_map(|&(kind, id)| {
                if kind != Recipient::Link as u8 {
                    return None;
                }
                let key = &self.graph.links.get(&id)?.1.key;
                (key.policy == policy
                    && key.collection == *collection
                    && key.object == *object
                    && self.link_revision(key).is_ok())
                .then_some(key)
            })
    }

    async fn verify_epoch(&mut self, e: &Epoch, local: bool) -> Result<(), Error> {
        if self.graph.closed.contains(&e.space) {
            return Err(invalid());
        }
        if !self.graph.historical.contains_key(&e.space)
            && self
                .inner
                .space_cell(&e.space)
                .and_then(|c| c.view())
                .is_none_or(|v| v.state.len() < e.length)
        {
            let fetched = if local {
                Err(Error::KeyUnavailable)
            } else {
                self.epoch(e.space, true).await
            };
            if let Err(err) = fetched {
                if self
                    .graph
                    .enrollment
                    .as_ref()
                    .is_none_or(|p| p.source.space == e.space)
                    || !(matches!(err, Error::NotFound | Error::KeyUnavailable)
                        || matches!(
                            err.code(),
                            Some(ErrorCode::Gone | ErrorCode::NotFound | ErrorCode::NotMember)
                        ))
                {
                    return Err(err);
                }
                let v = self.archived_membership(e.space, local).await?;
                self.graph.historical.insert(e.space, v);
            }
        }
        if let Some(view) = self.graph.historical.get(&e.space) {
            if Epoch::at(view, e.length).as_ref() != Some(e) {
                return Err(invalid());
            }
        } else {
            self.check_epoch(e)?;
            if self.graph.epochs.get(&e.space) != Some(e) {
                let view = self.view(e.space)?;
                self.graph
                    .set_deadline(e.space, audience_deadline(&view.state, e.length));
            }
        }
        Ok(())
    }

    /// Whether two signed revisions are equal or connected exclusively by
    /// owner re-encryption of the same album label or link attributes.
    /// A reader with no complete owner history can only match exact bases.
    pub fn unchanged_metadata(&self, original: Hash32, mut latest: Hash32) -> bool {
        for _ in 0..=self.graph.renewals.len() {
            if original == latest {
                return true;
            }
            let Some(previous) = self.graph.renewals.get(&latest) else {
                return false;
            };
            latest = *previous;
        }
        false
    }

    // The signature and epoch have been checked. The caller must still
    // validate the predecessor, incarnation and policy in Graph::apply.
    // Missing either key is insufficient evidence to advance a draft.
    fn renewal(&self, s: &Statement) -> Option<(Hash32, Hash32)> {
        if self.readable() || s.author.account != self.scope.owner {
            return None;
        }
        let (previous, old, new) = match &s.action {
            Action::Collect(c) => {
                let previous = c.previous?;
                let old = &self.graph.albums.get(&c.endpoint.id)?.1;
                if old.audience == c.audience {
                    return None;
                }
                let decode = |a: &Collection| {
                    self.project(
                        &a.audience,
                        &self.album_ad(&a.endpoint, &a.audience),
                        &a.metadata,
                    )
                    .ok()
                    .flatten()
                };
                (previous, decode(old)?, decode(c)?)
            }
            Action::Annotate(a) => {
                let old = &self.graph.links.get(&a.key.id)?.1;
                if old.audience == a.audience || old.attributes.public != a.attributes.public {
                    return None;
                }
                let (from, to) = (&old.attributes.body, &a.attributes.body);
                let decode = |e: &Epoch, body: &Bytes| self.protected(&a.key, e, body).ok();
                match (decode(&old.audience, from)?, decode(&a.audience, to)?) {
                    (Protected::Open(old), Protected::Open(new)) => (a.previous, old, new),
                    // Malformed fields are carried forward byte for byte.
                    (Protected::Malformed, Protected::Malformed) => {
                        (a.previous, from.0.clone(), to.0.clone())
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        (old == new).then(|| (s.digest(), previous))
    }

    async fn replay(&mut self, event: Change, local: bool) -> Result<(), Error> {
        match event {
            Change::Operation(raw) => {
                let op: Signed = from_slice(&raw.0).map_err(|_| invalid())?;
                let s = &op.statement;
                if local
                    && crate::account::chain::load_chain(&self.inner, &s.author.account)
                        .await?
                        .is_none_or(|c| c.len() < s.author.chain_length)
                {
                    return Err(Error::KeyUnavailable);
                }
                self.verify(
                    &op,
                    !matches!(s.action, Action::Annotate(_) | Action::Unlink(_)),
                )
                .await?;
                let epoch = match &s.action {
                    Action::Enroll(e) => {
                        if self.scope.enrollment != s.digest()
                            || e.readable != self.readable()
                            || e.namespace != self.inner.config.namespace
                            || e.instance != self.inner.api.api_base()?
                        {
                            return Err(invalid());
                        }
                        Some(&e.source)
                    }
                    Action::Collect(c) => Some(&c.audience),
                    Action::Grant(g) => Some(&g.audience),
                    Action::Certify(c) => Some(&c.audience),
                    Action::Link(l) => Some(&l.audience),
                    Action::Refresh(r) => Some(&r.audience),
                    Action::Annotate(a) => Some(&a.audience),
                    _ => None,
                };
                if let Some(e) = epoch {
                    self.verify_epoch(e, local).await?;
                }
                if let Some(r) = s.action.revision()
                    && !r.matches_profile(self.readable())
                {
                    return Err(invalid());
                }
                if s.author.account != self.scope.owner {
                    let (collection, admin) = match &s.action {
                        Action::Annotate(a) => (&a.key.collection, false),
                        Action::Unlink(k) => (&k.collection, true),
                        _ => return Err(invalid()),
                    };
                    let e = self.graph.audience(collection)?;
                    let live;
                    let state = if let Some(view) = self.graph.historical.get(&e.space) {
                        view
                    } else {
                        live = self.view(e.space)?;
                        &live.state
                    };
                    let m = state
                        .member_at(e.length, &MemberId::from(s.author.account))
                        .ok_or_else(invalid)?;
                    if (admin && !m.role.is_admin())
                        || !m.role.can_write()
                        || s.author.chain_length < m.chain_len
                    {
                        return Err(invalid());
                    }
                    let chain = self.chain(s.author.account, s.author.chain_length).await?;
                    if !chain.device_held_key(&s.author.device, &m.key_id, m.key_gen) {
                        return Err(invalid());
                    }
                }
                let renewal = self.renewal(s);
                self.graph.apply(op.statement)?;
                if let Some((revision, previous)) = renewal {
                    self.graph.renewals.insert(revision, previous);
                }
            }
            Change::Keyring(e) => {
                self.verify_epoch(&e, local).await?;
                let previous = self.graph.epochs.get(&e.space).ok_or_else(invalid)?;
                if e.length <= previous.length || e.epoch < previous.epoch {
                    return Err(invalid());
                }
                self.graph.head = Some(
                    self.graph
                        .policy()
                        .advance(e.digest())
                        .ok_or_else(invalid)?,
                );
                self.graph.certificates.remove(&e.space);
                self.graph.epochs.insert(e.space, e);
            }
            Change::Closed(space) => {
                // A closure can only narrow eligibility. Preserve the signed
                // history and original objects. Never infer a source tombstone.
                if self
                    .graph
                    .enrollment
                    .as_ref()
                    .is_none_or(|e| e.source.space == space)
                    || self.graph.closed.insert(space).is_some()
                {
                    return Err(invalid());
                }
                let last = self.graph.epochs.remove(&space).ok_or_else(invalid)?;
                if let Some(view) = self.graph.historical.remove(&space)
                    && Epoch::at(&view, view.len()) != Some(last)
                {
                    return Err(invalid());
                }
                self.graph.set_deadline(space, None);
                self.graph.certificates.remove(&space);
                self.graph.head = Some(
                    self.graph
                        .policy()
                        .advance(Change::closed_digest(space))
                        .ok_or_else(invalid)?,
                );
            }
        }
        self.graph.cut = self.graph.cut.checked_add(1).ok_or_else(invalid)?;
        Ok(())
    }

    async fn load_journal(&mut self, local: bool) -> Result<(), Error> {
        // The native test store is synchronous. Exercise the suspension point
        // a browser can hit when reading the local pin from IndexedDB.
        #[cfg(feature = "test-hooks")]
        {
            let mut ready = false;
            std::future::poll_fn(move |cx| {
                if std::mem::replace(&mut ready, true) {
                    std::task::Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            })
            .await;
        }
        let prefix = self.local(b'j')?;

        let pin = self
            .inner
            .db
            .get_rec::<Receipt>(table::META, &self.local(b'p')?)
            .await?;
        let target = pin.as_ref().map_or(0, |p| p.cut);
        if target < self.graph.cut {
            return Err(invalid());
        }
        let end = store::prefix_end(&[&prefix[..], &target.to_be_bytes()].concat());
        while self.graph.cut < target {
            let start = [&prefix[..], &(self.graph.cut + 1).to_be_bytes()].concat();
            let page = self
                .inner
                .db
                .scan(table::META, &start, end.as_deref(), 64)
                .await?;
            if page.is_empty() {
                return Err(invalid());
            }
            for (k, b) in page {
                if k != [&prefix[..], &(self.graph.cut + 1).to_be_bytes()].concat() {
                    return Err(invalid());
                }
                self.replay(from_slice(&b).map_err(|_| invalid())?, local)
                    .await?;
            }
        }
        if let Some(pin) = pin
            && (self.graph.policy() != pin.policy
                || self.graph.cut != pin.cut
                || pin.record != self.scope.enrollment)
        {
            return Err(invalid());
        }
        self.graph.initialized = true;
        Ok(())
    }

    /// Rebuild from the device's signed journal and verified keyrings only.
    /// This permits offline drafting. Publishing still requires a server
    /// comparison against current policy and the previous object revision.
    pub async fn open_local(&mut self) -> Result<Head, Error> {
        self.check_owner()?;
        let mut next = self.scratch(Graph::default());
        next.load_journal(true).await?;
        if next.graph.enrollment.is_none() || !next.graph.historical.is_empty() {
            return Err(Error::KeyUnavailable);
        }
        self.graph = next.graph;
        Ok(self.graph.policy())
    }

    fn check_owner(&self) -> Result<(), Error> {
        if self.inner.ready_identity()?.account_id() != self.scope.owner {
            return Err(Error::NotFound);
        }
        self.supported(false)
    }

    fn scratch(&self, graph: Graph) -> Self {
        Self {
            inner: self.inner.clone(),
            scope: self.scope,
            graph,
        }
    }

    /// Refresh the publisher's signed graph in bounded pages. A rollback,
    /// unexpected account or unverifiable keyring stops before key release.
    /// A failed history request leaves the last verified view available.
    pub async fn refresh(&mut self) -> Result<Head, Error> {
        self.check_owner()?;
        // A foreground and a background handle can share the local journal.
        // Resume from the verified prefix before downloading any new events.
        let mut next = self.scratch(self.graph.clone());
        next.load_journal(false).await?;
        self.graph = next.graph;
        loop {
            let q = History {
                library: self.scope.library,
                after: self.graph.cut,
                budget: 1_048_576,
            };
            let page: Journal = self.request("history", &q).await?;
            if page.cut < self.graph.cut
                || (page.changes.is_empty() && page.cut != self.graph.cut)
                || page.changes.len() as u64 > page.cut - self.graph.cut
            {
                return Err(invalid());
            }
            if page.changes.is_empty() {
                return (self.graph.historical.is_empty() && page.policy == self.graph.policy())
                    .then_some(page.policy)
                    .ok_or_else(invalid);
            }
            let mut next = self.scratch(self.graph.clone());
            let target = page.cut;
            if !next.apply_page(page).await? {
                // Another handle already persisted this page and possibly
                // more. Catch up without losing acknowledged generations.
                next.load_journal(false).await?;
                self.graph = next.graph;
                continue;
            }
            self.graph = next.graph;
            if target == self.graph.cut {
                return Ok(self.graph.policy());
            }
        }
    }

    async fn apply_page(&mut self, page: Journal) -> Result<bool, Error> {
        let prefix = self.local(b'j')?;
        let start = self.graph.cut;
        let mut batch = WriteBatch::default();
        for change in page.changes {
            let bytes = change.to_cbor();
            self.replay(change, false).await?;
            batch.put(
                table::META,
                [&prefix[..], &self.graph.cut.to_be_bytes()].concat(),
                bytes,
            );
        }
        if page.cut == self.graph.cut
            && (page.policy != self.graph.policy() || !self.graph.historical.is_empty())
        {
            return Err(invalid());
        }
        let pin = Receipt {
            operation: RefId::default(),
            record: self.scope.enrollment,
            cut: self.graph.cut,
            policy: self.graph.policy(),
            existing: None,
        };
        let key = self.local(b'p')?;
        let _guard = self.inner.reference_lock.lock().await;
        let stored = self.inner.db.get_rec::<Receipt>(table::META, &key).await?;
        let previous = stored.as_ref().map_or(0, |p| p.cut);
        if stored.is_some_and(|p| p.record != self.scope.enrollment) || previous < start {
            return Err(invalid());
        }
        if previous > start {
            // Compare only the overlap before accepting a concurrently
            // installed prefix. Never overwrite a conflicting local journal.
            let overlap = previous.min(pin.cut) - start;
            for op in batch.ops.iter().take(overlap as usize) {
                let crate::host::WriteOp::Put { key, value, .. } = op else {
                    return Err(invalid());
                };
                if self.inner.db.get(table::META, key).await?.as_ref() != Some(value) {
                    return Err(invalid());
                }
            }
            if previous >= pin.cut {
                return Ok(false);
            }
        }
        store::put_rec(&mut batch, table::META, key, &pin);
        self.inner.db.commit(batch).await?;
        Ok(true)
    }
}
