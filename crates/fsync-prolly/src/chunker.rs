//! The per-level chunker of PT-3.2 `chunk_level`, shared by the builder and the updater.

use crate::ProllyError;
use crate::page::{self, BodyWriter, BranchEntry, Page};
use crate::params::{MAX_PAGE_PLAINTEXT, PageHash, Params, TreeKeys};
use crate::seal::PageRef;

/// How a branch entry reaches its child.
#[derive(Clone, Debug)]
pub(crate) enum ChildRef {
    /// Hash-only build: no reference.
    None,
    /// A sealed page (an old page, or one sealed while building).
    Ref(PageRef),
    /// Index into the update's `new_pages`.
    New(usize),
}

/// An entry being chunked at some level.
#[derive(Clone, Debug)]
pub(crate) enum Ent {
    Leaf {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Branch {
        key: Vec<u8>,
        hash: PageHash,
        count: u64,
        child: ChildRef,
    },
}

impl Ent {
    pub(crate) fn key(&self) -> &[u8] {
        match self {
            Ent::Leaf { key, .. } | Ent::Branch { key, .. } => key,
        }
    }

    pub(crate) fn weight(&self) -> u32 {
        match self {
            Ent::Leaf { key, value } => page::leaf_weight(key, value),
            Ent::Branch { key, count, .. } => page::branch_weight(key, *count),
        }
    }

    pub(crate) fn count(&self) -> u64 {
        match self {
            Ent::Leaf { .. } => 1,
            Ent::Branch { count, .. } => *count,
        }
    }
}

/// Streaming `chunk_level` state for one level: entries of the open page and their weight.
#[derive(Debug)]
pub(crate) struct LevelChunker {
    pub level: u8,
    pub entries: Vec<Ent>,
    pub size: u64,
}

impl LevelChunker {
    pub(crate) fn new(level: u8) -> Self {
        LevelChunker {
            level,
            entries: Vec::new(),
            size: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Adds `e`; returns the closed page if `cut_after` holds (PT-3.3).
    pub(crate) fn push(&mut self, keys: &TreeKeys, p: &Params, e: Ent) -> Option<Vec<Ent>> {
        let w = e.weight();
        self.size += u64::from(w);
        let cut = page::cut_after(
            keys,
            p,
            self.level,
            e.key(),
            w,
            self.size,
            self.entries.len() + 1,
        );
        self.entries.push(e);
        if cut { self.take() } else { None }
    }

    /// Closes the open page, if any.
    pub(crate) fn take(&mut self) -> Option<Vec<Ent>> {
        self.size = 0;
        if self.entries.is_empty() {
            None
        } else {
            Some(core::mem::take(&mut self.entries))
        }
    }
}

/// A closed page: `PageBody` bytes, hash, leaf count and last key.
pub(crate) struct Closed {
    pub level: u8,
    pub entries: Vec<Ent>,
    pub body: Vec<u8>,
    pub hash: PageHash,
    pub count: u64,
}

impl Closed {
    pub(crate) fn last_key(&self) -> Option<&[u8]> {
        self.entries.last().map(Ent::key)
    }

    /// Encodes `PageBody` and hashes it (PT-3.5, PT-3.6).
    pub(crate) fn new(keys: &TreeKeys, level: u8, entries: Vec<Ent>) -> Result<Self, ProllyError> {
        let mut w = BodyWriter::new(level, entries.len(), 64 + entries.len() * 64);
        let mut count = 0u64;
        for e in &entries {
            match e {
                Ent::Leaf { key, value } => w.leaf(key, value),
                Ent::Branch {
                    key,
                    hash,
                    count: c,
                    ..
                } => w.branch(key, hash, *c),
            }
            count = count
                .checked_add(e.count())
                .ok_or(ProllyError::InvalidPage("count overflow"))?;
        }
        if w.out.len() > MAX_PAGE_PLAINTEXT {
            return Err(ProllyError::InvalidPage("page larger than 262144 bytes"));
        }
        let hash = page::hash(keys, &w.out);
        Ok(Closed {
            level,
            entries,
            body: w.out,
            hash,
            count,
        })
    }

    /// Full plaintext `PageBody || PageRefs` when every child has a reference.
    pub(crate) fn plaintext(&self) -> Result<Vec<u8>, ProllyError> {
        let mut out = self.body.clone();
        if self.level == 0 {
            out.push(0x80);
        } else {
            let refs = self
                .entries
                .iter()
                .map(|e| match e {
                    Ent::Branch {
                        child: ChildRef::Ref(r),
                        ..
                    } => Ok(r),
                    _ => Err(ProllyError::Unsealed),
                })
                .collect::<Result<Vec<_>, _>>()?;
            page::put_refs(&mut out, refs.into_iter());
        }
        if out.len() > MAX_PAGE_PLAINTEXT {
            return Err(ProllyError::InvalidPage("page larger than 262144 bytes"));
        }
        Ok(out)
    }

    /// The decoded [`Page`] (branch children: `Some` for references, `None` otherwise).
    pub(crate) fn to_page(&self) -> Page {
        if self.level == 0 {
            Page::Leaf(
                self.entries
                    .iter()
                    .filter_map(|e| match e {
                        Ent::Leaf { key, value } => Some((key.clone(), value.clone())),
                        Ent::Branch { .. } => None,
                    })
                    .collect(),
            )
        } else {
            Page::Branch {
                level: self.level,
                entries: self
                    .entries
                    .iter()
                    .filter_map(|e| match e {
                        Ent::Branch {
                            key,
                            hash,
                            count,
                            child,
                        } => Some(BranchEntry {
                            key: key.clone(),
                            hash: *hash,
                            count: *count,
                            child: match child {
                                ChildRef::Ref(r) => Some(r.clone()),
                                _ => None,
                            },
                        }),
                        Ent::Leaf { .. } => None,
                    })
                    .collect(),
            }
        }
    }
}
