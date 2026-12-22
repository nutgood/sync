//! `testvectors/client-native.json`: byte-exact `kv.log` files (client.md C-19.3).
//!
//! `kv_log` lists commit sequences and the exact file they produce; `replay` lists files
//! and what opening them yields (rows and the length kept, or `corrupt`). Written only when
//! `FSYNC_REGEN_VECTORS=1`, otherwise compared on every run.

use std::path::{Path, PathBuf};

use fsync_client::{LocalStore, StoreError, TableId, WriteBatch, WriteOp};
use serde_json::{Value, json};

use super::{FileStore, KV_LOG, kvlog};

fn vector_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testvectors/client-native.json")
}

fn pattern(n: usize, start: u8) -> Vec<u8> {
    (0..n).map(|i| start.wrapping_add(i as u8)).collect()
}

fn op_json(op: &WriteOp) -> Value {
    match op {
        WriteOp::Put { table, key, value } => {
            json!({"op": "put", "table": table.0, "key": hex::encode(key), "value": hex::encode(value)})
        }
        WriteOp::Delete { table, key } => {
            json!({"op": "delete", "table": table.0, "key": hex::encode(key)})
        }
        WriteOp::DeleteRange { table, start, end } => json!({
            "op": "delete_range", "table": table.0,
            "start": hex::encode(start), "end": hex::encode(end)
        }),
    }
}

fn op_from_json(v: &Value) -> WriteOp {
    let table = TableId(v["table"].as_u64().unwrap() as u8);
    let h = |k: &str| hex::decode(v[k].as_str().unwrap()).unwrap();
    match v["op"].as_str().unwrap() {
        "put" => WriteOp::Put {
            table,
            key: h("key"),
            value: h("value"),
        },
        "delete" => WriteOp::Delete {
            table,
            key: h("key"),
        },
        "delete_range" => WriteOp::DeleteRange {
            table,
            start: h("start"),
            end: h("end"),
        },
        other => panic!("unknown op {other}"),
    }
}

fn commit_sequences() -> Vec<(&'static str, Vec<Vec<WriteOp>>)> {
    let t1 = TableId(1);
    let t2 = TableId(2);
    let t255 = TableId(255);
    let put = |table, key: Vec<u8>, value: Vec<u8>| WriteOp::Put { table, key, value };
    vec![
        ("empty", vec![]),
        (
            "single_put",
            vec![vec![put(t1, pattern(4, 0), pattern(8, 0x10))]],
        ),
        (
            "ordering_and_overwrite",
            vec![
                vec![
                    put(t2, pattern(1, 0x20), pattern(3, 0)),
                    put(t1, pattern(2, 0x30), pattern(0, 0)),
                    put(t1, pattern(1, 0x30), pattern(2, 0x40)),
                    put(t255, vec![], pattern(1, 0xff)),
                ],
                vec![put(t1, pattern(1, 0x30), pattern(40, 0x50))],
            ],
        ),
        (
            "deletes_and_ranges",
            vec![
                vec![
                    put(t1, vec![1], vec![1]),
                    put(t1, vec![2], vec![2]),
                    put(t1, vec![3], vec![3]),
                    put(t2, vec![2], vec![2]),
                ],
                vec![
                    WriteOp::Delete {
                        table: t1,
                        key: vec![9],
                    },
                    WriteOp::DeleteRange {
                        table: t1,
                        start: vec![2],
                        end: vec![4],
                    },
                    put(t1, vec![3, 0], vec![0x33]),
                ],
                vec![WriteOp::Delete {
                    table: t1,
                    key: vec![1],
                }],
            ],
        ),
        (
            "long_value",
            vec![vec![put(t1, pattern(32, 0), pattern(300, 7))]],
        ),
    ]
}

async fn all_rows(s: &FileStore) -> Vec<Value> {
    let mut out = Vec::new();
    for t in 0u8..=255 {
        for (k, v) in s.scan(TableId(t), b"", None, usize::MAX).await.unwrap() {
            out.push(json!({"table": t, "key": hex::encode(k), "value": hex::encode(v)}));
        }
    }
    out
}

async fn run_commits(commits: &[Vec<WriteOp>]) -> (Vec<u8>, Vec<Value>) {
    let d = tempfile::tempdir().unwrap();
    let s = FileStore::open(d.path()).unwrap();
    for c in commits {
        s.commit(WriteBatch { ops: c.clone() }).await.unwrap();
    }
    let file = std::fs::read(d.path().join(KV_LOG)).unwrap();
    (file, all_rows(&s).await)
}

/// What opening `file` yields: `(kept_len, rows)` or `None` for `Corrupt`.
async fn replay(file: &[u8]) -> Option<(u64, Vec<Value>)> {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join(KV_LOG), file).unwrap();
    match FileStore::open(d.path()) {
        Ok(s) => Some((s.stats().unwrap().log_bytes, all_rows(&s).await)),
        Err(StoreError::Corrupt(_)) => None,
        Err(e) => panic!("{e}"),
    }
}

fn replay_inputs() -> Vec<(&'static str, Vec<u8>)> {
    let p1 = kvlog::encode_payload([(1u8, &[0xa1u8][..], Some(&[0x01u8][..]))]);
    let p2 = kvlog::encode_payload([
        (1u8, &[0xa1u8][..], None),
        (2, &[0xb2][..], Some(&[0x02][..])),
    ]);
    let r1 = kvlog::frame_record(&p1).unwrap();
    let r2 = kvlog::frame_record(&p2).unwrap();
    let mut clean = kvlog::MAGIC.to_vec();
    clean.extend(&r1);
    clean.extend(&r2);
    let torn = clean[..clean.len() - 5].to_vec();
    let mut bad_last = clean.clone();
    let n = bad_last.len();
    bad_last[n - 1] ^= 0x01;
    let mut bad_middle = clean.clone();
    bad_middle[8 + 4] ^= 0x01;
    let mut only_len = kvlog::MAGIC.to_vec();
    only_len.extend(&r1);
    only_len.extend([0x10, 0x00]);
    let mut noncanonical = kvlog::MAGIC.to_vec();
    noncanonical.extend(kvlog::frame_record(&[0x81, 0x83, 0x18, 0x01, 0x40, 0xf6]).unwrap());
    vec![
        ("clean", clean),
        ("torn_tail", torn),
        ("bad_check_last", bad_last),
        ("bad_check_middle", bad_middle),
        ("partial_length_prefix", only_len),
        ("checked_noncanonical_payload", noncanonical),
        ("bad_magic", b"FSKVLOG0".to_vec()),
    ]
}

async fn generate() -> Value {
    let mut kv = Vec::new();
    for (name, commits) in commit_sequences() {
        let (file, rows) = run_commits(&commits).await;
        kv.push(json!({
            "name": name,
            "commits": commits.iter().map(|c| c.iter().map(op_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
            "file": hex::encode(file),
            "rows": rows,
        }));
    }
    let mut rp = Vec::new();
    for (name, file) in replay_inputs() {
        let r = replay(&file).await;
        rp.push(match r {
            Some((len, rows)) => json!({
                "name": name, "file": hex::encode(&file), "result": "ok",
                "kept_len": len, "rows": rows,
            }),
            None => json!({"name": name, "file": hex::encode(&file), "result": "corrupt"}),
        });
    }
    json!({
        "description": "client.md C-19.3 FileStore kv.log: magic \"FSKVLOG1\", records u32le(len) || payload || H(\"fsync local record v1\"; payload)[0..16], payload = deterministic CBOR [* [table, key, value / null]] sorted by (table, key); DeleteRange expanded; no-op commits write nothing. replay: what open yields (torn final record truncated; a failed check followed by more data is corrupt).",
        "kv_log": kv,
        "replay": rp,
    })
}

/// client.md C-19.3 vectors: regenerated with `FSYNC_REGEN_VECTORS=1`, otherwise the
/// file must match what this implementation produces, and each listed input must replay
/// to the listed outcome.
#[tokio::test]
async fn client_native_vectors() {
    let generated = generate().await;
    let path = vector_path();
    if std::env::var("FSYNC_REGEN_VECTORS").as_deref() == Ok("1") {
        let mut s = serde_json::to_string_pretty(&generated).unwrap();
        s.push('\n');
        std::fs::write(&path, s).unwrap();
    }
    let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored, generated, "testvectors/client-native.json is stale");
    // Re-check from the stored inputs (not just equality of two generations).
    for case in stored["kv_log"].as_array().unwrap() {
        let commits: Vec<Vec<WriteOp>> = case["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_array().unwrap().iter().map(op_from_json).collect())
            .collect();
        let (file, rows) = run_commits(&commits).await;
        assert_eq!(hex::encode(&file), case["file"].as_str().unwrap());
        assert_eq!(Value::Array(rows.clone()), case["rows"]);
        // And the file replays to the same rows.
        let (len, rrows) = replay(&file).await.unwrap();
        assert_eq!(len, file.len() as u64);
        assert_eq!(rrows, rows);
    }
    for case in stored["replay"].as_array().unwrap() {
        let file = hex::decode(case["file"].as_str().unwrap()).unwrap();
        match (replay(&file).await, case["result"].as_str().unwrap()) {
            (None, "corrupt") => {}
            (Some((len, rows)), "ok") => {
                assert_eq!(len, case["kept_len"].as_u64().unwrap());
                assert_eq!(Value::Array(rows), case["rows"]);
            }
            (got, want) => panic!("{}: {got:?} vs {want}", case["name"]),
        }
    }
}
