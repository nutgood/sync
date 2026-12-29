//! Deterministic, application-defined indexes over a space (spec 9 and 13.1).
//!
//! A local view follows the same snapshot as directory reads, including durable
//! but as yet unacknowledged writes. Publication writes one signed batch. It
//! never uploads a query, definition source, or plaintext row.
//!
//! ```no_run
//! # use fsync_client::{Space, Error, views::*};
//! # async fn show(music: &Space) -> Result<(), Error> {
//! let index = music.define_view(ViewDef::new("byArtist", 1, vec![
//!     ViewField::Meta("artist".into()), ViewField::Meta("album".into()),
//! ]))?;
//! let mut albums = index.subscribe(ViewQuery::prefix(vec!["BoC".into()]))?;
//! let first_page = albums.next().await?;
//! // The host can await the next change or read one page without subscribing.
//! let page = music.view("byArtist")?.query(ViewQuery::default()).await?;
//! # Ok(()) }
//! ```
mod definition;
mod published;

#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

pub use definition::{ViewDef, ViewField, ViewProjection, ViewRow, ViewValue};
use fsync_prolly::{MAX_KEY, MAX_VALUE};
use fsync_proto::codec::{Encode, from_slice};
use fsync_tree::{ROOT, kind};
use futures::{StreamExt, channel::mpsc};

use crate::tree::{ProvTree, terr};
use crate::{Error, Space, tree};

/// Select the trust and retrieval policy (spec 9.2–9.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewRead {
    /// Use only the local index. Missing tree pages are fetched on demand.
    Local,
    /// Read a compatible publication if fresh, checking a sample of returned
    /// keys and values against the replica. Otherwise build locally.
    #[default]
    PreferPublished,
    /// Rebuild locally, compare the full root hash and check the requested page.
    Verify,
}

/// Where the returned rows came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewSource {
    /// Local by request or no available publication.
    Local,
    /// The requested range of a published index, with spot checks.
    Published,
    /// The published index agreed with a full local rebuild.
    Verified,
    /// Local changes or subsequent log batches made a publication out of date.
    Outdated,
    /// The other application published a different projection for this version.
    Incompatible,
    /// An unusable or inconsistent publication was replaced by the local result.
    Rebuilt,
}

/// A range over tuples. Bounds may themselves be partial tuples, so an artist
/// can be selected without supplying every album. `prefix`, `start` and `end`
/// are intersected. Sort order is ascending with node ID as final tie-breaker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewQuery {
    /// Match all of these leading key components exactly.
    pub prefix: Vec<ViewValue>,
    /// Inclusive lower bound.
    pub start: Option<Vec<ViewValue>>,
    /// Exclusive upper bound.
    pub end: Option<Vec<ViewValue>>,
    /// Exclusive opaque continuation returned by the preceding page.
    pub after: Option<Vec<u8>>,
    /// Number of results to return (1–1,024).
    pub limit: usize,
    /// How to use published pages.
    pub read: ViewRead,
}

impl Default for ViewQuery {
    fn default() -> Self {
        Self {
            prefix: vec![],
            start: None,
            end: None,
            after: None,
            limit: 128,
            read: ViewRead::default(),
        }
    }
}

impl ViewQuery {
    /// A tuple-prefix query using all other defaults.
    pub fn prefix(prefix: Vec<ViewValue>) -> Self {
        Self {
            prefix,
            ..Self::default()
        }
    }

    fn bounds(&self, width: usize) -> Result<Bounds, Error> {
        if !(1..=1024).contains(&self.limit)
            || [Some(&self.prefix), self.start.as_ref(), self.end.as_ref()]
                .into_iter()
                .flatten()
                .any(|k| k.len() > width)
        {
            return Err(Error::InvalidArgument(
                "Check the view key width and page limit.".into(),
            ));
        }
        let mut lo = definition::encode_key(&self.prefix)?;
        // All type tags are nonzero and strictly below 255.
        let mut hi = crate::store::prefix_end(&lo).unwrap_or_else(|| vec![255]);
        if let Some(start) = &self.start {
            lo = lo.max(definition::encode_key(start)?);
        }
        if let Some(end) = &self.end {
            hi = hi.min(definition::encode_key(end)?);
        }
        if lo >= hi {
            return Err(Error::InvalidArgument(
                "The view range is empty or reversed.".into(),
            ));
        }
        if let Some(k) = &self.after
            && (k.len() < 16 || k.len() > MAX_KEY || k < &lo || k >= &hi)
        {
            return Err(Error::InvalidArgument(
                "This continuation is outside the view range.".into(),
            ));
        }
        Ok(Bounds {
            lo,
            hi,
            after: self.after.clone(),
            limit: self.limit,
        })
    }
}

struct Bounds {
    lo: Vec<u8>,
    hi: Vec<u8>,
    after: Option<Vec<u8>>,
    limit: usize,
}

/// One window of results. A continuation is a key, not a row number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewPage {
    /// The entries in the requested range.
    pub rows: Vec<ViewRow>,
    /// Set `query.after` to this value to get the next page.
    pub next: Option<Vec<u8>>,
    /// Count across the entire index.
    pub total: u64,
    /// Count in the requested range, including earlier and later pages.
    pub matching: u64,
    /// Verified log position when this query began.
    pub seq: u64,
    /// Log position covered by the publication, when one is known.
    pub published_seq: Option<u64>,
    /// How the rows were loaded.
    pub source: ViewSource,
    /// Encrypted index pages read by the published range query. Excludes tree
    /// lookup for the announcement and local sample verification.
    pub pages: u64,
}

/// One locally committed publication, waiting for normal background delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Publication {
    /// Exact log position represented in the index.
    pub seq: u64,
    /// Rows in the index.
    pub entries: u64,
    /// Number of sealed pages including reused ones.
    pub pages: u64,
    /// Total ciphertext length before server deduplication.
    pub bytes: u64,
    /// Root page ID of this publication.
    pub manifest_id: crate::ManifestId,
}

#[derive(Default)]
pub(crate) struct Registry {
    definitions: RefCell<HashMap<String, Rc<Index>>>,
    listeners: RefCell<Vec<mpsc::Sender<()>>>,
}

impl Registry {
    pub(crate) fn invalidate(&self) {
        for index in self.definitions.borrow().values() {
            index.cache.take();
        }
        self.listeners.borrow_mut().retain_mut(|tx| {
            // Coalesce a burst of updates without an unbounded event queue.
            tx.try_send(()).map_or_else(|e| e.is_full(), |()| true)
        });
    }
}

struct Index {
    definition: ViewDef,
    code_hash: [u8; 32],
    cache: RefCell<Option<Cached>>,
    // An omitted or dishonest row may only be detectable on some ranges. Once
    // known, reject the entire publication until the publisher replaces it.
    rejected: Cell<Option<(u64, crate::ManifestId)>>,
}

struct Cached {
    // Avoid retaining an old snapshot of a space when a handle outlives it.
    tree: Weak<ProvTree>,
    data: Rc<Rows>,
}

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// A reusable, application-defined index handle. Cheap to clone.
#[derive(Clone)]
pub struct View {
    space: Space,
    index: Rc<Index>,
}

impl Space {
    /// Register the application definition for this space. Repeating an identical
    /// declaration reuses the index. A changed definition needs a higher version.
    pub fn define_view(&self, def: ViewDef) -> Result<View, Error> {
        def.validate()?;
        let cell = self.cell()?;
        cell.check_not_faulted()?;
        let hash = def.code_hash();
        let mut definitions = cell.views.definitions.borrow_mut();
        if let Some(old) = definitions.get(def.name()) {
            if old.definition.version() == def.version()
                && old.code_hash == hash
                && old.definition.fields() == def.fields()
            {
                return Ok(View {
                    space: self.clone(),
                    index: old.clone(),
                });
            }
            if old.definition.version() >= def.version() {
                return Err(Error::InvalidArgument(
                    "Bump the view version when changing its definition.".into(),
                ));
            }
        }
        let index = Rc::new(Index {
            definition: def,
            code_hash: hash,
            cache: RefCell::default(),
            rejected: Cell::default(),
        });
        definitions.insert(index.definition.name().to_owned(), index.clone());
        Ok(View {
            space: self.clone(),
            index,
        })
    }

    /// Look up an application-supplied definition. Re-register after reopening.
    pub fn view(&self, name: &str) -> Result<View, Error> {
        let cell = self.cell()?;
        cell.check_not_faulted()?;
        let index = cell
            .views
            .definitions
            .borrow()
            .get(name)
            .cloned()
            .ok_or(Error::NotFound)?;
        Ok(View {
            space: self.clone(),
            index,
        })
    }
}

impl View {
    /// Identity and projection of the index.
    pub fn definition(&self) -> &ViewDef {
        &self.index.definition
    }

    /// Subscribe before making the initial read. Local stages, cancellations,
    /// verified writes and checkpoint adoption invalidate the index.
    pub fn subscribe(&self, query: ViewQuery) -> Result<ViewSubscription, Error> {
        query.bounds(self.definition().fields())?;
        let (tx, rx) = mpsc::channel(1);
        let cell = self.space.cell()?;
        let mut listeners = cell.views.listeners.borrow_mut();
        listeners.retain(|tx| !tx.is_closed());
        listeners.push(tx);
        Ok(ViewSubscription {
            view: self.clone(),
            query,
            rx,
            dirty: true,
        })
    }

    /// Query a consistent snapshot. Uncommitted local edits are always visible.
    pub async fn query(&self, query: ViewQuery) -> Result<ViewPage, Error> {
        let bounds = query.bounds(self.definition().fields())?;
        let cell = self.space.cell()?;
        cell.check_not_faulted()?;
        let snapshot = tree::prov(&self.space.inner, &cell).await?;
        let seq = cell.rec.borrow().seq;
        if query.read == ViewRead::Local {
            self.local(&snapshot, &bounds, seq, None, ViewSource::Local)
                .await
        } else {
            self.query_published(&cell, &snapshot, &bounds, seq, query.read)
                .await
        }
    }

    async fn rows(&self, snapshot: &Rc<ProvTree>) -> Result<Rc<Rows>, Error> {
        let identity = Rc::downgrade(snapshot);
        if let Some(cached) = self.index.cache.borrow().as_ref()
            && cached.tree.ptr_eq(&identity)
        {
            return Ok(cached.data.clone());
        }
        let data = Rc::new(build(self.definition(), snapshot).await?);
        *self.index.cache.borrow_mut() = Some(Cached {
            tree: identity,
            data: data.clone(),
        });
        Ok(data)
    }

    async fn local(
        &self,
        snapshot: &Rc<ProvTree>,
        bounds: &Bounds,
        seq: u64,
        published_seq: Option<u64>,
        source: ViewSource,
    ) -> Result<ViewPage, Error> {
        let rows = self.rows(snapshot).await?;
        let start = rows.partition_point(|(k, _)| k < &bounds.lo);
        let end = rows.partition_point(|(k, _)| k < &bounds.hi);
        let offset = bounds
            .after
            .as_ref()
            .map_or(start, |after| rows.partition_point(|(k, _)| k <= after));
        let stop = offset.saturating_add(bounds.limit).min(end);
        Ok(ViewPage {
            rows: rows[offset..stop]
                .iter()
                .map(|(_, v)| decode_row(v))
                .collect::<Result<_, _>>()?,
            next: (stop < end).then(|| rows[stop - 1].0.clone()),
            total: rows.len() as u64,
            matching: (end - start) as u64,
            seq,
            published_seq,
            source,
            pages: 0,
        })
    }
}

/// The first `next` returns the initial result, later calls wait for invalidation.
/// Drop the handle to unsubscribe. A change stays due until `next` returns a
/// page for it, so a call can be cancelled, raced or retried without losing it.
pub struct ViewSubscription {
    view: View,
    query: ViewQuery,
    rx: mpsc::Receiver<()>,
    // Set by a received invalidation, cleared only by a delivered page.
    dirty: bool,
}

impl ViewSubscription {
    /// Await the current page or the next invalidation of this space.
    /// Dropping the future, for example on a timeout, is safe. After an error
    /// the next call retries at once instead of waiting for another change.
    pub async fn next(&mut self) -> Result<ViewPage, Error> {
        if !self.dirty {
            self.rx.next().await.ok_or(Error::NotFound)?;
            self.dirty = true;
        }
        // The query below covers everything signalled so far. A change during
        // the query leaves its own signal for the following call.
        while self.rx.try_recv().is_ok() {}
        let page = self.view.query(self.query.clone()).await?;
        self.dirty = false;
        Ok(page)
    }
}

fn decode_row(bytes: &[u8]) -> Result<ViewRow, Error> {
    from_slice(bytes).map_err(|_| Error::Protocol("Malformed published view row.".into()))
}

fn encode_row(row: ViewRow) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let key = row.entry_key()?;
    let value = row.to_cbor();
    if value.len() > MAX_VALUE {
        return Err(Error::InvalidArgument(
            "This view row exceeds the page value limit.".into(),
        ));
    }
    Ok((key, value))
}

/// Build once per provisional snapshot. Never walk mounts and never include
/// descendants of deleted folders. Resolve folder visibility once per parent
/// without doing a tree seek for each file in a large directory.
async fn build(def: &ViewDef, snapshot: &ProvTree) -> Result<Rows, Error> {
    let mut parents = HashMap::new();
    let mut entries = vec![];
    let mut after = None;
    loop {
        let page = snapshot.state.records(after, 512).await.map_err(terr)?;
        let done = page.len() < 512;
        for (id, r) in page {
            after = Some(id);
            if r.kind == kind::FOLDER
                && !r.deleted
                && r.moved_to.is_none()
                && let Some(parent) = r.parent
            {
                parents.insert(id, parent);
            }
            let parent = r.parent;
            if let Some(row) = def.row(id, r).transpose() {
                // A deleted ancestor also hides the descendant's projection
                // errors, for example a long metadata key in a trashed folder.
                let parent =
                    parent.ok_or_else(|| Error::Protocol("view node has no parent".into()))?;
                entries.push((parent, row.and_then(encode_row)));
            }
        }
        if done {
            break;
        }
    }
    let mut visible = HashMap::from([(ROOT, true)]);
    let mut out = Vec::with_capacity(entries.len());
    let mut chain = vec![];
    for (mut parent, entry) in entries {
        let include = loop {
            if let Some(&include) = visible.get(&parent) {
                break include;
            }
            let Some(&p) = parents.get(&parent) else {
                break false;
            };
            chain.push(parent);
            if chain.len() > parents.len() {
                return Err(Error::Protocol("Cycle in view ancestors.".into()));
            }
            parent = p;
        };
        for p in chain.drain(..) {
            visible.insert(p, include);
        }
        if include {
            out.push(entry?);
        }
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}
