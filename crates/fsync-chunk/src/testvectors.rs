//! Test vectors (chunker.md C-17).
//!
//! `testvectors/{chunker,chunk-format,manifest}.json` are generated here and compared on
//! every run: the checked-in file must exist and equal the regenerated content exactly.
//! Set `FSYNC_REGEN_VECTORS=1` to (re)write them after an intentional change. Every
//! vector uses the C-3 derivation (`KDF_72`, no expand step) and the C-8.4 nonce layout
//! `prefix19 || u32_be(i) || flag` (C-17.4).

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use fsync_crypto::secret::{DedupKey, FileKey};
use fsync_crypto::{pad, stream};
use serde_json::{Value, json};

use crate::chunker::{Chunker, chunk_lengths};
use crate::consts::MAX_CHUNK;
use crate::container::{container_len, frame_len, segment_byte_range, segments_for, shape};
use crate::data::{chunk_id, open_data_chunk, seal_data_chunk};
use crate::edges::{edge_list, edges_hash};
use crate::error::ManifestError;
use crate::keys::SpaceChunking;
use crate::keys::tests::tv;
use crate::manifest::tests::synth_ref;
use crate::manifest::{Content, Manifest, SubManifest, validate};
use crate::writer::{FinishedObject, ObjectWriter, write_all};
use crate::{ChunkId, ChunkRef, ManifestId};

fn dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testvectors"))
}

fn check_or_write(name: &str, v: &Value) {
    let path = dir().join(name);
    if std::env::var_os("FSYNC_REGEN_VECTORS").is_some() {
        std::fs::create_dir_all(dir()).expect("create testvectors dir");
        let mut s = serde_json::to_string_pretty(v).expect("serialize");
        s.push('\n');
        std::fs::write(&path, s).expect("write vectors");
        return;
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{name}: vector file missing or unreadable ({e}); \
             run with FSYNC_REGEN_VECTORS=1 and commit it"
        )
    });
    let existing: Value = serde_json::from_str(&text).expect("parse vectors");
    assert!(
        existing == *v,
        "{name}: regenerated vectors differ from the checked-in file \
         (set FSYNC_REGEN_VECTORS=1 only for an intentional change)"
    );
}

fn x(b: impl AsRef<[u8]>) -> String {
    hex::encode(b)
}

fn b3(b: &[u8]) -> String {
    x(blake3::hash(b).as_bytes())
}

/// C-17: `DK = 00 01 .. 1f`.
fn dk() -> DedupKey {
    DedupKey::from_bytes(core::array::from_fn(|i| i as u8))
}

/// C-17: `FK = 40 41 .. 5f`.
fn fk() -> FileKey {
    FileKey::from_bytes(core::array::from_fn(|i| 0x40 + i as u8))
}

fn keys() -> &'static Arc<SpaceChunking> {
    static K: OnceLock<Arc<SpaceChunking>> = OnceLock::new();
    K.get_or_init(|| SpaceChunking::new(&dk()))
}

const RANDOM_LABEL: &str = "fsync tv random 20MiB";
const RANDOM_LEN: usize = 20_971_520;

fn random20() -> &'static Vec<u8> {
    static D: OnceLock<Vec<u8>> = OnceLock::new();
    D.get_or_init(|| tv(RANDOM_LABEL, RANDOM_LEN))
}

fn random20_lengths() -> &'static Vec<u32> {
    static L: OnceLock<Vec<u32>> = OnceLock::new();
    L.get_or_init(|| chunk_lengths(keys(), random20()))
}

fn random20_object() -> &'static (Vec<crate::SealedChunk>, FinishedObject) {
    static O: OnceLock<(Vec<crate::SealedChunk>, FinishedObject)> = OnceLock::new();
    O.get_or_init(|| write_all(keys(), fk(), random20(), Some("audio/flac".into())).unwrap())
}

// ---------------------------------------------------------------- chunker.json (C-17.1)

fn window_entry(label: &str, w: &[u8; 64]) -> Value {
    let s = keys();
    let (ha, hb) = s.window_hashes(w);
    let c = s.cut_block(w);
    json!({
        "label": label,
        "window": x(w),
        "h_a": format!("{ha:016x}"),
        "h_b": format!("{hb:016x}"),
        "aes_out": x(c),
        "cut": s.cut_decision(w),
    })
}

fn stream_entry(generator: Value, data: &[u8], lengths: &[u32]) -> Value {
    json!({
        "data": generator,
        "len": data.len(),
        "blake3": b3(data),
        "chunk_lengths": lengths,
    })
}

fn chunker_vectors() -> Value {
    let dk = dk();
    let s = keys();
    let random = random20();
    let lens = random20_lengths();
    // The first content-defined cut of the 20 MiB stream (a non-last chunk below MAX_CHUNK).
    let mut end = 0usize;
    let mut first_cut = None;
    for (i, &l) in lens.iter().enumerate() {
        end += l as usize;
        if i + 1 < lens.len() && u64::from(l) < MAX_CHUNK {
            first_cut = Some(end);
            break;
        }
    }
    let fc = first_cut.expect("a content-defined cut in 20 MiB");
    let fcw: [u8; 64] = random[fc - 64..fc].try_into().unwrap();
    let seq: [u8; 64] = core::array::from_fn(|i| i as u8);
    let tvw: [u8; 64] = tv("fsync tv window", 64).try_into().unwrap();
    let mut first_cut_entry = window_entry("first cutting window of random 20MiB", &fcw);
    first_cut_entry["end_offset"] = json!(fc);

    let zeros = vec![0u8; RANDOM_LEN];
    let small = tv("fsync tv random 100KiB", 102_400);
    let minp1 = tv("fsync tv min+1", 262_145);
    let mut ins = random.clone();
    ins.insert(5_000_000, 0x5a);

    json!({
        "description": "chunker.md C-17.1: keyed CDC under DK = 00..1f. tv(label, n) = first n bytes of the BLAKE3 XOF of label (test data only). h_a/h_b are u64 in big-endian hex; aes_out is the 16-byte AES-256 block; cut iff u32_le(aes_out[0..4]) & 0xFFFFF == 0.",
        "dk": x(dk.expose_secret()),
        "derived": {
            "tk_a": x(*dk.chunker_hash_key_a()),
            "tk_b": x(*dk.chunker_hash_key_b()),
            "k_aes": x(*dk.chunker_aes_key()),
        },
        "windows": [
            window_entry("00 x 64", &[0u8; 64]),
            window_entry("ff x 64", &[0xffu8; 64]),
            window_entry("00 01 .. 3f", &seq),
            window_entry("tv(\"fsync tv window\", 64)", &tvw),
            first_cut_entry,
        ],
        "streams": [
            stream_entry(json!({"tv": RANDOM_LABEL}), random, lens),
            stream_entry(json!({"zeros": RANDOM_LEN}), &zeros, &chunk_lengths(s, &zeros)),
            stream_entry(json!({"tv": "fsync tv random 100KiB"}), &small, &chunk_lengths(s, &small)),
            stream_entry(json!({"tv": "fsync tv min+1"}), &minp1, &chunk_lengths(s, &minp1)),
            stream_entry(
                json!({"tv": RANDOM_LABEL, "insert": {"offset": 5_000_000, "byte": "5a"}}),
                &ins,
                &chunk_lengths(s, &ins),
            ),
        ],
    })
}

/// chunker.md C-17.1: chunker.json (derived keys, windows, streams) is reproduced exactly.
#[test]
fn chunker_json_c17_1() {
    let v = chunker_vectors();
    // Semantic checks independent of the file.
    let w = &v["windows"];
    assert_eq!(w[0]["h_a"], "0000000000000000");
    assert_eq!(w[0]["h_b"], "0000000000000000");
    assert_eq!(w[4]["cut"], true);
    let streams = v["streams"].as_array().unwrap();
    assert_eq!(streams[2]["chunk_lengths"], json!([102_400]));
    for s in streams {
        let total: u64 = s["chunk_lengths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_u64().unwrap())
            .sum();
        assert_eq!(total, s["len"].as_u64().unwrap());
    }
    // C-6.7: the insertion changes only the boundaries near it.
    let a = streams[0]["chunk_lengths"].as_array().unwrap();
    let b = streams[4]["chunk_lengths"].as_array().unwrap();
    assert_eq!(a.last(), b.last());
    check_or_write("chunker.json", &v);
}

/// chunker.md C-17.1: streaming the 20 MiB vector through `Chunker` in pieces of 1, 63,
/// 4096 and 1,000,003 bytes gives the same lengths (C-6.7).
#[test]
fn chunker_streaming_c17_1() {
    let data = random20();
    let want = random20_lengths();
    for piece in [1usize, 63, 4096, 1_000_003] {
        let mut c = Chunker::new(Arc::clone(keys()));
        let mut got = Vec::new();
        let mut cur = 0u64;
        for mut p in data.chunks(piece) {
            while let Some(n) = c.next_cut(p) {
                got.push((cur + n as u64) as u32);
                cur = 0;
                p = &p[n..];
            }
            cur += p.len() as u64;
        }
        if cur > 0 {
            got.push(cur as u32);
        }
        assert_eq!(&got, want, "piece {piece}");
    }
}

// ---------------------------------------------------------------- chunk-format.json (C-17.2)

const PADME: &[(u64, u64)] = &[
    (4, 4),
    (5, 5),
    (8, 8),
    (63, 64),
    (64, 64),
    (65, 72),
    (104, 104),
    (1004, 1024),
    (4096, 4096),
    (4100, 4352),
    (65535, 65536),
    (65536, 65536),
    (65537, 67584),
    (100_004, 100_352),
    (200_004, 200_704),
    (262_148, 270_336),
    (1_048_580, 1_081_344),
    (3_158_077, 3_211_264),
    (4_194_308, 4_325_376),
];

const CHUNK_SIZES: &[(usize, u64)] = &[
    (1, 23),
    (59, 82),
    (60, 82),
    (61, 90),
    (4092, 4114),
    (4096, 4370),
    (65531, 65554),
    (65532, 65554),
    (65533, 67618),
    (200_000, 200_770),
    (262_144, 270_418),
    (4_194_304, 4_326_434),
];

fn chunk_format_vectors() -> Value {
    let dk = dk();
    let s = keys();
    let padme: Vec<Value> = PADME
        .iter()
        .map(|&(l, p)| {
            assert_eq!(pad::padme(l), p, "C-17.2 padme({l})");
            json!([l, p])
        })
        .collect();
    let mut chunks = Vec::new();
    let mut multi = Value::Null;
    for &(n, want_len) in CHUNK_SIZES {
        let data = tv("fsync tv chunk", n);
        let (r, sc) = seal_data_chunk(s, &data).unwrap();
        assert_eq!(
            sc.container.len() as u64,
            want_len,
            "C-17.2 container_len({n})"
        );
        assert_eq!(open_data_chunk(&r, &sc.container).unwrap(), data);
        let h = dk.chunk_mac(&data);
        let sh = shape(sc.container.len() as u64).unwrap();
        let mut e = json!({
            "n": n,
            "h": x(h),
            "ck": x(r.key.expose_secret()),
            "nonce": x(r.nonce),
            "frame_len": frame_len(n as u64),
            "nseg": sh.nseg,
            "container_len": container_len(n as u64),
            "chunk_id": r.id.to_hex(),
        });
        if sc.container.len() <= 4114 {
            e["container"] = json!(x(&sc.container));
        } else {
            e["container_blake3"] = json!(b3(&sc.container));
        }
        chunks.push(e);
        if n == 200_000 {
            // C-17.4: per-segment nonces, so the u32_be counter and last flag are visible.
            let nonces: Vec<String> = (0..sh.nseg)
                .map(|i| x(stream::segment_nonce(&r.nonce, i, i + 1 == sh.nseg)))
                .collect();
            multi = json!({"n": n, "nseg": sh.nseg, "segment_nonces": nonces});
        }
    }

    // C-17.2 segment_ranges for the n = 200000 chunk.
    let clen = 200_770u64;
    let mut cases = Vec::new();
    for (f, l) in [
        (Some(0u32), Some(0u32)),
        (Some(1), Some(2)),
        (Some(3), Some(3)),
        (Some(0), Some(3)),
        (None, None),
        (Some(2), None),
        (Some(2), Some(1)),
        (Some(0), Some(4)),
    ] {
        let mut c = json!({});
        if let Some(f) = f {
            c["first"] = json!(f);
        }
        if let Some(l) = l {
            c["last"] = json!(l);
        }
        match segment_byte_range(clen, f, l) {
            Some(r) => {
                c["start"] = json!(r.start);
                c["end"] = json!(r.end);
            }
            None => c["invalid"] = json!(true),
        }
        cases.push(c);
    }
    let sf: Vec<Value> = [
        (0u32, 1u32),
        (65_531, 65_533),
        (65_532, 65_533),
        (131_068, 131_069),
        (100, 150_000),
        (0, 200_000),
        (199_999, 200_000),
    ]
    .iter()
    .map(|&(a, b)| {
        let (f, l) = segments_for(200_000, a, b).unwrap();
        json!({"x": a, "y": b, "first": f, "last": l})
    })
    .collect();

    let shapes: Vec<Value> = [22u64, 23, 2 + 65_552 + 16, 2 + 65_552, 4_326_434, 4_326_435]
        .iter()
        .map(|&c| match shape(c) {
            Ok(sh) => json!({"len": c, "valid": true, "nseg": sh.nseg, "frame_len": sh.frame_len}),
            Err(_) => json!({"len": c, "valid": false}),
        })
        .collect();

    json!({
        "description": "chunker.md C-17.2: Padmé frame lengths, data chunks of tv(\"fsync tv chunk\", n) under DK = 00..1f, segment-range arithmetic (fsync_proto::storage::segment_byte_range) and the keyless container shape check.",
        "dk": x(dk.expose_secret()),
        "padme": padme,
        "chunks": chunks,
        "multi_segment": multi,
        "segment_ranges": {
            "n": 200_000,
            "nseg": 4,
            "container_len": clen,
            "cases": cases,
            "segments_for": sf,
        },
        "shape": shapes,
    })
}

/// chunker.md C-17.2 (and C-8.5 container lengths, C-10.1 ranges, C-8.7 shapes):
/// chunk-format.json is reproduced exactly.
#[test]
fn chunk_format_json_c17_2() {
    let v = chunk_format_vectors();
    let sr = &v["segment_ranges"]["cases"];
    assert_eq!(
        sr[0],
        json!({"first": 0, "last": 0, "start": 0, "end": 65_554})
    );
    assert_eq!(sr[4], json!({"start": 0, "end": 200_770}));
    assert_eq!(sr[6]["invalid"], true);
    assert_eq!(sr[7]["invalid"], true);
    let sh = v["shape"].as_array().unwrap();
    let valid: Vec<bool> = sh.iter().map(|e| e["valid"].as_bool().unwrap()).collect();
    assert_eq!(valid, [false, true, false, true, true, false]);
    let nonces = v["multi_segment"]["segment_nonces"].as_array().unwrap();
    assert_eq!(nonces.len(), 4);
    // nonce = prefix19 || u32_be(i) || flag
    assert!(nonces[1].as_str().unwrap().ends_with("0000000100"));
    assert!(nonces[3].as_str().unwrap().ends_with("0000000301"));
    check_or_write("chunk-format.json", &v);
}

// ---------------------------------------------------------------- manifest.json (C-17.3)

fn object_entry(f: &FinishedObject, extra: Value) -> Value {
    let root = f.sealed.last().unwrap();
    let body = f.manifest.encode();
    let mut e = json!({
        "size": f.size,
        "media_type": f.manifest.media_type,
        "body": x(&body),
        "container": x(&root.container),
        "manifest_id": f.manifest_id.to_hex(),
        "edges": f.edges.iter().map(|i| i.to_hex()).collect::<Vec<_>>(),
        "edges_hash": f.edges_hash.to_hex(),
    });
    if let (Value::Object(m), Value::Object(x)) = (&mut e, extra) {
        m.extend(x);
    }
    // Readers reproduce everything from the container alone (C-12.5).
    let m = Manifest::open_root(&fk(), &f.manifest_id, &root.container).unwrap();
    assert_eq!(m, f.manifest);
    e
}

/// Synthetic refs at positions `idx`; the last position gets len 12,345, others 1 MiB.
fn synth_list(idx: &[u32]) -> Vec<ChunkRef> {
    idx.iter()
        .enumerate()
        .map(|(p, &i)| {
            synth_ref(
                i,
                if p + 1 == idx.len() {
                    12_345
                } else {
                    1_048_576
                },
            )
        })
        .collect()
}

fn err_name(e: &ManifestError) -> String {
    format!("{e:?}")
}

fn manifest_vectors() -> Value {
    let s = keys();
    let (_, empty) = write_all(s, fk(), &[], None).unwrap();
    assert_eq!(
        empty.manifest.encode(),
        [0x84, 0x01, 0x00, 0xf6, 0x82, 0x00, 0x40]
    );
    let inline_data = tv("fsync tv inline", 4095);
    let (_, inline) = write_all(
        s,
        fk(),
        &inline_data,
        Some("application/octet-stream".into()),
    )
    .unwrap();
    let (_, stream) = random20_object();
    let Content::Chunks(refs) = &stream.manifest.content else {
        panic!("20 MiB is a chunks manifest")
    };
    assert_eq!(
        refs.iter().map(|r| r.len).collect::<Vec<_>>(),
        *random20_lengths()
    );

    // dup: chunks [r0, r1, r0, r2] -> edges [r0, r1, r2].
    let dup_refs = synth_list(&[0, 1, 0, 2]);
    let dup_m = Manifest {
        size: dup_refs.iter().map(|r| u64::from(r.len)).sum(),
        media_type: None,
        content: Content::Chunks(dup_refs.clone()),
    };
    let dup_edges = edge_list(&dup_m, &[]).unwrap();
    assert_eq!(
        dup_edges,
        vec![dup_refs[0].id, dup_refs[1].id, dup_refs[3].id]
    );
    let dup_root = dup_m.seal_root(&fk()).unwrap();
    let dup = json!({
        "refs": [0, 1, 0, 2],
        "size": dup_m.size,
        "body": x(dup_m.encode()),
        "container": x(&dup_root.container),
        "manifest_id": dup_root.id.to_hex(),
        "edges": dup_edges.iter().map(|i| i.to_hex()).collect::<Vec<_>>(),
        "edges_hash": edges_hash(&dup_edges).to_hex(),
    });

    // split: 40,001 refs through the writer -> subs of 40,000 + 1.
    let idx: Vec<u32> = (0..40_001).collect();
    let mut w = ObjectWriter::new(Arc::clone(s), fk());
    let mut sealed = Vec::new();
    for r in synth_list(&idx) {
        sealed.extend(w.push_synthetic(r).unwrap());
    }
    let split = w.finish(None).unwrap();
    sealed.extend(split.sealed.iter().cloned());
    let Content::Subs(srs) = &split.manifest.content else {
        panic!("40,001 refs give subs")
    };
    assert_eq!(srs.len(), 2);
    assert_eq!(split.edges.len(), 40_003);
    let find = |id: &ChunkId| sealed.iter().find(|c| c.id == *id).unwrap();
    let subs: Vec<SubManifest> = srs
        .iter()
        .map(|sr| SubManifest::open(sr, &find(&sr.id).container).unwrap())
        .collect();
    validate(&split.manifest, &subs).unwrap();
    assert_eq!(edge_list(&split.manifest, &subs).unwrap(), split.edges);
    let split_root = sealed.last().unwrap();
    assert_eq!(split_root.id.0, split.manifest_id.0);
    let split_v = json!({
        "refs": 40_001,
        "size": split.size,
        "sub_ids": srs.iter().map(|s| s.id.to_hex()).collect::<Vec<_>>(),
        "sub_bodies_blake3": subs.iter().map(|s| b3(&s.encode())).collect::<Vec<_>>(),
        "sub_lens": srs.iter().map(|s| s.len).collect::<Vec<_>>(),
        "body": x(split.manifest.encode()),
        "container": x(&split_root.container),
        "manifest_id": split.manifest_id.to_hex(),
        "edges_count": split.edges.len(),
        "edges_hash": split.edges_hash.to_hex(),
    });

    // invalid bodies (C-11.5).
    let mut invalid = Vec::new();
    let mut bad = |name: &str, body: Vec<u8>| {
        let e = Manifest::decode(&body).unwrap_err();
        invalid.push(json!({"name": name, "body": x(&body), "error": err_name(&e)}));
    };
    bad(
        "non-shortest uint",
        vec![0x84, 0x01, 0x18, 0x00, 0xf6, 0x82, 0x00, 0x40],
    );
    bad("format = 2", vec![0x84, 0x02, 0x00, 0xf6, 0x82, 0x00, 0x40]);
    bad(
        "inline 4096 bytes",
        Manifest {
            size: 4096,
            media_type: None,
            content: Content::Inline(vec![0; 4096]),
        }
        .encode(),
    );
    bad(
        "empty chunks",
        vec![0x84, 0x01, 0x01, 0xf6, 0x82, 0x01, 0x80],
    );
    bad(
        "sum of len != size",
        Manifest {
            size: 1_048_577,
            media_type: None,
            content: Content::Chunks(vec![synth_ref(0, 1_048_576)]),
        }
        .encode(),
    );
    bad(
        "subs with one entry",
        Manifest {
            size: srs[1].size,
            media_type: None,
            content: Content::Subs(vec![srs[1].clone()]),
        }
        .encode(),
    );
    bad(
        "trailing bytes",
        vec![0x84, 0x01, 0x00, 0xf6, 0x82, 0x00, 0x40, 0x00],
    );
    // A non-last sub with 39,999 refs: body decodes; validate() fails.
    let short = SubManifest {
        refs: synth_list(&idx[..39_999]),
    };
    let last = SubManifest {
        refs: synth_list(&[40_000]),
    };
    let (ssr, _) = short.seal(&fk()).unwrap();
    let (lsr, _) = last.seal(&fk()).unwrap();
    let sm = Manifest {
        size: ssr.size + lsr.size,
        media_type: None,
        content: Content::Subs(vec![ssr, lsr]),
    };
    let body = sm.encode();
    assert_eq!(Manifest::decode(&body).unwrap(), sm);
    let e = validate(&sm, &[short.clone(), last.clone()]).unwrap_err();
    invalid.push(json!({
        "name": "non-last sub with 39,999 refs",
        "body": x(&body),
        "sub_bodies_blake3": [b3(&short.encode()), b3(&last.encode())],
        "check": "validate",
        "error": err_name(&e),
    }));

    json!({
        "description": "chunker.md C-17.3: manifests under FK = 40..5f (data chunks under DK = 00..1f). Synthetic ref i: id = blake3(\"tv-id\" || u32_le(i)), key = blake3(\"tv-key\" || u32_le(i)), nonce = blake3(\"tv-nonce\" || u32_le(i))[0..19], len 1048576 except the last position (12345).",
        "fk": x(fk().expose_secret()),
        "dk": x(dk().expose_secret()),
        "empty": object_entry(&empty, json!({})),
        "inline": object_entry(&inline, json!({"data": {"tv": "fsync tv inline", "len": 4095}})),
        "stream_20mib": object_entry(stream, json!({"data": {"tv": RANDOM_LABEL, "len": RANDOM_LEN}})),
        "dup": dup,
        "split": split_v,
        "invalid": invalid,
    })
}

/// chunker.md C-17.3 (C-11, C-12, C-14): manifest.json is reproduced exactly.
#[test]
fn manifest_json_c17_3() {
    let v = manifest_vectors();
    assert_eq!(v["empty"]["body"], "840100f6820040");
    assert_eq!(
        v["empty"]["edges_hash"],
        "4d8f6f59b2ce4ce6729ac2fd5e75434f94fdbaef98f5ef724e7ccad3eddb438c"
    );
    assert_eq!(v["split"]["edges_count"], 40_003);
    let errs: Vec<&str> = v["invalid"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["error"].as_str().unwrap())
        .collect();
    assert_eq!(
        errs,
        [
            "NonCanonical",
            "Format",
            "InlineTooLarge",
            "Limits",
            "SizeMismatch",
            "Limits",
            "NonCanonical",
            "SubStructure"
        ]
    );
    check_or_write("manifest.json", &v);
}

/// chunker.md C-17.3: the checked-in manifest.json opens with FK alone and its invalid
/// bodies are rejected (an independent reader path over the file's bytes).
#[test]
fn manifest_json_readable() {
    let Ok(text) = std::fs::read_to_string(dir().join("manifest.json")) else {
        return; // generated by manifest_json_c17_3 on regeneration
    };
    let v: Value = serde_json::from_str(&text).unwrap();
    for k in ["empty", "inline", "stream_20mib", "dup", "split"] {
        let c = hex::decode(v[k]["container"].as_str().unwrap()).unwrap();
        let id = ManifestId::from_hex(v[k]["manifest_id"].as_str().unwrap()).unwrap();
        assert_eq!(chunk_id(&c).0, id.0, "{k}");
        let m = Manifest::open_root(&fk(), &id, &c).unwrap();
        assert_eq!(x(m.encode()), v[k]["body"].as_str().unwrap(), "{k}");
    }
    for e in v["invalid"].as_array().unwrap() {
        let body = hex::decode(e["body"].as_str().unwrap()).unwrap();
        if e.get("check").is_none() {
            assert_eq!(
                err_name(&Manifest::decode(&body).unwrap_err()),
                e["error"].as_str().unwrap()
            );
        }
    }
}

/// Independent readers can use the exact bytes of both clear container types.
/// The larger case fixes every returned segment at a non-aligned boundary.
#[test]
fn plaintext_storage_vectors() {
    use crate::plaintext::{Plaintext, SegmentIndex};
    use fsync_proto::ids::SpaceId;
    let space = Plaintext(SpaceId([0x42; 16]));
    let small = b"one server-readable chunk";
    let mut samples = Vec::new();
    for data in [small.to_vec(), vec![0x4a; 65533]] {
        let (r, file) = space.data(&data).unwrap();
        let mut index = SegmentIndex::default();
        index.add(&r, &file).unwrap();
        let m = Manifest {
            size: data.len() as u64,
            content: Content::Chunks(vec![r]),
            media_type: None,
        };
        let root = space.manifest(&m, &index, &[0x73; 32]).unwrap();
        let read = space
            .read_manifest(ManifestId(root.id.0), &root.container)
            .unwrap();
        assert_eq!(read, m);
        let Content::Chunks(refs) = read.content else {
            panic!("chunk reference")
        };
        assert_eq!(space.read_data(&refs[0], &file.container).unwrap(), &data);
        samples.push(json!({
            "length": data.len(),
            "contents": if data.len() == small.len() { "one server-readable chunk" } else { "J repeated 65533 times" },
            "data_id": hex::encode(file.id.0),
            "data_container": (data.len() == small.len()).then(|| hex::encode(file.container)),
            "manifest_id": hex::encode(root.id.0),
            "manifest_container": hex::encode(root.container),
        }));
    }
    check_or_write(
        "plaintext-storage.json",
        &json!({
            "space": space.0.to_hex(), "revision": hex::encode([0x73; 32]), "cases": samples,
        }),
    );
}
