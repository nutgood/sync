//! Tree diff (PT-3.13) and storage verification of a new checkpoint against a verified
//! one (PT-8.5 step 4).

use std::rc::Rc;

use crate::ProllyError;
use crate::page::Page;
use crate::params::PageHash;
use crate::reader::{Node, Reader};
use crate::seal::PageRef;
use crate::store::PageStore;

/// A subtree not yet expanded: the root, or child `idx` of a loaded branch page.
enum Sub {
    Root {
        hash: PageHash,
        level: u8,
        page: Option<PageRef>,
    },
    Child {
        parent: Rc<Node>,
        idx: usize,
    },
}

impl Sub {
    fn entry(&self) -> Option<&crate::page::BranchEntry> {
        match self {
            Sub::Root { .. } => None,
            Sub::Child { parent, idx } => parent.branch().ok().and_then(|es| es.get(*idx)),
        }
    }

    fn hash(&self) -> Option<PageHash> {
        match self {
            Sub::Root { hash, .. } => Some(*hash),
            Sub::Child { .. } => self.entry().map(|e| e.hash),
        }
    }

    fn level(&self) -> u8 {
        match self {
            Sub::Root { level, .. } => *level,
            Sub::Child { parent, .. } => parent.page.level().saturating_sub(1),
        }
    }

    fn page_ref(&self) -> Option<&PageRef> {
        match self {
            Sub::Root { page, .. } => page.as_ref(),
            Sub::Child { .. } => self.entry().and_then(|e| e.child.as_ref()),
        }
    }

    /// Exclusive lower bound of the subtree's keys.
    fn lo(&self) -> Option<&[u8]> {
        match self {
            Sub::Root { .. } => None,
            Sub::Child { parent, idx } => {
                if *idx == 0 {
                    parent.lo.as_deref()
                } else {
                    parent
                        .branch()
                        .ok()
                        .and_then(|es| es.get(idx - 1))
                        .map(|e| e.key.as_slice())
                }
            }
        }
    }

    /// Inclusive upper bound (last key) of the subtree.
    fn hi(&self) -> Option<&[u8]> {
        self.entry().map(|e| e.key.as_slice())
    }
}

enum Item {
    Sub(Sub),
    Entry(Vec<u8>, Vec<u8>),
}

/// Replace a subtree only after loading and verifying its page, so a failed or
/// cancelled read leaves the next item in place for a retry.
async fn expand<S: PageStore>(r: &Reader<S>, stack: &mut Vec<Item>) -> Result<(), ProllyError> {
    let Some(Item::Sub(sub)) = stack.last() else {
        return Ok(());
    };
    let node = match sub {
        Sub::Root { .. } => r.root_node().await?,
        Sub::Child { parent, idx } => r.child(parent, *idx).await?,
    };
    stack.pop();
    match &node.page.page {
        Page::Leaf(es) => {
            for (k, v) in es.iter().rev() {
                stack.push(Item::Entry(k.clone(), v.clone()));
            }
        }
        Page::Branch { entries, .. } => {
            let n = entries.len();
            let parent = Rc::new(node);
            for idx in (0..n).rev() {
                stack.push(Item::Sub(Sub::Child {
                    parent: parent.clone(),
                    idx,
                }));
            }
        }
    }
    Ok(())
}

/// One difference: `(key, old value in a, new value in b)`.
pub type DiffEntry = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);

/// Streaming diff of two trees (PT-3.13), in key order.
pub struct Diff<'a, S: PageStore, T: PageStore> {
    a: &'a Reader<S>,
    b: &'a Reader<T>,
    sa: Vec<Item>,
    sb: Vec<Item>,
    /// PT-8.5 step 4 mode: skip only subtrees with equal hash *and* `PageRef`, never
    /// expand `a` beyond what matching needs, produce no output.
    verify: bool,
}

/// `diff(a, b)` (PT-3.13): yields `(key, Option<old>, Option<new>)` in key order, walking
/// both trees and skipping subtrees whose branch entries have equal hashes (equal hash
/// means equal page body, hence equal key range and content). Cost is proportional to
/// the number of differing pages.
pub fn diff<'a, S: PageStore, T: PageStore>(a: &'a Reader<S>, b: &'a Reader<T>) -> Diff<'a, S, T> {
    Diff::new(a, b, false)
}

fn root_item<S: PageStore>(r: &Reader<S>) -> Item {
    let root = r.root();
    Item::Sub(Sub::Root {
        hash: root.hash,
        level: root.level,
        page: root.page.clone(),
    })
}

impl<'a, S: PageStore, T: PageStore> Diff<'a, S, T> {
    fn new(a: &'a Reader<S>, b: &'a Reader<T>, verify: bool) -> Self {
        Diff {
            a,
            b,
            sa: vec![root_item(a)],
            sb: vec![root_item(b)],
            verify,
        }
    }

    fn same(&self, x: &Sub, y: &Sub) -> bool {
        match (x.hash(), y.hash()) {
            (Some(hx), Some(hy)) if hx == hy && x.level() == y.level() => {
                if self.verify {
                    matches!((x.page_ref(), y.page_ref()), (Some(rx), Some(ry)) if rx == ry)
                } else {
                    true
                }
            }
            _ => false,
        }
    }

    /// The next difference, or `None` when the trees have been fully compared.
    pub async fn next(&mut self) -> Result<Option<DiffEntry>, ProllyError> {
        if self.verify {
            self.run_verify().await?;
            return Ok(None);
        }
        loop {
            enum Act {
                Done,
                PopA,
                PopB,
                PopBoth,
                ExpandA,
                ExpandB,
                ExpandBoth,
                Cmp,
            }
            let act = match (self.sa.last(), self.sb.last()) {
                (None, None) => Act::Done,
                (Some(Item::Entry(..)), None) => Act::PopA,
                (None, Some(Item::Entry(..))) => Act::PopB,
                (Some(Item::Sub(_)), None) => Act::ExpandA,
                (None, Some(Item::Sub(_))) => Act::ExpandB,
                (Some(Item::Entry(..)), Some(Item::Entry(..))) => Act::Cmp,
                (Some(Item::Sub(x)), Some(Item::Sub(y))) => {
                    if self.same(x, y) {
                        Act::PopBoth
                    } else if x.level() > y.level() {
                        Act::ExpandA
                    } else if y.level() > x.level() {
                        Act::ExpandB
                    } else {
                        Act::ExpandBoth
                    }
                }
                (Some(Item::Sub(x)), Some(Item::Entry(kb, _))) => {
                    if x.lo().is_some_and(|lo| kb.as_slice() <= lo) {
                        Act::PopB
                    } else {
                        Act::ExpandA
                    }
                }
                (Some(Item::Entry(ka, _)), Some(Item::Sub(y))) => {
                    if y.lo().is_some_and(|lo| ka.as_slice() <= lo) {
                        Act::PopA
                    } else {
                        Act::ExpandB
                    }
                }
            };
            match act {
                Act::Done => return Ok(None),
                Act::PopBoth => {
                    self.sa.pop();
                    self.sb.pop();
                }
                Act::PopA => {
                    if let Some(Item::Entry(k, v)) = self.sa.pop() {
                        return Ok(Some((k, Some(v), None)));
                    }
                }
                Act::PopB => {
                    if let Some(Item::Entry(k, v)) = self.sb.pop() {
                        return Ok(Some((k, None, Some(v))));
                    }
                }
                Act::ExpandA => expand(self.a, &mut self.sa).await?,
                Act::ExpandB => expand(self.b, &mut self.sb).await?,
                Act::ExpandBoth => {
                    expand(self.a, &mut self.sa).await?;
                    expand(self.b, &mut self.sb).await?;
                }
                Act::Cmp => {
                    let (Some(Item::Entry(ka, _)), Some(Item::Entry(kb, _))) =
                        (self.sa.last(), self.sb.last())
                    else {
                        continue;
                    };
                    match ka.cmp(kb) {
                        core::cmp::Ordering::Less => {
                            if let Some(Item::Entry(k, v)) = self.sa.pop() {
                                return Ok(Some((k, Some(v), None)));
                            }
                        }
                        core::cmp::Ordering::Greater => {
                            if let Some(Item::Entry(k, v)) = self.sb.pop() {
                                return Ok(Some((k, None, Some(v))));
                            }
                        }
                        core::cmp::Ordering::Equal => {
                            if let (Some(Item::Entry(k, va)), Some(Item::Entry(_, vb))) =
                                (self.sa.pop(), self.sb.pop())
                                && va != vb
                            {
                                return Ok(Some((k, Some(va), Some(vb))));
                            }
                        }
                    }
                }
            }
        }
    }

    /// PT-8.5 step 4: every page of `b` not shared with `a` by `(key, hash, PageRef)` is
    /// fetched and checked (PT-3.9); `a` is only expanded to find matches.
    async fn run_verify(&mut self) -> Result<(), ProllyError> {
        loop {
            enum Act {
                Done,
                PopA,
                PopB,
                PopBoth,
                ExpandA,
                ExpandB,
            }
            let act = match (self.sa.last(), self.sb.last()) {
                (_, None) => Act::Done,
                (_, Some(Item::Entry(..))) => Act::PopB,
                (None, Some(Item::Sub(_))) => Act::ExpandB,
                (Some(Item::Entry(ka, _)), Some(Item::Sub(y))) => {
                    if y.lo().is_some_and(|lo| ka.as_slice() <= lo) {
                        Act::PopA
                    } else {
                        Act::ExpandB
                    }
                }
                (Some(Item::Sub(x)), Some(Item::Sub(y))) => {
                    let before = matches!((x.hi(), y.lo()), (Some(h), Some(l)) if h <= l);
                    let after = matches!((x.lo(), y.hi()), (Some(l), Some(h)) if l >= h);
                    if self.same(x, y) {
                        Act::PopBoth
                    } else if before {
                        Act::PopA
                    } else if after || y.level() >= x.level() {
                        Act::ExpandB
                    } else {
                        Act::ExpandA
                    }
                }
            };
            match act {
                Act::Done => {
                    self.sa.clear();
                    return Ok(());
                }
                Act::PopA => {
                    self.sa.pop();
                }
                Act::PopB => {
                    self.sb.pop();
                }
                Act::PopBoth => {
                    self.sa.pop();
                    if let Some(Item::Sub(Sub::Root { .. })) = self.sb.pop() {
                        // The page hash covers the root page's body but not the
                        // `CheckpointRoot` fields around it (`count`; the root rule for a
                        // page reused from below `prev`'s root). Read the one root page
                        // so PT-3.9 checks them against this root's metadata.
                        self.b.root_node().await?;
                    }
                }
                Act::ExpandA => expand(self.a, &mut self.sa).await?,
                Act::ExpandB => expand(self.b, &mut self.sb).await?,
            }
        }
    }
}

/// Pages and bytes fetched from the stores by [`verify_stored`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VerifyStats {
    /// Pages fetched (both readers; cache hits are not fetches).
    pub pages_fetched: u64,
    /// Ciphertext bytes fetched.
    pub bytes_fetched: u64,
}

/// PT-8.5 step 4: walks `next`'s stored tree against the verified `prev` tree. A child of a
/// `next` page whose `(key, hash, PageRef)` equals an entry of `prev` is skipped (it is
/// `prev`'s verified page); every other page is fetched and passes PT-3.9 (which checks
/// it hashes to its entry's hash), recursively. With an honest checkpointer that reuses
/// `PageRef`s (PT-3.7), only the new pages are read. `next`'s root page is always read
/// (one page, even when it is reused from `prev`), because its `CheckpointRoot` `count`
/// is not covered by the page hash (Implementation note prolly-2).
pub async fn verify_stored<S: PageStore>(
    prev: &Reader<S>,
    next: &Reader<S>,
) -> Result<VerifyStats, ProllyError> {
    let (p0, b0) = prev.fetched();
    let (p1, b1) = next.fetched();
    Diff::new(prev, next, true).run_verify().await?;
    let (p2, b2) = prev.fetched();
    let (p3, b3) = next.fetched();
    Ok(VerifyStats {
        pages_fetched: (p2 - p0) + (p3 - p1),
        bytes_fetched: (b2 - b0) + (b3 - b1),
    })
}
