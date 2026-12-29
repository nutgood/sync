//! Tree state: a verified base tree plus an overlay of the log tail (PT-8.6), reads
//! (PT-7.9), the state hash (PT-3.6) and checkpoints (PT-8.3).

use core::cell::{Cell, RefCell};
use core::ops::Bound;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use fsync_crypto::secret::DedupKey;
use fsync_prolly::{
    DEFAULT_BUDGET_NATIVE, DEFAULT_BUDGET_SMALL, PageCache, PageHash, PageSealer, PageSink,
    PageStore, Params, ProllyError, Reader, Root, SealedPage, TreeKeys,
};

use crate::keys::{self, Key};
use crate::{
    ChunkingCache, LeafSnapshotEdges, NodeId, NodeRecord, OpPos, PARAMS_V1, ROOT, TreeError, kind,
};

/// Every key changed since the base, with its new value (`None` = deleted) (PT-8.6).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overlay(pub BTreeMap<Vec<u8>, Option<Vec<u8>>>);

impl Overlay {
    fn require_sealed_journal(&self) -> Result<(), TreeError> {
        if self
            .0
            .range(crate::journal::PROVISIONAL.to_vec()..crate::journal::PREFIX.to_vec())
            .any(|(_, value)| value.is_some())
        {
            return Err(TreeError::Integrity("unsealed application journal"));
        }
        Ok(())
    }
}

/// Persisted parts of a [`TreeState`] besides its base reader (client.md C-11.2), for
/// [`TreeState::from_parts`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StateParts {
    /// The position the base covers ([`TreeState::base_pos`]): `(S, u32::MAX)` for a
    /// checkpoint at `S`, `None` for the empty tree. Ops at or before it are refused.
    pub base_pos: Option<OpPos>,
    /// The overlay of every key changed since the base.
    pub overlay: Overlay,
    /// The last applied position ([`TreeState::last_applied`]).
    pub last: Option<OpPos>,
    /// Documents carried across local rebases ([`TreeState::pending_documents`]).
    pub pending_documents: BTreeSet<NodeId>,
}

/// Result of [`TreeState::seal_checkpoint`]: the new root (with its `PageRef`) and the newly
/// sealed pages, children before parents (PT-3.11, PT-4.4).
#[derive(Clone, Debug)]
pub struct CheckpointPages {
    /// The new root: `hash` is the state hash, `page` the root page's reference.
    pub root: Root,
    /// New pages to upload (with their edge lists, PT-3.8).
    pub pages: Vec<SealedPage>,
}

/// The default page cache budget of this target (PT-4.2).
fn default_budget() -> usize {
    if cfg!(target_arch = "wasm32") {
        DEFAULT_BUDGET_SMALL
    } else {
        DEFAULT_BUDGET_NATIVE
    }
}

/// The reducer state of one space (PT-8.6): a base [`Reader`] (a checkpoint's tree, or the
/// empty tree for a space without checkpoint) and an overlay of every key changed since.
/// Reads check the overlay first; range scans merge it with the base. `apply` takes
/// `&mut self`; one task applies ops per space (PT-9.2).
pub struct TreeState<S: PageStore> {
    pub(crate) base: Rc<Reader<S>>,
    pub(crate) overlay: Overlay,
    dirty: BTreeSet<Vec<u8>>,
    pub(crate) last: Option<OpPos>,
    /// Ops at or before this position are in the base (from a checkpoint at `seq`).
    pub(crate) floor: Option<OpPos>,
    /// Documents that were not truncation-safe when a rebase dropped them from the overlay
    /// (PT-8.4 across local materializations); re-read by `unsafe_documents`.
    pending: BTreeSet<NodeId>,
    /// Whether the base passed the PT-5.1 reserved-prefix check (`check_base`).
    base_checked: Cell<bool>,
    hash_memo: RefCell<Option<PageHash>>,
    cache_budget: usize,
}

impl<S: PageStore> core::fmt::Debug for TreeState<S> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TreeState")
            .field("base", self.base.root())
            .field("overlay_keys", &self.overlay.0.len())
            .field("last", &self.last)
            .finish_non_exhaustive()
    }
}

impl<S: PageStore> TreeState<S> {
    /// The initial state of a space with no checkpoint (PT-5.4): the only entry is
    /// `0x01 ‖ 0^16 → {2: 0}`. Held as an overlay on the empty tree, so its key is also in
    /// [`take_dirty`](Self::take_dirty).
    pub fn initial(store: S, keys: TreeKeys, cache: PageCache) -> Self {
        Self::initial_with_params(store, keys, PARAMS_V1, cache)
    }

    /// [`initial`](Self::initial) with other Prolly parameters. Tree format 1 uses
    /// `PARAMS_V1`; other values are for tests and benchmarks only.
    pub fn initial_with_params(store: S, keys: TreeKeys, params: Params, cache: PageCache) -> Self {
        let mut s = Self::new(
            Reader::empty(store, keys, params, cache),
            Overlay::default(),
        );
        let mut w = BTreeMap::new();
        w.insert(
            keys::node_key(ROOT).to_vec(),
            Some(NodeRecord::root().encode()),
        );
        s.commit(w);
        s
    }

    fn new(reader: Reader<S>, overlay: Overlay) -> Self {
        let checked = reader.root().is_empty();
        TreeState {
            base: Rc::new(reader),
            overlay,
            dirty: BTreeSet::new(),
            last: None,
            floor: None,
            pending: BTreeSet::new(),
            base_checked: Cell::new(checked),
            hash_memo: RefCell::new(None),
            cache_budget: default_budget(),
        }
    }

    /// The state of a checkpoint at `seq` (PT-8.6): `reader` reads its tree (built on the
    /// opened `CheckpointRoot`, via = its `manifest_id`). Only ops with `seq` above the
    /// checkpoint's can be applied.
    pub fn from_checkpoint(reader: Reader<S>, seq: u64) -> Self {
        let mut s = Self::new(reader, Overlay::default());
        s.floor = Some(OpPos { seq, idx: u32::MAX });
        s
    }

    /// Reload of a persisted state (client.md C-11.2): the base reader and the persisted
    /// [`StateParts`]. `parts.base_pos` MUST be the base's position (`(S, u32::MAX)` for a
    /// checkpoint at `S`, [`base_pos`](Self::base_pos) after a rebase), or ops already in
    /// the base would be applied again. [`TreeError::Order`] if `last` is before `base_pos`.
    pub fn from_parts(reader: Reader<S>, parts: StateParts) -> Result<Self, TreeError> {
        parts.overlay.require_sealed_journal()?;
        if let (Some(b), Some(l)) = (parts.base_pos, parts.last)
            && l < b
        {
            return Err(TreeError::Order);
        }
        let mut s = Self::new(reader, parts.overlay);
        s.floor = parts.base_pos;
        s.last = parts.last;
        s.pending = parts.pending_documents;
        Ok(s)
    }

    /// A copy sharing the base reader (and its page cache), with a copied overlay: a
    /// provisional layer (client.md C-11.2). The copy has an empty dirty set.
    pub fn fork(&self) -> Self {
        TreeState {
            base: self.base.clone(),
            overlay: self.overlay.clone(),
            dirty: BTreeSet::new(),
            last: self.last,
            floor: self.floor,
            pending: self.pending.clone(),
            base_checked: Cell::new(self.base_checked.get()),
            hash_memo: RefCell::new(*self.hash_memo.borrow()),
            cache_budget: self.cache_budget,
        }
    }

    /// Fork the current in-memory view onto a different page store and a
    /// fresh cache. The base, keys and overlay stay the same. This lets an
    /// offline reader collect the exact pages it will need after a restart.
    /// A provisional overlay stays provisional. It still cannot be sealed
    /// into a checkpoint or restored by [Self::from_parts].
    pub fn fork_with_store<P: PageStore>(&self, store: P, cache: PageCache) -> TreeState<P> {
        let reader = Reader::new(
            store,
            self.base.keys().clone(),
            *self.base.params(),
            self.base.root().clone(),
            *self.base.via(),
            cache,
        );
        let mut copy = TreeState::new(reader, self.overlay.clone());
        copy.floor = self.floor;
        copy.last = self.last;
        copy.pending = self.pending.clone();
        copy.cache_budget = self.cache_budget;
        copy
    }

    /// Page cache budget for readers created by [`checkpoint_to`](Self::checkpoint_to) and
    /// [`materialize_to`](Self::materialize_to)
    /// (default 64 MiB native, 16 MiB wasm, PT-4.2).
    pub fn set_cache_budget(&mut self, bytes: usize) {
        self.cache_budget = bytes;
    }

    /// The base reader.
    pub fn reader(&self) -> &Reader<S> {
        &self.base
    }

    /// The overlay (PT-8.6).
    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    /// Keys changed (put or deleted in the overlay) since the previous call, with their
    /// current overlay value, in key order; clears the dirty set. For incremental persistence
    /// of the overlay (client.md C-11.2). A rebase and the constructors reset it (except
    /// [`initial`](Self::initial), whose ROOT entry is dirty).
    pub fn take_dirty(&mut self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let d = core::mem::take(&mut self.dirty);
        d.into_iter()
            .map(|k| {
                let v = self.overlay.0.get(&k).cloned().flatten();
                (k, v)
            })
            .collect()
    }

    /// Position of the last applied op (`None` if none since construction).
    pub fn last_applied(&self) -> Option<OpPos> {
        self.last
    }

    /// The position the base covers: ops at or before it are refused ([`TreeError::Order`]).
    /// `(S, u32::MAX)` after [`from_checkpoint`](Self::from_checkpoint) at `S`; the last
    /// applied position after a rebase; `None` for the initial state. Persist it with the
    /// base ([`StateParts::base_pos`]).
    pub fn base_pos(&self) -> Option<OpPos> {
        self.floor
    }

    /// Documents that were not truncation-safe when a rebase cleared them from the overlay
    /// (PT-8.4). [`unsafe_documents`](Self::unsafe_documents) re-reads them; persist them
    /// with the base ([`StateParts::pending_documents`]). Empty unless the state was
    /// materialized locally with unsafe documents.
    pub fn pending_documents(&self) -> &BTreeSet<NodeId> {
        &self.pending
    }

    /// PT-5.1: a tree whose keys use a reserved prefix (`0x00` or after application streams), or whose
    /// first key is not ROOT's record, is [`TreeError::Integrity`]. All keys are sorted, so
    /// checking both ends of the base covers every key: one descent at each end, once per
    /// base. Run before anything that hashes, folds into or re-seals the base.
    pub(crate) async fn check_base(&self) -> Result<(), TreeError> {
        if self.base_checked.get() {
            return Ok(());
        }
        let first = self
            .base
            .range(Bound::Unbounded, Bound::Unbounded)
            .with_read_hint(1)
            .next()
            .await?;
        match first {
            None => {}
            Some((k, _)) if k.as_slice() == keys::node_key(ROOT).as_slice() => {}
            Some(_) => {
                return Err(TreeError::Integrity(
                    "reserved key prefix or no ROOT record",
                ));
            }
        }
        let hi = [keys::LISTING_PREFIX + 1];
        let past = self
            .base
            .range(Bound::Included(&hi[..]), Bound::Unbounded)
            .with_read_hint(1)
            .next()
            .await?;
        if let Some((key, _)) = past {
            // Do not charge ordinary file spaces an additional page lookup.
            if !key.starts_with(&crate::journal::PREFIX) {
                return Err(TreeError::Integrity("unsupported application journal"));
            }
            crate::journal::parse_key(&key)?;
            if self
                .base
                .range(Bound::Included(&[3, 3]), Bound::Unbounded)
                .with_read_hint(1)
                .next()
                .await?
                .is_some()
            {
                return Err(TreeError::Integrity("reserved key prefix"));
            }
        }
        self.base_checked.set(true);
        Ok(())
    }

    /// Applies buffered writes of one op to the overlay.
    pub(crate) fn commit(&mut self, writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
        if writes.is_empty() {
            return;
        }
        for (k, v) in writes {
            self.dirty.insert(k.clone());
            self.overlay.0.insert(k, v);
        }
        *self.hash_memo.borrow_mut() = None;
    }

    // ------------------------------------------------------------------ reads

    /// Value of `key`: overlay first, then the base tree.
    pub(crate) async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, TreeError> {
        if let Some(v) = self.overlay.0.get(key) {
            return Ok(v.clone());
        }
        Ok(self.base.get(key).await?)
    }

    /// `record(id)` (PT-7.9): node-map lookup, strictly decoded and checked (PT-5.3).
    pub async fn record(&self, id: NodeId) -> Result<Option<NodeRecord>, TreeError> {
        match self.get(&keys::node_key(id)).await? {
            None => Ok(None),
            Some(b) => {
                let r = NodeRecord::decode(&b)?;
                r.check_for(id)?;
                Ok(Some(r))
            }
        }
    }

    /// [`record`](Self::record) for many nodes, in the order of `ids`. Cold records are
    /// read together ([`Reader::get_many`]). The result holds every record, so callers
    /// split long lists.
    pub async fn records_by_id(
        &self,
        ids: &[NodeId],
    ) -> Result<Vec<Option<NodeRecord>>, TreeError> {
        let keys: Vec<_> = ids.iter().map(|id| keys::node_key(*id)).collect();
        let base: Vec<_> = keys
            .iter()
            .filter(|k| !self.overlay.0.contains_key(k.as_slice()))
            .collect();
        let mut base = self.base.get_many(&base).await?.into_iter();
        ids.iter()
            .zip(&keys)
            .map(|(id, key)| {
                let value = match self.overlay.0.get(key.as_slice()) {
                    Some(v) => v.clone(),
                    None => base.next().flatten(),
                };
                let Some(value) = value else {
                    return Ok(None);
                };
                let record = NodeRecord::decode(&value)?;
                record.check_for(*id)?;
                Ok(Some(record))
            })
            .collect()
    }

    /// A page of the node map in ID order (spec 7.1), including ROOT, deleted and
    /// moved-out records. Used for local views such as trash where the listing map
    /// intentionally has no entry. The cursor excludes the last returned ID.
    pub async fn records(
        &self,
        after: Option<NodeId>,
        limit: usize,
    ) -> Result<Vec<(NodeId, NodeRecord)>, TreeError> {
        let start = match after {
            None => Bound::Included(vec![keys::NODE_PREFIX]),
            Some(id) => Bound::Excluded(keys::node_key(id).to_vec()),
        };
        self.scan(start, Bound::Excluded(vec![keys::LISTING_PREFIX]), limit)
            .await?
            .into_iter()
            .map(|(k, v)| {
                let Key::Node(id) = keys::parse(&k)? else {
                    return Err(TreeError::Integrity("node map key"));
                };
                let record = NodeRecord::decode(&v)?;
                record.check_for(id)?;
                Ok((id, record))
            })
            .collect()
    }

    /// Entries in `(lo, hi)`, overlay merged over the base, at most `limit`.
    pub(crate) async fn scan(
        &self,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, TreeError> {
        let mut out = Vec::new();
        if limit == 0 || empty_range(&lo, &hi) {
            return Ok(out);
        }
        let mut cur = self
            .base
            .range(as_slice(&lo), as_slice(&hi))
            .with_read_hint(limit);
        let mut ov = self.overlay.0.range((lo.clone(), hi.clone())).peekable();
        let mut b = cur.next().await?;
        while out.len() < limit {
            match (b.take(), ov.peek()) {
                (None, None) => break,
                (Some(be), None) => {
                    out.push(be);
                    if out.len() < limit {
                        b = cur.next().await?;
                    }
                }
                (Some(be), Some((ok, _))) if be.0.as_slice() < ok.as_slice() => {
                    out.push(be);
                    if out.len() < limit {
                        b = cur.next().await?;
                    }
                }
                (be, Some(&(ok, ov_v))) => {
                    let same = be.as_ref().is_some_and(|x| x.0 == *ok);
                    if let Some(v) = ov_v {
                        out.push((ok.clone(), v.clone()));
                    }
                    ov.next();
                    b = if same && out.len() < limit {
                        cur.next().await?
                    } else {
                        be
                    };
                }
            }
        }
        Ok(out)
    }

    /// `children(parent, after, limit)` (PT-7.9): listing range over `0x02 ‖ parent`,
    /// `(name, node_id)` in key order (name bytes, then `node_id`), starting after `after`.
    /// Only nodes that are not deleted and not moved out are listed (PT-5.1).
    pub async fn children(
        &self,
        parent: NodeId,
        after: Option<(&str, NodeId)>,
        limit: usize,
    ) -> Result<Vec<(String, NodeId)>, TreeError> {
        let prefix = keys::listing_prefix(parent);
        let lo = match after {
            None => Bound::Included(prefix.to_vec()),
            Some((name, id)) => Bound::Excluded(keys::listing_key(parent, name, id)),
        };
        let hi = keys::prefix_end(&prefix);
        let es = self.scan(lo, hi, limit).await?;
        es.into_iter()
            .map(|(k, v)| match keys::parse(&k)? {
                Key::Listing {
                    parent: p,
                    name,
                    id,
                } if p == parent && v.is_empty() => Ok((name, id)),
                _ => Err(TreeError::Integrity("listing entry")),
            })
            .collect()
    }

    /// `count_children(parent)` (PT-7.9): base count from branch counts (PT-3.10) adjusted
    /// by the overlay entries in the range.
    pub async fn count_children(&self, parent: NodeId) -> Result<u64, TreeError> {
        let prefix = keys::listing_prefix(parent);
        let lo = Bound::Included(prefix.to_vec());
        let hi = keys::prefix_end(&prefix);
        let mut n = self.base.count(as_slice(&lo), as_slice(&hi)).await?;
        for (k, v) in self.overlay.0.range((lo, hi)) {
            let in_base = self.base.get(k).await?.is_some();
            match (in_base, v.is_some()) {
                (false, true) => n += 1,
                (true, false) => {
                    n = n
                        .checked_sub(1)
                        .ok_or(TreeError::Integrity("listing count"))?
                }
                _ => {}
            }
        }
        Ok(n)
    }

    /// The first listed child of `parent` named `name` (lowest `node_id`, spec 7.1).
    pub async fn lookup(&self, parent: NodeId, name: &str) -> Result<Option<NodeId>, TreeError> {
        if !keys::valid_name(name) {
            return Ok(None);
        }
        let p = keys::name_prefix(parent, name);
        let hi = keys::prefix_end(&p);
        let es = self.scan(Bound::Included(p), hi, 1).await?;
        match es.first() {
            None => Ok(None),
            Some((k, _)) => match keys::parse(k)? {
                Key::Listing { id, .. } => Ok(Some(id)),
                _ => Err(TreeError::Integrity("listing entry")),
            },
        }
    }

    /// `resolve(path)` (PT-7.9): from ROOT, for each component the first listed child with
    /// that name (lowest `node_id` among same-named siblings). Stops at a mount node and
    /// returns it (the client continues in the child space). `None` if a component is
    /// missing or invalid.
    pub async fn resolve(&self, path: &[&str]) -> Result<Option<NodeId>, TreeError> {
        let mut cur = ROOT;
        for (i, name) in path.iter().enumerate() {
            match self.lookup(cur, name).await? {
                None => return Ok(None),
                Some(id) => cur = id,
            }
            if i + 1 < path.len() {
                let r = self
                    .record(cur)
                    .await?
                    .ok_or(TreeError::Integrity("listed node without record"))?;
                if r.kind == kind::MOUNT {
                    return Ok(Some(cur));
                }
            }
        }
        Ok(Some(cur))
    }

    /// `ancestors(id)` (PT-7.9): parents from `id`'s parent up to ROOT (inclusive), one
    /// node-map read per level. `None` if `id` is unknown. A cycle or a missing ancestor is
    /// [`TreeError::Integrity`].
    pub async fn ancestors(&self, id: NodeId) -> Result<Option<Vec<NodeId>>, TreeError> {
        Ok(self
            .walk(id)
            .await?
            .map(|v| v.into_iter().map(|(a, _)| a).collect()))
    }

    /// Records from `id` up to ROOT: `[(id, rec), (parent, rec), ..., (ROOT, rec)]`
    /// without the first element; `None` if `id` is unknown.
    async fn walk(&self, id: NodeId) -> Result<Option<Vec<(NodeId, NodeRecord)>>, TreeError> {
        let Some(mut r) = self.record(id).await? else {
            return Ok(None);
        };
        let mut seen = HashSet::new();
        seen.insert(id);
        let mut out = Vec::new();
        while let Some(p) = r.parent {
            if !seen.insert(p) {
                return Err(TreeError::Integrity("cycle in parent chain"));
            }
            r = self
                .record(p)
                .await?
                .ok_or(TreeError::Integrity("missing ancestor record"))?;
            out.push((p, r.clone()));
        }
        Ok(Some(out))
    }

    /// `path(id)` (PT-7.9): names from ROOT down to `id`; empty for ROOT. `None` if `id` is
    /// unknown or effectively deleted (it or an ancestor is deleted or moved out).
    pub async fn path(&self, id: NodeId) -> Result<Option<Vec<String>>, TreeError> {
        let Some(r) = self.record(id).await? else {
            return Ok(None);
        };
        if r.deleted || r.moved_to.is_some() {
            return Ok(None);
        }
        let Some(chain) = self.walk(id).await? else {
            return Ok(None);
        };
        let mut names = Vec::with_capacity(chain.len() + 1);
        if let Some(n) = r.name {
            names.push(n);
        }
        for (_, a) in chain {
            if a.deleted || a.moved_to.is_some() {
                return Ok(None);
            }
            if let Some(n) = a.name {
                names.push(n);
            }
        }
        names.reverse();
        Ok(Some(names))
    }

    // ------------------------------------------------------------------ hashing, checkpoints

    /// The canonical root hash of the current state (PT-3.6): PT-3.11 over the base with the
    /// overlay as mutations, hash-only (no sealing). Memoized until the next change.
    pub async fn state_hash(&self) -> Result<PageHash, TreeError> {
        if let Some(h) = *self.hash_memo.borrow() {
            return Ok(h);
        }
        self.check_base().await?;
        let u = fsync_prolly::apply(&self.base, &self.overlay.0).await?;
        *self.hash_memo.borrow_mut() = Some(u.root.hash);
        Ok(u.root.hash)
    }

    /// PT-8.3 step 2 (checkpointer): runs PT-3.11 with the overlay as mutations and seals
    /// the new pages under `dk`'s cached `SpaceChunking` (PT-2.2, PT-3.7), copying the
    /// `PageRef`s of unchanged children. The state is not changed: once the pages are
    /// stored and the checkpoint entry is verified, the caller rebases with
    /// [`rebase`](Self::rebase) on a reader of the published `CheckpointRoot`
    /// (client.md C-12.2 step 7). [`TreeError::Usage`] if
    /// [`unsafe_documents`](Self::unsafe_documents) is not empty (PT-8.4: a checkpointer
    /// MUST NOT sign such a checkpoint).
    pub async fn seal_checkpoint(
        &self,
        chunking: &mut ChunkingCache,
        dk: &DedupKey,
    ) -> Result<CheckpointPages, TreeError> {
        let sc = chunking.get(dk);
        self.seal_checkpoint_with(&*sc).await
    }

    /// Seal a truncation-safe checkpoint using a deployment-specific page
    /// sealer. The v1 page layout, boundaries, state hashes and edges are
    /// determined before any physical representation is selected.
    pub async fn seal_checkpoint_with(
        &self,
        sealer: &dyn PageSealer,
    ) -> Result<CheckpointPages, TreeError> {
        self.require_truncation_safe().await?;
        self.seal_overlay(sealer).await
    }

    /// [`seal_checkpoint`](Self::seal_checkpoint), then stores the new pages in `sink` and
    /// rebases onto them (read through the root page's own ID, PT-4.1). The state's store
    /// MUST read what `sink` stored (e.g. the same local replica).
    pub async fn checkpoint_to(
        &mut self,
        chunking: &mut ChunkingCache,
        dk: &DedupKey,
        sink: &impl PageSink,
    ) -> Result<CheckpointPages, TreeError>
    where
        S: Clone,
    {
        self.require_truncation_safe().await?;
        self.materialize_to(chunking, dk, sink).await
    }

    /// Local materialization (PT-8.6): like [`checkpoint_to`](Self::checkpoint_to) but
    /// allowed with unsafe documents, which are kept in
    /// [`pending_documents`](Self::pending_documents) so that
    /// [`unsafe_documents`](Self::unsafe_documents) still reports them after the overlay is
    /// cleared (PT-8.4). The resulting root is never a checkpoint by itself.
    pub async fn materialize_to(
        &mut self,
        chunking: &mut ChunkingCache,
        dk: &DedupKey,
        sink: &impl PageSink,
    ) -> Result<CheckpointPages, TreeError>
    where
        S: Clone,
    {
        let sc = chunking.get(dk);
        let cp = self.seal_overlay(&*sc).await?;
        sink.put_pages(&cp.pages).await.map_err(ProllyError::from)?;
        let via = cp
            .root
            .page
            .as_ref()
            .map(|r| r.id)
            .ok_or(ProllyError::Unsealed)?;
        let reader = Reader::new(
            self.base.store().clone(),
            self.base.keys().clone(),
            *self.base.params(),
            cp.root.clone(),
            via,
            PageCache::new(self.cache_budget),
        );
        self.rebase(reader).await?;
        Ok(cp)
    }

    async fn require_truncation_safe(&self) -> Result<(), TreeError> {
        if self.unsafe_documents().await?.is_empty() {
            Ok(())
        } else {
            Err(TreeError::Usage("document not truncation-safe"))
        }
    }

    async fn seal_overlay(&self, sealer: &dyn PageSealer) -> Result<CheckpointPages, TreeError> {
        self.check_base().await?;
        // Never persist provisional plaintext, including a pre-release
        // journal restored from the local overlay of an older client.
        self.overlay.require_sealed_journal()?;
        let u = fsync_prolly::apply(&self.base, &self.overlay.0).await?;
        let (root, pages) = fsync_prolly::seal(u, sealer, &LeafSnapshotEdges)?;
        *self.hash_memo.borrow_mut() = Some(root.hash);
        Ok(CheckpointPages { root, pages })
    }

    /// Rebase (PT-8.3 step 5, PT-8.6): `reader` (e.g. [`CheckpointRoot::reader`] of the
    /// checkpoint just published, via = its `manifest_id`) becomes the base and the overlay
    /// is cleared. `reader`'s tree MUST be the current state: its root hash must equal
    /// [`state_hash`](Self::state_hash), else [`TreeError::Usage`] and nothing changes.
    /// Documents that are not truncation-safe move to
    /// [`pending_documents`](Self::pending_documents); the base position becomes the last
    /// applied one.
    ///
    /// [`CheckpointRoot::reader`]: crate::checkpoint::CheckpointRoot::reader
    pub async fn rebase(&mut self, reader: Reader<S>) -> Result<(), TreeError> {
        let hash = self.state_hash().await?;
        if reader.root().hash != hash {
            return Err(TreeError::Usage("rebase onto a different state"));
        }
        let pending: BTreeSet<NodeId> = self.unsafe_documents().await?.into_iter().collect();
        self.base = Rc::new(reader);
        // Same hash as the checked state: same keys (PT-3.6).
        self.base_checked.set(true);
        self.overlay.0.clear();
        self.dirty.clear();
        self.pending = pending;
        self.floor = self.floor.max(self.last);
        *self.hash_memo.borrow_mut() = Some(hash);
        Ok(())
    }

    /// PT-8.4: documents changed since the base (overlay) or carried in
    /// [`pending_documents`](Self::pending_documents) that are not truncation-safe: they have
    /// a `DocState` and no `Snapshot` with `at_seq >= DocState.last.seq`. Sorted by ID.
    pub async fn unsafe_documents(&self) -> Result<Vec<NodeId>, TreeError> {
        let mut out = BTreeSet::new();
        for (k, v) in &self.overlay.0 {
            let Some(v) = v else { continue };
            if let Key::Node(id) = keys::parse(k)? {
                let r = NodeRecord::decode(v)?;
                r.check_for(id)?;
                if !truncation_safe(&r) {
                    out.insert(id);
                }
            }
        }
        for id in &self.pending {
            if self.overlay.0.contains_key(keys::node_key(*id).as_slice()) {
                continue;
            }
            if let Some(r) = self.record(*id).await?
                && !truncation_safe(&r)
            {
                out.insert(*id);
            }
        }
        Ok(out.into_iter().collect())
    }
}

/// PT-8.4: no `DocState`, or a `Snapshot` with `at_seq >= DocState.last.seq`.
fn truncation_safe(r: &NodeRecord) -> bool {
    r.doc
        .as_ref()
        .is_none_or(|d| d.snapshot.as_ref().is_some_and(|s| s.at_seq >= d.last.seq))
}

fn as_slice(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Whether `(lo, hi)` is empty (also guards `BTreeMap::range` against inverted bounds).
fn empty_range(lo: &Bound<Vec<u8>>, hi: &Bound<Vec<u8>>) -> bool {
    let (l, l_inc) = match lo {
        Bound::Unbounded => return false,
        Bound::Included(v) => (v, true),
        Bound::Excluded(v) => (v, false),
    };
    let (h, h_inc) = match hi {
        Bound::Unbounded => return false,
        Bound::Included(v) => (v, true),
        Bound::Excluded(v) => (v, false),
    };
    l > h || (l == h && !(l_inc && h_inc))
}
