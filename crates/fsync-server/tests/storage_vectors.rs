//! Deterministic storage rules as vectors: `testvectors/server-storage.json`.
//!
//! - `retention`: S-9.6.2 evaluation of one node (records, policy, `now` → removed
//!   indices), the protocol default (spec 8.5) and `versions: none`;
//! - `upload_framing`: S-10.6.3 step 2 item heads of `PUT …/chunks` (body hex → verified
//!   chunk ids or the failure code).
//!
//! Generated when absent; checked on every run. Regenerate deliberately with
//! `FSYNC_REGEN_VECTORS=1`.

use std::path::PathBuf;

use bytes::Bytes;
use fsync_crypto::chunk::chunk_id;
use fsync_proto::api::{Keep, Retention, RetentionVersions, VersionRule};
use fsync_server::domain::retention::{NodeRecord, evaluate_node, versions_none};
use fsync_server::http::storage::{Step, UploadParser};
use fsync_server::store::tables::VersionRow;
use serde_json::{Value, json};

const DAY: i64 = 86_400_000;
const T0: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z

fn rec(seq: u64, op: u16, kind: &str, at: i64, superseded: bool) -> NodeRecord {
    NodeRecord {
        seq,
        op,
        row: VersionRow {
            derivatives: vec![],
            author: None,
            kind: kind.into(),
            version_id: [seq as u8; 32],
            parents: vec![],
            manifest_id: None,
            committed_ms: at,
            superseded,
        },
    }
}

fn retention_cases() -> Vec<(String, Vec<NodeRecord>, Retention, i64)> {
    let def = Retention::default();
    let short = Retention {
        versions: RetentionVersions::Rules(vec![
            VersionRule {
                keep: Keep::All,
                for_days: Some(1),
            },
            VersionRule {
                keep: Keep::Daily,
                for_days: Some(2),
            },
        ]),
        trash_days: 1,
    };
    vec![
        (
            "default: all kept for 30 days".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(2, 0, "version", T0 + 1000, true),
                rec(3, 0, "version", T0 + 2000, false),
            ],
            def.clone(),
            T0 + 29 * DAY,
        ),
        (
            "default: one per UTC day after 30 days".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(1, 1, "version", T0 + 1000, true),
                rec(2, 0, "version", T0 + DAY + 5, true),
                rec(3, 0, "version", T0 + 2 * DAY, false),
            ],
            def.clone(),
            T0 + 40 * DAY,
        ),
        (
            "default: one per month after 395 days".into(),
            vec![
                rec(1, 0, "version", T0 + 3 * DAY, true),
                rec(2, 0, "version", T0 + 20 * DAY, true),
                rec(3, 0, "version", T0 + 40 * DAY, true),
                rec(4, 0, "version", T0 + 500 * DAY, false),
            ],
            def.clone(),
            T0 + 450 * DAY,
        ),
        (
            "default: trash kept 30 days".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(2, 0, "tombstone", T0 + DAY, false),
            ],
            def.clone(),
            T0 + 30 * DAY,
        ),
        (
            "default: trash emptied after 30 days".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(2, 0, "tombstone", T0 + DAY, false),
            ],
            def.clone(),
            T0 + 31 * DAY,
        ),
        (
            "moved heads follow the version policy".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(2, 0, "moved", T0 + DAY, false),
            ],
            def.clone(),
            T0 + 31 * DAY,
        ),
        (
            "bounded rules: older than the last phase removed, heads kept".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(2, 0, "version", T0 + DAY + 1, true),
                rec(3, 0, "version", T0 + 2 * DAY + 1, false),
            ],
            short.clone(),
            T0 + 4 * DAY,
        ),
        (
            "versions none: superseded removed at once".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(2, 0, "version", T0, false),
            ],
            versions_none(),
            T0,
        ),
        (
            "versions none: deleted node removed at once".into(),
            vec![
                rec(1, 0, "version", T0, true),
                rec(2, 0, "tombstone", T0, false),
            ],
            versions_none(),
            T0,
        ),
        (
            "conflict with a tombstone head is not deleted".into(),
            vec![
                rec(1, 0, "version", T0, false),
                rec(2, 0, "tombstone", T0, false),
            ],
            versions_none(),
            T0 + 1000 * DAY,
        ),
    ]
}

fn retention_vectors() -> Value {
    let cases: Vec<Value> = retention_cases()
        .into_iter()
        .map(|(desc, recs, pol, now)| {
            let removed = evaluate_node(&recs, &pol, now);
            json!({
                "desc": desc,
                "policy": pol,
                "now_ms": now,
                "records": recs.iter().map(|r| json!({
                    "seq": r.seq, "op": r.op, "kind": r.row.kind,
                    "committed_ms": r.row.committed_ms, "superseded": r.row.superseded,
                })).collect::<Vec<_>>(),
                "removed": removed,
            })
        })
        .collect();
    Value::Array(cases)
}

fn item(ct: &[u8]) -> Vec<u8> {
    use fsync_proto::api::ChunkUpload;
    use fsync_proto::codec::{Bytes as CBytes, Encode};
    use fsync_proto::ids::{ChunkId, Hash32};
    ChunkUpload {
        chunk_id: ChunkId(chunk_id(ct)),
        locality: Hash32([0x10; 32]),
        ciphertext: CBytes(ct.to_vec()),
    }
    .to_cbor()
}

fn parse(budget: u64, body: &[u8]) -> Value {
    let mut p = UploadParser::new(budget);
    let mut steps = match p.feed(Bytes::copy_from_slice(body)) {
        Ok(s) => s,
        Err(a) => return json!({"abort": a.0.code().as_str()}),
    };
    let (more, hash) = p.finish();
    steps.extend(more);
    let mut verified = Vec::new();
    let mut failed = Value::Null;
    for s in steps {
        match s {
            Step::Verified { chunk_id, .. } => verified.push(hex::encode(chunk_id)),
            Step::Failed { chunk_id, error } => {
                failed = json!({"chunk_id": hex::encode(chunk_id), "code": error.code().as_str()})
            }
            Step::Spool(_) => {}
        }
    }
    json!({"verified": verified, "failed": failed, "body_hash": hex::encode(hash)})
}

fn framing_vectors() -> Value {
    let a = vec![1u8, 1, 2, 3];
    let b: Vec<u8> = (0..300u32).map(|i| i as u8).collect();
    let good = [item(&a), item(&b)].concat();
    let mut tampered = item(&a);
    let n = tampered.len();
    tampered[n - 1] ^= 1;
    let mut noncanon = item(&a)[..69].to_vec();
    noncanon.extend([0x58, 0x04]);
    noncanon.extend(&a);
    let mut indefinite = item(&a)[..69].to_vec();
    indefinite.extend([0x5f, 0x44, 1, 1, 2, 3, 0xff]);
    let cases = vec![
        ("two items", 1000u64, good.clone()),
        ("tampered ciphertext", 1000, tampered),
        ("over the reservation", 100, good.clone()),
        ("non-canonical length head", 1000, noncanon),
        ("indefinite-length ciphertext", 1000, indefinite),
        ("truncated", 1000, good[..good.len() - 1].to_vec()),
        ("empty body", 1000, vec![]),
    ];
    Value::Array(
        cases
            .into_iter()
            .map(|(desc, budget, body)| {
                json!({"desc": desc, "budget": budget, "body": hex::encode(&body),
                       "result": parse(budget, &body)})
            })
            .collect(),
    )
}

fn vectors() -> Value {
    json!({
        "description": "fsync-server storage rules (server.md S-9.6.2 retention evaluation, S-10.6.3 upload framing)",
        "retention": retention_vectors(),
        "upload_framing": framing_vectors(),
    })
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testvectors/server-storage.json")
}

/// server.md S-9.6.2 / S-10.6.3: the vectors match the implementation on every run.
#[test]
fn server_storage_vectors() {
    let want = vectors();
    let p = path();
    let regen = std::env::var("FSYNC_REGEN_VECTORS").is_ok_and(|v| v == "1");
    if regen || !p.exists() {
        let text = serde_json::to_string_pretty(&want).unwrap() + "\n";
        std::fs::write(&p, text).unwrap();
    }
    let have: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    assert_eq!(have, want, "testvectors/server-storage.json is out of date");
    // The file's own inputs reproduce its outputs (independent of the generator).
    for c in have["upload_framing"].as_array().unwrap() {
        let body = hex::decode(c["body"].as_str().unwrap()).unwrap();
        assert_eq!(parse(c["budget"].as_u64().unwrap(), &body), c["result"]);
    }
    for c in have["retention"].as_array().unwrap() {
        let pol: Retention = serde_json::from_value(c["policy"].clone()).unwrap();
        let recs: Vec<NodeRecord> = c["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                rec(
                    r["seq"].as_u64().unwrap(),
                    r["op"].as_u64().unwrap() as u16,
                    r["kind"].as_str().unwrap(),
                    r["committed_ms"].as_i64().unwrap(),
                    r["superseded"].as_bool().unwrap(),
                )
            })
            .collect();
        let got = evaluate_node(&recs, &pol, c["now_ms"].as_i64().unwrap());
        assert_eq!(json!(got), c["removed"], "{}", c["desc"]);
    }
}
