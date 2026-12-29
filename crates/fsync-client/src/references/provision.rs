//! Re-protect current labels, link attributes and read grants after a no-history
//! join. Reuse the canonical payload. Never hand out a prior generation key.
use super::{feed::Protected, *};

/// Result of a bounded publisher pass. Repeat until `more` is false.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Provisioned {
    /// Collection names protected by the current audience.
    pub collections: usize,
    /// Current captions and positions only.
    pub annotations: usize,
    /// Current-only openings (including resumed deliveries).
    pub deliveries: usize,
    /// There may be work left for this audience.
    pub more: bool,
}
enum Work {
    Album(Endpoint),
    Caption(LinkKey),
    Access(Path),
}
impl Library {
    /// Rename an album, preserving its ID, approved audience and live associations.
    pub async fn rename_collection(
        &mut self,
        collection: &Endpoint,
        name: &[u8],
    ) -> Result<Receipt, Error> {
        let action = self.prepare_collection_label(collection, name)?;
        self.submit(action).await
    }

    /// Protect an updated label without changing the album identity.
    pub fn prepare_collection_label(
        &self,
        endpoint: &Endpoint,
        name: &[u8],
    ) -> Result<Pending, Error> {
        let audience = self.graph.audience(endpoint)?.clone();
        let previous = self
            .graph
            .albums
            .get(&endpoint.id)
            .ok_or(Error::NotFound)?
            .0;
        let metadata = if self.readable() {
            Bytes(name.to_vec())
        } else {
            keys::seal(
                &self.audience_secret(&audience)?,
                &self.album_ad(endpoint, &audience),
                name,
            )?
        };
        self.prepare(
            Action::Collect(Collection {
                endpoint: endpoint.clone(),
                audience,
                previous: Some(previous),
                metadata,
            }),
            None,
            vec![],
        )
    }

    fn work<'a>(&'a self, epoch: &'a Epoch) -> impl Iterator<Item = Work> + 'a {
        let albums = self
            .graph
            .albums
            .values()
            .filter(move |(_, a)| a.audience.space == epoch.space && a.audience != *epoch)
            .map(|(_, a)| Work::Album(a.endpoint.clone()));
        let attrs = self
            .graph
            .links
            .values()
            .filter(move |(_, l)| {
                l.audience.space == epoch.space
                    && l.audience != *epoch
                    && self.graph.policies.contains_key(&l.key.policy)
                    && self.graph.audience(&l.key.collection).is_ok()
                    && self.graph.revision(&l.key.object).is_ok()
            })
            .map(|(_, l)| Work::Caption(l.key.clone()));
        let keys = self
            .graph
            .approved_epochs
            .iter()
            .filter_map(move |(&(kind, id), previous)| {
                if previous.space != epoch.space {
                    return None;
                }
                let kind = if kind == Recipient::Link as u8 {
                    Recipient::Link
                } else {
                    Recipient::Direct
                };
                let path = Path { kind, id };
                let (object, now) = self.graph.path(&path).ok()?;
                let current = self.graph.revision(object).ok()?;
                let ready = self.graph.complete.contains(&object.id)
                    && current.policy == self.graph.policy()
                    || self
                        .graph
                        .delivered
                        .get(&path.order())
                        .is_some_and(|(d, e)| e == epoch && *d == current.digest());
                (now == epoch && !ready).then_some(Work::Access(path))
            });
        albums.chain(attrs).chain(keys)
    }

    // A lost reply leaves its request behind. Maintenance holds no user edits
    // and is derived again from the journal, so an older attempt is only of
    // use while its opening may still have to reach the server.
    pub(super) async fn retire_maintenance(&self) -> Result<(), Error> {
        let head = self.graph.policy();
        let done: Vec<_> = self
            .pending()
            .await?
            .iter()
            .filter(|p| p.is_maintenance())
            .filter(|p| match &p.statement().action {
                Action::Refresh(r) => {
                    let live = self.graph.epochs.get(&r.audience.space) == Some(&r.audience)
                        && self
                            .graph
                            .replacements
                            .get(&r.path.order())
                            .is_some_and(|(d, e)| *d == r.revision && *e == r.audience);
                    !live && p.statement().policy != head
                }
                _ => true,
            })
            .map(Pending::id)
            .collect();
        for ids in done.chunks(256) {
            self.discard_many(ids).await?;
        }
        Ok(())
    }

    // A positive response only avoids redundant repair. It must not count
    // as authority to reuse a distribution key or grant a new path.
    pub(super) async fn inspect(&self, epoch: &Epoch, paths: &[Path]) -> Result<Vec<bool>, Error> {
        let q = Inspection {
            library: self.scope.library,
            cut: self.graph.cut,
            audience: epoch.clone(),
            paths: paths.to_vec(),
        };
        let response: Readiness = self.request("inspect", &q).await?;
        if response.cut != q.cut || response.ready.len() != paths.len() {
            return Err(invalid());
        }
        Ok(response.ready)
    }

    /// Enroll current members without prior history. Use a small budget to
    /// interleave large joins with interactive work. Each step checks both
    /// authorities against the current policy. A changed policy stops the run.
    pub async fn provision(&mut self, space: SpaceId, budget: usize) -> Result<Provisioned, Error> {
        if !(1..=256).contains(&budget) {
            return Err(Error::InvalidArgument(
                "use 1 to 256 provisioning steps".into(),
            ));
        }
        self.refresh().await?;
        let mut result = Provisioned::default();
        let epoch = self
            .graph
            .epochs
            .get(&space)
            .ok_or(Error::NotFound)?
            .clone();
        if self.readable() {
            return Ok(result);
        }
        if self.certify(space).await? != epoch {
            return Err(changed());
        }
        self.retire_maintenance().await?;
        // If we lost the reply after committing a replacement, the signed
        // journal alone does not say whether its envelope reached the server.
        for pending in self.pending().await? {
            if let Action::Refresh(r) = &pending.statement().action
                && r.audience == epoch
                && self
                    .graph
                    .replacements
                    .get(&r.path.order())
                    .is_some_and(|(d, e)| *d == r.revision && *e == epoch)
            {
                self.submit(pending).await?;
                result.deliveries += 1;
                if result.deliveries == budget {
                    result.more = true;
                    return Ok(result);
                }
            }
        }
        let todo = self
            .work(&epoch)
            .take(budget - result.deliveries)
            .collect::<Vec<_>>();
        // Check deliveries even when another owner already signed Refresh.
        // Limit status reads and actual releases to this pass's work budget.
        let paths: Vec<_> = todo
            .iter()
            .filter_map(|w| match w {
                Work::Access(p) => Some(p.clone()),
                _ => None,
            })
            .collect();
        for batch in paths.chunks(64) {
            let ready = self.inspect(&epoch, batch).await?;
            for (path, found) in batch.iter().zip(ready) {
                if found {
                    let (obj, _) = self.graph.path(path)?;
                    let digest = self.graph.revision(obj)?.digest();
                    self.graph
                        .delivered
                        .insert(path.order(), (digest, epoch.clone()));
                }
            }
        }
        for task in todo {
            if self.graph.epochs.get(&space) != Some(&epoch) {
                return Err(changed());
            }
            match task {
                Work::Album(ep) => {
                    let album = &self.graph.albums.get(&ep.id).ok_or(Error::NotFound)?.1;
                    let name = self
                        .project(
                            &album.audience,
                            &self.album_ad(&ep, &album.audience),
                            &album.metadata,
                        )?
                        .ok_or(Error::KeyUnavailable)?;
                    let op = self.prepare_collection_label(&ep, &name)?.maintenance();
                    self.submit(op).await?;
                    result.collections += 1;
                }
                Work::Caption(k) => {
                    let l = &self.graph.links.get(&k.id).ok_or(Error::NotFound)?.1;
                    let op = match self.protected(&k, &l.audience, &l.attributes.body)? {
                        Protected::Open(body) => {
                            self.prepare_annotation(&k, &body, l.attributes.public.clone())?
                        }
                        // Nobody can open these, whatever the epoch. Move the
                        // same bytes along, so that current members see one
                        // malformed link rather than wait for an older key.
                        Protected::Malformed => self.annotate_as(
                            &k,
                            self.graph.audience(&k.collection)?.clone(),
                            l.attributes.clone(),
                        )?,
                        Protected::Preparing => return Err(Error::KeyUnavailable),
                    };
                    self.submit(op.maintenance()).await?;
                    result.annotations += 1;
                }
                Work::Access(path) => {
                    let (obj, _) = self.graph.path(&path)?;
                    let digest = self.graph.revision(obj)?.digest();
                    if self
                        .graph
                        .delivered
                        .get(&path.order())
                        .is_some_and(|(d, e)| *d == digest && *e == epoch)
                    {
                        continue;
                    }
                    let op = self.prepare_refresh(&path).await?.maintenance();
                    self.submit(op).await?;
                    result.deliveries += 1;
                }
            }
        }
        result.more = self.work(&epoch).next().is_some();
        Ok(result)
    }
}
