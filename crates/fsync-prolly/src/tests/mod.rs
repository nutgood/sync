//! Crate-level tests: build, read, update, diff, integrity, vectors.

use std::collections::{BTreeMap, HashSet};

use fsync_crypto::secret::{DedupKey, MacKey};

use crate::chunker::{ChildRef, Closed, Ent};
use crate::*;

mod build;
mod diff;
mod integrity;
mod read;
mod update;
mod vectors;

pub(crate) fn keys() -> TreeKeys {
    TreeKeys::new(MacKey::from_bytes([1; 32]), MacKey::from_bytes([2; 32]))
}

pub(crate) fn dk(b: u8) -> std::sync::Arc<SpaceChunking> {
    SpaceChunking::new(&DedupKey::from_bytes([b; 32]))
}

pub(crate) const TINY: Params = Params {
    min: 64,
    target: 256,
    max: 1024,
};

pub(crate) fn block<F: core::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
}

pub(crate) type Map = BTreeMap<Vec<u8>, Vec<u8>>;
pub(crate) type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// Builds and seals `m` into `store`; returns the root.
pub(crate) fn build_into(
    store: &MemPageStore,
    k: &TreeKeys,
    p: Params,
    sealer: &dyn PageSealer,
    m: &Map,
) -> Root {
    let mut b = Builder::new(k, p, Some(sealer), &NoEdges);
    let mut out = Vec::new();
    for (key, v) in m {
        b.push(key, v, &mut out).unwrap();
        store.insert_sealed(&out);
        out.clear();
    }
    let root = b.finish(&mut out).unwrap();
    store.insert_sealed(&out);
    root
}

pub(crate) fn hash_only(k: &TreeKeys, p: Params, m: &Map) -> Root {
    let mut b = Builder::new(k, p, None, &NoEdges);
    let mut out = Vec::new();
    for (key, v) in m {
        b.push(key, v, &mut out).unwrap();
    }
    let r = b.finish(&mut out).unwrap();
    assert!(out.is_empty());
    r
}

pub(crate) fn reader<'s>(
    store: &'s MemPageStore,
    k: &TreeKeys,
    p: Params,
    root: &Root,
) -> Reader<&'s MemPageStore> {
    let via = root.page.as_ref().map(|r| r.id).unwrap_or(ChunkId([0; 32]));
    Reader::new(
        store,
        k.clone(),
        p,
        root.clone(),
        via,
        PageCache::new(1 << 20),
    )
}

/// All `(key, value)` of a tree through an unbounded cursor.
pub(crate) fn scan<S: PageStore>(r: &Reader<S>) -> Result<Entries, ProllyError> {
    block(async {
        let mut c = r.range(core::ops::Bound::Unbounded, core::ops::Bound::Unbounded);
        let mut out = Vec::new();
        while let Some(e) = c.next().await? {
            out.push(e);
        }
        Ok(out)
    })
}

/// Sink recording every page it receives.
#[derive(Default)]
pub(crate) struct Collect(pub core::cell::RefCell<Vec<SealedPage>>);

impl PageSink for Collect {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
        self.0.borrow_mut().extend_from_slice(pages);
        Ok(())
    }
}

/// IDs of every page of the tree (verified on the way).
pub(crate) fn page_ids<S: PageStore>(r: &Reader<S>) -> HashSet<ChunkId> {
    let c = Collect::default();
    block(r.prefetch_all(&c)).unwrap();
    c.0.into_inner().iter().map(|p| p.r#ref.id).collect()
}

/// PT-3.2 literally: whole levels with `chunk_level`, hash-only. Returns the root and
/// every page body per level.
pub(crate) fn canonical(k: &TreeKeys, p: &Params, m: &Map) -> (Root, Vec<Vec<Vec<u8>>>) {
    let mut levels = Vec::new();
    let mut es: Vec<Ent> = m
        .iter()
        .map(|(key, v)| Ent::Leaf {
            key: key.clone(),
            value: v.clone(),
        })
        .collect();
    let mut level = 0u8;
    loop {
        // chunk_level(E, level)
        let mut pages: Vec<Vec<Ent>> = Vec::new();
        let mut cur: Vec<Ent> = Vec::new();
        let mut size = 0u64;
        for e in es {
            size += u64::from(e.weight());
            let cut = page::cut_after(k, p, level, e.key(), e.weight(), size, cur.len() + 1);
            cur.push(e);
            if cut {
                pages.push(core::mem::take(&mut cur));
                size = 0;
            }
        }
        if !cur.is_empty() {
            pages.push(cur);
        }
        if pages.is_empty() {
            pages.push(Vec::new());
        }
        let closed: Vec<Closed> = pages
            .into_iter()
            .map(|pg| Closed::new(k, level, pg).unwrap())
            .collect();
        levels.push(closed.iter().map(|c| c.body.clone()).collect());
        if closed.len() == 1 {
            let c = &closed[0];
            return (
                Root {
                    hash: c.hash,
                    level,
                    count: c.count,
                    page: None,
                },
                levels,
            );
        }
        es = closed
            .iter()
            .map(|c| Ent::Branch {
                key: c.last_key().unwrap().to_vec(),
                hash: c.hash,
                count: c.count,
                child: ChildRef::None,
            })
            .collect();
        level += 1;
    }
}

/// Deterministic pseudo-random bytes (splitmix64), for test data only.
pub(crate) struct Rng(pub u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// `n` random entries with 1..=24 byte keys and 0..=max_v byte values.
pub(crate) fn random_map(rng: &mut Rng, n: usize, max_v: usize) -> Map {
    let mut m = Map::new();
    while m.len() < n {
        let kl = 1 + rng.below(24) as usize;
        let vl = rng.below(max_v as u64 + 1) as usize;
        let k = rng.bytes(kl);
        let v = rng.bytes(vl);
        m.insert(k, v);
    }
    m
}
