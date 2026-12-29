//! Keep individual encrypted stream histories offline. Durable overlay
//! entries live in the local tree already. A cold reader retains the exact
//! checkpoint lookup pages and the large events' sealed object containers.
//! Independent selections share the file pin store, budget and commit gate.
use super::*;
use crate::{store::cbor_record, streams::EventLog};

pub(super) type AppKey = (SpaceId, [u8; 32]);

/// Device-only selection of a versioned stream, optionally including
/// dependent streams such as an application schema catalogue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamPin {
    /// Selected space.
    pub space: SpaceId,
    /// Primary stream's name.
    pub name: String,
    /// Primary stream's version.
    pub version: u32,
    /// Number of locally retained events across the selection.
    pub events: u64,
    /// Logical event bytes. Only additional pinned containers count
    /// against the common storage budget returned by [Sync::pin_usage].
    pub bytes: u64,
    /// Whether the copy tracks the current local replica.
    pub state: PinState,
}

#[derive(Clone, PartialEq, Eq)]
struct StreamName {
    name: String,
    version: u32,
}
cbor_record!(StreamName {
    name: "name",
    version: "version"
});

impl From<&EventLog> for StreamName {
    fn from(log: &EventLog) -> Self {
        Self {
            name: log.name().to_owned(),
            version: log.version(),
        }
    }
}

impl StreamName {
    fn key(&self, space: SpaceId) -> AppKey {
        (
            space,
            fsync_crypto::hash::hash(
                fsync_crypto::ctx::LOCAL_STREAM_SELECTION,
                &[&self.version.to_be_bytes(), self.name.as_bytes()],
            ),
        )
    }
}

fn key_bytes(key: AppKey) -> Vec<u8> {
    [&key.0.0[..], &key.1].concat()
}

#[derive(Clone, PartialEq, Eq)]
struct Large {
    id: ManifestId,
    chunks: Vec<JobChunk>,
}
cbor_record!(Large {
    id: "id",
    chunks: "chunks"
});

#[derive(PartialEq, Eq)]
pub(super) struct Record {
    seq: u64,
    base: Option<ManifestId>,
    bytes: u64,
    pages: Vec<JobChunk>,
    events: u64,
    keyring: u64,
    objects: Vec<Large>,
    pending: bool,
    streams: Vec<StreamName>,
}

cbor_record!(Record {
    seq: "seq",
    base: "base",
    bytes: "bytes",
    pages: "pages",
    events: "events",
    keyring: "keyring",
    objects: "objects",
    pending: "pending",
    streams: "streams",
});

impl Record {
    pub(super) fn chunks(&self) -> impl Iterator<Item = &JobChunk> + Clone {
        self.pages
            .iter()
            .chain(self.objects.iter().flat_map(|item| &item.chunks))
    }
}

pub(super) struct AppSaved {
    pub(super) record: Rc<Record>,
    generation: Option<u64>,
    issue: Option<PinState>,
    retry: Retry,
}

impl AppSaved {
    /// A container is gone from this device. Fetch it on the next refresh.
    pub(super) fn lost(&mut self) {
        self.generation = None;
        self.issue = Some(PinState::Unavailable);
        self.retry = Retry::default();
    }

    fn state(&self, cell: &SpaceCell) -> PinState {
        if let Some(issue) = self.issue {
            return issue;
        }
        let rec = cell.rec.borrow();
        if self.generation == Some(cell.prov_gen.get())
            && self.record.seq == rec.seq
            && self.record.base == rec.tree_base.as_ref().map(|b| b.cp_id)
            && cell
                .view()
                .is_some_and(|v| v.state.len() as u64 == self.record.keyring)
        {
            PinState::Ready
        } else {
            PinState::Refreshing
        }
    }

    fn info(&self, cell: &SpaceCell) -> StreamPin {
        let primary = &self.record.streams[0];
        StreamPin {
            space: cell.id,
            name: primary.name.clone(),
            version: primary.version,
            events: self.record.events,
            bytes: self.record.bytes,
            state: self.state(cell),
        }
    }
}

pub(super) fn load(
    cell: &SpaceCell,
    key: &[u8],
    bytes: &[u8],
    present: &HashSet<[u8; 32]>,
    pending: bool,
) -> Result<(AppKey, AppSaved), Error> {
    let invalid = || StoreError::Corrupt("offline application selection".into());
    let record: Record = fsync_proto::from_slice(bytes).map_err(|_| invalid())?;
    let address = record.streams.first().ok_or_else(invalid)?.key(cell.id);
    if key_bytes(address) != key
        || record.streams.len() > 32
        || record
            .streams
            .iter()
            .any(|s| fsync_tree::journal::Stream::new(&s.name, s.version).is_none())
    {
        return Err(invalid().into());
    }
    let missing = record.chunks().any(|c| !present.contains(&c.0.0));
    let generation = (!pending && !record.pending && !missing).then(|| cell.prov_gen.get());
    Ok((
        address,
        AppSaved {
            generation,
            record: Rc::new(record),
            issue: missing.then_some(PinState::Unavailable),
            retry: Retry::default(),
        },
    ))
}

impl Sync {
    /// List application selections on this device without network access.
    pub fn stream_pins(&self) -> Result<Vec<StreamPin>, Error> {
        self.inner.ready_identity()?;
        Ok(self
            .inner
            .pins
            .apps
            .borrow()
            .iter()
            .filter_map(|(&(id, _), row)| {
                let cell = followed(&self.inner, id)?;
                (!cell.is_faulted()).then(|| row.info(&cell))
            })
            .collect())
    }
}

impl EventLog {
    /// Status of this primary stream's direct offline selection.
    pub fn pin_status(&self) -> Option<StreamPin> {
        let s = self.space();
        let cell = followed(&s.inner, s.id)?;
        if cell.is_faulted() {
            return None;
        }
        s.inner
            .pins
            .apps
            .borrow()
            .get(&StreamName::from(self).key(s.id))
            .map(|p| p.info(&cell))
    }

    /// Keep this stream available on this device across cache eviction and
    /// restart. This only includes objects containing the actual event body.
    /// Blob references embedded in application data are opaque to the SDK.
    pub async fn pin(&self, offline: bool) -> Result<Option<StreamPin>, Error> {
        if offline {
            return self.pin_with(&[]).await.map(Some);
        }
        let space = self.space();
        let inner = &space.inner;
        inner.ready_identity()?;
        let key = StreamName::from(self).key(space.id);
        inner.pins.work.cancel(Slot::Stream(key));
        let _guard = enter(inner).await?;
        remove_app(inner, key).await?;
        // Another selection may fit now.
        inner.pins.wake();
        Ok(None)
    }

    /// Atomically pin this stream and up to 31 dependent streams in the
    /// same space. A subsequent call replaces the set for this primary
    /// stream. Independent pins on the dependencies remain unchanged.
    pub async fn pin_with(&self, related: &[EventLog]) -> Result<StreamPin, Error> {
        let space = self.space();
        let inner = &space.inner;
        inner.ready_identity()?;
        if related.len() > 31 {
            return Err(too_many());
        }
        let mut names = vec![StreamName::from(self)];
        for log in related {
            if space.id != log.space().id || !Rc::ptr_eq(&space.inner, &log.space().inner) {
                return Err(Error::InvalidArgument(
                    "Offline streams must belong to the same replica and space.".into(),
                ));
            }
            let n = StreamName::from(log);
            if !names.contains(&n) {
                names.push(n);
            }
        }
        let pins = &inner.pins;
        let key = names[0].key(space.id);
        let result = {
            let ticket = pins.work.begin(pins, Slot::Stream(key));
            let lane = pins.work.lane(ticket.slot);
            let _turn = ticket.run(async { Ok(lane.lock().await) }).await?;
            update_app(inner, key, names, &ticket).await
        };
        if result.is_err() {
            drop(enter(inner).await);
        }
        result?;
        self.pin_status().ok_or(Error::KeyUnavailable)
    }
}

async fn remove_app(inner: &Inner, key: AppKey) -> Result<(), Error> {
    let pins = &inner.pins;
    if !pins.apps.borrow().contains_key(&key) {
        return Ok(());
    }
    let mut batch = WriteBatch::default();
    batch.delete(table::OFFLINE_PIN, key_bytes(key));
    pins.interrupted.set(true);
    inner.db.commit(batch).await?;
    let old = pins.apps.borrow_mut().remove(&key);
    pins.rebuild();
    pins.changed();
    pins.freed.set(pins.freed.get().wrapping_add(1));
    let chunks = old.iter().flat_map(|p| p.record.chunks()).map(|c| c.0);
    discard(inner, Slot::Stream(key), chunks.collect()).await?;
    pins.interrupted.set(false);
    inner.emit(Event::PinsChanged { space: key.0 });
    Ok(())
}

pub(super) async fn refresh(inner: &Inner, force: bool) -> Result<(), Error> {
    let pins = &inner.pins;
    let keys = pins.apps.borrow().keys().copied().collect::<Vec<_>>();
    let mut failed = None;
    for key in keys {
        let ticket = pins.work.begin(pins, Slot::Stream(key));
        let lane = pins.work.lane(ticket.slot);
        let Ok(_turn) = ticket.run(async { Ok(lane.lock().await) }).await else {
            continue;
        };
        let (names, stamp) = {
            let _guard = enter(inner).await?;
            let Some(cell) = followed(inner, key.0) else {
                remove_app(inner, key).await?;
                continue;
            };
            if cell.is_faulted() {
                continue;
            }
            let apps = pins.apps.borrow();
            let Some(item) = apps.get(&key) else {
                continue;
            };
            let keyring = cell.view().map_or(0, |v| v.state.len() as u64);
            let stamp = pins.stamp(&cell, keyring);
            if item.state(&cell) == PinState::Ready
                || !(force || item.retry.due(item.issue, stamp, inner.now_ms()))
            {
                continue;
            }
            (item.record.streams.clone(), stamp)
        };
        let kept = pins.work.size(pins, ticket.slot);
        if let Err(err) = update_app(inner, key, names, &ticket).await {
            if !ticket.live() {
                continue;
            }
            let reason = match err {
                Error::Store(StoreError::QuotaExceeded) => PinState::StorageFull,
                Error::InvalidArgument(_) => PinState::TooLarge,
                _ => PinState::Unavailable,
            };
            let progress = pins.work.size(pins, ticket.slot) > kept;
            let changed = pins.apps.borrow_mut().get_mut(&key).is_some_and(|item| {
                item.retry.failed(&err, stamp, inner.now_ms(), progress);
                item.issue.replace(reason) != Some(reason)
            });
            if changed {
                inner.emit(Event::PinsChanged { space: key.0 });
            }
            failed.get_or_insert(err);
        }
    }
    failed.map_or(Ok(()), Err)
}

async fn capture_app(
    inner: &Inner,
    cell: &SpaceCell,
    budget: &Budget,
    streams: Vec<StreamName>,
    old: Option<&Record>,
) -> Result<(Record, u64), Error> {
    let space = Space {
        id: cell.id,
        inner: inner.me.upgrade().ok_or(Error::KeyUnavailable)?,
    };
    let tree = crate::tree::prov(inner, cell).await?;
    // Freeze all the readers before any network await so that a current
    // catalogue cannot be committed with an older application stream.
    let readers = streams
        .iter()
        .map(|s| {
            space
                .stream(&s.name, s.version)?
                .snapshot(cell, tree.clone())
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let gen_id = cell.prov_gen.get();
    let rec = cell.rec();
    let mut record = Record {
        streams,
        seq: rec.seq,
        base: rec.tree_base.map(|b| b.cp_id),
        keyring: cell.view().ok_or(Error::KeyUnavailable)?.state.len() as u64,
        pending: tree.next_seq > rec.seq.saturating_add(1),
        events: 0,
        bytes: 0,
        pages: vec![],
        objects: vec![],
    };
    let pages = budget.sink();
    let state = cold_tree(inner, &tree, &pages);
    let reusable = old
        .into_iter()
        .flat_map(|r| &r.objects)
        .map(|o| (o.id, o))
        .collect::<HashMap<_, _>>();
    // Walk every index page before downloading any large event.
    let mut changed = Vec::new();
    let mut objects = Vec::new();
    let mut included = HashSet::new();
    for reader in readers {
        let mut cursor = 0;
        loop {
            let page = reader.offline_page(&state, cursor).await?;
            if page.is_empty() {
                break;
            }
            for entry in page {
                cursor = entry.seq;
                record.events = record.events.saturating_add(1);
                record.bytes = record.bytes.saturating_add(entry.bytes);
                if record.bytes > inner.config.policy.pin_limit_bytes {
                    return Err(too_many());
                }
                let Some(object) = entry.object else {
                    continue;
                };
                let material = object.event_material(inner, cell.id)?;
                if !included.insert(object.id()) {
                    continue;
                }
                if let Some(previous) = reusable.get(&object.id())
                    && budget.reuse(inner, &previous.chunks)?
                {
                    record.objects.push((*previous).clone());
                } else {
                    // Each object has at least a manifest in the index.
                    if objects.len() >= MAX_REFS {
                        return Err(too_many());
                    }
                    changed.push(record.objects.len());
                    objects.push(material);
                    record.objects.push(Large {
                        id: object.id(),
                        chunks: Vec::new(),
                    });
                }
            }
        }
    }
    for (index, chunks) in changed
        .into_iter()
        .zip(budget.download(inner, cell, &objects).await?)
    {
        record.objects[index].chunks = chunks;
    }
    drop(state);
    record.pages = pages.finish();
    Ok((record, gen_id))
}

async fn update_app(
    inner: &Inner,
    key: AppKey,
    names: Vec<StreamName>,
    ticket: &Ticket<'_>,
) -> Result<(), Error> {
    let pins = &inner.pins;
    let cell = followed(inner, key.0).ok_or(Error::KeyUnavailable)?;
    cell.check_not_faulted()?;
    let old = pins.apps.borrow().get(&key).map(|p| p.record.clone());
    let budget = Budget::new(pins, key.0, ticket.owner(), None);
    if budget.entries.get() >= MAX_ENTRIES {
        return Err(too_many());
    }
    let captured = ticket
        .run(capture_app(inner, &cell, &budget, names, old.as_deref()))
        .await;
    let _guard = enter(inner).await?;
    ticket.check()?;
    let captured = captured.and_then(|row| {
        cell.check_not_faulted()?;
        followed(inner, key.0).ok_or(Error::KeyUnavailable)?;
        budget.settle(inner, None, 1, row.0.chunks(), &[])?;
        Ok(row)
    });
    let (record, generation) = match captured {
        Ok(value) => value,
        Err(err) => {
            give_up(inner, ticket.slot, &err).await?;
            return Err(err);
        }
    };
    let old = pins.apps.borrow().get(&key).map(|p| p.record.clone());
    pins.interrupted.set(true);
    if old.as_deref() != Some(&record) {
        let mut batch = WriteBatch::default();
        put_rec(&mut batch, table::OFFLINE_PIN, key_bytes(key), &record);
        if let Err(err) = inner.db.commit(batch).await {
            super::load(inner).await?;
            let err = err.into();
            give_up(inner, ticket.slot, &err).await?;
            return Err(err);
        }
        pins.changed();
    }
    pins.apps.borrow_mut().insert(
        key,
        AppSaved {
            record: Rc::new(record),
            generation: Some(generation),
            issue: None,
            retry: Retry::default(),
        },
    );
    pins.missing
        .borrow_mut()
        .retain(|&id| !pins.work.complete(ticket.slot, std::iter::once(id)));
    pins.rebuild();
    let replaced = old.iter().flat_map(|r| r.chunks()).map(|c| c.0).collect();
    discard(inner, ticket.slot, replaced).await?;
    pins.interrupted.set(false);
    if cell.prov_gen.get() != generation || followed(inner, key.0).is_none() {
        pins.wake();
    }
    inner.emit(Event::PinsChanged { space: key.0 });
    Ok(())
}
