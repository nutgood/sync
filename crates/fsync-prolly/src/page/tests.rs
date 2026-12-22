//! Page format, weights, boundary rule and hash tests (PT-3.1, PT-3.3, PT-3.5, PT-3.6).

use super::*;
use fsync_crypto::hash as chash;
use fsync_crypto::secret::MacKey;
use proptest::prelude::*;

fn keys() -> TreeKeys {
    TreeKeys::new(MacKey::from_bytes([1; 32]), MacKey::from_bytes([2; 32]))
}

fn pref(i: u8) -> PageRef {
    PageRef {
        id: ChunkId([i; 32]),
        ck: ChunkKey::from_bytes([i.wrapping_add(1); 32]),
        nonce: [i.wrapping_add(2); 19],
    }
}

fn leaf(es: &[(&[u8], &[u8])]) -> Page {
    Page::Leaf(es.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect())
}

/// PT-3.5 vector anchor: the PT-5.4 empty-space tree leaf page.
#[test]
fn vector_anchor_pt_3_5() {
    let mut k = vec![0x01];
    k.extend([0u8; 16]);
    let p = leaf(&[(&k, &[0xA1, 0x02, 0x00])]);
    let (pt, body_len) = encode(&p).unwrap();
    let mut want = vec![0x83, 0x01, 0x00, 0x81, 0x82, 0x51, 0x01];
    want.extend([0u8; 16]);
    want.extend([0x43, 0xA1, 0x02, 0x00]);
    assert_eq!(want.len(), 27);
    assert_eq!(&pt[..body_len], &want[..]);
    assert_eq!(&pt[body_len..], &[0x80]);
    assert_eq!(decode_parts(&pt).unwrap(), (p, 27));
}

/// PT-3.1 weight example: 17 B key and 3 B value weigh 23; a `PageRef` encodes in 89 B.
#[test]
fn weights_pt_3_1() {
    assert_eq!(leaf_weight(&[0; 17], &[0; 3]), 23);
    // Weight equals the encoded entry length, across head-size boundaries.
    for (kl, vl) in [(1, 0), (23, 23), (24, 24), (255, 256), (2048, 65536)] {
        let p = leaf(&[(&vec![1u8; kl], &vec![0u8; vl])]);
        let body = encode_body(&p).unwrap();
        let entry_len = body.len() - (1 + 1 + 1 + head_len(1) as usize);
        assert_eq!(
            leaf_weight(&vec![1u8; kl], &vec![0u8; vl]) as usize,
            entry_len
        );
    }
    // Branch: encoded [key, hash, count] plus the 89-byte PageRef.
    for (kl, count) in [(1usize, 1u64), (30, 24), (300, 70_000), (2048, u64::MAX)] {
        let key = vec![5u8; kl];
        let p = Page::Branch {
            level: 1,
            entries: vec![BranchEntry {
                key: key.clone(),
                hash: PageHash([3; 32]),
                count,
                child: Some(pref(1)),
            }],
        };
        let (pt, body_len) = encode(&p).unwrap();
        let entry_len = body_len - 4; // 83 01 01 81
        let refs_len = pt.len() - body_len - 1; // 81 then one PageRef
        assert_eq!(refs_len, PAGE_REF_LEN as usize);
        assert_eq!(branch_weight(&key, count) as usize, entry_len + 89);
    }
}

/// PT-3.3 boundary PRF definition.
#[test]
fn prf_definition_pt_3_3() {
    let k = keys();
    let m = chash::mac(&[2; 32], ctx::PROLLY_BOUNDARY, &[&[7u8], b"abc"]);
    assert_eq!(
        prf(&k, 7, b"abc"),
        u64::from_le_bytes(m[..8].try_into().unwrap())
    );
    // The level is part of the input.
    assert_ne!(prf(&k, 0, b"abc"), prf(&k, 1, b"abc"));
}

/// PT-3.6 page hash definition and the empty tree's hash.
#[test]
fn hash_definition_pt_3_6() {
    let k = keys();
    assert_eq!(
        hash(&k, b"body").0,
        chash::mac(&[1; 32], ctx::PROLLY_PAGE, &[b"body"])
    );
    let (pt, bl) = encode(&Page::Leaf(vec![])).unwrap();
    assert_eq!(pt, [0x83, 0x01, 0x00, 0x80, 0x80]);
    assert_eq!(&pt[..bl], &EMPTY_BODY);
    assert_eq!(empty_hash(&k), hash(&k, &EMPTY_BODY));
}

/// PT-3.3 `natural`: integer arithmetic, `prf * D < w << 64`.
#[test]
fn natural_integer_rule() {
    // w / D is the per-entry probability: prf below (w << 64) / D hits.
    let d = 3072u32;
    let w = 23u32;
    let threshold = ((u128::from(w) << 64) / u128::from(d)) as u64;
    assert!(natural(threshold - 1, w, d));
    assert!(natural(threshold, w, d) == (u128::from(threshold) * 3072 < 23u128 << 64));
    assert!(!natural(threshold + 1, w, d));
    assert!(natural(0, 1, d));
    assert!(!natural(u64::MAX, 1, d));
    // w >= D: always natural.
    assert!(natural(u64::MAX, d, d));
    // D == 0 (min == target): always natural.
    assert!(natural(u64::MAX, 1, 0));
}

/// PT-3.3 `cut_after`: `n >= 2` at levels >= 1, forced at MAX, none below MIN.
#[test]
fn cut_after_rules_pt_3_3() {
    let k = keys();
    let p = Params {
        min: 100,
        target: 200,
        max: 300,
    };
    for level in 0..3u8 {
        for key in [b"a".as_slice(), b"b", b"zz"] {
            // Below MIN: never.
            assert!(!cut_after(&k, &p, level, key, 10, 99, 5));
            // At or above MAX: always (with n >= 2 at branch levels).
            assert!(cut_after(&k, &p, level, key, 10, 300, 2));
            assert!(cut_after(&k, &p, level, key, 10, 10_000, 2));
            // Between: the PRF decides.
            let nat = natural(prf(&k, level, key), 10, 100);
            assert_eq!(cut_after(&k, &p, level, key, 10, 150, 2), nat);
        }
    }
    // n = 1 at level >= 1: never, even far above MAX (progress rule).
    assert!(!cut_after(&k, &p, 1, b"a", 5000, 5000, 1));
    assert!(cut_after(&k, &p, 0, b"a", 5000, 5000, 1));
}

/// PT-3.3 byte-weighted probability: the empirical cut rate per entry tracks `w / D`.
#[test]
fn byte_weighted_probability() {
    let k = keys();
    let d = 3072u32;
    for w in [60u32, 400] {
        let hits = (0..20_000u32)
            .filter(|i| natural(prf(&k, 0, &i.to_be_bytes()), w, d))
            .count() as f64;
        let expect = 20_000.0 * f64::from(w) / f64::from(d);
        assert!(
            (hits - expect).abs() < 5.0 * expect.sqrt() + 5.0,
            "w={w} hits={hits}"
        );
    }
}

fn branch_page(n: usize) -> Page {
    Page::Branch {
        level: 2,
        entries: (0..n)
            .map(|i| BranchEntry {
                key: vec![b'k', i as u8],
                hash: PageHash([i as u8; 32]),
                count: 1 + i as u64 * 1000,
                child: Some(pref(i as u8)),
            })
            .collect(),
    }
}

/// PT-3.5 round trip of leaf and branch pages; `decode(encode(p)) == p`.
#[test]
fn roundtrip_pt_3_5() {
    for p in [
        Page::Leaf(vec![]),
        leaf(&[(b"a", b""), (b"b", &[0; 300])]),
        branch_page(1),
        branch_page(40),
    ] {
        let (pt, bl) = encode(&p).unwrap();
        let (q, bl2) = decode_parts(&pt).unwrap();
        assert_eq!(q, p);
        assert_eq!(bl, bl2);
        assert_eq!(encode_body(&p).unwrap(), pt[..bl]);
    }
}

/// Encoder refuses pages that are not PT-3.5 pages.
#[test]
fn encode_errors() {
    let mut p = branch_page(2);
    if let Page::Branch { entries, .. } = &mut p {
        entries[1].child = None;
    }
    assert!(matches!(encode(&p), Err(ProllyError::Unsealed)));
    assert!(encode_body(&p).is_ok());
    assert!(matches!(
        encode_body(&leaf(&[(b"b", b""), (b"a", b"")])),
        Err(ProllyError::KeyOrder)
    ));
    assert!(matches!(
        encode_body(&leaf(&[(b"a", b""), (b"a", b"")])),
        Err(ProllyError::KeyOrder)
    ));
    assert!(matches!(
        encode_body(&leaf(&[(b"", b"")])),
        Err(ProllyError::EmptyKey)
    ));
    assert!(matches!(
        encode_body(&leaf(&[(&[0; 2049], b"")])),
        Err(ProllyError::KeyTooLarge)
    ));
    assert!(matches!(
        encode_body(&leaf(&[(b"a", &[0; 65537])])),
        Err(ProllyError::ValueTooLarge)
    ));
    assert!(matches!(
        encode_body(&Page::Branch {
            level: 1,
            entries: vec![]
        }),
        Err(ProllyError::InvalidPage(_))
    ));
    assert!(matches!(
        encode_body(&Page::Branch {
            level: 64,
            entries: vec![]
        }),
        Err(ProllyError::InvalidPage(_))
    ));
    let mut z = branch_page(1);
    if let Page::Branch { entries, .. } = &mut z {
        entries[0].count = 0;
    }
    assert!(matches!(encode_body(&z), Err(ProllyError::InvalidPage(_))));
    // Over the PT-3.15 size limit.
    let big: Vec<(Vec<u8>, Vec<u8>)> = (0..5u8).map(|i| (vec![i + 1], vec![0; 65536])).collect();
    assert!(matches!(
        encode_body(&Page::Leaf(big)),
        Err(ProllyError::InvalidPage(_))
    ));
}

fn rejects(bytes: &[u8], why: &str) {
    match decode(bytes) {
        Err(ProllyError::Malformed(m)) => assert_eq!(m, why, "{bytes:02x?}"),
        other => panic!("expected Malformed({why}), got {other:?} for {bytes:02x?}"),
    }
}

/// PT-0.3 / PT-3.9 check 2: strict decoding rejects every non-canonical or malformed form.
#[test]
fn strict_decoder_rejections() {
    // Non-shortest heads.
    rejects(&[0x98, 0x03, 0x01, 0x00, 0x80, 0x80], "non-shortest head");
    rejects(&[0x83, 0x18, 0x01, 0x00, 0x80, 0x80], "non-shortest head");
    rejects(
        &[0x83, 0x01, 0x19, 0x00, 0x00, 0x80, 0x80],
        "non-shortest head",
    );
    rejects(&[0x83, 0x01, 0x00, 0x80, 0x98, 0x00], "non-shortest head");
    // Indefinite lengths.
    rejects(&[0x9f, 0x01, 0x00, 0x80, 0xff, 0x80], "indefinite length");
    rejects(&[0x83, 0x01, 0x00, 0x9f, 0xff, 0x80], "indefinite length");
    rejects(
        &[
            0x83, 0x01, 0x00, 0x81, 0x82, 0x5f, 0x41, 0x61, 0xff, 0x40, 0x80,
        ],
        "indefinite length",
    );
    // Reserved additional info.
    rejects(&[0x83, 0x01, 0x1c, 0x80, 0x80], "reserved additional info");
    // Trailing bytes / extra item / missing item.
    rejects(&[0x83, 0x01, 0x00, 0x80, 0x80, 0x00], "trailing bytes");
    rejects(&[0x83, 0x01, 0x00, 0x80, 0x80, 0x80], "trailing bytes");
    rejects(&[0x83, 0x01, 0x00, 0x80], "truncated");
    // Format and level.
    rejects(&[0x83, 0x02, 0x00, 0x80, 0x80], "unknown page format");
    rejects(&[0x83, 0x00, 0x00, 0x80, 0x80], "unknown page format");
    rejects(
        &[0x83, 0x01, 0x18, 0x40, 0x81, 0x80, 0x80],
        "level above 63",
    );
    // Wrong item types.
    rejects(&[0xa0, 0x01, 0x00, 0x80, 0x80], "expected array");
    rejects(&[0x84, 0x01, 0x00, 0x80, 0x80, 0x80], "wrong array length");
    rejects(&[0x83, 0x21, 0x00, 0x80, 0x80], "expected uint");
    rejects(&[0x83, 0x01, 0x00, 0xa0, 0x80], "expected array");
    rejects(&[0x83, 0x01, 0x00, 0x80, 0xc0, 0x80], "expected array");
    // Leaf entries: shape, key text instead of bytes, tag, empty key, value size.
    rejects(
        &[0x83, 0x01, 0x00, 0x81, 0x83, 0x41, 0x61, 0x40, 0x40, 0x80],
        "wrong array length",
    );
    rejects(
        &[0x83, 0x01, 0x00, 0x81, 0x82, 0x61, 0x61, 0x40, 0x80],
        "expected bstr",
    );
    rejects(
        &[0x83, 0x01, 0x00, 0x81, 0x82, 0xc2, 0x41, 0x61, 0x40, 0x80],
        "expected bstr",
    );
    rejects(
        &[0x83, 0x01, 0x00, 0x81, 0x82, 0x40, 0x40, 0x80],
        "key length out of range",
    );
    // Leaf page with page refs.
    rejects(
        &[0x83, 0x01, 0x00, 0x81, 0x82, 0x41, 0x61, 0x40, 0x81, 0x80],
        "leaf page with page refs",
    );
    // Empty branch page.
    rejects(
        &[0x83, 0x01, 0x01, 0x80, 0x80],
        "branch page without entries",
    );
}

fn branch_bytes(
    hash_len: usize,
    count: u8,
    nrefs: usize,
    id_len: usize,
    nonce_len: usize,
) -> Vec<u8> {
    let mut b = vec![0x83, 0x01, 0x01, 0x81, 0x83, 0x41, b'k'];
    put_bstr(&mut b, &vec![0u8; hash_len]);
    b.push(count);
    put_head(&mut b, 4, nrefs as u64);
    for _ in 0..nrefs {
        b.push(0x83);
        put_bstr(&mut b, &vec![1u8; id_len]);
        put_bstr(&mut b, &[2u8; 32]);
        put_bstr(&mut b, &vec![3u8; nonce_len]);
    }
    b
}

/// PT-3.5 branch shapes: hash and `PageRef` field sizes, count >= 1, one ref per entry.
#[test]
fn strict_branch_rejections() {
    assert!(decode(&branch_bytes(32, 1, 1, 32, 19)).is_ok());
    rejects(&branch_bytes(31, 1, 1, 32, 19), "wrong bstr length");
    rejects(&branch_bytes(33, 1, 1, 32, 19), "wrong bstr length");
    rejects(&branch_bytes(32, 0, 1, 32, 19), "branch count is zero");
    rejects(&branch_bytes(32, 1, 0, 32, 19), "page refs count mismatch");
    rejects(&branch_bytes(32, 1, 2, 32, 19), "page refs count mismatch");
    rejects(&branch_bytes(32, 1, 1, 31, 19), "wrong bstr length");
    rejects(&branch_bytes(32, 1, 1, 32, 20), "wrong bstr length");
    rejects(&branch_bytes(32, 1, 1, 32, 18), "wrong bstr length");
}

/// PT-3.15: oversize pages, keys and values; hostile array counts do not allocate.
#[test]
fn decoder_limits() {
    let mut b = vec![0x83, 0x01, 0x00, 0x81, 0x82];
    put_bstr(&mut b, &[1u8; 2049]);
    b.extend([0x40, 0x80]);
    rejects(&b, "key length out of range");
    let mut b = vec![0x83, 0x01, 0x00, 0x81, 0x82, 0x41, 0x61];
    put_bstr(&mut b, &vec![0u8; 65537]);
    b.push(0x80);
    rejects(&b, "value too large");
    rejects(
        &vec![0u8; MAX_PAGE_PLAINTEXT + 1],
        "page larger than 262144 bytes",
    );
    // Array claiming 2^64-1 entries.
    rejects(
        &[
            0x83, 0x01, 0x00, 0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ],
        "truncated",
    );
    // Hostile counts that would fit 1-byte entries but not the minimum entry encodings
    // (4 B per leaf entry, 38 B per branch entry) are rejected before any
    // entry decodes, so they cannot reserve tens of MB.
    for head in [
        &[0x83, 0x01, 0x01, 0x9a, 0x00, 0x03, 0xff, 0xf0][..],
        &[0x83, 0x01, 0x01, 0x99, 0x1b, 0x00],
        &[0x83, 0x01, 0x00, 0x99, 0xff, 0xff],
    ] {
        let mut b = head.to_vec();
        b.resize(MAX_PAGE_PLAINTEXT, 0xf0);
        rejects(&b, "truncated");
    }
    // A plausible branch count still decodes entry by entry (and fails on the padding).
    let mut b = vec![0x83, 0x01, 0x01, 0x99, 0x03, 0xe8];
    b.resize(MAX_PAGE_PLAINTEXT, 0xf0);
    rejects(&b, "expected array");
}

/// Truncation at every position fails.
#[test]
fn truncation_everywhere() {
    for p in [leaf(&[(b"ab", b"cd"), (b"b", &[7; 30])]), branch_page(3)] {
        let (pt, _) = encode(&p).unwrap();
        for i in 0..pt.len() {
            assert!(decode(&pt[..i]).is_err(), "prefix {i}");
        }
    }
}

fn arb_page() -> impl Strategy<Value = Page> {
    let leafp = prop::collection::btree_map(
        prop::collection::vec(any::<u8>(), 1..40),
        prop::collection::vec(any::<u8>(), 0..300),
        0..20,
    )
    .prop_map(|m| Page::Leaf(m.into_iter().collect()));
    let branchp = (
        1u8..=63,
        prop::collection::btree_map(
            prop::collection::vec(any::<u8>(), 1..40),
            (any::<[u8; 32]>(), 1u64..u64::MAX, any::<u8>()),
            1..20,
        ),
    )
        .prop_map(|(level, m)| Page::Branch {
            level,
            entries: m
                .into_iter()
                .map(|(key, (h, count, r))| BranchEntry {
                    key,
                    hash: PageHash(h),
                    count,
                    child: Some(pref(r)),
                })
                .collect(),
        });
    prop_oneof![leafp, branchp]
}

/// Mirror of the page structure for the ciborium cross-check.
fn to_ciborium(p: &Page) -> (ciborium::Value, ciborium::Value) {
    use ciborium::Value as V;
    let int = |n: u64| V::Integer(n.into());
    match p {
        Page::Leaf(es) => (
            V::Array(vec![
                int(1),
                int(0),
                V::Array(
                    es.iter()
                        .map(|(k, v)| V::Array(vec![V::Bytes(k.clone()), V::Bytes(v.clone())]))
                        .collect(),
                ),
            ]),
            V::Array(vec![]),
        ),
        Page::Branch { level, entries } => (
            V::Array(vec![
                int(1),
                int(u64::from(*level)),
                V::Array(
                    entries
                        .iter()
                        .map(|e| {
                            V::Array(vec![
                                V::Bytes(e.key.clone()),
                                V::Bytes(e.hash.0.to_vec()),
                                int(e.count),
                            ])
                        })
                        .collect(),
                ),
            ]),
            V::Array(
                entries
                    .iter()
                    .map(|e| {
                        let r = e.child.as_ref().unwrap();
                        V::Array(vec![
                            V::Bytes(r.id.0.to_vec()),
                            V::Bytes(r.ck.expose_secret().to_vec()),
                            V::Bytes(r.nonce.to_vec()),
                        ])
                    })
                    .collect(),
            ),
        ),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// PT-3.5 implementation: the hand-written codec agrees with `ciborium` on random pages.
    #[test]
    fn ciborium_cross_check(p in arb_page()) {
        let (pt, bl) = encode(&p).unwrap();
        let (body, refs) = to_ciborium(&p);
        let mut want = Vec::new();
        ciborium::into_writer(&body, &mut want).unwrap();
        prop_assert_eq!(&pt[..bl], &want[..]);
        let mut want_refs = Vec::new();
        ciborium::into_writer(&refs, &mut want_refs).unwrap();
        prop_assert_eq!(&pt[bl..], &want_refs[..]);
        prop_assert_eq!(decode(&pt).unwrap(), p);
    }

    /// PT-0.3 "decode, re-encode, compare bytes": any mutation of a valid page either fails
    /// to decode or decodes to a page that re-encodes to exactly the mutated bytes.
    #[test]
    fn mutated_encodings_are_rejected_or_canonical(
        p in arb_page(),
        pos in any::<prop::sample::Index>(),
        byte in any::<u8>(),
        cut in any::<bool>(),
    ) {
        let (mut pt, _) = encode(&p).unwrap();
        let i = pos.index(pt.len());
        if cut {
            pt.insert(i, byte);
        } else {
            pt[i] = byte;
        }
        if let Ok(q) = decode(&pt) {
            let ordered = (1..q.len()).all(|j| q.key(j - 1) < q.key(j));
            if ordered {
                prop_assert_eq!(encode(&q).unwrap().0, pt);
            }
        }
    }
}
