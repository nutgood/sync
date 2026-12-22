//! `testvectors/prolly.json` (PT-10.2): generated here and compared on every run. Set
//! `FSYNC_REGEN_VECTORS=1` to rewrite after an intentional change (same policy as
//! crypto.md implementation note crypto-2).

use std::path::PathBuf;

use fsync_crypto::secret::{DedupKey, MacKey};
use serde_json::{Value, json};

use super::*;

const FILE: &str = "prolly.json";

fn dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testvectors"))
}

fn seq(start: u8) -> [u8; 32] {
    core::array::from_fn(|i| start + i as u8)
}

fn x(b: impl AsRef<[u8]>) -> String {
    hex::encode(b)
}

fn vkeys() -> TreeKeys {
    TreeKeys::new(MacKey::from_bytes(seq(0x00)), MacKey::from_bytes(seq(0x20)))
}

fn vsealer() -> std::sync::Arc<SpaceChunking> {
    SpaceChunking::new(&DedupKey::from_bytes(seq(0x40)))
}

/// Entry `i` of the 1000-entry vector tree.
fn entry(i: u32) -> (Vec<u8>, Vec<u8>) {
    (
        format!("entry/{i:05}").into_bytes(),
        vec![(i % 256) as u8; (i % 7 * 11) as usize],
    )
}

fn tree_vector(p: Params, name: &str) -> Value {
    let k = vkeys();
    let s = vsealer();
    let mut b = Builder::new(&k, p, Some(&s as &dyn PageSealer), &NoEdges);
    let mut out = Vec::new();
    for i in 0..1000 {
        let (key, v) = entry(i);
        b.push(&key, &v, &mut out).unwrap();
    }
    let root = b.finish(&mut out).unwrap();
    let pages: Vec<Value> = out
        .iter()
        .map(|sp| {
            let pt = sp.r#ref.open(&sp.ciphertext).unwrap();
            let (pg, bl) = page::decode_parts(&pt).unwrap();
            json!({
                "level": sp.level,
                "entries": pg.len(),
                "body": x(&pt[..bl]),
                "plaintext_len": pt.len(),
                "hash": x(page::hash(&k, &pt[..bl]).0),
                "chunk_id": x(sp.r#ref.id.0),
                "ck": x(sp.r#ref.ck.expose_secret()),
                "nonce": x(sp.r#ref.nonce),
                "container_len": sp.ciphertext.len(),
            })
        })
        .collect();
    // An incremental update of this tree: delete every 10th entry, change every 7th,
    // insert 50 new keys.
    let store = MemPageStore::new();
    store.insert_sealed(&out);
    let mut m = Mutations::new();
    for i in (0..1000).step_by(10) {
        m.insert(entry(i).0, None);
    }
    for i in (3..1000).step_by(7) {
        m.insert(entry(i).0, Some(b"changed".to_vec()));
    }
    for i in 0..50u32 {
        m.insert(
            format!("entry/{:05}+", i * 20).into_bytes(),
            Some(vec![0xee; 5]),
        );
    }
    let r = Reader::new(
        &store,
        k.clone(),
        p,
        root.clone(),
        root.page.as_ref().unwrap().id,
        PageCache::new(1 << 20),
    );
    let u = block(apply(&r, &m)).unwrap();
    let (r2, new_pages) = seal(u, &s, &NoEdges).unwrap();
    json!({
        "name": name,
        "params": {"min": p.min, "target": p.target, "max": p.max},
        "root": {
            "hash": x(root.hash.0),
            "level": root.level,
            "count": root.count,
            "chunk_id": x(root.page.as_ref().unwrap().id.0),
        },
        "pages": pages,
        "update": {
            "description": "delete entry i for i % 10 == 0; set entry i to \"changed\" for i % 7 == 3; insert \"entry/{i*20:05}+\" = ee*5 for i in 0..50",
            "root_hash": x(r2.hash.0),
            "root_level": r2.level,
            "root_count": r2.count,
            "root_chunk_id": x(r2.page.as_ref().unwrap().id.0),
            "new_pages": new_pages.iter().map(|sp| x(sp.r#ref.id.0)).collect::<Vec<_>>(),
        },
    })
}

fn generate() -> Value {
    let k = vkeys();
    let prf_keys: [&[u8]; 6] = [
        b"a",
        b"entry/00000",
        &[0x01; 17],
        &[0x02, 0xff, 0x00],
        &[0u8; 2048],
        b"\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
    ];
    let mut prfs = Vec::new();
    for key in prf_keys {
        for level in [0u8, 1, 2, 63] {
            let v = page::prf(&k, level, key);
            prfs.push(json!({
                "level": level,
                "key": x(key),
                "prf": v.to_string(),
                "mac": x(fsync_crypto::hash::mac(&seq(0x20), fsync_crypto::ctx::PROLLY_BOUNDARY, &[&[level], key])),
            }));
        }
    }
    let mut cuts = Vec::new();
    for (pname, p) in [("PARAMS_V1", PARAMS_V1), ("tiny", TINY)] {
        for key in [b"a".as_slice(), b"entry/00000", b"entry/00001", b"zz"] {
            for (level, weight, size, n) in [
                (0u8, 23u32, 10u64, 1usize),
                (0, 23, u64::from(p.min) + 1, 5),
                (0, 400, u64::from(p.target), 3),
                (0, 23, u64::from(p.max), 9),
                (1, 150, u64::from(p.max) + 5, 1),
                (1, 150, u64::from(p.max) + 5, 2),
                (1, 150, u64::from(p.min) + 150, 4),
            ] {
                cuts.push(json!({
                    "params": pname,
                    "level": level,
                    "key": x(key),
                    "weight": weight,
                    "size": size,
                    "n": n,
                    "cut": page::cut_after(&k, &p, level, key, weight, size, n),
                }));
            }
        }
    }
    let mut anchor_key = vec![0x01];
    anchor_key.extend([0u8; 16]);
    let anchor = Page::Leaf(vec![(anchor_key.clone(), vec![0xA1, 0x02, 0x00])]);
    let (apt, abl) = page::encode(&anchor).unwrap();
    let (aref, act) = vsealer().seal_page(&apt).unwrap();
    let (ept, _) = page::encode(&Page::Leaf(vec![])).unwrap();
    let (eref, ect) = vsealer().seal_page(&ept).unwrap();
    json!({
        "description": "fsync-prolly vectors (prolly-tree.md PT-10.2). Keys: K_state = 00..1f, K_bound = 20..3f, DK = 40..5f. Tree entries: key = \"entry/{i:05}\" (ASCII), value = (i % 256) repeated (i % 7) * 11 times, i in 0..1000. Pages listed in emission order (children before parents, root last).",
        "keys": {"k_state": x(seq(0x00)), "k_bound": x(seq(0x20)), "dk": x(seq(0x40))},
        "weights": [
            {"key_len": 17, "value_len": 3, "leaf_weight": page::leaf_weight(&[0; 17], &[0; 3])},
            {"key_len": 24, "value_len": 256, "leaf_weight": page::leaf_weight(&[0; 24], &[0; 256])},
            {"key_len": 17, "count": 1, "branch_weight": page::branch_weight(&[0; 17], 1)},
            {"key_len": 300, "count": 70000, "branch_weight": page::branch_weight(&[0; 300], 70000)},
        ],
        "prf": prfs,
        "cut_after": cuts,
        "empty_tree": {
            "plaintext": x(&ept),
            "hash": x(page::empty_hash(&k).0),
            "chunk_id": x(eref.id.0),
            "container": x(&ect),
        },
        "anchor_page": {
            "plaintext": x(&apt),
            "body_len": abl,
            "hash": x(page::hash(&k, &apt[..abl]).0),
            "chunk_id": x(aref.id.0),
            "ck": x(aref.ck.expose_secret()),
            "nonce": x(aref.nonce),
            "container": x(&act),
        },
        "trees": [tree_vector(PARAMS_V1, "PARAMS_V1"), tree_vector(TINY, "tiny")],
    })
}

/// PT-10.2: `testvectors/prolly.json` is regenerated and compared on every run.
#[test]
fn prolly_vectors_pt_10_2() {
    let v = generate();
    let path = dir().join(FILE);
    if std::env::var_os("FSYNC_REGEN_VECTORS").is_some() {
        let mut s = serde_json::to_string_pretty(&v).expect("serialize");
        s.push('\n');
        std::fs::write(&path, s).expect("write vectors");
        return;
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!("{FILE}: missing or unreadable ({e}); run with FSYNC_REGEN_VECTORS=1")
    });
    let existing: Value = serde_json::from_str(&text).expect("parse vectors");
    assert!(
        existing == v,
        "{FILE}: regenerated vectors differ from the checked-in file"
    );
    // Independent checks of the file's content against the definitions.
    let anchor = &existing["anchor_page"];
    assert_eq!(
        anchor["plaintext"].as_str().unwrap(),
        "830100818251010000000000000000000000000000000043a1020080"
    );
    for t in existing["trees"].as_array().unwrap() {
        let pages = t["pages"].as_array().unwrap();
        let last = pages.last().unwrap();
        assert_eq!(last["hash"], t["root"]["hash"]);
        assert_eq!(last["chunk_id"], t["root"]["chunk_id"]);
        let leaf_entries: u64 = pages
            .iter()
            .filter(|p| p["level"] == 0)
            .map(|p| p["entries"].as_u64().unwrap())
            .sum();
        assert_eq!(leaf_entries, 1000);
    }
}
