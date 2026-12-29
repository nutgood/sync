//! Verified reads: point lookups, range cursors, counts and whole-tree prefetch (PT-3.9,
//! PT-3.10, PT-4.2, PT-8.6).

use core::cell::{Cell, RefCell};
use core::ops::{Bound, Range};
use std::collections::VecDeque;
use std::rc::Rc;

use futures::StreamExt;

use crate::cache::PageCache;
use crate::page::Page;
use crate::params::{MAX_LEVEL, Params, Root, TreeKeys};
use crate::seal::PageRef;
use crate::store::{LeafEdges, NoEdges, PageSink, PageStore, SealedPage};
use crate::verify::{Expect, VerifiedPage, check_context, verify_plaintext};
use crate::{ChunkId, ProllyError, StoreError, page, sealed_edges};

/// Children fetched per `get_pages` call by cursors and prefetch (PT-3.10).
pub const FETCH_BATCH: usize = 32;

/// `get_pages` calls in flight for one [`Reader::get_many`]. Together with [`FETCH_BATCH`]
/// this bounds the pages it holds that are not in the cache.
const LOOKUP_CALLS: usize = 4;

/// A verified page and where it sits: its exclusive lower bound and whether it is the
/// rightmost page of its level (needed for its children's PT-3.9 checks).
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub page: Rc<VerifiedPage>,
    pub lo: Option<Vec<u8>>,
    pub rightmost: bool,
}

impl Node {
    pub(crate) fn branch(&self) -> Result<&[page::BranchEntry], ProllyError> {
        match &self.page.page {
            Page::Branch { entries, .. } => Ok(entries),
            Page::Leaf(_) => Err(ProllyError::Integrity(self.page.id, "expected branch page")),
        }
    }

    /// PT-3.9 expectations for child `i` of this branch page.
    pub(crate) fn child_expect(&self, i: usize) -> Result<Expect<'_>, ProllyError> {
        let es = self.branch()?;
        let e = &es[i];
        Ok(Expect {
            hash: e.hash,
            level: self.page.level() - 1,
            count: e.count,
            key: Some(&e.key),
            lo: if i == 0 {
                self.lo.as_deref()
            } else {
                Some(&es[i - 1].key)
            },
            rightmost: self.rightmost && i + 1 == es.len(),
            root: false,
        })
    }

    pub(crate) fn child_ref(&self, i: usize) -> Result<&PageRef, ProllyError> {
        self.branch()?[i]
            .child
            .as_ref()
            .ok_or(ProllyError::Integrity(
                self.page.id,
                "branch entry without page ref",
            ))
    }

    fn child_node(&self, i: usize, page: Rc<VerifiedPage>) -> Result<Node, ProllyError> {
        let es = self.branch()?;
        Ok(Node {
            page,
            lo: if i == 0 {
                self.lo.clone()
            } else {
                Some(es[i - 1].key.clone())
            },
            rightmost: self.rightmost && i + 1 == es.len(),
        })
    }
}

/// Reads a tree from a [`PageStore`], verifying every page (PT-3.9) and caching verified
/// pages (PT-4.2). Interior mutability is `RefCell`; no borrow is held across an `.await`.
pub struct Reader<S: PageStore> {
    store: S,
    pub(crate) keys: TreeKeys,
    pub(crate) params: Params,
    cache: RefCell<PageCache>,
    root: Root,
    via: ChunkId,
    fetched_pages: Cell<u64>,
    fetched_bytes: Cell<u64>,
}

impl<S: PageStore> Reader<S> {
    /// A reader of the tree at `root`. `via` is the ID the root page is fetched through:
    /// the `CheckpointRoot` ID, or the root page's own ID for a locally built root (PT-4.1).
    pub fn new(
        store: S,
        keys: TreeKeys,
        params: Params,
        root: Root,
        via: ChunkId,
        cache: PageCache,
    ) -> Self {
        Reader {
            store,
            keys,
            params,
            cache: RefCell::new(cache),
            root,
            via,
            fetched_pages: Cell::new(0),
            fetched_bytes: Cell::new(0),
        }
    }

    /// A reader of the empty tree (one empty leaf page, held in memory).
    pub fn empty(store: S, keys: TreeKeys, params: Params, cache: PageCache) -> Self {
        let root = Root::empty(&keys);
        Self::new(store, keys, params, root, ChunkId([0; 32]), cache)
    }

    /// The root this reader reads.
    pub fn root(&self) -> &Root {
        &self.root
    }

    /// The ID the root page is fetched through.
    pub fn via(&self) -> &ChunkId {
        &self.via
    }

    /// The tree keys.
    pub fn keys(&self) -> &TreeKeys {
        &self.keys
    }

    /// The parameters.
    pub fn params(&self) -> &Params {
        &self.params
    }

    /// The page store.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Pages and ciphertext bytes fetched from the store by this reader so far.
    pub fn fetched(&self) -> (u64, u64) {
        (self.fetched_pages.get(), self.fetched_bytes.get())
    }

    /// Drops cached pages.
    pub fn clear_cache(&self) {
        self.cache.borrow_mut().clear();
    }

    fn pin(&self, level: u8) -> bool {
        u16::from(level) + 1 >= u16::from(self.root.level)
    }

    fn root_expect(&self) -> Expect<'static> {
        Expect {
            hash: self.root.hash,
            level: self.root.level,
            count: self.root.count,
            key: None,
            lo: None,
            rightmost: true,
            root: true,
        }
    }

    /// Fetches `ids` through `via`, checking the store returned one ciphertext per ID.
    async fn fetch(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, ProllyError> {
        let cts = self.store.get_pages(via, ids).await?;
        if cts.len() != ids.len() {
            return Err(StoreError::Transport(format!(
                "store returned {} pages for {} ids",
                cts.len(),
                ids.len()
            ))
            .into());
        }
        self.fetched_pages
            .set(self.fetched_pages.get() + cts.len() as u64);
        self.fetched_bytes
            .set(self.fetched_bytes.get() + cts.iter().map(|c| c.len() as u64).sum::<u64>());
        Ok(cts)
    }

    fn open_verify(
        &self,
        r: &PageRef,
        ct: &[u8],
        ex: &Expect<'_>,
    ) -> Result<VerifiedPage, ProllyError> {
        // Branch plaintext holds every child's CK (PT-2.4).
        let pt = zeroize::Zeroizing::new(r.open_in(self.store.plaintext_scope(), ct)?);
        verify_plaintext(&self.keys, &self.params, r.id, &pt, ex)
    }

    /// The verified root page (PT-3.9 with the root's expectations).
    pub(crate) async fn root_node(&self) -> Result<Node, ProllyError> {
        self.params.validate()?;
        if self.root.level > MAX_LEVEL {
            return Err(ProllyError::InvalidPage("root level above 63"));
        }
        let ex = self.root_expect();
        let page = match &self.root.page {
            None => {
                if self.root.level == 0
                    && self.root.count == 0
                    && self.root.hash == page::empty_hash(&self.keys)
                {
                    Rc::new(VerifiedPage::empty(&self.keys))
                } else {
                    return Err(ProllyError::Unsealed);
                }
            }
            Some(r) => {
                let hit = self.cache.borrow_mut().get(&r.id, &self.root.hash);
                match hit {
                    Some(p) => {
                        check_context(&p, &ex)?;
                        p
                    }
                    None => {
                        let cts = self.fetch(&self.via, &[r.id]).await?;
                        let vp = Rc::new(self.open_verify(r, &cts[0], &ex)?);
                        self.cache.borrow_mut().insert(vp.clone(), true);
                        vp
                    }
                }
            }
        };
        Ok(Node {
            page,
            lo: None,
            rightmost: true,
        })
    }

    /// Verified children `range` of branch node `parent`, cache hits first, misses in one
    /// `get_pages` call through the parent (PT-3.10, PT-4.3).
    pub(crate) async fn child_nodes(
        &self,
        parent: &Node,
        range: Range<usize>,
        use_cache: bool,
    ) -> Result<Vec<Node>, ProllyError> {
        let n = parent.branch()?.len();
        if range.start > range.end || range.end > n {
            return Err(ProllyError::Integrity(
                parent.page.id,
                "child index out of range",
            ));
        }
        self.children_at(parent, &range.collect::<Vec<_>>(), use_cache)
            .await
    }

    /// [`child_nodes`](Self::child_nodes) for any valid child indexes of `parent`.
    async fn children_at(
        &self,
        parent: &Node,
        idx: &[usize],
        use_cache: bool,
    ) -> Result<Vec<Node>, ProllyError> {
        let mut got: Vec<Option<Rc<VerifiedPage>>> = vec![None; idx.len()];
        let mut miss = Vec::new();
        for (slot, &i) in idx.iter().enumerate() {
            let r = parent.child_ref(i)?;
            let ex = parent.child_expect(i)?;
            let hit = if use_cache {
                self.cache.borrow_mut().get(&r.id, &ex.hash)
            } else {
                None
            };
            match hit {
                Some(p) => {
                    check_context(&p, &ex)?;
                    got[slot] = Some(p);
                }
                None => miss.push((slot, i)),
            }
        }
        if !miss.is_empty() {
            let ids: Vec<ChunkId> = miss
                .iter()
                .map(|&(_, i)| parent.child_ref(i).map(|r| r.id))
                .collect::<Result<_, _>>()?;
            let cts = self.fetch(&parent.page.id, &ids).await?;
            for (&(slot, i), ct) in miss.iter().zip(cts.iter()) {
                let ex = parent.child_expect(i)?;
                let vp = Rc::new(self.open_verify(parent.child_ref(i)?, ct, &ex)?);
                if use_cache {
                    let pin = self.pin(vp.level());
                    self.cache.borrow_mut().insert(vp.clone(), pin);
                }
                got[slot] = Some(vp);
            }
        }
        idx.iter()
            .zip(got)
            .map(|(&i, p)| {
                let p = p.ok_or(ProllyError::Integrity(parent.page.id, "missing child"))?;
                parent.child_node(i, p)
            })
            .collect()
    }

    /// One verified child.
    pub(crate) async fn child(&self, parent: &Node, i: usize) -> Result<Node, ProllyError> {
        let mut v = self.child_nodes(parent, i..i + 1, true).await?;
        v.pop()
            .ok_or(ProllyError::Integrity(parent.page.id, "missing child"))
    }

    /// `get(key)` (PT-3.10): descend taking the first entry with `entry.key >= key`.
    /// Reads `height` pages.
    pub async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, ProllyError> {
        let mut node = self.root_node().await?;
        loop {
            let i = match &node.page.page {
                Page::Leaf(es) => {
                    return Ok(es
                        .binary_search_by(|(k, _)| k.as_slice().cmp(key))
                        .ok()
                        .map(|i| es[i].1.clone()));
                }
                Page::Branch { entries, .. } => {
                    let i = entries.partition_point(|e| e.key.as_slice() < key);
                    if i == entries.len() {
                        return Ok(None);
                    }
                    i
                }
            };
            node = self.child(&node, i).await?;
        }
    }

    /// [`get`](Self::get) for many keys: their values in the order of `keys`, which may
    /// be unsorted and repeat. Reads each page on their paths once, level by level, with
    /// one `get_pages` call for up to 32 children of a parent and a few calls at a time.
    /// Like repeated `get`s, a failure reports the first unreadable page in key order and
    /// keeps the verified pages before it in the cache for a retry.
    pub async fn get_many<K: AsRef<[u8]>>(
        &self,
        keys: &[K],
    ) -> Result<Vec<Option<Vec<u8>>>, ProllyError> {
        let mut out = vec![None; keys.len()];
        if keys.is_empty() {
            return Ok(out);
        }
        let key = |at: usize| keys[at].as_ref();
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_unstable_by(|&a, &b| key(a).cmp(key(b)));
        let order = &order[..];
        // Values found in a leaf for the keys at `order[span]`.
        let find = |node: &Node, span: Range<usize>| -> Vec<(usize, Vec<u8>)> {
            let Page::Leaf(es) = &node.page.page else {
                return Vec::new();
            };
            order[span]
                .iter()
                .filter_map(|&at| {
                    let i = es
                        .binary_search_by(|(k, _)| k.as_slice().cmp(key(at)))
                        .ok()?;
                    Some((at, es[i].1.clone()))
                })
                .collect()
        };

        let root = self.root_node().await?;
        for (at, value) in find(&root, 0..order.len()) {
            out[at] = Some(value);
        }
        // Branch pages of one level, each with the keys below it.
        let mut level = Vec::new();
        if root.page.level() > 0 {
            level.push((root, 0..order.len()));
        }
        while !level.is_empty() {
            let mut calls = Vec::new();
            for (node, span) in level.drain(..) {
                let es = node.branch()?;
                let mut children: Vec<(usize, Range<usize>)> = Vec::new();
                let mut start = span.start;
                while start < span.end {
                    let i = es.partition_point(|e| e.key.as_slice() < key(order[start]));
                    let Some(e) = es.get(i) else {
                        // Above the last key of the tree.
                        break;
                    };
                    let below =
                        order[start..span.end].partition_point(|&at| key(at) <= e.key.as_slice());
                    children.push((i, start..start + below));
                    start += below;
                }
                for group in children.chunks(FETCH_BATCH) {
                    calls.push((node.clone(), group.to_vec()));
                }
            }
            let mut calls = futures::stream::iter(calls)
                .map(|(parent, group)| async move {
                    let idx: Vec<usize> = group.iter().map(|(i, _)| *i).collect();
                    let nodes = self.children_at(&parent, &idx, true).await?;
                    // Keep only the values of a leaf, so a large lookup does not hold
                    // every page it visits.
                    let (mut values, mut branches) = (Vec::new(), Vec::new());
                    for (node, (_, span)) in nodes.into_iter().zip(group) {
                        if node.page.level() > 0 {
                            branches.push((node, span));
                        } else {
                            values.extend(find(&node, span));
                        }
                    }
                    Ok::<_, ProllyError>((values, branches))
                })
                .buffered(LOOKUP_CALLS);
            while let Some(done) = calls.next().await {
                let (values, branches) = done?;
                for (at, value) in values {
                    out[at] = Some(value);
                }
                level.extend(branches);
            }
        }
        Ok(out)
    }

    /// A cursor over the entries in `(lo, hi)` in key order (PT-3.10).
    pub fn range<'a>(&'a self, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Cursor<'a, S> {
        Cursor {
            r: self,
            lo: lo.map(<[u8]>::to_vec),
            hi: hi.map(<[u8]>::to_vec),
            stack: Vec::new(),
            state: CursorState::Start,
            hint: u64::MAX,
            read: 0,
        }
    }

    /// Number of leaf keys `< key` (or `<= key` if `inclusive`), from branch counts.
    async fn rank(&self, key: &[u8], inclusive: bool) -> Result<u64, ProllyError> {
        let mut node = self.root_node().await?;
        let mut acc = 0u64;
        loop {
            let i = match &node.page.page {
                Page::Leaf(es) => {
                    let n = if inclusive {
                        es.partition_point(|(k, _)| k.as_slice() <= key)
                    } else {
                        es.partition_point(|(k, _)| k.as_slice() < key)
                    };
                    return Ok(acc + n as u64);
                }
                Page::Branch { entries, .. } => {
                    let i = entries.partition_point(|e| e.key.as_slice() < key);
                    acc += entries[..i].iter().map(|e| e.count).sum::<u64>();
                    if i == entries.len() {
                        return Ok(acc);
                    }
                    i
                }
            };
            node = self.child(&node, i).await?;
        }
    }

    /// Number of entries in `(lo, hi)` (PT-3.10), using branch counts: `O(height)` pages
    /// at each end of the range.
    pub async fn count(&self, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Result<u64, ProllyError> {
        let start = match lo {
            Bound::Unbounded => 0,
            Bound::Included(k) => self.rank(k, false).await?,
            Bound::Excluded(k) => self.rank(k, true).await?,
        };
        let end = match hi {
            Bound::Unbounded => self.root_node().await?.page.count,
            Bound::Included(k) => self.rank(k, true).await?,
            Bound::Excluded(k) => self.rank(k, false).await?,
        };
        Ok(end.saturating_sub(start))
    }

    /// Fetches and verifies every page once and hands the ciphertexts to `sink` (whole-tree
    /// clients, PT-8.6). Leaf edge lists are computed with [`NoEdges`]; use
    /// [`prefetch_all_with`](Self::prefetch_all_with) for real leaf edges. Returns the
    /// number of pages. Does not fill the cache.
    pub async fn prefetch_all(&self, sink: &impl PageSink) -> Result<u64, ProllyError> {
        self.prefetch_all_with(sink, &NoEdges).await
    }

    /// [`prefetch_all`](Self::prefetch_all) with a leaf edge hook (PT-3.8).
    pub async fn prefetch_all_with(
        &self,
        sink: &impl PageSink,
        edges: &dyn LeafEdges,
    ) -> Result<u64, ProllyError> {
        self.params.validate()?;
        let Some(rr) = &self.root.page else {
            // The in-memory empty tree has no stored page.
            self.root_node().await?;
            return Ok(0);
        };
        let cts = self.fetch(&self.via, &[rr.id]).await?;
        let ex = self.root_expect();
        let root = Rc::new(self.open_verify(rr, &cts[0], &ex)?);
        let mut total = 1u64;
        sink.put_pages(&[sealed_page(rr, &root, &cts[0], edges)])
            .await?;
        let mut stack = Vec::new();
        if root.level() > 0 {
            stack.push(Node {
                page: root,
                lo: None,
                rightmost: true,
            });
        }
        while let Some(node) = stack.pop() {
            let n = node.branch()?.len();
            let mut branches = Vec::new();
            let mut start = 0;
            while start < n {
                let end = (start + FETCH_BATCH).min(n);
                let ids: Vec<ChunkId> = (start..end)
                    .map(|i| node.child_ref(i).map(|r| r.id))
                    .collect::<Result<_, _>>()?;
                let cts = self.fetch(&node.page.id, &ids).await?;
                let mut out = Vec::with_capacity(cts.len());
                for (i, ct) in (start..end).zip(cts.iter()) {
                    let ex = node.child_expect(i)?;
                    let r = node.child_ref(i)?;
                    let vp = Rc::new(self.open_verify(r, ct, &ex)?);
                    out.push(sealed_page(r, &vp, ct, edges));
                    if vp.level() > 0 {
                        branches.push(node.child_node(i, vp)?);
                    }
                }
                total += out.len() as u64;
                sink.put_pages(&out).await?;
                start = end;
            }
            // Depth-first, left to right.
            stack.extend(branches.into_iter().rev());
        }
        Ok(total)
    }
}

fn sealed_page(r: &PageRef, vp: &VerifiedPage, ct: &[u8], hook: &dyn LeafEdges) -> SealedPage {
    let (edges, edges_hash) = sealed_edges(&vp.page, hook);
    SealedPage {
        r#ref: r.clone(),
        level: vp.level(),
        ciphertext: ct.to_vec(),
        edges,
        edges_hash,
    }
}

enum CursorState {
    Start,
    Running,
    Done,
}

struct Frame {
    node: Node,
    /// Next entry to visit.
    idx: usize,
    /// Prefetched children starting at `idx` (branch frames).
    ahead: VecDeque<Node>,
}

/// Range scan cursor (PT-3.10). Holds the path from the root to the current leaf; fetches
/// sibling child pages in batches of up to 32 through their parent.
pub struct Cursor<'a, S: PageStore> {
    r: &'a Reader<S>,
    lo: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
    stack: Vec<Frame>,
    state: CursorState,
    /// Entries the caller expects to consume.
    hint: u64,
    /// Entries returned so far.
    read: u64,
}

impl<S: PageStore> Cursor<'_, S> {
    /// Tune prefetch for a caller expecting to consume about this many entries.
    /// This never limits iteration. A merge can skip deleted rows and keep scanning.
    /// Past the hint, each fetch looks ahead by as many entries as were already read.
    pub fn with_read_hint(mut self, entries: usize) -> Self {
        self.hint = entries as u64;
        self
    }

    fn above_hi(&self, k: &[u8]) -> bool {
        match &self.hi {
            Bound::Unbounded => false,
            Bound::Included(h) => k > h.as_slice(),
            Bound::Excluded(h) => k >= h.as_slice(),
        }
    }

    /// Children `start..end` to fetch: up to 32, stopping after the first child whose
    /// subtree reaches past `hi`, or once they hold enough entries for the caller.
    fn window(&self, node: &Node, start: usize) -> Result<usize, ProllyError> {
        let es = node.branch()?;
        let mut end = start;
        // An exhausted hint was too low. Doubling keeps a long scan at a few requests
        // without fetching much more than it has already used.
        let mut needed = match self.hint.saturating_sub(self.read) {
            0 => self.read,
            left => left,
        };
        while end < es.len() && end < start + FETCH_BATCH {
            // Seeking can skip all but one entry of the first child. Later
            // children start at their first key, so their whole count applies.
            let count = if end == start { 1 } else { es[end].count };
            needed = needed.saturating_sub(count);
            end += 1;
            let past = match &self.hi {
                Bound::Unbounded => false,
                Bound::Included(h) | Bound::Excluded(h) => {
                    es[end - 1].key.as_slice() >= h.as_slice()
                }
            };
            if past || needed == 0 {
                break;
            }
        }
        Ok(end)
    }

    async fn fetch_window(&self, node: &Node, start: usize) -> Result<VecDeque<Node>, ProllyError> {
        let end = self.window(node, start)?;
        Ok(self.r.child_nodes(node, start..end, true).await?.into())
    }

    async fn seek(&mut self) -> Result<(), ProllyError> {
        let mut node = self.r.root_node().await?;
        loop {
            match &node.page.page {
                Page::Leaf(es) => {
                    let idx = match &self.lo {
                        Bound::Unbounded => 0,
                        Bound::Included(k) => es.partition_point(|(x, _)| x < k),
                        Bound::Excluded(k) => es.partition_point(|(x, _)| x <= k),
                    };
                    self.stack.push(Frame {
                        node,
                        idx,
                        ahead: VecDeque::new(),
                    });
                    return Ok(());
                }
                Page::Branch { entries, .. } => {
                    let i = match &self.lo {
                        Bound::Unbounded => 0,
                        Bound::Included(k) => entries.partition_point(|e| &e.key < k),
                        Bound::Excluded(k) => entries.partition_point(|e| &e.key <= k),
                    };
                    if i == entries.len() {
                        let idx = entries.len();
                        self.stack.push(Frame {
                            node,
                            idx,
                            ahead: VecDeque::new(),
                        });
                        return Ok(());
                    }
                    let mut ahead = self.fetch_window(&node, i).await?;
                    let child = ahead
                        .pop_front()
                        .ok_or(ProllyError::Integrity(node.page.id, "missing child"))?;
                    self.stack.push(Frame {
                        node,
                        idx: i + 1,
                        ahead,
                    });
                    node = child;
                }
            }
        }
    }

    /// The next `(key, value)` in range, or `None` at the end.
    pub async fn next(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>, ProllyError> {
        match self.state {
            CursorState::Done => return Ok(None),
            CursorState::Start => {
                // A failed or cancelled descent may have installed ancestor frames.
                self.stack.clear();
                self.seek().await?;
                self.state = CursorState::Running;
            }
            CursorState::Running => {}
        }
        loop {
            let Some(top) = self.stack.last_mut() else {
                self.state = CursorState::Done;
                return Ok(None);
            };
            let step = match &top.node.page.page {
                Page::Leaf(es) => {
                    if top.idx < es.len() {
                        let (k, v) = &es[top.idx];
                        top.idx += 1;
                        Some((k.clone(), v.clone()))
                    } else {
                        None
                    }
                }
                Page::Branch { .. } => None,
            };
            if let Some((k, v)) = step {
                if self.above_hi(&k) {
                    self.finish();
                    return Ok(None);
                }
                self.read += 1;
                return Ok(Some((k, v)));
            }
            // Leaf exhausted or a branch frame: advance.
            let (node, idx, n, prev_past_hi) = {
                let Some(top) = self.stack.last() else {
                    continue;
                };
                match &top.node.page.page {
                    Page::Leaf(_) => {
                        self.stack.pop();
                        continue;
                    }
                    Page::Branch { entries, .. } => {
                        let past = top.idx > 0
                            && top.idx <= entries.len()
                            && match &self.hi {
                                Bound::Unbounded => false,
                                Bound::Included(h) | Bound::Excluded(h) => {
                                    entries[top.idx - 1].key.as_slice() >= h.as_slice()
                                }
                            };
                        (top.node.clone(), top.idx, entries.len(), past)
                    }
                }
            };
            if idx >= n {
                self.stack.pop();
                continue;
            }
            if prev_past_hi {
                // Every key in child `idx` is above the previous entry key, which is >= hi.
                self.finish();
                return Ok(None);
            }
            let child = self.stack.last_mut().and_then(|top| top.ahead.pop_front());
            let child = match child {
                Some(c) => c,
                None => {
                    let mut ahead = self.fetch_window(&node, idx).await?;
                    let c = ahead
                        .pop_front()
                        .ok_or(ProllyError::Integrity(node.page.id, "missing child"))?;
                    if let Some(top) = self.stack.last_mut() {
                        top.ahead = ahead;
                    }
                    c
                }
            };
            if let Some(top) = self.stack.last_mut() {
                top.idx += 1;
            }
            self.stack.push(Frame {
                node: child,
                idx: 0,
                ahead: VecDeque::new(),
            });
        }
    }

    fn finish(&mut self) {
        self.stack.clear();
        self.state = CursorState::Done;
    }
}
