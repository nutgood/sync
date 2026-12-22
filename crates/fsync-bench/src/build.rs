//! Parallel bulk build (prolly-tree.md PT-3.12 "Parallel build", PT-11.4).
//!
//! Because a cut depends only on the entries of the current page (PT-3.3 locality), each
//! level is built in three steps: (a) parallel: weight and boundary PRF of every entry;
//! (b) sequential: a scan over `(weight, natural)` pairs that places the cuts (integer
//! comparisons only); (c) parallel: encode, hash and seal each page. Level `l + 1` is then
//! built from the branch entries emitted by level `l`, until a level has one page (the
//! root rule of PT-3.2). The result MUST equal `fsync_prolly::Builder`'s (tests).
//!
//! Level 0 is streamed in chunks of sorted entries (the open page carries over between
//! chunks); levels >= 1 are held in memory (at most 1/14 of the leaf entries).

use std::sync::Arc;

use fsync_prolly::page::{self, BranchEntry, Page};
use fsync_prolly::{
    ChunkId, LeafEdges, MAX_LEVEL, PageHash, PageRef, PageSealer, Params, ProllyError, Root,
    SpaceChunking, TreeKeys,
};
use rayon::prelude::*;

/// One page produced by the parallel build, in emission order (level by level, key order
/// within a level).
#[derive(Clone, Debug)]
pub struct BuiltPage {
    /// Page level.
    pub level: u8,
    /// Chunk ID (`None` for a hash-only build).
    pub id: Option<ChunkId>,
    /// Container bytes (empty for a hash-only build).
    pub ciphertext: Vec<u8>,
    /// Page hash.
    pub hash: PageHash,
    /// Plaintext bytes (`PageBody || PageRefs`; the body only for hash-only builds).
    pub plaintext_len: u32,
    /// Number of entries.
    pub entries: u32,
    /// Edge-list length (PT-3.8).
    pub edges: u32,
    /// First byte of the first and last keys (the map a leaf belongs to, PT-5.1).
    pub prefixes: (u8, u8),
}

/// A sorted level-0 entry.
pub type Entry = (Vec<u8>, Vec<u8>);

/// Sink of built pages, called on the coordinating thread in emission order.
pub trait PageOut {
    /// Receives a batch of pages.
    fn pages(&mut self, pages: Vec<BuiltPage>) -> Result<(), crate::BenchError>;
}

impl<F: FnMut(Vec<BuiltPage>) -> Result<(), crate::BenchError>> PageOut for F {
    fn pages(&mut self, pages: Vec<BuiltPage>) -> Result<(), crate::BenchError> {
        self(pages)
    }
}

/// Entries of one level and how to weigh them.
trait LevelEntry: Send + Sync + Sized {
    fn key(&self) -> &[u8];
    fn weight(&self) -> u32;
}

impl LevelEntry for Entry {
    fn key(&self) -> &[u8] {
        &self.0
    }
    fn weight(&self) -> u32 {
        page::leaf_weight(&self.0, &self.1)
    }
}

impl LevelEntry for BranchEntry {
    fn key(&self) -> &[u8] {
        &self.key
    }
    fn weight(&self) -> u32 {
        page::branch_weight(&self.key, self.count)
    }
}

/// State of the cut scan at one level: the open page.
struct Open<E> {
    entries: Vec<E>,
    size: u64,
    pages: u64,
    last_key: Option<Vec<u8>>,
}

impl<E> Open<E> {
    fn new() -> Self {
        Open {
            entries: Vec::new(),
            size: 0,
            pages: 0,
            last_key: None,
        }
    }
}

/// The parallel builder. Push sorted level-0 chunks with [`push_chunk`](Self::push_chunk),
/// then [`finish`](Self::finish).
pub struct ParBuilder<'a> {
    keys: &'a TreeKeys,
    params: Params,
    sealer: Option<Arc<dyn PageSealer + Send + Sync>>,
    edges: &'a (dyn LeafEdges + Sync),
    level0: Open<Entry>,
    /// Branch entries for level 1, in key order.
    up: Vec<BranchEntry>,
    entries: u64,
}

impl<'a> ParBuilder<'a> {
    /// `sealer = None` builds hash-only.
    pub fn new(
        keys: &'a TreeKeys,
        params: Params,
        sealer: Option<Arc<SpaceChunking>>,
        edges: &'a (dyn LeafEdges + Sync),
    ) -> Result<Self, ProllyError> {
        Self::with_sealer(keys, params, sealer.map(|s| s as _), edges)
    }

    /// Build with a custom physical page format, preserving the logical cut scan.
    pub fn with_sealer(
        keys: &'a TreeKeys,
        params: Params,
        sealer: Option<Arc<dyn PageSealer + Send + Sync>>,
        edges: &'a (dyn LeafEdges + Sync),
    ) -> Result<Self, ProllyError> {
        params.validate()?;
        Ok(ParBuilder {
            keys,
            params,
            sealer,
            edges,
            level0: Open::new(),
            up: Vec::new(),
            entries: 0,
        })
    }

    /// Leaf entries pushed so far.
    pub fn len(&self) -> u64 {
        self.entries
    }

    /// Whether nothing was pushed.
    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }

    /// Pushes the next chunk of strictly increasing entries (continuing the previous
    /// chunk's order). Complete pages go to `out`.
    pub fn push_chunk(
        &mut self,
        chunk: Vec<Entry>,
        out: &mut dyn PageOut,
    ) -> Result<(), crate::BenchError> {
        for e in &chunk {
            if e.0.is_empty() {
                return Err(ProllyError::EmptyKey.into());
            }
            if e.0.len() > fsync_prolly::MAX_KEY {
                return Err(ProllyError::KeyTooLarge.into());
            }
            if e.1.len() > fsync_prolly::MAX_VALUE {
                return Err(ProllyError::ValueTooLarge.into());
            }
        }
        self.entries += chunk.len() as u64;
        let mut open = std::mem::replace(&mut self.level0, Open::new());
        let pages = scan_level(self.keys, &self.params, 0, &mut open, chunk)?;
        self.level0 = open;
        let built = self.close_pages(0, pages)?;
        self.emit(built, out)
    }

    /// Encodes, hashes and seals pages in parallel; returns them with their branch entries.
    fn close_pages<E: LevelEntry>(
        &self,
        level: u8,
        pages: Vec<Vec<E>>,
    ) -> Result<Vec<(BuiltPage, BranchEntry)>, ProllyError>
    where
        Vec<E>: IntoPage,
    {
        let keys = self.keys;
        let sealer = self.sealer.as_deref();
        let edges = self.edges;
        pages
            .into_par_iter()
            .map(|es| close_page(keys, sealer, edges, level, es))
            .collect()
    }

    fn emit(
        &mut self,
        built: Vec<(BuiltPage, BranchEntry)>,
        out: &mut dyn PageOut,
    ) -> Result<(), crate::BenchError> {
        let mut pages = Vec::with_capacity(built.len());
        for (p, b) in built {
            pages.push(p);
            self.up.push(b);
        }
        if !pages.is_empty() {
            out.pages(pages)?;
        }
        Ok(())
    }

    /// Closes level 0 and builds every level above it; returns the root (PT-3.2).
    pub fn finish(mut self, out: &mut dyn PageOut) -> Result<Root, crate::BenchError> {
        let open = std::mem::replace(&mut self.level0, Open::new());
        if open.pages == 0 {
            // Single leaf page (possibly the empty tree): it is the root.
            let (p, b) = close_page(
                self.keys,
                self.sealer.as_deref(),
                self.edges,
                0,
                open.entries,
            )?;
            out.pages(vec![p])?;
            return Ok(root_of(b, 0));
        }
        if open.pages == 1 && open.entries.is_empty() {
            // The one completed leaf page (already emitted) is the root.
            let b = self
                .up
                .pop()
                .ok_or(ProllyError::InvalidPage("missing root entry"))?;
            return Ok(root_of(b, 0));
        }
        if !open.entries.is_empty() {
            let built = self.close_pages(0, vec![open.entries])?;
            self.emit(built, out)?;
        }
        let mut level = 0u8;
        loop {
            level += 1;
            if level > MAX_LEVEL {
                return Err(ProllyError::InvalidPage("tree taller than 64 levels").into());
            }
            let entries = std::mem::take(&mut self.up);
            let mut open = Open::<BranchEntry>::new();
            let mut pages = scan_level(self.keys, &self.params, level, &mut open, entries)?;
            if !open.entries.is_empty() {
                pages.push(std::mem::take(&mut open.entries));
            }
            if pages.len() == 1 {
                let built = self.close_pages(level, pages)?;
                let (p, b) = built
                    .into_iter()
                    .next()
                    .ok_or(ProllyError::InvalidPage("missing root"))?;
                out.pages(vec![p])?;
                return Ok(root_of(b, level));
            }
            // A wide branch level can contain millions of pages. Keep only one
            // batch of sealed containers alive while emitting in key order.
            let mut pages = pages.into_iter();
            while pages.len() > 0 {
                let batch = pages.by_ref().take(8192).collect();
                let built = self.close_pages(level, batch)?;
                self.emit(built, out)?;
            }
        }
    }
}

fn root_of(b: BranchEntry, level: u8) -> Root {
    Root {
        hash: b.hash,
        level,
        count: b.count,
        page: b.child,
    }
}

/// Pages of one level as `Page` values.
trait IntoPage {
    fn into_page(self, level: u8) -> Page;
}

impl IntoPage for Vec<Entry> {
    fn into_page(self, _level: u8) -> Page {
        Page::Leaf(self)
    }
}

impl IntoPage for Vec<BranchEntry> {
    fn into_page(self, level: u8) -> Page {
        Page::Branch {
            level,
            entries: self,
        }
    }
}

fn close_page<E: LevelEntry>(
    keys: &TreeKeys,
    sealer: Option<&(dyn PageSealer + Send + Sync)>,
    hook: &(dyn LeafEdges + Sync),
    level: u8,
    es: Vec<E>,
) -> Result<(BuiltPage, BranchEntry), ProllyError>
where
    Vec<E>: IntoPage,
{
    let n = es.len();
    let prefixes = (
        es.first()
            .and_then(|e| e.key().first().copied())
            .unwrap_or(0),
        es.last()
            .and_then(|e| e.key().first().copied())
            .unwrap_or(0),
    );
    let last_key = es.last().map(|e| e.key().to_vec()).unwrap_or_default();
    let p = es.into_page(level);
    let count = p.count();
    let (id, ciphertext, hash, pt_len, child, edges) = match sealer {
        Some(s) => {
            let (pt, body_len) = page::encode(&p)?;
            let pt = zeroize::Zeroizing::new(pt);
            let hash = page::hash(keys, &pt[..body_len]);
            let (r, ct): (PageRef, Vec<u8>) = s.seal_page(&pt)?;
            let edges = fsync_prolly::page_edges(&p, hook).0.len() as u32;
            (Some(r.id), ct, hash, pt.len(), Some(r), edges)
        }
        None => {
            let body = page::encode_body(&p)?;
            let hash = page::hash(keys, &body);
            let edges = match &p {
                Page::Leaf(_) => fsync_prolly::page_edges(&p, hook).0.len() as u32,
                Page::Branch { entries, .. } => entries.len() as u32,
            };
            (None, Vec::new(), hash, body.len(), None, edges)
        }
    };
    Ok((
        BuiltPage {
            level,
            id,
            ciphertext,
            hash,
            plaintext_len: pt_len as u32,
            entries: n as u32,
            edges,
            prefixes,
        },
        BranchEntry {
            key: last_key,
            hash,
            count,
            child,
        },
    ))
}

/// Steps (a) and (b) for one chunk of a level: parallel weights and PRF decisions, then a
/// sequential cut scan continuing `open`. Returns the completed pages; the open page stays
/// in `open`.
fn scan_level<E: LevelEntry>(
    keys: &TreeKeys,
    params: &Params,
    level: u8,
    open: &mut Open<E>,
    chunk: Vec<E>,
) -> Result<Vec<Vec<E>>, ProllyError> {
    let d = params.target - params.min;
    // (a) weight and `natural` per entry (the PRF is evaluated for every entry; the scan
    // only consults it when the page is at least MIN).
    let wn: Vec<(u32, bool)> = chunk
        .par_iter()
        .map(|e| {
            let w = e.weight();
            (w, page::natural(page::prf(keys, level, e.key()), w, d))
        })
        .collect();
    // (b) sequential scan.
    let mut cuts = Vec::new();
    let mut size = open.size;
    let mut n = open.entries.len();
    let mut last: Option<&[u8]> = open.last_key.as_deref();
    for (j, (e, &(w, nat))) in chunk.iter().zip(wn.iter()).enumerate() {
        if last.is_some_and(|l| l >= e.key()) {
            return Err(ProllyError::KeyOrder);
        }
        last = Some(e.key());
        size += u64::from(w);
        n += 1;
        let cut = (level == 0 || n >= 2)
            && (size >= u64::from(params.max) || (size >= u64::from(params.min) && nat));
        if cut {
            cuts.push(j);
            size = 0;
            n = 0;
        }
    }
    let last_key = last.map(<[u8]>::to_vec);
    // Split the chunk at the cuts; the first page continues the open page.
    let mut pages = Vec::with_capacity(cuts.len());
    let mut rest = chunk.into_iter();
    let mut prev = 0usize;
    let mut cur = std::mem::take(&mut open.entries);
    for c in cuts {
        cur.extend(rest.by_ref().take(c + 1 - prev));
        prev = c + 1;
        pages.push(std::mem::take(&mut cur));
    }
    cur.extend(rest);
    open.entries = cur;
    open.size = size;
    open.pages += pages.len() as u64;
    open.last_key = last_key;
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_crypto::secret::{DedupKey, MacKey};
    use fsync_prolly::{Builder, NoEdges, PARAMS_V1, SealedPage};

    fn keys() -> TreeKeys {
        TreeKeys::new(MacKey::from_bytes([1; 32]), MacKey::from_bytes([2; 32]))
    }

    fn entries(n: u64, salt: u8) -> Vec<Entry> {
        (0..n)
            .map(|i| {
                let k = format!("k{:012}", i * 7 + u64::from(salt)).into_bytes();
                let v = vec![(i % 251) as u8; (i % 37) as usize * 3];
                (k, v)
            })
            .collect()
    }

    fn par(
        keys: &TreeKeys,
        params: Params,
        sealer: Option<Arc<SpaceChunking>>,
        es: Vec<Entry>,
        chunk: usize,
    ) -> (Root, Vec<BuiltPage>) {
        let mut b = ParBuilder::new(keys, params, sealer, &NoEdges).unwrap();
        let mut all = Vec::new();
        let mut out = |p: Vec<BuiltPage>| {
            all.extend(p);
            Ok(())
        };
        let mut it = es.into_iter().peekable();
        while it.peek().is_some() {
            let c: Vec<Entry> = it.by_ref().take(chunk).collect();
            b.push_chunk(c, &mut out).unwrap();
        }
        let root = b.finish(&mut out).unwrap();
        (root, all)
    }

    fn seq(
        keys: &TreeKeys,
        params: Params,
        sealer: Option<&dyn PageSealer>,
        es: &[Entry],
    ) -> (Root, Vec<SealedPage>) {
        let mut b = Builder::new(keys, params, sealer, &NoEdges);
        let mut out = Vec::new();
        for (k, v) in es {
            b.push(k, v, &mut out).unwrap();
        }
        let r = b.finish(&mut out).unwrap();
        (r, out)
    }

    /// PT-3.12: the parallel build gives the same root as `Builder`, tested at 10^6
    /// entries (hash-only).
    #[test]
    fn parallel_equals_builder_1e6_pt_3_12() {
        let k = keys();
        let es = entries(1_000_000, 1);
        let (want, _) = seq(&k, PARAMS_V1, None, &es);
        let (got, pages) = par(&k, PARAMS_V1, None, es, 65_536);
        assert_eq!(got, want);
        assert_eq!(got.count, 1_000_000);
        assert!(pages.iter().all(|p| p.id.is_none()));
    }

    /// PT-3.12 with sealing: identical pages (chunk IDs, levels, order of levels) and root
    /// `PageRef`, for several parameter sets and chunk sizes (deep trees with tiny params).
    #[test]
    fn parallel_equals_builder_sealed_pt_3_12() {
        let k = keys();
        let sc = SpaceChunking::new(&DedupKey::from_bytes([5; 32]));
        let tiny = Params {
            min: 64,
            target: 256,
            max: 1024,
        };
        for (params, n, chunk) in [
            (tiny, 20_000u64, 1000usize),
            (tiny, 3, 1),
            (tiny, 1, 7),
            (PARAMS_V1, 30_000, 4096),
            (PARAMS_V1, 2_500, 333),
        ] {
            let es = entries(n, 3);
            let (want, wp) = seq(&k, params, Some(&*sc), &es);
            let (got, gp) = par(&k, params, Some(sc.clone()), es, chunk);
            assert_eq!(got, want, "{params:?} {n}");
            let mut w: Vec<(u8, ChunkId)> = wp.iter().map(|p| (p.level, p.r#ref.id)).collect();
            let mut g: Vec<(u8, ChunkId)> = gp.iter().map(|p| (p.level, p.id.unwrap())).collect();
            w.sort();
            g.sort();
            assert_eq!(g, w, "{params:?} {n}");
            for p in &gp {
                assert_eq!(
                    p.ciphertext.len() as u64,
                    fsync_prolly::container_len(u64::from(p.plaintext_len))
                );
            }
        }
    }

    /// PT-3.2: the empty tree is one empty leaf page; one entry gives a level-0 root.
    #[test]
    fn empty_and_single() {
        let k = keys();
        let (r, pages) = par(&k, PARAMS_V1, None, Vec::new(), 10);
        assert_eq!(r, Root::empty(&k));
        assert_eq!(pages.len(), 1);
        let (r, _) = par(&k, PARAMS_V1, None, entries(1, 0), 10);
        assert_eq!(r.level, 0);
        assert_eq!(r.count, 1);
    }

    /// Adversarial input: out-of-order, duplicate, empty and oversize keys are refused
    /// (PT-3.1), also across chunk boundaries.
    #[test]
    fn rejects_bad_entries_pt_3_1() {
        let k = keys();
        let mut sink = |_: Vec<BuiltPage>| Ok(());
        let mut b = ParBuilder::new(&k, PARAMS_V1, None, &NoEdges).unwrap();
        b.push_chunk(vec![(b"b".to_vec(), vec![])], &mut sink)
            .unwrap();
        assert!(
            b.push_chunk(vec![(b"a".to_vec(), vec![])], &mut sink)
                .is_err()
        );
        let mut b = ParBuilder::new(&k, PARAMS_V1, None, &NoEdges).unwrap();
        assert!(
            b.push_chunk(
                vec![(b"a".to_vec(), vec![]), (b"a".to_vec(), vec![])],
                &mut sink
            )
            .is_err()
        );
        let mut b = ParBuilder::new(&k, PARAMS_V1, None, &NoEdges).unwrap();
        assert!(b.push_chunk(vec![(vec![], vec![])], &mut sink).is_err());
        let mut b = ParBuilder::new(&k, PARAMS_V1, None, &NoEdges).unwrap();
        assert!(
            b.push_chunk(vec![(vec![1; 2049], vec![])], &mut sink)
                .is_err()
        );
        let mut b = ParBuilder::new(&k, PARAMS_V1, None, &NoEdges).unwrap();
        assert!(
            b.push_chunk(vec![(vec![1], vec![0; 65_537])], &mut sink)
                .is_err()
        );
        assert!(
            ParBuilder::new(
                &k,
                Params {
                    min: 10,
                    target: 5,
                    max: 20
                },
                None,
                &NoEdges
            )
            .is_err()
        );
    }
}
