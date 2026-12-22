//! PT-3.2, PT-3.12 bulk build tests.

use super::*;

/// PT-3.2 / PT-3.12: the streaming builder produces exactly the canonical tree of the
/// literal level-by-level algorithm, for many sizes and parameter sets.
#[test]
fn builder_equals_canonical_pt_3_2() {
    let k = keys();
    let mut rng = Rng(1);
    for p in [
        TINY,
        PARAMS_V1,
        Params {
            min: 0,
            target: 40,
            max: 120,
        },
        Params {
            min: 100,
            target: 100,
            max: 100,
        },
    ] {
        for n in [0usize, 1, 2, 3, 10, 57, 300, 2000] {
            let m = random_map(&mut rng, n, 60);
            let (want, _) = canonical(&k, &p, &m);
            let got = hash_only(&k, p, &m);
            assert_eq!(got, want, "params {p:?} n {n}");
            // Sealed build: same hash, level and count, with a reference.
            let store = MemPageStore::new();
            let sealed = build_into(&store, &k, p, &dk(3), &m);
            assert_eq!(sealed.hash, want.hash);
            assert_eq!((sealed.level, sealed.count), (want.level, want.count));
            assert!(sealed.page.is_some());
        }
    }
}

/// PT-3.2: an empty tree is one empty leaf page; a sealed empty tree has a page.
#[test]
fn empty_tree_pt_3_2() {
    let k = keys();
    let r = hash_only(&k, TINY, &Map::new());
    assert_eq!(r, Root::empty(&k));
    let store = MemPageStore::new();
    let s = build_into(&store, &k, TINY, &dk(1), &Map::new());
    assert_eq!(s.hash, r.hash);
    assert_eq!(store.len(), 1);
    let rd = reader(&store, &k, TINY, &s);
    assert_eq!(scan(&rd).unwrap(), vec![]);
    assert_eq!(block(rd.get(b"x")).unwrap(), None);
}

/// PT-3.2: a root at level >= 1 has >= 2 entries; height grows logarithmically.
#[test]
fn root_rule_and_height() {
    let k = keys();
    let mut rng = Rng(2);
    let m = random_map(&mut rng, 5000, 30);
    let (root, levels) = canonical(&k, &TINY, &m);
    assert!(root.level >= 2);
    assert_eq!(levels.len(), usize::from(root.level) + 1);
    assert_eq!(levels.last().unwrap().len(), 1);
    // The root body is `83 01 <level> <array head of >= 2 entries>`.
    let body = &levels.last().unwrap()[0];
    assert_eq!(body[2], root.level);
    assert!(body[3] >= 0x82);
    // Every non-top level has >= 2 pages.
    for l in &levels[..levels.len() - 1] {
        assert!(l.len() >= 2);
    }
}

/// PT-3.12: keys must be strictly increasing; limits of PT-3.1 are errors, never truncation.
#[test]
fn builder_errors() {
    let k = keys();
    let mut out = Vec::new();
    let mut b = Builder::new(&k, TINY, None, &NoEdges);
    b.push(b"b", b"", &mut out).unwrap();
    assert!(matches!(
        b.push(b"b", b"", &mut out),
        Err(ProllyError::KeyOrder)
    ));
    assert!(matches!(
        b.push(b"a", b"", &mut out),
        Err(ProllyError::KeyOrder)
    ));
    assert!(matches!(
        b.push(b"", b"", &mut out),
        Err(ProllyError::EmptyKey)
    ));
    assert!(matches!(
        b.push(&[b'z'; 2049], b"", &mut out),
        Err(ProllyError::KeyTooLarge)
    ));
    assert!(matches!(
        b.push(b"z", &[0; 65537], &mut out),
        Err(ProllyError::ValueTooLarge)
    ));
    // Maximal key and value are accepted.
    b.push(&[b'z'; 2048], &[0; 65536], &mut out).unwrap();
    assert_eq!(b.len(), 2);
    let r = b.finish(&mut out).unwrap();
    assert_eq!(r.count, 2);
    // Bad parameters.
    let bad = Params {
        min: 5,
        target: 1,
        max: 10,
    };
    let mut b = Builder::new(&k, bad, None, &NoEdges);
    assert!(matches!(
        b.push(b"a", b"", &mut out),
        Err(ProllyError::InvalidParams(_))
    ));
}

/// PT-3.14: forced cuts bound page sizes even with huge entries; level >= 1 pages take at
/// least two entries (progress), so maximal keys still converge to one root.
#[test]
fn forced_cuts_and_progress() {
    let k = keys();
    let mut m = Map::new();
    for i in 0..40u32 {
        let mut key = vec![b'k'; 2048];
        key[..4].copy_from_slice(&i.to_be_bytes());
        m.insert(key, vec![i as u8; 3000]);
    }
    let (want, levels) = canonical(&k, &TINY, &m);
    assert_eq!(hash_only(&k, TINY, &m), want);
    // Each leaf is one entry (every entry is above MAX); branch pages have >= 2 entries,
    // except possibly the last page of a level.
    assert_eq!(levels[0].len(), 40);
    for level in &levels[1..] {
        for body in &level[..level.len() - 1] {
            assert!(body[3] >= 0x82);
        }
    }
    let store = MemPageStore::new();
    let r = build_into(&store, &k, TINY, &dk(1), &m);
    let rd = reader(&store, &k, TINY, &r);
    assert_eq!(scan(&rd).unwrap(), m.into_iter().collect::<Vec<_>>());
}

/// PT-3.12: memory is O(height × MAX): the builder never holds more than a page per level,
/// and sealed pages stream out as they close. Hash-only build of 300k entries.
#[test]
fn streaming_bounded_memory() {
    let k = keys();
    let mut b = Builder::new(&k, PARAMS_V1, None, &NoEdges);
    let mut out = Vec::new();
    let mut max_pending = 0u64;
    for i in 0..300_000u64 {
        let mut key = [0u8; 17];
        key[0] = 1;
        key[1..9].copy_from_slice(&i.to_be_bytes());
        b.push(&key, &[7; 40], &mut out).unwrap();
        let pending: u64 = b.pending_bytes();
        max_pending = max_pending.max(pending);
    }
    let r = b.finish(&mut out).unwrap();
    assert_eq!(r.count, 300_000);
    assert!(r.level >= 2);
    // Each level holds less than MAX + one entry.
    let bound = (u64::from(r.level) + 2) * (u64::from(PARAMS_V1.max) + 200);
    assert!(max_pending < bound, "{max_pending} >= {bound}");
}

/// PT-3.8: leaf edges come from the hook, deduplicated in order of first appearance;
/// branch edges are the children's chunk IDs; `edges_hash` per chunker.md C-14.2.
#[test]
fn page_edges_pt_3_8() {
    struct ValueIds;
    impl LeafEdges for ValueIds {
        fn edges(&self, _k: &[u8], v: &[u8], out: &mut Vec<ChunkId>) {
            for c in v {
                out.push(ChunkId([*c; 32]));
            }
        }
    }
    let k = keys();
    let mut m = Map::new();
    m.insert(b"a".to_vec(), vec![3, 1, 3]);
    m.insert(b"b".to_vec(), vec![2, 1]);
    m.insert(b"c".to_vec(), vec![]);
    let s1 = dk(1);
    let mut b = Builder::new(&k, TINY, Some(&s1 as &dyn PageSealer), &ValueIds);
    let mut out = Vec::new();
    for (key, v) in &m {
        b.push(key, v, &mut out).unwrap();
    }
    b.finish(&mut out).unwrap();
    assert_eq!(out.len(), 1);
    let want = vec![ChunkId([3; 32]), ChunkId([1; 32]), ChunkId([2; 32])];
    assert_eq!(out[0].edges, want);
    let mut cat = Vec::new();
    for e in &want {
        cat.extend_from_slice(&e.0);
    }
    assert_eq!(
        out[0].edges_hash,
        fsync_crypto::hash::hash(fsync_crypto::ctx::EDGES, &[&cat])
    );

    // Branch pages: children in entry order.
    let mut rng = Rng(9);
    let big = random_map(&mut rng, 400, 30);
    let mut b = Builder::new(&k, TINY, Some(&s1 as &dyn PageSealer), &NoEdges);
    let mut out = Vec::new();
    for (key, v) in &big {
        b.push(key, v, &mut out).unwrap();
    }
    b.finish(&mut out).unwrap();
    for sp in out.iter().filter(|s| s.level > 0) {
        let pt = sp.r#ref.open(&sp.ciphertext).unwrap();
        let Page::Branch { entries, .. } = page::decode(&pt).unwrap() else {
            panic!()
        };
        let ids: Vec<ChunkId> = entries
            .iter()
            .map(|e| e.child.as_ref().unwrap().id)
            .collect();
        assert_eq!(sp.edges, ids);
        assert_eq!(sp.edges_hash, fsync_proto::ids::edges_hash(&ids).0);
    }
    for sp in out.iter().filter(|s| s.level == 0) {
        assert!(sp.edges.is_empty());
        assert_eq!(
            sp.edges_hash,
            fsync_crypto::hash::hash(fsync_crypto::ctx::EDGES, &[])
        );
    }
}

/// PT-3.7: sealing is deterministic per DK (identical pages dedup), and differs across
/// DKs while the state hash does not (hash independent of encryption).
#[test]
fn sealing_deterministic_and_hash_independent() {
    let k = keys();
    let mut rng = Rng(4);
    let m = random_map(&mut rng, 500, 50);
    let s1 = MemPageStore::new();
    let s2 = MemPageStore::new();
    let s3 = MemPageStore::new();
    let r1 = build_into(&s1, &k, TINY, &dk(1), &m);
    let r2 = build_into(&s2, &k, TINY, &dk(1), &m);
    let r3 = build_into(&s3, &k, TINY, &dk(2), &m);
    assert_eq!(r1, r2);
    let mut a = s1.ids();
    let mut b = s2.ids();
    a.sort();
    b.sort();
    assert_eq!(a, b);
    assert_eq!(r1.hash, r3.hash);
    assert_ne!(r1.page, r3.page);
}

/// PT-3.12 at scale: 100k entries with format-1 parameters, streaming builder vs the
/// literal PT-3.2 algorithm.
#[test]
fn builder_equals_canonical_100k() {
    let k = keys();
    let m: Map = (0..100_000u64)
        .map(|i| {
            let mut key = vec![0x01];
            key.extend_from_slice(&i.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes());
            (key, vec![(i % 251) as u8; (i % 97) as usize])
        })
        .collect();
    let (want, levels) = canonical(&k, &PARAMS_V1, &m);
    assert!(want.level >= 2);
    assert!(levels[0].len() > 500);
    assert_eq!(hash_only(&k, PARAMS_V1, &m), want);
}
