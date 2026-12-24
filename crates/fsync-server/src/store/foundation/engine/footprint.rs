//! Physical key and value sizes on an isolated, disposable FoundationDB.
//! scripts/benchmark-metadata.py supplies the same row shapes as PostgreSQL.
use super::*;
use crate::store::TableKind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Sample {
    units: i64,
    owners: i64,
    fanout: i64,
    batch: i64,
    seed: String,
    rows: Vec<(u8, String, usize)>,
}

struct Row {
    table: Table,
    key: Vec<u8>,
    value: Vec<u8>,
}

#[derive(Default, Serialize, Debug, PartialEq)]
struct Size {
    rows: u64,
    keys: u64,
    values: u64,
}

impl Size {
    fn charge(&mut self, key: usize, value: usize) {
        self.rows += 1;
        self.keys += key as u64;
        self.values += value as u64;
    }
}

impl Sample {
    fn generate(&self, i: i64, out: &mut Vec<Row>) {
        let file = (i - 1) / self.fanout;
        let edge = (((i - 1) % self.fanout) as i32).to_be_bytes();
        let seq = i.to_be_bytes();
        let seeded = |v: i64| {
            Sha256::new()
                .chain_update(&self.seed)
                .chain_update(v.to_be_bytes())
                .finalize()
        };
        let owner = seeded(file % self.owners);
        let chunk = seeded(-i);
        let manifest = Sha256::digest(file.to_be_bytes());
        let node = Sha256::digest(i.to_be_bytes());
        let version = Sha256::digest((-i).to_be_bytes());
        for (tag, expression, width) in &self.rows {
            let table = Table::from_id(*tag).expect("unknown table in footprint model");
            assert_eq!(table.kind() == TableKind::Counter, *width == 0);
            let mut key = Vec::with_capacity(96);
            for part in expression.split(" || ") {
                key.extend_from_slice(match part {
                    "owner" => &owner[..],
                    "space" => &owner[..16],
                    "device" => &owner[16..],
                    "tail" => &owner[..3],
                    "substring(tail for 1)" => &owner[..1],
                    "chunk" => &chunk[..],
                    "manifest" => &manifest[..],
                    "node" => &node[..],
                    "version" => &version[..],
                    "seq" => &seq,
                    "edge" => &edge,
                    "int2send(0::smallint)" => &[0, 0],
                    "int4send(1)" => &[0, 0, 0, 1],
                    "int4send(2)" => &[0, 0, 0, 2],
                    other => panic!("unknown field: {other}"),
                });
            }
            // Distinct incompressible payloads even if the engine compresses
            // many adjacent values together.
            let mut value = vec![0; *width];
            if *width > 0 {
                blake3::Hasher::new()
                    .update(&[*tag])
                    .update(&key)
                    .finalize_xof()
                    .fill(&mut value);
            }
            out.push(Row { table, key, value });
        }
    }

    fn load(&self, store: &FoundationStore) -> Result<BTreeMap<u8, Size>> {
        let mut expected = BTreeMap::<u8, Size>::new();
        let mut rows = Vec::new();
        for lo in (0..self.units).step_by(self.batch as usize) {
            rows.clear();
            for i in lo + 1..=(lo + self.batch).min(self.units) {
                self.generate(i, &mut rows);
            }
            for row in &rows {
                let value = if row.value.is_empty() {
                    8
                } else {
                    1 + row.value.len()
                };
                expected
                    .entry(row.table.id())
                    .or_default()
                    .charge(TABLE_START + row.key.len(), value);
            }
            measure_batch(|| {
                store.write(&mut |tx| {
                    // Every sample starts on an empty cluster. Its first row is
                    // unique to this batch and commits atomically with its counters.
                    // Also read it on the first attempt to fence a late commit.
                    let first = &rows[0];
                    assert!(!first.value.is_empty());
                    if tx.get(first.table, &first.key)?.is_some() {
                        return Ok(());
                    }
                    tx.prefetch_for_update(
                        &mut rows
                            .iter()
                            .filter(|row| row.value.is_empty())
                            .map(|row| (row.table, row.key.clone())),
                    )?;
                    for row in &rows {
                        if row.value.is_empty() {
                            tx.add(row.table, &row.key, 1)?;
                        } else {
                            tx.put(row.table, &row.key, &row.value)?;
                        }
                    }
                    Ok(())
                })
            })?;
        }
        Ok(expected)
    }
}

// Only retry complete, idempotent samples. A loaded single-process test
// cluster may briefly stop serving reads while it catches up with its log.
fn measure_batch<T>(mut work: impl FnMut() -> Result<T>) -> Result<T> {
    for attempt in 1..=4 {
        match work() {
            Err(e @ (StoreError::Interrupted | StoreError::Conflict)) => {
                eprintln!("Retrying footprint sample ({attempt}): {e:?}");
                std::thread::sleep(std::time::Duration::from_secs(attempt));
            }
            result => return result,
        }
    }
    work()
}

// Count the native bytes written by the adapter, including prefixes,
// value envelopes and any unexpected side keys. Do not rely on sampled
// estimates from the storage server to validate row counts.
fn read_back(store: &FoundationStore) -> Result<BTreeMap<u8, Size>> {
    let mut counts = BTreeMap::<u8, Size>::new();
    let mut lo = store.key(1, &[]);
    let (_, hi) = prefix_range(&store.root);
    loop {
        let (mut last, page) = measure_batch(|| {
            let mut page = BTreeMap::<u8, Size>::new();
            let mut last = Vec::new();
            let mut bytes = 0;
            walk(
                &store.begin()?,
                lo.clone(),
                hi.clone(),
                10_000,
                false,
                |k, v| {
                    page.entry(k[ROOT_LEN])
                        .or_default()
                        .charge(k.len(), v.len());
                    last.clear();
                    last.extend_from_slice(k);
                    bytes += k.len() + v.len();
                    Ok(bytes < 4 * 1024 * 1024)
                },
            )?;
            Ok((last, page))
        })?;
        for (table, batch) in page {
            let total = counts.entry(table).or_default();
            total.rows += batch.rows;
            total.keys += batch.keys;
            total.values += batch.values;
        }
        if last.is_empty() {
            break;
        }
        last.push(0);
        lo = last;
    }
    Ok(counts)
}

#[test]
#[ignore = "run via scripts/benchmark-metadata.py --backend foundationdb"]
fn measure_metadata() -> Result<()> {
    let input = std::env::var("FSYNC_TEST_FDB_SAMPLE").expect("sample from benchmark-metadata.py");
    let sample: Sample = serde_json::from_str(&input).unwrap();
    assert!(sample.units > 0 && sample.owners > 0 && sample.fanout > 0 && sample.batch > 0);
    let store = super::tests::open()?;
    let expected = sample.load(&store)?;
    let sizes = read_back(&store)?;
    assert_eq!(sizes, expected);
    println!("FOOTPRINT {}", serde_json::to_string(&sizes).unwrap());
    Ok(())
}
