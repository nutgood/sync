//! Sorted streaming bulk build (PT-3.12).

use crate::chunker::{ChildRef, Closed, Ent, LevelChunker};
use crate::page::check_kv;
use crate::params::{MAX_LEVEL, Params, Root, TreeKeys};
use crate::seal::PageSealer;
use crate::store::{LeafEdges, SealedPage};
use crate::{ChunkId, ProllyError};

struct Level {
    chunker: LevelChunker,
    /// Pages closed at this level so far.
    closed: u64,
}

/// Streaming builder (PT-3.12): `push` entries in strictly increasing key order; one
/// chunker per level; each closed page is encoded, hashed, optionally sealed and emitted,
/// and its branch entry is pushed to the next level. Memory is `O(height × max)`
/// regardless of the number of entries; sealed pages are handed to the caller as they
/// close (drain `out` between pushes).
pub struct Builder<'k> {
    keys: &'k TreeKeys,
    params: Params,
    sealer: Option<&'k dyn PageSealer>,
    edges: &'k dyn LeafEdges,
    levels: Vec<Level>,
    last: Option<Vec<u8>>,
    entries: u64,
}

impl<'k> Builder<'k> {
    /// `sealer = None` builds hash-only (no [`SealedPage`] output, no references).
    pub fn new(
        keys: &'k TreeKeys,
        params: Params,
        sealer: Option<&'k dyn PageSealer>,
        edges: &'k dyn LeafEdges,
    ) -> Self {
        Builder {
            keys,
            params,
            sealer,
            edges,
            levels: vec![Level {
                chunker: LevelChunker::new(0),
                closed: 0,
            }],
            last: None,
            entries: 0,
        }
    }

    /// Entries pushed so far.
    pub fn len(&self) -> u64 {
        self.entries
    }

    /// Whether nothing was pushed.
    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }

    /// Weight of the entries held in open pages, all levels together (bounded by
    /// `O(height × max)`).
    pub fn pending_bytes(&self) -> u64 {
        self.levels.iter().map(|l| l.chunker.size).sum()
    }

    /// Appends one leaf entry. Keys MUST be strictly increasing ([`ProllyError::KeyOrder`]).
    pub fn push(
        &mut self,
        key: &[u8],
        value: &[u8],
        out: &mut Vec<SealedPage>,
    ) -> Result<(), ProllyError> {
        self.params.validate()?;
        check_kv(key, value)?;
        if let Some(prev) = &self.last
            && prev.as_slice() >= key
        {
            return Err(ProllyError::KeyOrder);
        }
        match &mut self.last {
            Some(prev) => {
                prev.clear();
                prev.extend_from_slice(key);
            }
            None => self.last = Some(key.to_vec()),
        }
        self.entries += 1;
        let e = Ent::Leaf {
            key: key.to_vec(),
            value: value.to_vec(),
        };
        if let Some(page) = self.levels[0].chunker.push(self.keys, &self.params, e) {
            self.emit(0, page, out)?;
        }
        Ok(())
    }

    /// Encodes, hashes and (optionally) seals one page, returning its parent entry.
    fn close(
        &self,
        level: u8,
        entries: Vec<Ent>,
        out: &mut Vec<SealedPage>,
    ) -> Result<(Closed, ChildRef), ProllyError> {
        let c = Closed::new(self.keys, level, entries)?;
        let child = match self.sealer {
            None => ChildRef::None,
            Some(s) => {
                // Branch plaintext holds every child's CK (PT-2.4).
                let pt = zeroize::Zeroizing::new(c.plaintext()?);
                let (r, ct) = s.seal_page(&pt)?;
                let (edges, edges_hash) = ent_edges(&c.entries, self.edges);
                out.push(SealedPage {
                    r#ref: r.clone(),
                    level,
                    ciphertext: ct,
                    edges,
                    edges_hash,
                });
                ChildRef::Ref(r)
            }
        };
        Ok((c, child))
    }

    /// Closes a page at `level` and pushes its entry upward, cascading cuts.
    fn emit(
        &mut self,
        level: usize,
        entries: Vec<Ent>,
        out: &mut Vec<SealedPage>,
    ) -> Result<(), ProllyError> {
        let mut lvl = level;
        let mut entries = entries;
        loop {
            let (c, child) = self.close(lvl as u8, entries, out)?;
            self.levels[lvl].closed += 1;
            let key = c
                .last_key()
                .ok_or(ProllyError::InvalidPage("closed page without entries"))?
                .to_vec();
            let up = Ent::Branch {
                key,
                hash: c.hash,
                count: c.count,
                child,
            };
            if lvl + 1 == self.levels.len() {
                if lvl + 1 > usize::from(MAX_LEVEL) {
                    return Err(ProllyError::InvalidPage("tree taller than 64 levels"));
                }
                self.levels.push(Level {
                    chunker: LevelChunker::new((lvl + 1) as u8),
                    closed: 0,
                });
            }
            match self.levels[lvl + 1]
                .chunker
                .push(self.keys, &self.params, up)
            {
                Some(p) => {
                    lvl += 1;
                    entries = p;
                }
                None => return Ok(()),
            }
        }
    }

    /// Flushes every level from 0 up and applies the root rule of PT-3.2: the root is the
    /// only page of the first level that has exactly one page.
    pub fn finish(mut self, out: &mut Vec<SealedPage>) -> Result<Root, ProllyError> {
        self.params.validate()?;
        let mut lvl = 0usize;
        loop {
            let closed = self.levels[lvl].closed;
            let pending = self.levels[lvl].chunker.take();
            if closed == 0 {
                // This level's only page is the open one (or the empty leaf at level 0).
                let (c, child) = self.close(lvl as u8, pending.unwrap_or_default(), out)?;
                return Ok(Root {
                    hash: c.hash,
                    level: lvl as u8,
                    count: c.count,
                    page: match child {
                        ChildRef::Ref(r) => Some(r),
                        _ => None,
                    },
                });
            }
            if closed == 1 && pending.is_none() {
                // The single closed page is the root; its entry is alone at the next level.
                let mut up = self.levels[lvl + 1]
                    .chunker
                    .take()
                    .ok_or(ProllyError::InvalidPage("missing root entry"))?;
                return match (up.pop(), up.is_empty()) {
                    (
                        Some(Ent::Branch {
                            hash, count, child, ..
                        }),
                        true,
                    ) => Ok(Root {
                        hash,
                        level: lvl as u8,
                        count,
                        page: match child {
                            ChildRef::Ref(r) => Some(r),
                            _ => None,
                        },
                    }),
                    _ => Err(ProllyError::InvalidPage("missing root entry")),
                };
            }
            if let Some(p) = pending {
                self.emit(lvl, p, out)?;
            }
            lvl += 1;
        }
    }
}

/// PT-3.8 edge list of a page being built, straight from its entries.
fn ent_edges(entries: &[Ent], hook: &dyn LeafEdges) -> (Vec<ChunkId>, [u8; 32]) {
    let mut edges = Vec::new();
    for e in entries {
        match e {
            Ent::Leaf { key, value } => hook.edges(key, value, &mut edges),
            Ent::Branch {
                child: ChildRef::Ref(r),
                ..
            } => edges.push(r.id),
            Ent::Branch { .. } => {}
        }
    }
    let mut seen = std::collections::HashSet::with_capacity(edges.len());
    edges.retain(|id| seen.insert(*id));
    let h = fsync_chunk::edges_hash(&edges).0;
    (edges, h)
}
