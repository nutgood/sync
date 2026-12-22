//! PT-3.11 incremental update: `apply(build(A), M) == build(A ⊕ M)` page for page.

use proptest::prelude::*;

use super::*;

/// Applies `m` to the tree at `root` in `store`, seals with `sealer`, stores the new pages.
fn apply_sealed(
    store: &MemPageStore,
    k: &TreeKeys,
    p: Params,
    root: &Root,
    m: &Mutations,
    sealer: &dyn PageSealer,
) -> (Root, Update, Vec<SealedPage>) {
    let r = reader(store, k, p, root);
    let u = block(apply(&r, m)).unwrap();
    let (root2, pages) = seal(u.clone(), sealer, &NoEdges).unwrap();
    store.insert_sealed(&pages);
    (root2, u, pages)
}

fn merged(a: &Map, m: &Mutations) -> Map {
    let mut c = a.clone();
    for (k, v) in m {
        match v {
            Some(v) => {
                c.insert(k.clone(), v.clone());
            }
            None => {
                c.remove(k);
            }
        }
    }
    c
}

/// The full PT-3.11 property for one case: same root (hash, level, count and sealed
/// `PageRef`, hence every page byte-identical) as a fresh build; hash-only root agrees;
/// unchanged pages are reused; contents read back.
fn check_case(p: Params, a: &Map, m: &Mutations) {
    let k = keys();
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, p, &dk(1), a);
    let old_ids = page_ids(&reader(&store, &k, p, &ra));
    let (r2, u, pages) = apply_sealed(&store, &k, p, &ra, m, &dk(1));
    let c = merged(a, m);
    let fresh = MemPageStore::new();
    let rb = build_into(&fresh, &k, p, &dk(1), &c);
    assert_eq!(r2, rb, "apply != build");
    assert_eq!(u.root.hash, rb.hash);
    assert_eq!((u.root.level, u.root.count), (rb.level, rb.count));
    // Page for page: the tree reachable from r2 is exactly the fresh build's page set.
    let got_ids = page_ids(&reader(&store, &k, p, &r2));
    let mut want_ids: Vec<ChunkId> = fresh.ids();
    want_ids.sort();
    let mut got_sorted: Vec<ChunkId> = got_ids.iter().copied().collect();
    got_sorted.sort();
    assert_eq!(got_sorted, want_ids);
    // New pages are exactly the pages not in the old tree.
    let new_ids: HashSet<ChunkId> = pages.iter().map(|s| s.r#ref.id).collect();
    assert_eq!(new_ids.len(), pages.len(), "duplicate new pages");
    for id in &got_ids {
        assert!(
            new_ids.contains(id) ^ old_ids.contains(id),
            "page both new and old"
        );
    }
    for id in &new_ids {
        assert!(got_ids.contains(id), "unreachable new page");
    }
    // Children before parents; the root last when new.
    for (i, np) in u.new_pages.iter().enumerate() {
        for ch in &np.children {
            if let Child::New(j) = ch {
                assert!(*j < i);
            }
        }
    }
    if u.root.page.is_none() {
        assert_eq!(r2.page.as_ref().unwrap().id, pages.last().unwrap().r#ref.id);
    }
    assert_eq!(
        scan(&reader(&store, &k, p, &r2)).unwrap(),
        c.into_iter().collect::<Vec<_>>()
    );
}

fn key_strat() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(0u8..6, 1..7)
}

fn val_strat() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        8 => prop::collection::vec(any::<u8>(), 0..40),
        1 => prop::collection::vec(any::<u8>(), 900..1300),
    ]
}

fn case_strat() -> impl Strategy<Value = (Map, Mutations)> {
    (
        prop::collection::btree_map(key_strat(), val_strat(), 0..400),
        prop::collection::vec(
            (
                any::<prop::sample::Index>(),
                any::<bool>(),
                key_strat(),
                prop::option::weighted(0.6, val_strat()),
            ),
            0..80,
        ),
    )
        .prop_map(|(a, ops)| {
            let keys: Vec<Vec<u8>> = a.keys().cloned().collect();
            let mut m = Mutations::new();
            for (idx, existing, key, v) in ops {
                let key = if existing && !keys.is_empty() {
                    keys[idx.index(keys.len())].clone()
                } else {
                    key
                };
                m.insert(key, v);
            }
            (a, m)
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(160))]

    /// PT-3.11 (MUST): incremental update equals the canonical build, page for page,
    /// with small parameters (deep trees).
    #[test]
    fn apply_equals_build_tiny((a, m) in case_strat()) {
        check_case(TINY, &a, &m);
    }

    /// PT-3.11 with degenerate parameters: min 0, and min == target == max.
    #[test]
    fn apply_equals_build_degenerate((a, m) in case_strat(), which in any::<bool>()) {
        let p = if which {
            Params { min: 0, target: 48, max: 200 }
        } else {
            Params { min: 150, target: 150, max: 150 }
        };
        check_case(p, &a, &m);
    }

    /// PT-3.11 / PT-3.12: the root depends only on the content, not on how it was
    /// reached: any split of the content into batches, applied in any order, with
    /// interleaved puts and deletes of extra keys, gives the bulk build's root.
    #[test]
    fn insertion_order_independent(
        content in prop::collection::btree_map(key_strat(), val_strat(), 0..250),
        extra in prop::collection::btree_map(key_strat(), val_strat(), 0..40),
        seed in any::<u64>(),
        nbatches in 1usize..6,
    ) {
        let k = keys();
        let store = MemPageStore::new();
        let mut root = Root::empty(&k);
        let mut rng = Rng(seed);
        // Ops: put every content entry, put then later delete every extra key that is not
        // part of the content, shuffled into batches.
        let mut ops: Vec<(u64, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        for (key, v) in &content {
            ops.push((rng.next(), key.clone(), Some(v.clone())));
        }
        let mut deletes = Vec::new();
        for (key, v) in &extra {
            if !content.contains_key(key) {
                ops.push((rng.next(), key.clone(), Some(v.clone())));
                deletes.push(key.clone());
            }
        }
        ops.sort_by_key(|o| o.0);
        let per = ops.len().div_ceil(nbatches).max(1);
        let mut batches: Vec<Mutations> = ops
            .chunks(per)
            .map(|c| c.iter().map(|(_, key, v)| (key.clone(), v.clone())).collect())
            .collect();
        batches.push(deletes.into_iter().map(|key| (key, None)).collect());
        let mut first = true;
        for b in &batches {
            let r = if first {
                Reader::empty(&store, k.clone(), TINY, PageCache::new(1 << 20))
            } else {
                reader(&store, &k, TINY, &root)
            };
            first = false;
            let u = block(apply(&r, b)).unwrap();
            let (r2, pages) = seal(u, &dk(1), &NoEdges).unwrap();
            store.insert_sealed(&pages);
            root = r2;
        }
        let fresh = MemPageStore::new();
        let want = build_into(&fresh, &k, TINY, &dk(1), &content);
        prop_assert_eq!(root, want);
    }
}

fn seq_map(n: u32, vlen: usize) -> Map {
    (0..n)
        .map(|i| {
            (
                format!("key{i:06}").into_bytes(),
                vec![(i % 251) as u8; vlen],
            )
        })
        .collect()
}

/// PT-3.11 required cases: delete everything but one key; delete everything.
#[test]
fn delete_all_but_one_and_all() {
    let a = seq_map(2000, 20);
    let mut m: Mutations = a.keys().map(|k| (k.clone(), None)).collect();
    m.remove(b"key001234".as_slice());
    check_case(TINY, &a, &m);
    let mut m2: Mutations = a.keys().map(|k| (k.clone(), None)).collect();
    check_case(TINY, &a, &m2);
    // Keep only the first / the last key.
    m2.remove(b"key000000".as_slice());
    check_case(TINY, &a, &m2);
    let mut m3: Mutations = a.keys().map(|k| (k.clone(), None)).collect();
    m3.remove(b"key001999".as_slice());
    check_case(TINY, &a, &m3);
}

/// PT-3.11 required case: grow from one key (and from empty) to a deep tree.
#[test]
fn grow_from_one_key() {
    let one: Map = [(b"key000500".to_vec(), b"v".to_vec())]
        .into_iter()
        .collect();
    let m: Mutations = seq_map(3000, 16)
        .into_iter()
        .map(|(k, v)| (k, Some(v)))
        .collect();
    check_case(TINY, &one, &m);
    check_case(TINY, &Map::new(), &m);
    check_case(PARAMS_V1, &one, &m);
}

/// PT-3.11 required case: long forced-cut runs (every entry above MAX) with an insert at
/// the start shifting every later cut, and deletes inside the run.
#[test]
fn long_forced_cut_runs() {
    // PT-3.14 adversarial run: keys ground so that no entry is a natural cut at level 0,
    // so every leaf cut is forced at MAX. An insert of another ground key near the start
    // shifts every later forced cut.
    let k = keys();
    let d = TINY.target - TINY.min;
    let ground: Vec<Vec<u8>> = (0..20_000u32)
        .map(|i| format!("g{i:06}").into_bytes())
        .filter(|key| !page::natural(page::prf(&k, 0, key), page::leaf_weight(key, &[5; 8]), d))
        .collect();
    let a: Map = ground[1..1200]
        .iter()
        .map(|key| (key.clone(), vec![5; 8]))
        .collect();
    let (_, levels) = canonical(&k, &TINY, &a);
    // Every level-0 page ends with a forced cut (except possibly the last).
    for body in &levels[0][..levels[0].len() - 1] {
        assert!(body.len() >= TINY.max as usize);
    }
    let mut m = Mutations::new();
    m.insert(ground[0].clone(), Some(vec![5; 8]));
    check_case(TINY, &a, &m);
    let mut m = Mutations::new();
    m.insert(ground[3].clone(), None);
    m.insert(ground[600].clone(), Some(vec![9; 5]));
    check_case(TINY, &a, &m);
    // Entries each above MAX: every page holds one entry at level 0.
    let big = seq_map(200, 1100);
    let mut m = Mutations::new();
    m.insert(b"key000100".to_vec(), None);
    m.insert(b"key000100x".to_vec(), Some(vec![1; 3]));
    check_case(TINY, &big, &m);
}

/// PT-3.7 (MUST): unchanged pages are never re-sealed. Sealing with another DK, the new tree
/// still references every unchanged page by its old `PageRef`; no-op mutations produce no
/// new page at all.
#[test]
fn reuses_old_page_refs_pt_3_7() {
    let k = keys();
    let a = seq_map(5000, 20);
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, TINY, &dk(1), &a);
    let old_ids = page_ids(&reader(&store, &k, TINY, &ra));
    let mut m = Mutations::new();
    // Keep the encoded length fixed. Shortening a value can move a size
    // boundary and legitimately change more than one path to the root.
    let mut changed = a[b"key002500".as_slice()].clone();
    changed[0] ^= 1;
    m.insert(b"key002500".to_vec(), Some(changed));
    let (r2, _u, pages) = apply_sealed(&store, &k, TINY, &ra, &m, &dk(2));
    assert_eq!(pages.len(), usize::from(ra.level) + 1);
    let new_ids: HashSet<ChunkId> = pages.iter().map(|p| p.r#ref.id).collect();
    for id in page_ids(&reader(&store, &k, TINY, &r2)) {
        assert!(new_ids.contains(&id) || old_ids.contains(&id));
    }
    // Same state hash as the DK-1 build (hash independent of DK).
    let fresh = MemPageStore::new();
    assert_eq!(
        r2.hash,
        build_into(&fresh, &k, TINY, &dk(1), &merged(&a, &m)).hash
    );

    // No-op mutations: delete absent keys, rewrite equal values.
    let mut noop = Mutations::new();
    noop.insert(b"absent".to_vec(), None);
    noop.insert(
        b"key000007".to_vec(),
        Some(a[&b"key000007".to_vec()].clone()),
    );
    let r = reader(&store, &k, TINY, &ra);
    let u = block(apply(&r, &noop)).unwrap();
    assert!(u.new_pages.is_empty());
    assert_eq!(u.root, ra);
    // Empty mutation set.
    let u = block(apply(&r, &Mutations::new())).unwrap();
    assert!(u.new_pages.is_empty());
    assert_eq!(u.root, ra);
}

/// PT-3.11 step 1: only pages containing mutations (and pages a run walks into) are read:
/// a single-key update reads O(height) pages.
#[test]
fn reads_only_affected_pages() {
    let k = keys();
    let a = seq_map(20_000, 12);
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, TINY, &dk(1), &a);
    let cs = CountingStore::new(&store);
    let r = Reader::new(
        &cs,
        k.clone(),
        TINY,
        ra.clone(),
        ra.page.as_ref().unwrap().id,
        PageCache::new(0),
    );
    let mut m = Mutations::new();
    m.insert(b"key010001".to_vec(), Some(b"x".to_vec()));
    let u = block(apply(&r, &m)).unwrap();
    let fetched = cs.stats().pages;
    assert!(
        fetched <= 3 * (u64::from(ra.level) + 1),
        "fetched {fetched} pages, height {}",
        ra.level + 1
    );
    assert!(!u.new_pages.is_empty());
}

/// PT-3.11 on the in-memory empty tree, and an update yielding the empty tree.
#[test]
fn empty_tree_updates() {
    let k = keys();
    let store = MemPageStore::new();
    let r = Reader::empty(&store, k.clone(), TINY, PageCache::new(0));
    // Empty mutations on the in-memory empty tree: the empty leaf becomes a new page so the
    // result can be sealed.
    let u = block(apply(&r, &Mutations::new())).unwrap();
    assert_eq!(u.root.hash, Root::empty(&k).hash);
    assert_eq!(u.new_pages.len(), 1);
    let (root, pages) = seal(u, &dk(1), &NoEdges).unwrap();
    assert_eq!(pages.len(), 1);
    store.insert_sealed(&pages);
    // Deleting from a stored empty tree keeps the same page.
    let mut m = Mutations::new();
    m.insert(b"x".to_vec(), None);
    let u = block(apply(&reader(&store, &k, TINY, &root), &m)).unwrap();
    assert!(u.new_pages.is_empty());
    assert_eq!(u.root, root);
}

/// PT-3.1: mutation keys and values are validated before any work.
#[test]
fn apply_rejects_bad_mutations() {
    let k = keys();
    let store = MemPageStore::new();
    let r = Reader::empty(&store, k, TINY, PageCache::new(0));
    for (key, v, want) in [
        (vec![], None, "empty"),
        (vec![1u8; 2049], None, "key"),
        (vec![1u8], Some(vec![0u8; 65537]), "value"),
    ] {
        let mut m = Mutations::new();
        m.insert(key, v);
        let e = block(apply(&r, &m)).unwrap_err();
        match want {
            "empty" => assert!(matches!(e, ProllyError::EmptyKey)),
            "key" => assert!(matches!(e, ProllyError::KeyTooLarge)),
            _ => assert!(matches!(e, ProllyError::ValueTooLarge)),
        }
    }
}

/// PT-3.11 step 6 shrink through old and new pages; then grow again.
#[test]
fn shrink_and_regrow() {
    let a = seq_map(3000, 10);
    // Delete everything except a run at the start: the root shrinks onto old pages.
    let m: Mutations = a.keys().skip(10).map(|k| (k.clone(), None)).collect();
    check_case(TINY, &a, &m);
    // Delete everything except a run in the middle that spans two leaves.
    let m: Mutations = a
        .keys()
        .enumerate()
        .filter(|(i, _)| !(1500..1540).contains(i))
        .map(|(_, k)| (k.clone(), None))
        .collect();
    check_case(TINY, &a, &m);
}

/// Larger randomized cases with PARAMS_V1 (format 1 parameters).
#[test]
fn apply_equals_build_params_v1() {
    let mut rng = Rng(77);
    for round in 0..6 {
        let a = random_map(&mut rng, 4000 + round * 1000, 200);
        let keys: Vec<Vec<u8>> = a.keys().cloned().collect();
        let mut m = Mutations::new();
        for _ in 0..(50 * (round + 1)) {
            match rng.below(3) {
                0 => {
                    m.insert(keys[rng.below(keys.len() as u64) as usize].clone(), None);
                }
                1 => {
                    m.insert(
                        keys[rng.below(keys.len() as u64) as usize].clone(),
                        Some({
                            let n = rng.below(300) as usize;
                            rng.bytes(n)
                        }),
                    );
                }
                _ => {
                    m.insert(
                        {
                            let n = 1 + rng.below(24) as usize;
                            rng.bytes(n)
                        },
                        Some(rng.bytes(30)),
                    );
                }
            }
        }
        check_case(PARAMS_V1, &a, &m);
    }
}

/// PT-3.8 / PT-3.7 `seal`: new leaf pages get the hook's edges, new branch pages their
/// children's chunk IDs (old refs copied, new refs from the pages just sealed).
#[test]
fn seal_edges_pt_3_8() {
    struct FirstByte;
    impl LeafEdges for FirstByte {
        fn edges(&self, _k: &[u8], v: &[u8], out: &mut Vec<ChunkId>) {
            if let Some(b) = v.first() {
                out.push(ChunkId([*b; 32]));
            }
        }
    }
    let k = keys();
    let a = seq_map(3000, 4);
    let store = MemPageStore::new();
    let ra = build_into(&store, &k, TINY, &dk(1), &a);
    let mut m = Mutations::new();
    m.insert(b"key000010".to_vec(), Some(vec![42, 1]));
    m.insert(b"key002000".to_vec(), Some(vec![43]));
    let u = block(apply(&reader(&store, &k, TINY, &ra), &m)).unwrap();
    let (root, pages) = seal(u, &dk(1), &FirstByte).unwrap();
    assert_eq!(
        root.page.as_ref().unwrap().id,
        pages.last().unwrap().r#ref.id
    );
    for sp in &pages {
        let pg = page::decode(&sp.r#ref.open(&sp.ciphertext).unwrap()).unwrap();
        let (e, h) = page_edges(&pg, &FirstByte);
        assert_eq!((&sp.edges, sp.edges_hash), (&e, h));
        assert_eq!(sp.level, pg.level());
        if sp.level == 0 {
            assert!(e.contains(&ChunkId([42; 32])) || e.contains(&ChunkId([43; 32])));
        } else {
            assert_eq!(e.len(), pg.len());
        }
    }
    // A malformed update is rejected, not sealed.
    let u = block(apply(&reader(&store, &k, TINY, &ra), &m)).unwrap();
    let mut bad = u.clone();
    if let Some(np) = bad.new_pages.iter_mut().find(|p| p.level > 0) {
        np.children.pop();
    }
    assert!(seal(bad, &dk(1), &NoEdges).is_err());
}

/// PT-3.11 at scale: 60k entries, format-1 parameters, 600 scattered mutations.
#[test]
fn apply_equals_build_60k() {
    let mut rng = Rng(5150);
    let a: Map = (0..60_000u64)
        .map(|i| {
            let mut key = vec![0x01];
            key.extend_from_slice(&i.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes());
            (key, vec![(i % 251) as u8; (i % 61) as usize])
        })
        .collect();
    let keys: Vec<Vec<u8>> = a.keys().cloned().collect();
    let mut m = Mutations::new();
    for _ in 0..600 {
        let key = keys[rng.below(keys.len() as u64) as usize].clone();
        if rng.below(2) == 0 {
            m.insert(key, None);
        } else {
            m.insert(key, Some(rng.bytes(20)));
        }
    }
    for _ in 0..200 {
        let mut key = vec![0x01];
        key.extend_from_slice(&rng.next().to_be_bytes());
        m.insert(key, Some(vec![1; 9]));
    }
    check_case(PARAMS_V1, &a, &m);
}
