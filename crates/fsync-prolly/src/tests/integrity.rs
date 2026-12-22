//! PT-3.9: every page read is verified; any failure is `ProllyError::Integrity`, never
//! "key absent". Trees here are hand-built: hash-consistent but tampered or non-canonical.

use super::*;

/// No natural cut below 60000 B: small canonical trees are a single leaf.
const NO_CUT: Params = Params {
    min: 60000,
    target: 60000,
    max: 65536,
};
/// Every leaf entry is a natural cut (D = 1).
const ALL_CUT: Params = Params {
    min: 0,
    target: 1,
    max: 65536,
};

fn put(store: &MemPageStore, p: &Page) -> (PageRef, PageHash) {
    let (pt, bl) = page::encode(p).unwrap();
    let (r, ct) = dk(1).seal_page(&pt).unwrap();
    store.insert(r.id, ct);
    (r, page::hash(&keys(), &pt[..bl]))
}

fn lf(keys: &[&str]) -> Page {
    Page::Leaf(
        keys.iter()
            .map(|k| (k.as_bytes().to_vec(), b"v".to_vec()))
            .collect(),
    )
}

fn be(key: &str, h: PageHash, count: u64, r: &PageRef) -> BranchEntry {
    BranchEntry {
        key: key.as_bytes().to_vec(),
        hash: h,
        count,
        child: Some(r.clone()),
    }
}

fn root_page(store: &MemPageStore, p: &Page) -> Root {
    let (r, h) = put(store, p);
    Root {
        hash: h,
        level: p.level(),
        count: p.count(),
        page: Some(r),
    }
}

fn expect_integrity<T: core::fmt::Debug>(res: Result<T, ProllyError>, why: &str) {
    match res {
        Err(ProllyError::Integrity(_, w)) => assert_eq!(w, why),
        other => panic!("expected Integrity({why}), got {other:?}"),
    }
}

/// Two leaves under one root: `[a, b]`, `[c, d]`.
fn split_tree(store: &MemPageStore, l1: &Page, l2: &Page, k1: &str, k2: &str) -> Root {
    let (r1, h1) = put(store, l1);
    let (r2, h2) = put(store, l2);
    root_page(
        store,
        &Page::Branch {
            level: 1,
            entries: vec![be(k1, h1, l1.count(), &r1), be(k2, h2, l2.count(), &r2)],
        },
    )
}

/// PT-3.9 check 5 (local canonicality): a page that ends without a cut while not the
/// rightmost page of its level is rejected when read, though every hash matches.
#[test]
fn non_canonical_missing_cut() {
    let store = MemPageStore::new();
    let root = split_tree(&store, &lf(&["a", "b"]), &lf(&["c", "d"]), "b", "d");
    let r = reader(&store, &keys(), NO_CUT, &root);
    expect_integrity(block(r.get(b"a")), "not canonical: no cut after last entry");
    // The rightmost leaf on its own is locally canonical.
    assert_eq!(block(r.get(b"d")).unwrap(), Some(b"v".to_vec()));
    // A scan hits the bad page.
    expect_integrity(scan(&r), "not canonical: no cut after last entry");
}

/// PT-3.9 check 5: a cut inside a page is rejected.
#[test]
fn non_canonical_cut_inside() {
    let store = MemPageStore::new();
    let root = root_page(&store, &lf(&["a", "b"]));
    let r = reader(&store, &keys(), ALL_CUT, &root);
    expect_integrity(block(r.get(b"a")), "not canonical: cut inside page");
    // The canonical form under ALL_CUT reads fine.
    let store2 = MemPageStore::new();
    let mut m = Map::new();
    m.insert(b"a".to_vec(), b"v".to_vec());
    m.insert(b"b".to_vec(), b"v".to_vec());
    let good = build_into(&store2, &keys(), ALL_CUT, &dk(1), &m);
    assert_eq!(good.level, 1);
    assert_eq!(
        block(reader(&store2, &keys(), ALL_CUT, &good).get(b"a")).unwrap(),
        Some(b"v".to_vec())
    );
}

/// PT-3.9 check 5: a root at level >= 1 with one entry; an empty non-root page.
#[test]
fn root_and_empty_rules() {
    let store = MemPageStore::new();
    let (r1, h1) = put(&store, &lf(&["a"]));
    let root = root_page(
        &store,
        &Page::Branch {
            level: 1,
            entries: vec![be("a", h1, 1, &r1)],
        },
    );
    expect_integrity(
        block(reader(&store, &keys(), NO_CUT, &root).get(b"a")),
        "root branch page with one entry",
    );
    // Empty leaf below a branch: the parent cannot even claim count 0 (decoder), so claim 1.
    let (re, he) = put(&store, &Page::Leaf(vec![]));
    let (rb, hb) = put(&store, &lf(&["b"]));
    let root = root_page(
        &store,
        &Page::Branch {
            level: 1,
            entries: vec![be("a", he, 1, &re), be("b", hb, 1, &rb)],
        },
    );
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "entry count mismatch",
    );
}

/// PT-3.9 check 4: parent key must equal the child's last key; keys must lie above the
/// previous sibling's key; counts must match.
#[test]
fn bounds_and_counts() {
    let store = MemPageStore::new();
    let l1 = lf(&["a"]);
    let l2 = lf(&["b"]);
    let (r1, h1) = put(&store, &l1);
    let (r2, h2) = put(&store, &l2);
    let mk = |es: Vec<BranchEntry>| Page::Branch {
        level: 1,
        entries: es,
    };
    // Parent key differs from the child's last key.
    let root = root_page(&store, &mk(vec![be("a0", h1, 1, &r1), be("b", h2, 1, &r2)]));
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "last key differs from parent entry key",
    );
    // Children swapped: the second child's keys are not above the first entry's key.
    let (r3, h3) = put(&store, &lf(&["c"]));
    let root = root_page(&store, &mk(vec![be("b", h2, 1, &r2), be("c", h1, 1, &r1)]));
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"c")),
        "last key differs from parent entry key",
    );
    // Sibling bound: child [a] placed after entry "b" with key "a"... use a two-key leaf
    // [a, c] under "c" after "b": first key "a" <= "b".
    let store2 = MemPageStore::new();
    let (rb, hb) = put(&store2, &lf(&["b"]));
    let (rac, hac) = put(&store2, &lf(&["a", "c"]));
    let root = root_page(
        &store2,
        &mk(vec![be("b", hb, 1, &rb), be("c", hac, 2, &rac)]),
    );
    expect_integrity(
        block(reader(&store2, &keys(), NO_CUT, &root).get(b"c")),
        "key not above previous sibling's key",
    );
    // Count mismatch.
    let root = root_page(&store, &mk(vec![be("a", h1, 2, &r1), be("c", h3, 1, &r3)]));
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "entry count mismatch",
    );
    // Root count mismatch.
    let mut root = root_page(&store, &mk(vec![be("a", h1, 1, &r1), be("c", h3, 1, &r3)]));
    root.count = 3;
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "entry count mismatch",
    );
}

/// PT-3.9 checks 2-4: unsorted keys inside a page (decoder accepts the shape; the reader
/// rejects the order).
#[test]
fn unsorted_page() {
    let store = MemPageStore::new();
    let p = Page::Leaf(vec![
        (b"b".to_vec(), b"v".to_vec()),
        (b"a".to_vec(), b"v".to_vec()),
    ]);
    // `page::encode` refuses unsorted pages; build the bytes by hand.
    let mut pt = vec![0x83, 0x01, 0x00, 0x82];
    if let Page::Leaf(es) = &p {
        for (k, v) in es {
            pt.push(0x82);
            page::put_bstr(&mut pt, k);
            page::put_bstr(&mut pt, v);
        }
    }
    let bl = pt.len();
    pt.push(0x80);
    let (r, ct) = dk(1).seal_page(&pt).unwrap();
    store.insert(r.id, ct);
    let root = Root {
        hash: page::hash(&keys(), &pt[..bl]),
        level: 0,
        count: 2,
        page: Some(r),
    };
    expect_integrity(
        block(reader(&store, &keys(), NO_CUT, &root).get(b"a")),
        "keys not strictly increasing",
    );
}

/// PT-3.9 check 3: hash and level must match the parent's claim.
#[test]
fn hash_and_level() {
    let store = MemPageStore::new();
    let (r1, h1) = put(&store, &lf(&["a"]));
    let (r2, h2) = put(&store, &lf(&["b"]));
    let mut bad = h1;
    bad.0[0] ^= 1;
    let root = root_page(
        &store,
        &Page::Branch {
            level: 1,
            entries: vec![be("a", bad, 1, &r1), be("b", h2, 1, &r2)],
        },
    );
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "page hash mismatch",
    );
    // Level 2 page pointing straight at leaves.
    let root = root_page(
        &store,
        &Page::Branch {
            level: 2,
            entries: vec![be("a", h1, 1, &r1), be("b", h2, 1, &r2)],
        },
    );
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "page level mismatch",
    );
    // Root hash wrong.
    let mut root = root_page(&store, &lf(&["a"]));
    root.hash.0[5] ^= 1;
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "page hash mismatch",
    );
    // Root level wrong.
    let mut root = root_page(&store, &lf(&["a"]));
    root.level = 1;
    expect_integrity(
        block(reader(&store, &keys(), ALL_CUT, &root).get(b"a")),
        "page level mismatch",
    );
}

/// PT-3.9 check 1: tampered, truncated or replayed ciphertexts and wrong keys are
/// integrity errors, never absent keys.
#[test]
fn tampered_and_replayed_ciphertext() {
    let k = keys();
    let mut rng = Rng(21);
    let m = random_map(&mut rng, 800, 20);
    let store = MemPageStore::new();
    let root = build_into(&store, &k, TINY, &dk(1), &m);
    let ids = store.ids();
    let probe = |store: &MemPageStore| -> Result<(), ProllyError> {
        let r = reader(store, &k, TINY, &root);
        for key in m.keys() {
            assert!(block(r.get(key))?.is_some());
        }
        Ok(())
    };
    probe(&store).unwrap();
    for (n, id) in ids.iter().enumerate().take(12) {
        let orig = store.get(id).unwrap();
        // Bit flip.
        let mut t = orig.clone();
        let pos = n * 7919 % t.len();
        t[pos] ^= 0x40;
        store.insert(*id, t);
        expect_integrity(probe(&store), "chunk id mismatch");
        // Truncation.
        store.insert(*id, orig[..orig.len() - 1].to_vec());
        expect_integrity(probe(&store), "chunk id mismatch");
        // Replay of another valid page under this ID.
        let other = ids[(n + 1) % ids.len()];
        store.insert(*id, store.get(&other).unwrap());
        expect_integrity(probe(&store), "chunk id mismatch");
        store.insert(*id, orig);
    }
    probe(&store).unwrap();
    // Replay of an older tree's root: a reader for the new root with the old root's
    // ciphertext under a forged reference fails the chunk ID or hash check.
    let mut m2 = m.clone();
    m2.insert(b"new".to_vec(), b"x".to_vec());
    let root2 = build_into(&store, &k, TINY, &dk(1), &m2);
    let forged = Root {
        page: root.page.clone(),
        ..root2.clone()
    };
    expect_integrity(
        block(reader(&store, &k, TINY, &forged).get(b"new")),
        "page hash mismatch",
    );
}

/// PT-3.9: an encrypted page under the right ID and key whose plaintext is not a page.
#[test]
fn garbage_plaintext() {
    let store = MemPageStore::new();
    let (r, ct) = dk(1).seal_page(b"not a page").unwrap();
    store.insert(r.id, ct);
    let root = Root {
        hash: PageHash([0; 32]),
        level: 0,
        count: 0,
        page: Some(r),
    };
    expect_integrity(
        block(reader(&store, &keys(), TINY, &root).get(b"a")),
        "expected array",
    );
}

/// Cached pages reached through a parent claiming a different hash are not hits (PT-4.2):
/// the same chunk referenced twice in one tree under different hashes fails PT-3.9 on the
/// second path even though the first path cached it.
#[test]
fn cache_respects_expected_hash() {
    let store = MemPageStore::new();
    let (r1, h1) = put(&store, &lf(&["a"]));
    let mut bad = h1;
    bad.0[1] ^= 1;
    let root = root_page(
        &store,
        &Page::Branch {
            level: 1,
            entries: vec![be("a", h1, 1, &r1), be("b", bad, 1, &r1)],
        },
    );
    let r = reader(&store, &keys(), ALL_CUT, &root);
    assert!(block(r.get(b"a")).unwrap().is_some());
    expect_integrity(block(r.get(b"b")), "page hash mismatch");
    assert!(block(r.get(b"a")).unwrap().is_some());
}
