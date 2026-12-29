//! PT-3.10 reads, PT-4.1 store contract, PT-4.2 cache.

use core::cell::RefCell;
use core::ops::Bound;

use super::*;

fn setup(n: usize, seed: u64) -> (MemPageStore, TreeKeys, Root, Map) {
    let k = keys();
    let mut rng = Rng(seed);
    let m = random_map(&mut rng, n, 40);
    let store = MemPageStore::new();
    let root = build_into(&store, &k, TINY, &dk(1), &m);
    (store, k, root, m)
}

/// PT-3.10 `get`: every present key is found, absent keys are `None`.
#[test]
fn get_pt_3_10() {
    let (store, k, root, m) = setup(3000, 11);
    assert!(root.level >= 2);
    let r = reader(&store, &k, TINY, &root);
    for (key, v) in m.iter().step_by(7) {
        assert_eq!(block(r.get(key)).unwrap().as_ref(), Some(v));
    }
    let mut rng = Rng(99);
    for _ in 0..500 {
        let q = {
            let n = 1 + rng.below(24) as usize;
            rng.bytes(n)
        };
        assert_eq!(block(r.get(&q)).unwrap(), m.get(&q).cloned());
    }
    // Above the last key and below the first.
    assert_eq!(block(r.get(&[0xff; 30])).unwrap(), None);
    assert_eq!(block(r.get(&[0x00])).unwrap(), m.get(&vec![0u8]).cloned());
}

/// PT-3.10 `get` reads `height` pages cold.
#[test]
fn get_reads_height_pages() {
    let (store, k, root, m) = setup(3000, 12);
    let cs = CountingStore::new(&store);
    let r = Reader::new(
        &cs,
        k.clone(),
        TINY,
        root.clone(),
        root.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let key = m.keys().nth(1234).unwrap();
    block(r.get(key)).unwrap();
    // Root and the level below are pinned; with a zero budget the rest is refetched.
    assert_eq!(cs.stats().pages, u64::from(root.level) + 1);
    assert_eq!(cs.stats().calls, u64::from(root.level) + 1);
    cs.reset();
    block(r.get(key)).unwrap();
    assert_eq!(cs.stats().pages, u64::from(root.level) - 1);
}

fn bound(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(x) => Bound::Included(x),
        Bound::Excluded(x) => Bound::Excluded(x),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// PT-3.10 range cursor and `count` agree with a `BTreeMap` for every bound kind.
#[test]
fn range_and_count_pt_3_10() {
    let (store, k, root, m) = setup(2500, 13);
    let r = reader(&store, &k, TINY, &root);
    let keys: Vec<Vec<u8>> = m.keys().cloned().collect();
    let mut rng = Rng(5);
    let pick = |rng: &mut Rng| -> Bound<Vec<u8>> {
        match rng.below(5) {
            0 => Bound::Unbounded,
            1 => Bound::Included(keys[rng.below(keys.len() as u64) as usize].clone()),
            2 => Bound::Excluded(keys[rng.below(keys.len() as u64) as usize].clone()),
            3 => Bound::Included({
                let n = 1 + rng.below(4) as usize;
                rng.bytes(n)
            }),
            _ => Bound::Excluded({
                let n = 1 + rng.below(4) as usize;
                rng.bytes(n)
            }),
        }
    };
    for _ in 0..150 {
        let lo = pick(&mut rng);
        let hi = pick(&mut rng);
        let want: Vec<(Vec<u8>, Vec<u8>)> = m
            .iter()
            .filter(|(key, _)| {
                (match &lo {
                    Bound::Unbounded => true,
                    Bound::Included(x) => *key >= x,
                    Bound::Excluded(x) => *key > x,
                }) && (match &hi {
                    Bound::Unbounded => true,
                    Bound::Included(x) => *key <= x,
                    Bound::Excluded(x) => *key < x,
                })
            })
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect();
        let got = block(async {
            let mut c = r.range(bound(&lo), bound(&hi));
            let mut v = Vec::new();
            while let Some(e) = c.next().await.unwrap() {
                v.push(e);
            }
            // Exhausted cursors stay exhausted.
            assert!(c.next().await.unwrap().is_none());
            v
        });
        assert_eq!(got, want, "lo {lo:?} hi {hi:?}");
        let n = block(r.count(bound(&lo), bound(&hi))).unwrap();
        assert_eq!(n, want.len() as u64, "count lo {lo:?} hi {hi:?}");
    }
    assert_eq!(
        block(r.count(Bound::Unbounded, Bound::Unbounded)).unwrap(),
        m.len() as u64
    );
}

/// Records `(via, ids)` of every call.
#[derive(Default)]
struct ViaStore {
    inner: MemPageStore,
    calls: RefCell<Vec<(ChunkId, Vec<ChunkId>)>>,
}

impl PageStore for ViaStore {
    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        self.calls.borrow_mut().push((*via, ids.to_vec()));
        self.inner.get_pages(via, ids).await
    }
}

/// PT-3.10 / PT-4.1: a full scan fetches sibling pages through their parent, at most 32 per
/// call; the root is fetched through the reader's `via`.
#[test]
fn scan_batches_through_parent() {
    let k = keys();
    let mut rng = Rng(14);
    let m = random_map(&mut rng, 30_000, 10);
    let p = PARAMS_V1;
    let vs = ViaStore::default();
    let root = build_into(&vs.inner, &k, p, &dk(1), &m);
    assert!(root.level >= 2);
    let via = ChunkId([0xee; 32]);
    let r = Reader::new(
        &vs,
        k.clone(),
        p,
        root.clone(),
        via,
        PageCache::new(1 << 24),
    );
    let all = scan(&r).unwrap();
    assert_eq!(all, m.into_iter().collect::<Vec<_>>());
    let calls = vs.calls.borrow().clone();
    assert_eq!(calls[0], (via, vec![root.page.as_ref().unwrap().id]));
    // Parent -> children map from the pages' edge lists.
    let c = Collect::default();
    block(reader(&vs.inner, &k, p, &root).prefetch_all(&c)).unwrap();
    let edges: std::collections::HashMap<ChunkId, Vec<ChunkId>> =
        c.0.into_inner()
            .into_iter()
            .map(|p| (p.r#ref.id, p.edges))
            .collect();
    // Every other call: 1..=32 IDs, all children (edge targets) of `via`.
    let mut pages = 1;
    for (v, ids) in calls.iter().skip(1) {
        assert!(!ids.is_empty() && ids.len() <= FETCH_BATCH);
        let children = &edges[v];
        assert!(ids.iter().all(|id| children.contains(id)));
        pages += ids.len();
    }
    assert_eq!(pages, vs.inner.len());
    // Fewer calls than pages (batching).
    assert!(calls.len() * 4 < vs.inner.len());
}

/// PT-4.2: warm reads are served from the cache; a smaller budget evicts but pinned top
/// levels stay.
#[test]
fn cache_hits() {
    let (store, k, root, m) = setup(3000, 15);
    let cs = CountingStore::new(&store);
    let r = Reader::new(
        &cs,
        k.clone(),
        TINY,
        root.clone(),
        root.page.as_ref().unwrap().id,
        PageCache::new(64 << 20),
    );
    let ks: Vec<&Vec<u8>> = m.keys().step_by(50).collect();
    for key in &ks {
        block(r.get(key)).unwrap();
    }
    let cold = cs.stats();
    cs.reset();
    for key in &ks {
        block(r.get(key)).unwrap();
    }
    assert_eq!(cs.stats().pages, 0);
    assert!(cold.pages > 0);
    r.clear_cache();
    block(r.get(ks[0])).unwrap();
    assert_eq!(cs.stats().pages, u64::from(root.level) + 1);
}

/// PT-8.6 `prefetch_all`: every page once, verified, with correct edges.
#[test]
fn prefetch_all_pt_8_6() {
    let (store, k, root, _) = setup(2000, 16);
    let r = reader(&store, &k, TINY, &root);
    let c = Collect::default();
    let n = block(r.prefetch_all(&c)).unwrap();
    let got = c.0.into_inner();
    assert_eq!(n as usize, got.len());
    assert_eq!(got.len(), store.len());
    let ids: HashSet<ChunkId> = got.iter().map(|p| p.r#ref.id).collect();
    assert_eq!(ids.len(), got.len());
    for p in &got {
        assert_eq!(store.get(&p.r#ref.id).unwrap(), p.ciphertext);
        let (e, h) = page_edges(
            &page::decode(&p.r#ref.open(&p.ciphertext).unwrap()).unwrap(),
            &NoEdges,
        );
        assert_eq!((&p.edges, &p.edges_hash), (&e, &h));
    }
    // A copy of the pages is a complete store.
    let copy = MemPageStore::new();
    copy.insert_sealed(&got);
    assert_eq!(
        scan(&reader(&copy, &k, TINY, &root)).unwrap(),
        scan(&r).unwrap()
    );
    // Empty in-memory tree: nothing to fetch.
    let e = Reader::empty(&store, k.clone(), TINY, PageCache::new(0));
    assert_eq!(block(e.prefetch_all(&Collect::default())).unwrap(), 0);
}

/// Retry the same iterator after a page becomes available. The first descent has
/// already visited at least one branch when the store reports the missing leaf.
#[test]
fn retry_failed_cursor_and_diff_without_losing_position() {
    let (store, k, root, expected) = setup(1500, 817);
    assert!(root.level >= 2);
    let r = reader(&store, &k, TINY, &root);
    let c = Collect::default();
    block(r.prefetch_all(&c)).unwrap();
    let pages = c.0.into_inner();
    let missing: Vec<_> = pages
        .iter()
        .filter(|p| p.level == 0)
        .map(|p| (p.r#ref.id, store.remove(&p.r#ref.id).unwrap()))
        .collect();
    let r = reader(&store, &k, TINY, &root);
    let mut cursor = r.range(Bound::Unbounded, Bound::Unbounded);
    assert!(block(cursor.next()).is_err());
    for (id, bytes) in missing {
        store.insert(id, bytes);
    }
    for (key, value) in &expected {
        assert_eq!(
            block(cursor.next()).unwrap(),
            Some((key.clone(), value.clone()))
        );
    }
    assert_eq!(block(cursor.next()).unwrap(), None);

    let empty = build_into(&store, &k, TINY, &dk(1), &Map::new());
    let a = reader(&store, &k, TINY, &root);
    let b = reader(&store, &k, TINY, &empty);
    let mut d = diff(&a, &b);
    let id = root.page.as_ref().unwrap().id;
    let bytes = store.remove(&id).unwrap();
    assert!(block(d.next()).is_err());
    store.insert(id, bytes);
    for (key, value) in expected {
        assert_eq!(block(d.next()).unwrap(), Some((key, Some(value), None)));
    }
    assert_eq!(block(d.next()).unwrap(), None);
}

/// Fails the calls selected by `fail`, counted from creation.
struct Flaky<'a> {
    inner: &'a MemPageStore,
    call: core::cell::Cell<u64>,
    fail: fn(u64) -> bool,
}

impl PageStore for Flaky<'_> {
    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        let n = self.call.get();
        self.call.set(n + 1);
        if (self.fail)(n) {
            return Err(StoreError::Transport("flaky".into()));
        }
        self.inner.get_pages(via, ids).await
    }
}

/// A read hint only tunes prefetch. A scan returns the same rows for any hint and keeps
/// its position when any of its fetches fails. A long scan with a small hint recovers its
/// read-ahead, while a single read still fetches one path.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn read_hint_is_only_a_hint() {
    let (store, k, root, m) = setup(3000, 23);
    let all: Entries = m.into_iter().collect();
    let via = root.page.as_ref().unwrap().id;
    let mut plain = 0;
    for hint in [usize::MAX, 0, 1, 100] {
        let flaky = Flaky {
            inner: &store,
            call: Default::default(),
            fail: |n| n % 2 == 0,
        };
        let r = Reader::new(
            &flaky,
            k.clone(),
            TINY,
            root.clone(),
            via,
            PageCache::new(1 << 24),
        );
        let lo = &all[40].0;
        let mut c = r
            .range(Bound::Excluded(lo.as_slice()), Bound::Unbounded)
            .with_read_hint(hint);
        let (mut got, mut failed) = (Vec::new(), 0);
        loop {
            match block(c.next()) {
                Ok(Some(e)) => got.push(e),
                Ok(None) => break,
                Err(ProllyError::Store(StoreError::Transport(_))) if failed < 3000 => failed += 1,
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(got, all[41..]);
        assert!(failed > 10);

        let cs = CountingStore::new(&store);
        let r = Reader::new(
            &cs,
            k.clone(),
            TINY,
            root.clone(),
            via,
            PageCache::new(1 << 24),
        );
        let mut c = r
            .range(Bound::Unbounded, Bound::Unbounded)
            .with_read_hint(hint);
        block(c.next()).unwrap();
        if hint <= 1 {
            assert_eq!(cs.stats().pages, u64::from(root.level) + 1);
        }
        while block(c.next()).unwrap().is_some() {}
        assert_eq!(cs.stats().pages as usize, store.len());
        if hint == usize::MAX {
            plain = cs.stats().calls;
        }
        assert!(cs.stats().calls <= plain + 16, "{hint}: {:?}", cs.stats());
    }
}

/// Yields once per call, so that concurrent calls overlap.
struct Slow<'a> {
    inner: CountingStore<&'a MemPageStore>,
    open: core::cell::Cell<usize>,
    most: core::cell::Cell<usize>,
    largest: core::cell::Cell<usize>,
}

impl PageStore for Slow<'_> {
    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        self.open.set(self.open.get() + 1);
        self.most.set(self.most.get().max(self.open.get()));
        self.largest.set(self.largest.get().max(ids.len()));
        let mut waited = false;
        core::future::poll_fn(|cx| {
            if core::mem::replace(&mut waited, true) {
                return core::task::Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        })
        .await;
        self.open.set(self.open.get() - 1);
        self.inner.get_pages(via, ids).await
    }
}

/// A batched lookup agrees with `get` for unsorted, repeated and absent keys, reads each
/// page once, and bounds both its request size and its concurrency.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn get_many_matches_get() {
    let (store, k, root, m) = setup(3000, 24);
    let mut rng = Rng(7);
    let present: Vec<_> = m.keys().cloned().collect();
    let mut keys: Vec<Vec<u8>> = (0..600)
        .map(|_| present[rng.below(3000) as usize].clone())
        .collect();
    keys.extend((0..100).map(|_| rng.bytes(5)));
    keys.extend([vec![], vec![0xff; 30], keys[0].clone()]);
    let want: Vec<_> = keys.iter().map(|key| m.get(key).cloned()).collect();

    let cs = CountingStore::new(&store);
    let new = |cache| {
        Reader::new(
            &cs,
            k.clone(),
            TINY,
            root.clone(),
            root.page.as_ref().unwrap().id,
            PageCache::new(cache),
        )
    };
    let r = new(1 << 24);
    let one_by_one: Vec<_> = keys.iter().map(|key| block(r.get(key)).unwrap()).collect();
    assert_eq!(one_by_one, want);
    let single = cs.stats();

    let slow = Slow {
        inner: CountingStore::new(&store),
        open: Default::default(),
        most: Default::default(),
        largest: Default::default(),
    };
    // Works the same without room to cache the leaves.
    for cache in [1 << 24, 0] {
        slow.inner.reset();
        let r = Reader::new(
            &slow,
            k.clone(),
            TINY,
            root.clone(),
            root.page.as_ref().unwrap().id,
            PageCache::new(cache),
        );
        assert_eq!(block(r.get_many(&keys)).unwrap(), want);
        let many = slow.inner.stats();
        assert_eq!(many.pages, single.pages);
        assert!(many.calls * 3 < single.calls * 2, "{many:?} {single:?}");
        assert!((2..=4).contains(&slow.most.get()));
        assert!(slow.largest.get() <= FETCH_BATCH);
        if cache > 0 {
            slow.inner.reset();
            assert_eq!(block(r.get_many(&keys)).unwrap(), want);
            assert_eq!(slow.inner.stats().calls, 0);
        }
    }

    // No keys, no reads. The empty tree and a tree of one leaf have no branch pages.
    cs.reset();
    assert!(block(new(0).get_many::<Vec<u8>>(&[])).unwrap().is_empty());
    assert_eq!(cs.stats().calls, 0);
    let e = Reader::empty(&store, k.clone(), TINY, PageCache::new(0));
    assert_eq!(block(e.get_many(&keys[..2])).unwrap(), [None, None]);
    let leaf = Map::from([(b"a".to_vec(), vec![1])]);
    let leaf_root = build_into(&store, &k, TINY, &dk(1), &leaf);
    let r = reader(&store, &k, TINY, &leaf_root);
    assert_eq!(
        block(r.get_many(&[&b"b"[..], b"a", b"a"])).unwrap(),
        [None, Some(vec![1]), Some(vec![1])]
    );
}

/// A failed batched lookup is an error for the first missing page in key order, never an
/// absent key. A retry keeps what was already read and succeeds once the page is back.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn get_many_missing_page_and_retry() {
    let (store, k, root, m) = setup(3000, 25);
    let c = Collect::default();
    block(reader(&store, &k, TINY, &root).prefetch_all(&c)).unwrap();
    let leaves: Vec<_> =
        c.0.into_inner()
            .into_iter()
            .filter(|p| p.level == 0)
            .map(|p| p.r#ref.id)
            .collect();
    let first = leaves[leaves.len() / 2];
    let second = leaves[leaves.len() * 3 / 4];
    let gone = [first, second].map(|id| (id, store.remove(&id).unwrap()));
    let cs = CountingStore::new(&store);
    let r = Reader::new(
        &cs,
        k.clone(),
        TINY,
        root.clone(),
        root.page.as_ref().unwrap().id,
        PageCache::new(1 << 24),
    );
    let keys: Vec<_> = m.keys().rev().cloned().collect();
    let want: Vec<_> = m.values().rev().cloned().map(Some).collect();
    for (id, bytes) in gone {
        match block(r.get_many(&keys)) {
            Err(ProllyError::Store(StoreError::NotFound(got))) => assert_eq!(got, id),
            other => panic!("{other:?}"),
        }
        store.insert(id, bytes);
    }
    let before = cs.stats().pages;
    assert_eq!(block(r.get_many(&keys)).unwrap(), want);
    assert!(cs.stats().pages - before < store.len() as u64 / 2);

    // Each call can fail in turn without changing the result.
    let flaky = Flaky {
        inner: &store,
        call: Default::default(),
        fail: |n| n % 3 != 2,
    };
    let r = Reader::new(
        &flaky,
        k.clone(),
        TINY,
        root.clone(),
        root.page.as_ref().unwrap().id,
        PageCache::new(1 << 24),
    );
    let got = (0..1000).find_map(|_| block(r.get_many(&keys)).ok());
    assert_eq!(got, Some(want));

    // A damaged page fails verification.
    let mut bytes = store.get(&first).unwrap();
    let n = bytes.len();
    bytes[n / 2] ^= 1;
    store.insert(first, bytes);
    let r = reader(&store, &k, TINY, &root);
    assert!(matches!(
        block(r.get_many(&keys)),
        Err(ProllyError::Integrity(..))
    ));
}

/// PT-4.1: a missing page is a store error, never "key absent".
#[test]
fn missing_page_is_error() {
    let (store, k, root, m) = setup(1500, 17);
    // Remove one leaf page.
    let c = Collect::default();
    block(reader(&store, &k, TINY, &root).prefetch_all(&c)).unwrap();
    let leaf =
        c.0.into_inner()
            .into_iter()
            .find(|p| p.level == 0)
            .unwrap()
            .r#ref
            .id;
    store.remove(&leaf);
    let r = reader(&store, &k, TINY, &root);
    let mut saw = false;
    for key in m.keys() {
        match block(r.get(key)) {
            Ok(v) => assert!(v.is_some()),
            Err(ProllyError::Store(StoreError::NotFound(id))) => {
                assert_eq!(id, leaf);
                saw = true;
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert!(saw);
    assert!(matches!(
        scan(&r),
        Err(ProllyError::Store(StoreError::NotFound(_)))
    ));
}

/// A store answering with the wrong number of pages is an error.
#[test]
fn store_contract_violation() {
    struct Short(MemPageStore);
    impl PageStore for Short {
        async fn get_pages(
            &self,
            via: &ChunkId,
            ids: &[ChunkId],
        ) -> Result<Vec<Vec<u8>>, StoreError> {
            let mut v = self.0.get_pages(via, ids).await?;
            v.pop();
            Ok(v)
        }
    }
    let k = keys();
    let s = Short(MemPageStore::new());
    let root = build_into(&s.0, &k, TINY, &dk(1), &random_map(&mut Rng(3), 50, 5));
    let r = Reader::new(
        &s,
        k,
        TINY,
        root.clone(),
        root.page.unwrap().id,
        PageCache::new(0),
    );
    assert!(matches!(
        block(r.get(b"a")),
        Err(ProllyError::Store(StoreError::Transport(_)))
    ));
}

/// A hash-only root cannot be read.
#[test]
fn unsealed_root() {
    let k = keys();
    let m = random_map(&mut Rng(3), 50, 5);
    let root = hash_only(&k, TINY, &m);
    let store = MemPageStore::new();
    let r = Reader::new(&store, k, TINY, root, ChunkId([0; 32]), PageCache::new(0));
    assert!(matches!(block(r.get(b"a")), Err(ProllyError::Unsealed)));
}

/// PT-4.1 `CountingStore`: counts calls, pages and bytes; `reset` zeroes them.
#[test]
fn counting_store_pt_4_1() {
    let s = MemPageStore::new();
    s.insert(ChunkId([1; 32]), vec![0; 10]);
    s.insert(ChunkId([2; 32]), vec![0; 5]);
    let c = CountingStore::new(&s);
    let v = block(c.get_pages(&ChunkId([0; 32]), &[ChunkId([1; 32]), ChunkId([2; 32])])).unwrap();
    assert_eq!(v, vec![vec![0; 10], vec![0; 5]]);
    assert_eq!(
        c.stats(),
        StoreStats {
            calls: 1,
            pages: 2,
            bytes: 15
        }
    );
    assert!(matches!(
        block(c.get_pages(&ChunkId([0; 32]), &[ChunkId([3; 32])])),
        Err(StoreError::NotFound(id)) if id == ChunkId([3; 32])
    ));
    assert_eq!(c.stats().calls, 2);
    c.reset();
    assert_eq!(c.stats(), StoreStats::default());
    assert_eq!(s.len(), 2);
    assert!(s.remove(&ChunkId([1; 32])).is_some());
    assert_eq!(s.len(), 1);
}
