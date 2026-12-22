//! PT-3.13 diff and PT-8.5 step 4 storage verification.

use proptest::prelude::*;

use super::*;

fn naive(a: &Map, b: &Map) -> Vec<DiffEntry> {
    let mut keys: Vec<&Vec<u8>> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter_map(|k| {
            let (x, y) = (a.get(k), b.get(k));
            (x != y).then(|| (k.clone(), x.cloned(), y.cloned()))
        })
        .collect()
}

fn run_diff<S: PageStore, T: PageStore>(a: &Reader<S>, b: &Reader<T>) -> Vec<DiffEntry> {
    block(async {
        let mut d = diff(a, b);
        let mut v = Vec::new();
        while let Some(e) = d.next().await.unwrap() {
            v.push(e);
        }
        assert!(d.next().await.unwrap().is_none());
        v
    })
}

fn apply_store(store: &MemPageStore, root: &Root, a: &Map, m: &Mutations) -> (Root, Map, usize) {
    let k = keys();
    let u = block(apply(&reader(store, &k, TINY, root), m)).unwrap();
    let (r2, pages) = seal(u, &dk(1), &NoEdges).unwrap();
    store.insert_sealed(&pages);
    let mut c = a.clone();
    for (key, v) in m {
        match v {
            Some(v) => c.insert(key.clone(), v.clone()),
            None => c.remove(key),
        };
    }
    (r2, c, pages.len())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// PT-3.13: diff of a tree and its update equals the map difference, both ways.
    #[test]
    fn diff_matches_naive(
        a in prop::collection::btree_map(prop::collection::vec(0u8..8, 1..6), prop::collection::vec(any::<u8>(), 0..30), 0..400),
        ops in prop::collection::vec((prop::collection::vec(0u8..8, 1..6), prop::option::of(prop::collection::vec(any::<u8>(), 0..30))), 0..60),
    ) {
        let k = keys();
        let store = MemPageStore::new();
        let ra = build_into(&store, &k, TINY, &dk(1), &a);
        let m: Mutations = ops.into_iter().collect();
        let (rb, b, _) = apply_store(&store, &ra, &a, &m);
        let x = reader(&store, &k, TINY, &ra);
        let y = reader(&store, &k, TINY, &rb);
        prop_assert_eq!(run_diff(&x, &y), naive(&a, &b));
        prop_assert_eq!(run_diff(&y, &x), naive(&b, &a));
        prop_assert_eq!(run_diff(&x, &x), vec![]);
        // PT-8.5 step 4 on an honest update.
        block(verify_stored(&x, &y)).unwrap();
    }
}

/// PT-3.13 on unrelated trees, empty trees and trees in different stores.
#[test]
fn diff_unrelated_and_empty() {
    let k = keys();
    let mut rng = Rng(31);
    let a = random_map(&mut rng, 700, 20);
    let b = random_map(&mut rng, 900, 20);
    let sa = MemPageStore::new();
    let sb = MemPageStore::new();
    let ra = build_into(&sa, &k, TINY, &dk(1), &a);
    let rb = build_into(&sb, &k, TINY, &dk(2), &b);
    let x = reader(&sa, &k, TINY, &ra);
    let y = reader(&sb, &k, TINY, &rb);
    assert_eq!(run_diff(&x, &y), naive(&a, &b));
    let e = Reader::empty(&sa, k.clone(), TINY, PageCache::new(0));
    assert_eq!(run_diff(&e, &y), naive(&Map::new(), &b));
    assert_eq!(run_diff(&x, &e), naive(&a, &Map::new()));
    assert_eq!(run_diff(&e, &e), vec![]);
    // Same content under different DKs: equal hashes, nothing to read beyond the roots.
    let sc = MemPageStore::new();
    let rc = build_into(&sc, &k, TINY, &dk(3), &a);
    let cs = CountingStore::new(&sc);
    let z = Reader::new(
        &cs,
        k.clone(),
        TINY,
        rc.clone(),
        rc.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    assert_eq!(run_diff(&x, &z), vec![]);
    assert_eq!(cs.stats().pages, 0);
}

/// PT-3.13: cost proportional to the number of differing pages.
#[test]
fn diff_cost_is_local() {
    let k = keys();
    let a: Map = (0..20_000u32)
        .map(|i| (format!("k{i:06}").into_bytes(), vec![1; 10]))
        .collect();
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, TINY, &dk(1), &a);
    let mut m = Mutations::new();
    m.insert(b"k012345".to_vec(), Some(b"x".to_vec()));
    let (rb, b, _) = apply_store(&store, &ra, &a, &m);
    let ca = CountingStore::new(&store);
    let cb = CountingStore::new(&store);
    let x = Reader::new(
        &ca,
        k.clone(),
        TINY,
        ra.clone(),
        ra.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let y = Reader::new(
        &cb,
        k.clone(),
        TINY,
        rb.clone(),
        rb.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    assert_eq!(run_diff(&x, &y), naive(&a, &b));
    let h = u64::from(ra.level) + 1;
    assert!(ca.stats().pages <= 3 * h, "{:?}", ca.stats());
    assert!(cb.stats().pages <= 3 * h, "{:?}", cb.stats());
}

/// PT-8.5 step 4: an honest checkpointer's tree is verified by reading only its new pages
/// (plus the matching pages of the previous tree).
#[test]
fn verify_stored_reads_only_new_pages() {
    let k = keys();
    let a: Map = (0..20_000u32)
        .map(|i| (format!("k{i:06}").into_bytes(), vec![1; 10]))
        .collect();
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, TINY, &dk(1), &a);
    let mut m = Mutations::new();
    for i in [5u32, 9000, 9001, 15_000] {
        m.insert(format!("k{i:06}").into_bytes(), Some(b"y".to_vec()));
    }
    let (rb, _, new_pages) = apply_store(&store, &ra, &a, &m);
    let ca = CountingStore::new(&store);
    let cb = CountingStore::new(&store);
    let x = Reader::new(
        &ca,
        k.clone(),
        TINY,
        ra.clone(),
        ra.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let y = Reader::new(
        &cb,
        k.clone(),
        TINY,
        rb.clone(),
        rb.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let st = block(verify_stored(&x, &y)).unwrap();
    assert_eq!(cb.stats().pages, new_pages as u64);
    assert!(ca.stats().pages <= new_pages as u64);
    assert_eq!(st.pages_fetched, ca.stats().pages + cb.stats().pages);
    assert_eq!(st.bytes_fetched, ca.stats().bytes + cb.stats().bytes);
    // Identical roots.
    let ca2 = CountingStore::new(&store);
    let x2 = Reader::new(
        &ca2,
        k.clone(),
        TINY,
        ra.clone(),
        ra.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let cb2 = CountingStore::new(&store);
    let y2 = Reader::new(
        &cb2,
        k.clone(),
        TINY,
        ra.clone(),
        ra.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let st = block(verify_stored(&x2, &y2)).unwrap();
    // Identical roots: only `next`'s root page is read (its `count` is checked).
    assert_eq!(ca2.stats().pages, 0);
    assert_eq!(cb2.stats().pages, 1);
    assert_eq!(st.pages_fetched, 1);
}

/// PT-8.5 step 4: a reused root (or a reused subtree of the previous tree promoted to
/// root) whose `CheckpointRoot` carries a wrong `count` is rejected, not accepted with
/// zero reads (the count is not covered by the page hash).
#[test]
fn verify_stored_rejects_reused_root_with_wrong_count() {
    let k = keys();
    let a: Map = (0..3000u32)
        .map(|i| (format!("key{i:06}").into_bytes(), vec![2; 8]))
        .collect();
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, TINY, &dk(1), &a);
    let x = reader(&store, &k, TINY, &ra);
    let honest = reader(&store, &k, TINY, &ra);
    block(verify_stored(&x, &honest)).unwrap();
    for delta in [1i64, -1] {
        let mut bad = ra.clone();
        bad.count = (bad.count as i64 + delta) as u64;
        let y = reader(&store, &k, TINY, &bad);
        assert!(matches!(
            block(verify_stored(&x, &y)),
            Err(ProllyError::Integrity(_, "entry count mismatch"))
        ));
    }
    // A child subtree of `prev` reused as `next`'s root, with the parent entry's count
    // altered.
    let root = block(x.root_node()).unwrap();
    let es = root.branch().unwrap();
    let e = &es[es.len() - 1];
    let sub = Root {
        hash: e.hash,
        level: ra.level - 1,
        count: e.count + 1,
        page: e.child.clone(),
    };
    let y = reader(&store, &k, TINY, &sub);
    let r = block(verify_stored(&x, &y));
    assert!(matches!(r, Err(ProllyError::Integrity(..))), "{r:?}");
}

/// PT-8.5 step 4: pages with equal hashes but different `PageRef`s are not skipped (a
/// checkpointer that re-sealed everything is fully re-read), and still verify.
#[test]
fn verify_stored_resealed_reads_everything() {
    let k = keys();
    let mut rng = Rng(33);
    let a = random_map(&mut rng, 1500, 20);
    let s1 = MemPageStore::new();
    let ra = build_into(&s1, &k, TINY, &dk(1), &a);
    let rb = build_into(&s1, &k, TINY, &dk(2), &a);
    assert_eq!(ra.hash, rb.hash);
    let all_b = page_ids(&reader(&s1, &k, TINY, &rb)).len() as u64;
    let cb = CountingStore::new(&s1);
    let x = Reader::new(
        CountingStore::new(&s1),
        k.clone(),
        TINY,
        ra.clone(),
        ra.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let y = Reader::new(
        cb,
        k.clone(),
        TINY,
        rb.clone(),
        rb.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    block(verify_stored(&x, &y)).unwrap();
    assert_eq!(y.store().stats().pages, all_b);
}

/// PT-8.5 step 4 rejects a stored tree that is hash-consistent but not canonical, and a
/// tampered page, with `ProllyError::Integrity`.
#[test]
fn verify_stored_rejects_bad_trees() {
    let k = keys();
    let mut rng = Rng(34);
    let a = random_map(&mut rng, 1500, 20);
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, TINY, &dk(1), &a);
    // Same content chunked with other parameters: valid pages, wrong shape for TINY.
    let rb = build_into(&store, &k, PARAMS_V1, &dk(1), &a);
    let x = reader(&store, &k, TINY, &ra);
    let y = reader(&store, &k, TINY, &rb);
    assert!(matches!(
        block(verify_stored(&x, &y)),
        Err(ProllyError::Integrity(_, _))
    ));
    // Tampered new page.
    let mut m = Mutations::new();
    m.insert(b"zzz".to_vec(), Some(b"1".to_vec()));
    let u = block(apply(&x, &m)).unwrap();
    let (rc, pages) = seal(u, &dk(1), &NoEdges).unwrap();
    store.insert_sealed(&pages);
    let victim = pages[0].r#ref.id;
    let mut ct = store.get(&victim).unwrap();
    ct[10] ^= 1;
    store.insert(victim, ct);
    let z = reader(&store, &k, TINY, &rc);
    assert!(matches!(
        block(verify_stored(&x, &z)),
        Err(ProllyError::Integrity(_, "chunk id mismatch"))
    ));
}
