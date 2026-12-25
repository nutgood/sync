//! encoding.md E-19: the `encoding_vectors` test. It regenerates every vector of E-19 from
//! the production code, compares it with `testvectors/encoding.json`, and replays the
//! state-machine vectors from the file's bytes alone. The file is written only with
//! `FSYNC_REGEN_VECTORS=1` (same policy as crypto.md implementation note crypto-2).

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::codec::{Encode, Encoder, Raw, from_slice};
use crate::ids::{self, ChunkId, Head, NodeTag, SpaceId, VersionId};
use crate::json::{hex_decode, hex_encode};
use crate::keyring::KeyringEntry;
use crate::keyring::state::tests::{Case, member_add_cases, promotion_cases, run_case};
use crate::log::{Batch, merkle_leaf, merkle_root, next_head};
use crate::op::tests::{e19_envelope, e19_payload, e19_tombstone_plain};
use crate::op::{OpEnvelope, pad_payload};
use crate::realtime::{Frame, Message, Subscribe, SubscribeSpace};

const PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../testvectors/encoding.json"
);

struct Pool {
    items: Vec<String>,
    index: HashMap<String, usize>,
}

impl Pool {
    fn add(&mut self, b: &[u8]) -> usize {
        let h = hex_encode(b);
        if let Some(&i) = self.index.get(&h) {
            return i;
        }
        self.items.push(h.clone());
        self.index.insert(h, self.items.len() - 1);
        self.items.len() - 1
    }

    fn list(&mut self, v: &[Vec<u8>]) -> Vec<usize> {
        v.iter().map(|b| self.add(b)).collect()
    }
}

fn cases_json(pool: &mut Pool, cases: &[Case]) -> Value {
    Value::Array(
        cases
            .iter()
            .map(|c| {
                json!({
                    "name": c.name,
                    "chains": c.chains.iter().map(|ch| pool.list(ch)).collect::<Vec<_>>(),
                    "parent": pool.list(&c.parent),
                    "setup": pool.list(&c.setup),
                    "op": c.op,
                    "entry": pool.add(&c.entry),
                    "expect": c.expect,
                })
            })
            .collect(),
    )
}

fn negative() -> Value {
    let mut v = Vec::new();
    let mut push = |name: &str, ty: &str, b: Vec<u8>| {
        v.push(json!({"name": name, "type": ty, "hex": hex_encode(&b)}));
    };
    let h = |s: &str| hex_decode(s).unwrap();
    push("non-shortest uint", "uint", h("1805"));
    push("indefinite array", "any", h("9f01ff"));
    push(
        "map keys out of order",
        "any",
        h("a2646865616401637365710 2".replace(' ', "").as_str()),
    );
    push("duplicate key", "any", h("a263736571016373657102"));
    push("tag", "any", h("c000"));
    push("float", "any", h("f90000"));
    push("undefined", "any", h("f7"));
    push("invalid utf-8", "tstr", h("62c328"));
    push("trailing byte", "uint", h("0500"));
    let mut b = vec![0x58, 31];
    b.extend_from_slice(&[0; 31]);
    push("bstr .size 32 of 31 bytes", "h32", b);
    // unknown key in a KeyringEntry
    let e = crate::keyring::tests::e19_2_entry_suite1();
    let mut kb = e.to_cbor();
    kb[0] = 0xac;
    kb.push(0x6c);
    kb.extend_from_slice(b"zzzzzzzzzzzz");
    kb.push(0);
    push("unknown key in KeyringEntry", "KeyringEntry", kb);
    // op with len(ct) = 255
    let op = e19_envelope(vec![0xab; 255], [0x88; 32]);
    push("op with len(ct) = 255", "OpEnvelope", op.to_cbor());
    // embedded body with trailing bytes
    let mut body = e.body.to_body_bytes();
    body.push(0);
    let mut enc = Encoder::new();
    enc.map(11);
    for (k, val) in [
        ("n", Raw::of(&e.n)),
        ("sig", Raw::of(&e.sig)),
        ("body", Raw::of(&crate::codec::Bytes(body))),
        ("kind", Raw::of(&7u8)),
        ("prev", Raw::of(&e.prev)),
        ("suite", Raw::of(&e.suite)),
        ("log_seq", Raw::of(&e.log_seq)),
        ("log_head", Raw::of(&e.log_head)),
        ("space_id", Raw::of(&e.space_id)),
        ("device_id", Raw::of(&e.device_id)),
        ("account_id", Raw::of(&e.account_id)),
    ] {
        enc.text(k);
        val.encode(&mut enc);
    }
    push(
        "embedded body with trailing bytes",
        "KeyringEntry",
        enc.into_vec(),
    );
    Value::Array(v)
}

fn rejected(ty: &str, b: &[u8]) -> bool {
    match ty {
        "uint" => from_slice::<u64>(b).is_err(),
        "any" => from_slice::<Raw>(b).is_err(),
        "tstr" => from_slice::<String>(b).is_err(),
        "h32" => from_slice::<[u8; 32]>(b).is_err(),
        "KeyringEntry" => from_slice::<KeyringEntry>(b).is_err(),
        "OpEnvelope" => from_slice::<OpEnvelope>(b).is_err(),
        _ => false,
    }
}

fn generate() -> Value {
    let mut pool = Pool {
        items: Vec::new(),
        index: HashMap::new(),
    };
    // E-19.1, E-19.2
    let entry = crate::keyring::tests::e19_2_entry();
    let cp_body = match &entry.body {
        crate::keyring::KeyringBody::Checkpoint(c) => c.to_cbor(),
        _ => unreachable!(),
    };
    // E-19.3
    let tag = NodeTag([0x88; 32]);
    let a = ids::version_id(
        &tag,
        &[0x22; 32],
        &[VersionId([0x0a; 32]), VersionId([0x0b; 32])],
    );
    let b = ids::version_id(&tag, &[0x22; 32], &[]);
    let t = ids::version_id(&tag, &ids::TOMBSTONE_MARKER, &[a]);
    // E-19.4
    let (h, body) = e19_payload();
    let padded = pad_payload(&h, &body);
    let env = e19_envelope(vec![], [0x88; 32]);
    let readable = crate::op::PayloadCodec::Plaintext
        .encode(
            &SpaceId([0xa5; 16]),
            crate::op::EnvelopeFields {
                epoch: env.epoch,
                plain: env.plain.clone(),
                suite: env.suite,
                version: env.version,
                node_tag: env.node_tag,
            },
            &h,
            &body,
        )
        .unwrap();
    assert_eq!(
        crate::op::decode_plaintext_op(&readable).unwrap(),
        (h.clone(), body.clone())
    );
    // E-19.5
    let ops: Vec<OpEnvelope> = (0u8..3)
        .map(|i| e19_envelope(vec![0xab; 256], [i; 32]))
        .collect();
    let leaves: Vec<[u8; 32]> = ops.iter().map(|o| merkle_leaf(&o.to_cbor())).collect();
    // E-19.6
    let bid = ids::batch_id(&[0xa0]);
    // E-19.8
    let sub = Message::new(
        7,
        Frame::Subscribe(Subscribe {
            spaces: vec![SubscribeSpace {
                space_id: SpaceId([0xa5; 16]),
                seq: 1842,
                keyring_n: 42,
            }],
        }),
    );
    // E-19.11
    let mut fk = [0x0f; 73];
    fk[0] = 1;
    let snap = crate::op::SnapshotBody {
        seq: 1000,
        state: crate::ids::Hash32([0x44; 32]),
        fk_wrap: fk,
        node_id: crate::ids::NodeId([0x99; 16]),
    };
    let promo = promotion_cases();
    let classes = member_add_cases();
    let promo_json = cases_json(&mut pool, &promo);
    let classes_json = cases_json(&mut pool, &classes);
    json!({
        "description": "encoding.md E-19 vectors, generated by fsync-proto test encoding_vectors",
        "plaintext_operation": hex_encode(&readable.to_cbor()),
        "checkpoint_body": hex_encode(&cp_body),
        "checkpoint_entry": {
            "signing_input": hex_encode(&entry.signing_input()),
            "entry_with_placeholder_sig": hex_encode(&entry.to_cbor()),
            "keyring_entry_hash": hex_encode(&entry.hash().0),
        },
        "version_ids": {
            "node_tag": hex_encode(&tag.0),
            "manifest_id": hex_encode(&[0x22; 32]),
            "parents_0a_0b": hex_encode(&a.0),
            "no_parents": hex_encode(&b.0),
            "tombstone": hex_encode(&t.0),
        },
        "markers": {
            "tombstone": hex_encode(&ids::TOMBSTONE_MARKER),
            "moved": hex_encode(&ids::MOVED_MARKER),
        },
        "tombstone_op": {
            "plain": hex_encode(&e19_tombstone_plain().to_cbor()),
            "payload_unpadded": hex_encode(&padded[..83]),
            "padded_len": padded.len(),
            "ad": hex_encode(&env.ad(&SpaceId([0xa5; 16]))),
        },
        "merkle": {
            "leaves": leaves.iter().map(|l| hex_encode(l)).collect::<Vec<_>>(),
            "root_1": hex_encode(&merkle_root(&leaves[..1])),
            "root_2": hex_encode(&merkle_root(&leaves[..2])),
            "root_3": hex_encode(&merkle_root(&leaves)),
            "root_empty": hex_encode(&merkle_root(&[])),
            "batch_root_3": hex_encode(&Batch::compute_root(&ops).0),
        },
        "head": {
            "batch_id_a0": hex_encode(&bid.0),
            "head_1": hex_encode(&next_head(&Head([0; 32]), &bid).0),
        },
        "edges": {
            "empty": hex_encode(&ids::edges_hash(&[]).0),
            "01_02": hex_encode(&ids::edges_hash(&[ChunkId([1; 32]), ChunkId([2; 32])]).0),
        },
        "frames": {
            "subscribe": hex_encode(&sub.to_cbor()),
            "ping": hex_encode(&Message::new(0, Frame::Ping).to_cbor()),
        },
        "snapshot_body": hex_encode(&snap.to_cbor()),
        "negative": negative(),
        "promotion_epoch0": promo_json,
        "member_add_classes": classes_json,
        "pool": pool.items,
    })
}

fn case_from_json(v: &Value, pool: &[Value]) -> (String, Case) {
    let get = |i: &Value| hex_decode(pool[i.as_u64().unwrap() as usize].as_str().unwrap()).unwrap();
    let list = |a: &Value| a.as_array().unwrap().iter().map(get).collect::<Vec<_>>();
    let name = v["name"].as_str().unwrap().to_string();
    let c = Case {
        name: "from-file",
        chains: v["chains"].as_array().unwrap().iter().map(list).collect(),
        parent: list(&v["parent"]),
        setup: list(&v["setup"]),
        op: if v["op"] == "check_mounted_genesis" {
            "check_mounted_genesis"
        } else {
            "apply"
        },
        entry: get(&v["entry"]),
        expect: v["expect"].as_str().unwrap().to_string(),
    };
    (name, c)
}

/// encoding E-19: every vector reproduces, the file matches, negative vectors are rejected,
/// and the state-machine vectors give their expected outcome from the file's bytes alone.
#[test]
fn encoding_vectors() {
    let generated = generate();
    let text = serde_json::to_string_pretty(&generated).unwrap() + "\n";
    if std::env::var("FSYNC_REGEN_VECTORS").as_deref() == Ok("1") {
        std::fs::write(PATH, &text).expect("write testvectors/encoding.json");
    }
    let on_disk = std::fs::read_to_string(PATH)
        .expect("testvectors/encoding.json missing (run with FSYNC_REGEN_VECTORS=1)");
    let file: Value = serde_json::from_str(&on_disk).unwrap();
    assert_eq!(file, generated, "testvectors/encoding.json is out of date");

    // E-19 literal values (the doc's numbers)
    assert_eq!(
        file["checkpoint_entry"]["keyring_entry_hash"],
        "22d7db9b4a373c981ba17a638e92271399843cee941244845b66093ef6af59a5"
    );
    assert_eq!(
        file["merkle"]["root_3"],
        "a8fe503b35c86382c13726a3fe6f78f51ccad830800332375c214126e964db89"
    );
    assert_eq!(
        file["head"]["head_1"],
        "e84f4844762526d5c1c6223fefca89876ba902dd24ec968354cca0b641eef6b5"
    );
    assert_eq!(file["tombstone_op"]["padded_len"], 240);

    // E-19.9: every negative vector is rejected
    for n in file["negative"].as_array().unwrap() {
        let b = hex_decode(n["hex"].as_str().unwrap()).unwrap();
        assert!(rejected(n["type"].as_str().unwrap(), &b), "{}", n["name"]);
    }

    // E-19.10 / E-19.12 replayed from the file
    let pool = file["pool"].as_array().unwrap();
    for key in ["promotion_epoch0", "member_add_classes"] {
        for v in file[key].as_array().unwrap() {
            let (name, c) = case_from_json(v, pool);
            assert_eq!(run_case(&c), c.expect, "{key}/{name}");
        }
    }
}
