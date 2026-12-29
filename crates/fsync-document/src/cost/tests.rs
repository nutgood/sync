use std::collections::HashMap;

use fsync_proto::ids::DeviceId;
use loro::{ExportMode, ID, LoroDoc, LoroValue};

use serde_columnar::BoolRleEncoder;

use super::*;
use crate::{Edit, Replica, Style};

const A: DeviceId = DeviceId([17; 16]);

fn writer() -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_record_timestamp(false);
    doc.set_change_merge_interval(0);
    doc.set_peer_id(9).unwrap();
    doc
}

fn export(doc: &LoroDoc) -> Vec<u8> {
    doc.commit();
    doc.export(ExportMode::all_updates()).unwrap()
}

fn sorted(history: &[u8]) -> Vec<u8> {
    canonical(history.to_vec(), u64::MAX).unwrap().0
}

/// One update with every kind of operation in this profile.
fn every_operation() -> Vec<u8> {
    let peer = Some(crate::Peer { id: 9, next: 0 });
    let format = |enabled| Edit::Format {
        start: 0,
        end: 3,
        style: Style::Bold,
        enabled,
    };
    let field = |value: Option<&str>| Edit::Field {
        key: "trip".into(),
        value: value.map(Into::into),
    };
    let item = |value: &str| Edit::InsertItem {
        at: 0,
        value: value.into(),
    };
    let edits = [
        Edit::Splice {
            at: 0,
            delete: 0,
            insert: "Lake 🛶".into(),
        },
        format(true),
        format(false),
        field(Some("Alps")),
        field(None),
        item("Pier"),
        item("Lunch"),
        Edit::DeleteItem { at: 0 },
        Edit::Splice {
            at: 1,
            delete: 2,
            insert: "x".into(),
        },
    ];
    let change = Replica::default().edit(A, peer, None, &edits);
    change.unwrap().unwrap().update
}

/// A map in the order of this host's engine, and the same field again.
fn nested(doc: &LoroDoc, seed: usize, entries: usize) {
    let map: HashMap<String, LoroValue> = (0..entries)
        .map(|i| {
            let inner = HashMap::from([
                (format!("b{i}"), LoroValue::I64(-70_000)),
                (format!("a{seed}"), LoroValue::List(vec![].into())),
            ]);
            (format!("k{}", i * 31 + seed), LoroValue::Map(inner.into()))
        })
        .collect();
    let fields = doc.get_map("fields");
    fields.insert("value", LoroValue::Map(map.into())).unwrap();
    for i in 0..entries.min(20) {
        fields.insert(&format!("k{}", i * 31 + seed), "x").unwrap();
        fields.delete(&format!("k{}", i * 31 + seed)).unwrap();
    }
    fields.delete("value").unwrap();
}

// The expected values are literals. Native and WebAssembly runs therefore show
// that hosts with different hash maps store the same bytes.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn nested_maps_are_stored_alike_everywhere() {
    let doc = writer();
    nested(&doc, 1, 200);
    let history = export(&doc);
    let stored = sorted(&history);
    assert_ne!(stored, history);
    assert_eq!((stored.len(), xxh32(&stored, 0)), (4772, 320_042_148));
    // The result is a complete history of the same document.
    let loaded = LoroDoc::new();
    loaded.import(&stored).unwrap();
    assert_eq!(loaded.oplog_vv(), doc.oplog_vv());
    assert_eq!(sorted(&export(&loaded)), stored);
    for counter in 0..doc.oplog_vv()[&9] {
        for d in [&loaded, &doc] {
            d.checkout(&ID::new(9, counter).into()).unwrap();
        }
        assert_eq!(loaded.get_deep_value(), doc.get_deep_value());
    }
    assert_eq!(sorted(&stored), stored);
    // A signed update that contains such a map is valid.
    let replica = Replica::default().apply(A, &history).unwrap();
    assert_eq!(replica.updates, stored);
}

/// A map or a change that happens to be in the right order already shows that
/// the columns are written exactly as the engine writes them.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn sorting_reproduces_an_encoding_of_the_engine() {
    let same = (0..40)
        .filter(|&seed| {
            let doc = writer();
            nested(&doc, seed, 1);
            let history = export(&doc);
            sorted(&history) == history
        })
        .count();
    assert!((1..40).contains(&same), "{same}");
    let same = (0..40)
        .filter(|&seed| {
            let doc = writer();
            for id in [100 + seed, 200 + 3 * seed] {
                let other = LoroDoc::new();
                other.set_peer_id(id).unwrap();
                other.get_text("text").insert(0, "né").unwrap();
                doc.import(&export(&other)).unwrap();
            }
            let text = doc.get_text("text");
            text.delete(1, 2).unwrap();
            text.insert(0, "x").unwrap();
            let history = export(&doc);
            sorted(&history) == history
        })
        .count();
    assert!((1..40).contains(&same), "{same}");
}

/// The engine ignores the highest bit of an operation tag, so another writer
/// could have set it.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn the_reserved_bit_of_an_operation_tag_is_ignored() {
    let update = every_operation();
    let marked = rewrite(update.clone(), |bytes| {
        let block = Block::read(bytes)?;
        let mut table: wire::Ops = serde_columnar::from_bytes(block.ops).unwrap();
        for row in &mut table.ops {
            row.value |= !tag::MASK;
        }
        let ops = &serde_columnar::to_vec(&table).unwrap();
        Ok(Some(Block { ops, ..block }.write()))
    })
    .unwrap();
    assert_ne!(marked, update);
    let expected = Replica::default().apply(A, &update).unwrap();
    let replica = Replica::default().apply(A, &marked).unwrap();
    assert_eq!(replica.state_hash(), expected.state_hash());
    assert_eq!(replica.snapshot(), expected.snapshot());
}

/// `changes` changes of a field by one author, who saw nobody else's.
fn alone(doc: &LoroDoc, changes: usize) -> Vec<u8> {
    let before = doc.oplog_vv();
    let key = doc.peer_id().to_string();
    for i in 0..changes {
        let value = i.to_string();
        doc.get_map("fields").insert(&key, value).unwrap();
        // Changes with different times stay separate.
        doc.set_next_commit_timestamp(i as i64);
        doc.commit();
    }
    doc.export(ExportMode::updates(&before)).unwrap()
}

/// Let each change of an update follow an operation of each of the `others`.
/// `target` has its counter for the change and author index. To write a long
/// history in this way takes a fraction of the time that the engine needs.
fn follow(update: Vec<u8>, others: &[u64], target: fn(i64, usize) -> i64) -> Vec<u8> {
    let mut changes = 0..;
    let update = rewrite(update, |bytes| {
        let block = Block::read(bytes)?;
        let old = Header::read(block.header, block.changes, &mut Total::unlimited())?;
        let (_, rest) = old.dependencies()?;
        let mut r = Reader(block.header);
        let peers = r.uint()?;
        r.take(peers * 8)?;
        let lengths = r.0;
        for _ in 1..block.changes {
            r.uint()?;
        }
        let lengths = &lengths[..lengths.len() - r.0.len()];
        // Whether each change follows the one before it.
        let mut own = BoolRleEncoder::new();
        let mut counts = AnyRleEncoder::<u64>::new();
        let mut indices = AnyRleEncoder::<u32>::new();
        let mut counters = DeltaOfDeltaEncoder::new();
        for change in changes.by_ref().take(block.changes as usize) {
            own.append(change > 0).unwrap();
            let followed = if target(change, 0) < 0 {
                0
            } else {
                others.len()
            };
            counts.append(followed as u64).unwrap();
            for index in 1..=followed {
                indices.append(index as u32).unwrap();
                counters.append(target(change, index - 1)).unwrap();
            }
        }
        let mut header = vec![];
        put_uint(&mut header, others.len() as u64 + 1);
        header.extend(old.ids()[0].to_le_bytes());
        header.extend(others.iter().flat_map(|id| id.to_le_bytes()));
        header.extend(lengths);
        header.extend(own.finish().unwrap());
        header.extend(counts.finish().unwrap());
        header.extend(indices.finish().unwrap());
        header.extend(counters.finish().unwrap());
        header.extend(rest);
        let header = &header;
        Ok(Some(Block { header, ..block }.write()))
    });
    update.unwrap()
}

/// Different counters make the byte count depend on the order of authors
/// in an engine export. All readers store the same portable history.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn uneven_counters_have_one_portable_encoding() {
    let ids = [303, 100, 606, 201, 504, 402];
    let doc = writer();
    for &id in &ids {
        let author = writer();
        author.set_peer_id(id).unwrap();
        doc.import(&alone(&author, 720)).unwrap();
    }
    let reader = writer();
    let update = follow(alone(&reader, 128), &ids, |change, author| {
        change + 96 * author as i64
    });
    assert!(doc.import(&update).unwrap().pending.is_none());
    assert_eq!(doc.len_changes(), ids.len() * 720 + 128);
    let history = export(&doc);
    let stored = sorted(&history);
    assert_eq!(
        (stored.len(), xxh32(&stored, 0)),
        (30_367, 905_077_328),
        "engine bytes: {}",
        history.len()
    );
    assert_eq!(stored, sorted(&stored));
    let opened = writer();
    assert!(opened.import(&stored).unwrap().pending.is_none());
    assert_eq!(opened.oplog_vv(), doc.oplog_vv());
    assert_eq!(opened.get_deep_value(), doc.get_deep_value());
}

/// Rounds of concurrent changes by ten authors who then see each other's work.
/// An earlier build charged such a history for an encoding that does not exist
/// and rejected it at a quarter of the real limit.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn many_authors_can_use_the_whole_size_limit() {
    let ids: Vec<u64> = (0..10).map(|i| 1 + i * 0x1234_5678_9abc).collect();
    let updates: Vec<_> = ids
        .iter()
        .map(|&id| {
            let doc = writer();
            doc.set_peer_id(id).unwrap();
            let others: Vec<_> = ids.iter().copied().filter(|&x| x != id).collect();
            follow(alone(&doc, 3000), &others, |change, _| change - 1)
        })
        .collect();
    let doc = writer();
    assert!(doc.import_batch(&updates).unwrap().pending.is_none());
    assert_eq!(doc.len_changes(), 30_000);
    let owners = ids.iter().map(|&id| (id, A)).collect();
    let replica = Replica::from_merged(&doc, owners, crate::MAX_VISIBLE).unwrap();
    // The history is far below both limits.
    assert_eq!((replica.updates.len(), replica.cost), (623_246, 11_633_260));
    // Every budget of an earlier build that could hold it is above that cost.
    let stats = doc.memory_stats();
    assert!(replica.cost <= (stats.change_cache_bytes + stats.dag_bytes) as u64);
    let insert = Edit::Splice {
        at: 0,
        delete: 0,
        insert: "accepted".into(),
    };
    let next = replica.edit(A, Some(crate::Peer { id: 5, next: 0 }), None, &[insert]);
    let next = next.unwrap().unwrap().replica;
    assert_eq!(next.content().text(), "accepted");
    assert_eq!(
        (next.updates.len(), xxh32(&next.updates, 0)),
        (623_413, 2_628_073_746)
    );
    let opened = Replica::restore(&next.snapshot(), next.state_hash()).unwrap();
    assert_eq!(opened.content(), next.content());
}

/// Each dependency splits the causal graph, which takes far more memory than
/// the byte or so that it needs in an update.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn dependencies_are_charged_for_the_causal_graph() {
    let ids: Vec<u64> = (100..200).collect();
    let doc = writer();
    for &id in &ids {
        let other = LoroDoc::new();
        other.set_peer_id(id).unwrap();
        let text = other.get_text("text");
        text.insert(0, &"x".repeat(1000)).unwrap();
        text.delete(0, 1000).unwrap();
        doc.import(&export(&other)).unwrap();
    }
    let update = follow(alone(&doc.fork(), 1000), &ids, |change, _| change);
    let cost = measure(&update, u64::MAX).unwrap();
    assert!(update.len() < 130_000 && cost > 12_000_000);
    let before = doc.memory_stats().total_bytes;
    assert!(doc.import(&update).unwrap().pending.is_none());
    let used = (doc.memory_stats().total_bytes - before) as f64 / cost as f64;

    assert!((1.0..1.7).contains(&used), "{used}");
    // The engine gives the same history back, in the portable order.
    let history = export(&doc);
    let (stored, total) = canonical(history, u64::MAX).unwrap();
    assert!(total >= cost);
    assert!(LoroDoc::new().import(&stored).unwrap().pending.is_none());
    assert_eq!(measure(&update, cost - 1), Err(Error::Limit));
}

fn positions(rows: &[(usize, &[u8])]) -> Vec<u8> {
    let positions = rows
        .iter()
        .map(|&(prefix, rest)| wire::Position {
            prefix,
            rest: rest.into(),
        })
        .collect();
    serde_columnar::to_vec(&wire::Positions { positions }).unwrap()
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn unused_positions_are_accepted_unless_they_expand_too_far() {
    let update = every_operation();
    let expected = Replica::default().apply(A, &update).unwrap();
    let apply = |column: &[u8]| {
        let update = rewrite(update.clone(), |bytes| {
            let block = Block::read(bytes)?;
            Ok(Some(
                Block {
                    positions: column,
                    ..block
                }
                .write(),
            ))
        });
        Replica::default().apply(A, &update.unwrap())
    };
    let replica = apply(&positions(&[(0, b"ab"), (1, b"c"), (2, b"")])).unwrap();
    assert_eq!(replica.snapshot(), expected.snapshot());
    // The engine refuses this table too.
    assert_eq!(apply(&positions(&[(1, b"")])).err(), Some(Error::Invalid));
    // Each of the later rows repeats the first one: 20 GiB in 300 KiB.
    let long = vec![7; 200_000];
    let mut rows = vec![(0, &long[..])];
    rows.resize(100_000, (long.len(), &[]));
    let column = positions(&rows);
    assert!(column.len() < 310_000);
    let error = apply(&column).err().unwrap();
    assert_eq!(error, Error::Limit);
    assert!(!error.is_local());
}

/// Every byte of an update with one bit changed or cleared, with a valid
/// checksum. The scan must not reject what the engine accepts, and no input may
/// look like a failure of this device.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn damaged_updates_get_a_verdict_that_agrees_with_the_engine() {
    // A change that follows two authors and deletes the work of one of them.
    let insert = |at, delete, text: &str| Edit::Splice {
        at,
        delete,
        insert: text.into(),
    };
    let mut shared = Replica::default();
    for id in [12, 70_000] {
        let peer = Some(crate::Peer { id, next: 0 });
        let change = Replica::default().edit(A, peer, None, &[insert(0, 0, "né🌅")]);
        shared = shared.apply(A, &change.unwrap().unwrap().update).unwrap();
    }
    let peer = Some(crate::Peer { id: 9, next: 0 });
    let first = shared.edit(A, peer, None, &[insert(1, 2, "x")]);
    let following = first.unwrap().unwrap().update;

    // The engine panics on some of these bytes. That has its own error.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let mut wrong = vec![];
    let mut verdicts = vec![];
    for (base, update) in [(Replica::default(), every_operation()), (shared, following)] {
        let (mut accepted, mut rejected) = (0, 0);
        for at in HEADER..update.len() {
            for byte in (0..8).map(|bit| update[at] ^ (1 << bit)).chain([0]) {
                let mut damaged = update.clone();
                damaged[at] = byte;
                let checksum = xxh32(&damaged[CHECKSUM.end..], CHECKSUM_SEED);
                damaged[CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
                let scan = measure(&damaged, 1 << 20);
                if scan == Err(Error::Limit) {
                    continue;
                }
                let engine = crate::isolated(|| {
                    let doc = crate::load_history(&base.updates)?;
                    let status = doc.import(&damaged).map_err(|_| Error::Invalid)?;
                    if status.pending.is_some() {
                        return Err(Error::History);
                    }
                    for (&peer, &end) in doc.oplog_vv().iter() {
                        crate::check_roots(&doc, peer, 0, end)?;
                    }
                    Ok(())
                });
                let result = base.apply(A, &damaged);
                let local = result.as_ref().is_err_and(|e| e.is_local());
                if engine.is_ok() && scan.is_err() || local && engine != Err(Error::Engine) {
                    wrong.push((at, byte, scan, engine, result.err()));
                } else if result.is_ok() {
                    accepted += 1;
                } else {
                    rejected += 1;
                }
            }
        }
        verdicts.push((accepted, rejected));
    }
    std::panic::set_hook(hook);
    assert!(wrong.is_empty(), "{wrong:?}");
    // Both outcomes are common, so the comparison means something.
    assert!(
        verdicts.iter().all(|&(a, r)| a > 50 && r > 200),
        "{verdicts:?}"
    );
}
