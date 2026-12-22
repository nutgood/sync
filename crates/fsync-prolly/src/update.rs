//! Incremental update (PT-3.11) and sealing of its new pages (PT-3.7).

use std::collections::{BTreeMap, HashMap};
use std::iter::Peekable;
use std::rc::Rc;

use crate::chunker::{ChildRef, Closed, Ent, LevelChunker};
use crate::page::{Page, check_key, check_kv};
use crate::params::{MAX_LEVEL, PageHash, Params, Root, TreeKeys};
use crate::reader::{Node, Reader};
use crate::seal::{PageRef, PageSealer};
use crate::store::{LeafEdges, PageStore, SealedPage};
use crate::verify::{VerifiedPage, check_context};
use crate::{ChunkId, ProllyError, sealed_edges};

/// A sorted mutation set: `Some(value)` puts, `None` deletes (PT-3.11).
pub type Mutations = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// How a new branch page reaches a child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Child {
    /// An unchanged page of the old tree: its `PageRef` MUST be copied (PT-3.7).
    Old(PageRef),
    /// `Update::new_pages[i]`.
    New(usize),
}

/// A page created by [`apply`], not yet sealed.
#[derive(Clone, Debug)]
pub struct NewPage {
    /// Page level.
    pub level: u8,
    /// The page. Branch entries carry `Some(ref)` for old children and `None` for new ones.
    pub page: Page,
    /// Its page hash (PT-3.6).
    pub hash: PageHash,
    /// One per branch entry, same order; empty for leaves.
    pub children: Vec<Child>,
}

/// Result of [`apply`]: the new root and the new pages, children before parents.
/// `root.page` is `None` exactly when the root is `new_pages.last()`.
#[derive(Clone, Debug)]
pub struct Update {
    /// The new root (hash = new state hash).
    pub root: Root,
    /// New pages, children before parents.
    pub new_pages: Vec<NewPage>,
}

/// Where a page of the old tree sits: its parent and its index there.
struct EntryLoc {
    parent: Node,
    idx: usize,
}

impl EntryLoc {
    fn entry(&self) -> Result<&crate::page::BranchEntry, ProllyError> {
        Ok(&self.parent.branch()?[self.idx])
    }
    fn rightmost(&self) -> Result<bool, ProllyError> {
        Ok(self.parent.rightmost && self.idx + 1 == self.parent.branch()?.len())
    }
}

/// An old page replaced by a run, as its parent described it.
struct OldEntry {
    key: Vec<u8>,
    hash: PageHash,
    child: Option<PageRef>,
}

type MutIter = Peekable<std::collections::btree_map::IntoIter<Vec<u8>, Option<Ent>>>;

struct Updater<'r, S: PageStore> {
    r: &'r Reader<S>,
    keys: &'r TreeKeys,
    params: Params,
    root: Node,
    /// Pages read during this update (memory is O(pages touched), PT-3.15).
    memo: HashMap<ChunkId, Rc<VerifiedPage>>,
    new_pages: Vec<NewPage>,
}

impl<S: PageStore> Updater<'_, S> {
    async fn child(&mut self, parent: &Node, i: usize) -> Result<Node, ProllyError> {
        let r = parent.child_ref(i)?;
        if let Some(p) = self.memo.get(&r.id) {
            let ex = parent.child_expect(i)?;
            if p.hash == ex.hash {
                check_context(p, &ex)?;
                let es = parent.branch()?;
                return Ok(Node {
                    page: p.clone(),
                    lo: if i == 0 {
                        parent.lo.clone()
                    } else {
                        Some(es[i - 1].key.clone())
                    },
                    rightmost: parent.rightmost && i + 1 == es.len(),
                });
            }
        }
        let n = self.r.child(parent, i).await?;
        self.memo.insert(n.page.id, n.page.clone());
        Ok(n)
    }

    /// The parent entry of the old page at `level` (< root level) containing `key`
    /// (`strict`: the first page whose keys are all `> key`). Keys above the level's last
    /// key belong to its last page.
    async fn locate(
        &mut self,
        level: u8,
        key: &[u8],
        strict: bool,
    ) -> Result<EntryLoc, ProllyError> {
        let mut node = self.root.clone();
        loop {
            let es = node.branch()?;
            let mut i = if strict {
                es.partition_point(|e| e.key.as_slice() <= key)
            } else {
                es.partition_point(|e| e.key.as_slice() < key)
            };
            if i == es.len() {
                if strict {
                    return Err(ProllyError::Integrity(node.page.id, "no next page"));
                }
                i = es.len() - 1;
            }
            if node.page.level() == level + 1 {
                return Ok(EntryLoc {
                    parent: node,
                    idx: i,
                });
            }
            node = self.child(&node, i).await?;
        }
    }

    /// Records a closed page of a run: reuses the old page if identical (PT-3.7), else
    /// adds a new page. Returns its parent entry.
    fn materialize(&mut self, c: Closed, old: &[OldEntry]) -> Result<Ent, ProllyError> {
        let key = c
            .last_key()
            .ok_or(ProllyError::InvalidPage("closed page without entries"))?
            .to_vec();
        let same = old
            .binary_search_by(|o| o.key.as_slice().cmp(&key))
            .ok()
            .and_then(|j| {
                let o = &old[j];
                (o.hash == c.hash).then(|| o.child.clone()).flatten()
            });
        let child = match same {
            Some(r) => ChildRef::Ref(r),
            None => ChildRef::New(self.push_new(c.level, &c)?),
        };
        Ok(Ent::Branch {
            key,
            hash: c.hash,
            count: c.count,
            child,
        })
    }

    fn push_new(&mut self, level: u8, c: &Closed) -> Result<usize, ProllyError> {
        let children = if level == 0 {
            Vec::new()
        } else {
            c.entries
                .iter()
                .map(|e| match e {
                    Ent::Branch {
                        child: ChildRef::Ref(r),
                        ..
                    } => Ok(Child::Old(r.clone())),
                    Ent::Branch {
                        child: ChildRef::New(i),
                        ..
                    } => Ok(Child::New(*i)),
                    _ => Err(ProllyError::Unsealed),
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        self.new_pages.push(NewPage {
            level,
            page: c.to_page(),
            hash: c.hash,
            children,
        });
        Ok(self.new_pages.len() - 1)
    }

    /// Feeds the merge of `node`'s old entries with the mutations that fall in it (all of
    /// them if `rightmost`, else keys `<= bound`) into `ch`; closed pages go to `out`.
    fn merge_page(
        &mut self,
        node: &Node,
        bound: Option<&[u8]>,
        muts: &mut MutIter,
        ch: &mut LevelChunker,
        old: &[OldEntry],
        out: &mut Vec<Ent>,
    ) -> Result<(), ProllyError> {
        let olds: Vec<Ent> = match &node.page.page {
            Page::Leaf(es) => es
                .iter()
                .map(|(k, v)| Ent::Leaf {
                    key: k.clone(),
                    value: v.clone(),
                })
                .collect(),
            Page::Branch { entries, .. } => entries
                .iter()
                .map(|e| {
                    Ok(Ent::Branch {
                        key: e.key.clone(),
                        hash: e.hash,
                        count: e.count,
                        child: ChildRef::Ref(e.child.clone().ok_or(ProllyError::Integrity(
                            node.page.id,
                            "branch entry without page ref",
                        ))?),
                    })
                })
                .collect::<Result<_, ProllyError>>()?,
        };
        let in_page = |k: &[u8]| bound.is_none_or(|b| k <= b);
        let mut olds = olds.into_iter().peekable();
        loop {
            let next_mut_in = muts.peek().is_some_and(|(k, _)| in_page(k));
            let feed = match (olds.peek(), next_mut_in) {
                (None, false) => break,
                (Some(_), false) => olds.next(),
                (None, true) => muts.next().and_then(|(_, m)| m),
                (Some(o), true) => {
                    let mk = muts.peek().map(|(k, _)| k.as_slice()).unwrap_or_default();
                    match o.key().cmp(mk) {
                        core::cmp::Ordering::Less => olds.next(),
                        core::cmp::Ordering::Equal => {
                            olds.next();
                            muts.next().and_then(|(_, m)| m)
                        }
                        core::cmp::Ordering::Greater => muts.next().and_then(|(_, m)| m),
                    }
                }
            };
            if let Some(e) = feed
                && let Some(p) = ch.push(self.keys, &self.params, e)
            {
                let c = Closed::new(self.keys, ch.level, p)?;
                out.push(self.materialize(c, old)?);
            }
        }
        Ok(())
    }

    /// PT-3.11 steps 1-3 for a level below the root: returns `M_{ℓ+1}`.
    async fn level(
        &mut self,
        level: u8,
        muts: BTreeMap<Vec<u8>, Option<Ent>>,
    ) -> Result<BTreeMap<Vec<u8>, Option<Ent>>, ProllyError> {
        let mut next: BTreeMap<Vec<u8>, Option<Ent>> = BTreeMap::new();
        let mut it: MutIter = muts.into_iter().peekable();
        while let Some(first) = it.peek().map(|(k, _)| k.clone()) {
            // A run starts at the first affected page with a reset chunker.
            let mut loc = self.locate(level, &first, false).await?;
            let mut ch = LevelChunker::new(level);
            let mut old: Vec<OldEntry> = Vec::new();
            let mut produced: Vec<Ent> = Vec::new();
            loop {
                let (key, rightmost) = {
                    let e = loc.entry()?;
                    old.push(OldEntry {
                        key: e.key.clone(),
                        hash: e.hash,
                        child: e.child.clone(),
                    });
                    (e.key.clone(), loc.rightmost()?)
                };
                let node = self.child(&loc.parent, loc.idx).await?;
                self.merge_page(
                    &node,
                    (!rightmost).then_some(key.as_slice()),
                    &mut it,
                    &mut ch,
                    &old,
                    &mut produced,
                )?;
                if rightmost {
                    if let Some(p) = ch.take() {
                        let c = Closed::new(self.keys, level, p)?;
                        produced.push(self.materialize(c, &old)?);
                    }
                    break;
                }
                let nloc = self.locate(level, &key, true).await?;
                if ch.is_empty() {
                    let ne = nloc.entry()?;
                    let mut_in_next = it
                        .peek()
                        .is_some_and(|(k, _)| nloc.rightmost().unwrap_or(true) || *k <= ne.key);
                    if !mut_in_next {
                        break; // resynced
                    }
                }
                loc = nloc;
            }
            // Step 3: M_{ℓ+1} = deletes of the replaced keys, then puts of the new pages,
            // dropping pairs that are unchanged.
            for o in &old {
                next.insert(o.key.clone(), None);
            }
            for e in produced {
                let unchanged = old
                    .binary_search_by(|o| o.key.as_slice().cmp(e.key()))
                    .ok()
                    .is_some_and(|j| match &e {
                        Ent::Branch { hash, .. } => old[j].hash == *hash,
                        Ent::Leaf { .. } => false,
                    });
                if unchanged {
                    next.remove(e.key());
                } else {
                    next.insert(e.key().to_vec(), Some(e));
                }
            }
        }
        Ok(next)
    }

    /// Loads (if old) or looks up (if new) a branch entry's page entry count and only child.
    async fn single_child(&mut self, e: &Ent, level: u8) -> Result<Option<Ent>, ProllyError> {
        let Ent::Branch {
            key,
            hash,
            count,
            child,
        } = e
        else {
            return Ok(None);
        };
        match child {
            ChildRef::New(i) => {
                let np = self
                    .new_pages
                    .get(*i)
                    .ok_or(ProllyError::InvalidPage("bad new page index"))?;
                match (&np.page, np.children.as_slice()) {
                    (Page::Branch { entries, .. }, [c]) if entries.len() == 1 => {
                        let be = &entries[0];
                        Ok(Some(Ent::Branch {
                            key: be.key.clone(),
                            hash: be.hash,
                            count: be.count,
                            child: match c {
                                Child::Old(r) => ChildRef::Ref(r.clone()),
                                Child::New(j) => ChildRef::New(*j),
                            },
                        }))
                    }
                    _ => Ok(None),
                }
            }
            ChildRef::Ref(r) => {
                if level == 0 {
                    return Ok(None);
                }
                if level >= self.root.page.level() {
                    // Only the old root sits at the old root level; it has >= 2 entries.
                    return Ok(None);
                }
                // An unchanged old page: read it through its old parent (PT-4.1 `via`).
                let loc = self.locate(level, key, false).await?;
                let e = loc.entry()?;
                if e.hash != *hash || e.count != *count || e.child.as_ref() != Some(r) {
                    return Err(ProllyError::Integrity(
                        loc.parent.page.id,
                        "old page not found at its position",
                    ));
                }
                let n = self.child(&loc.parent, loc.idx).await?;
                match &n.page.page {
                    Page::Branch { entries, .. } if entries.len() == 1 => {
                        let be = &entries[0];
                        Ok(Some(Ent::Branch {
                            key: be.key.clone(),
                            hash: be.hash,
                            count: be.count,
                            child: ChildRef::Ref(be.child.clone().ok_or(
                                ProllyError::Integrity(n.page.id, "branch entry without page ref"),
                            )?),
                        }))
                    }
                    _ => Ok(None),
                }
            }
            ChildRef::None => Err(ProllyError::Unsealed),
        }
    }
}

/// PT-3.11 incremental update, hash-only: returns the canonical tree of the old entries
/// with `m` applied (identical to a [`crate::Builder`] build of the same content), reusing
/// every unchanged page by its old `PageRef`, and the new pages in children-before-parents
/// order. Reads only the pages containing mutations and the pages a run walks into.
pub async fn apply<S: PageStore>(r: &Reader<S>, m: &Mutations) -> Result<Update, ProllyError> {
    r.params.validate()?;
    for (k, v) in m {
        match v {
            Some(v) => check_kv(k, v)?,
            None => check_key(k)?,
        }
    }
    let old_root = r.root().clone();
    if m.is_empty() && old_root.page.is_some() {
        return Ok(Update {
            root: old_root,
            new_pages: Vec::new(),
        });
    }
    let root = r.root_node().await?;
    let top = root.page.level();
    let mut u = Updater {
        r,
        keys: &r.keys,
        params: r.params,
        root: root.clone(),
        memo: HashMap::new(),
        new_pages: Vec::new(),
    };
    let mut muts: BTreeMap<Vec<u8>, Option<Ent>> = m
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.as_ref().map(|v| Ent::Leaf {
                    key: k.clone(),
                    value: v.clone(),
                }),
            )
        })
        .collect();
    for level in 0..top {
        if muts.is_empty() {
            return Ok(Update {
                root: old_root,
                new_pages: Vec::new(),
            });
        }
        muts = u.level(level, muts).await?;
    }
    if muts.is_empty() && old_root.page.is_some() {
        return Ok(Update {
            root: old_root,
            new_pages: Vec::new(),
        });
    }
    // Step 4 at the root level: one page, so the run covers the whole level.
    let old = vec![OldEntry {
        key: root.page.page.last_key().unwrap_or_default().to_vec(),
        hash: root.page.hash,
        child: old_root.page.clone(),
    }];
    let mut ch = LevelChunker::new(top);
    let mut pages: Vec<Ent> = Vec::new();
    let mut it: MutIter = muts.into_iter().peekable();
    u.merge_page(&root, None, &mut it, &mut ch, &old, &mut pages)?;
    if let Some(p) = ch.take() {
        let c = Closed::new(u.keys, top, p)?;
        pages.push(u.materialize(c, &old)?);
    }
    // Step 7: nothing left is the empty leaf root.
    if pages.is_empty() {
        let c = Closed::new(u.keys, 0, Vec::new())?;
        if let Some(r0) = &old_root.page
            && old_root.hash == c.hash
        {
            return Ok(Update {
                root: Root {
                    page: Some(r0.clone()),
                    ..old_root
                },
                new_pages: Vec::new(),
            });
        }
        let hash = c.hash;
        u.push_new(0, &c)?;
        return Ok(Update {
            root: Root {
                hash,
                level: 0,
                count: 0,
                page: None,
            },
            new_pages: u.new_pages,
        });
    }
    // Step 5: grow.
    let mut level = top;
    while pages.len() > 1 {
        if level >= MAX_LEVEL {
            return Err(ProllyError::InvalidPage("tree taller than 64 levels"));
        }
        level += 1;
        let mut ch = LevelChunker::new(level);
        let mut next = Vec::new();
        for e in pages {
            if let Some(p) = ch.push(u.keys, &u.params, e) {
                let c = Closed::new(u.keys, level, p)?;
                next.push(u.materialize(c, &[])?);
            }
        }
        if let Some(p) = ch.take() {
            let c = Closed::new(u.keys, level, p)?;
            next.push(u.materialize(c, &[])?);
        }
        pages = next;
    }
    // Step 6: shrink while the root is a branch page with one entry.
    let mut rootent = pages
        .pop()
        .ok_or(ProllyError::InvalidPage("no root page"))?;
    while level >= 1 {
        match u.single_child(&rootent, level).await? {
            Some(c) => {
                rootent = c;
                level -= 1;
            }
            None => break,
        }
    }
    let Ent::Branch {
        hash, count, child, ..
    } = rootent
    else {
        return Err(ProllyError::InvalidPage("root is not a page"));
    };
    let (page, root_new) = match child {
        ChildRef::Ref(r) => (Some(r), None),
        ChildRef::New(i) => (None, Some(i)),
        ChildRef::None => return Err(ProllyError::Unsealed),
    };
    let new_pages = compact(u.new_pages, root_new)?;
    Ok(Update {
        root: Root {
            hash,
            level,
            count,
            page,
        },
        new_pages,
    })
}

/// Keeps only the new pages reachable from the root (shrinking can orphan the single-entry
/// pages above the final root), preserving order and remapping indices. The root ends last.
fn compact(pages: Vec<NewPage>, root: Option<usize>) -> Result<Vec<NewPage>, ProllyError> {
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let mut keep = vec![false; pages.len()];
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let p = pages
            .get(i)
            .ok_or(ProllyError::InvalidPage("bad new page index"))?;
        if keep[i] {
            continue;
        }
        keep[i] = true;
        for c in &p.children {
            if let Child::New(j) = c {
                stack.push(*j);
            }
        }
    }
    let mut map = vec![usize::MAX; pages.len()];
    let mut out = Vec::new();
    for (i, mut p) in pages.into_iter().enumerate() {
        if !keep[i] {
            continue;
        }
        for c in &mut p.children {
            if let Child::New(j) = c {
                *j = map[*j];
            }
        }
        map[i] = out.len();
        out.push(p);
    }
    if map[root] + 1 != out.len() {
        return Err(ProllyError::InvalidPage("root is not the last new page"));
    }
    Ok(out)
}

/// Seals the new pages of `u` bottom-up (PT-3.7), filling child references from the old
/// `PageRef`s and from the pages just sealed, and returns the root with `page` set plus
/// the sealed pages (children before parents) with their edge lists (PT-3.8).
pub fn seal(
    u: Update,
    sealer: &dyn PageSealer,
    edges: &dyn LeafEdges,
) -> Result<(Root, Vec<SealedPage>), ProllyError> {
    let mut out: Vec<SealedPage> = Vec::with_capacity(u.new_pages.len());
    for np in u.new_pages {
        let mut page = np.page;
        if let Page::Branch { entries, .. } = &mut page {
            if entries.len() != np.children.len() {
                return Err(ProllyError::InvalidPage("children do not match entries"));
            }
            for (e, c) in entries.iter_mut().zip(np.children) {
                e.child = Some(match c {
                    Child::Old(r) => r,
                    Child::New(j) => out
                        .get(j)
                        .map(|s| s.r#ref.clone())
                        .ok_or(ProllyError::InvalidPage("child sealed after parent"))?,
                });
            }
        }
        let (pt, body_len) = crate::page::encode(&page)?;
        // Branch plaintext holds every child's CK (PT-2.4).
        let pt = zeroize::Zeroizing::new(pt);
        debug_assert_eq!(
            crate::page::decode_parts(&pt).map(|(_, l)| l).ok(),
            Some(body_len)
        );
        let (r, ct) = sealer.seal_page(&pt)?;
        let (edges, edges_hash) = sealed_edges(&page, edges);
        out.push(SealedPage {
            r#ref: r,
            level: np.level,
            ciphertext: ct,
            edges,
            edges_hash,
        });
    }
    let mut root = u.root;
    if root.page.is_none() {
        root.page = Some(
            out.last()
                .map(|s| s.r#ref.clone())
                .ok_or(ProllyError::Unsealed)?,
        );
    }
    Ok((root, out))
}
