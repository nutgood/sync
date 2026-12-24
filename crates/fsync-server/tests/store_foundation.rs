//! Run against an isolated native cluster. Each test allocates a fresh subspace.
//! No use of the deployment configuration or global clear operations.
#![cfg(feature = "foundationdb")]
use fsync_server::store::{
    Dir, FoundationConfig, FoundationStore, KeyRange, MAX_VALUE_BYTES, MetaStore, StoreError,
    Table, WriteRetry, run_write,
};
use std::{ops::Bound, sync::Arc};

fn config() -> FoundationConfig {
    FoundationConfig {
        cluster_file: Some(
            std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
                .expect("disposable cluster")
                .into(),
        ),
        prefix: Some(hex::encode(fsync_crypto::rng::random32().unwrap())[..16].to_owned()),
        ..Default::default()
    }
}

const MAP: Table = Table::Log;
const COUNT: Table = Table::ChunkRef;

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn ordered_binary_ranges_bounds_counters_and_rollback() -> Result<(), StoreError> {
    let cfg = config();
    let db = FoundationStore::open(&cfg)?;
    let keys: &[&[u8]] = &[
        b"",
        b"\0",
        b"\0\0",
        b"\0\xff",
        b"\x7f",
        b"\x80",
        b"\xff",
        b"\xff\0",
        b"\xff\xff",
    ];
    db.write(&mut |tx| {
        tx.prefetch(&mut keys.iter().map(|k| (MAP, k.to_vec())))?;
        for k in keys.iter().rev() {
            tx.put(MAP, k, k)?;
            tx.add(COUNT, k, -7)?;
            tx.add(COUNT, k, 9)?;
            assert_eq!(tx.counter(COUNT, k)?, 2);
            assert_eq!(tx.get(MAP, k)?.as_deref(), Some(*k));
        }
        tx.add(COUNT, b"", -2)?;
        tx.add(COUNT, b"overflow", i64::MAX)?;
        Ok(())
    })?;
    let peer = FoundationStore::open(&cfg)?;
    peer.read(&mut |tx| {
        for key in keys {
            for low in [
                Bound::Unbounded,
                Bound::Included(*key),
                Bound::Excluded(*key),
            ] {
                for end in keys {
                    for high in [
                        Bound::Unbounded,
                        Bound::Included(*end),
                        Bound::Excluded(*end),
                    ] {
                        let r = KeyRange::new(low, high);
                        let mut expected = keys
                            .iter()
                            .copied()
                            .filter(|k| r.contains(k))
                            .collect::<Vec<_>>();
                        for dir in [Dir::Asc, Dir::Desc] {
                            let rows = tx.scan(MAP, r, 6, dir)?;
                            assert_eq!(
                                rows,
                                expected
                                    .iter()
                                    .take(6)
                                    .map(|k| (k.to_vec(), k.to_vec()))
                                    .collect::<Vec<_>>()
                            );
                            expected.reverse();
                        }
                    }
                }
            }
        }
        assert_eq!(tx.counter(COUNT, b"")?, 0);
        assert_eq!(
            tx.scan_counters(COUNT, KeyRange::all(), 100, Dir::Asc)?
                .len(),
            keys.len()
        );
        Ok(())
    })?;
    for n in [0, 10_001, usize::MAX] {
        assert!(
            db.read(&mut |tx| tx.scan(MAP, KeyRange::all(), n, Dir::Asc).map(drop))
                .is_err()
        );
    }
    for mode in 0..3 {
        let r = db.write(&mut |tx| {
            tx.delete_range(MAP, KeyRange::all())?;
            match mode {
                0 => {
                    let _ = tx.get(COUNT, b"");
                }
                1 => {
                    let _ = tx.add(COUNT, b"overflow", 1);
                }
                _ => return Err(StoreError::Aborted),
            }
            Ok(())
        });
        assert!(matches!(
            (mode, r),
            (0, Err(StoreError::WrongKind))
                | (1, Err(StoreError::Backend(_)))
                | (2, Err(StoreError::Aborted))
        ));
    }
    peer.write(&mut |tx| {
        let hints = keys.iter().map(|k| (MAP, k.to_vec()));
        tx.prefetch(&mut hints.clone())?;
        assert_eq!(tx.get(MAP, b"")?, Some(Vec::new()));
        tx.delete_range(MAP, KeyRange::prefix(b"\xff", &mut Vec::new()))?;
        tx.delete(MAP, b"\0")?;
        tx.put(MAP, b"\x80", b"changed")?;
        tx.prefetch_for_update(&mut hints.clone())?;
        assert_eq!(tx.get(MAP, b"\xff\0")?, None);
        assert_eq!(tx.get(MAP, b"\0")?, None);
        assert_eq!(tx.get(MAP, b"\x80")?, Some(b"changed".to_vec()));
        Ok(())
    })?;
    FoundationStore::open(&config())?.read(&mut |tx| {
        assert!(tx.scan(MAP, KeyRange::all(), 1, Dir::Asc)?.is_empty());
        Ok(())
    })
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn multipart_atomic_publication_read_your_writes_and_reopen() -> Result<(), StoreError> {
    let cfg = config();
    let db = FoundationStore::open(&cfg)?;
    let bytes: Vec<_> = (0..MAX_VALUE_BYTES).map(|i| (i % 251) as u8).collect();
    let lengths = [0, 89_999, 90_000, 90_001, 1_048_576, MAX_VALUE_BYTES];
    db.write(&mut |tx| {
        for (i, n) in lengths.into_iter().enumerate() {
            let k = &[i as u8];
            tx.put(MAP, k, &bytes[..n])?;
            assert_eq!(tx.get(MAP, k)?.as_deref(), Some(&bytes[..n]));
        }
        tx.put(Table::Space, b"epoch", b"published")?;
        Ok(())
    })?;
    drop(db);
    let db = FoundationStore::open(&cfg)?;
    db.read(&mut |tx| {
        assert_eq!(
            tx.get(Table::Space, b"epoch")?.as_deref(),
            Some(b"published".as_slice())
        );
        let rows = tx.scan(MAP, KeyRange::all(), 10, Dir::Desc)?;
        assert_eq!(rows.len(), lengths.len());
        for ((k, v), i) in rows.iter().zip((0..lengths.len()).rev()) {
            assert_eq!(k, &[i as u8]);
            assert!(v == &bytes[..lengths[i]]);
        }
        let rows = tx.scan_capped(MAP, KeyRange::all(), 10, Dir::Asc, 179_999)?;
        assert_eq!(rows.len(), 3);
        assert_eq!(
            tx.scan_capped(MAP, KeyRange::all(), 10, Dir::Desc, 1)?
                .len(),
            1
        );
        Ok(())
    })?;
    db.write(&mut |tx| {
        tx.put(MAP, &[5], b"small")?;
        tx.put(MAP, &[2], &bytes[..105_000])?;
        tx.delete_range(MAP, KeyRange::between(&[1], &[5]))?;
        tx.put(MAP, &[3], &bytes[..100_000])?;
        assert_eq!(tx.get(MAP, &[2])?, None);
        Ok(())
    })?;
    db.read(&mut |tx| {
        let page = tx.scan(MAP, KeyRange::all(), 10, Dir::Asc)?;
        assert_eq!(
            page.iter().map(|(_, v)| v.len()).collect::<Vec<_>>(),
            vec![0, 100_000, 5]
        );
        Ok(())
    })
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn bulk_read_conflicts_include_absent_points_and_prefix_phantoms() -> Result<(), StoreError> {
    let cfg = config();
    let a = FoundationStore::open(&cfg)?;
    let b = FoundationStore::open(&cfg)?;
    let key = |i: u32| [&[7; 32][..], &i.to_be_bytes()].concat();
    for prefixes in [false, true] {
        let result = a.write_attempt(&mut WriteRetry::default(), &mut |tx| {
            let keys = (0..5000).map(key).collect::<Vec<_>>();
            if prefixes {
                assert!(tx.prefix_keys(MAP, &keys, 1)?[4999].is_empty());
            } else {
                tx.prefetch(&mut keys.iter().cloned().map(|k| (MAP, k)))?;
                assert_eq!(tx.get(MAP, &key(4999))?, None);
            }
            let mut last = key(4999);
            if prefixes {
                last.push(42);
            }
            b.write(&mut |other| other.put(MAP, &last, b"other"))?;
            tx.put(MAP, b"result", b"stale")
        });
        assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
        a.write(&mut |tx| {
            assert!(tx.get(MAP, b"result")?.is_none());
            tx.delete_range(MAP, KeyRange::all())
        })?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
async fn concurrent_adds_match_every_successful_commit() {
    let cfg = config();
    let db: Arc<dyn MetaStore> = Arc::new(FoundationStore::open(&cfg).unwrap());
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let db = db.clone();
        tasks.spawn(async move {
            for _ in 0..20 {
                run_write::<_, StoreError, _>(db.clone(), |tx| {
                    let n = tx.counter(COUNT, b"x")?;
                    tx.add(COUNT, b"x", 1)?;
                    assert_eq!(tx.counter(COUNT, b"x")?, n + 1);
                    Ok(())
                })
                .await
                .unwrap();
            }
        });
    }
    while let Some(r) = tasks.join_next().await {
        r.unwrap();
    }
    FoundationStore::open(&cfg)
        .unwrap()
        .read(&mut |tx| {
            assert_eq!(tx.counter(COUNT, b"x")?, 80);
            Ok(())
        })
        .unwrap();
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn grouped_writes_conflict_with_point_readers_but_leave_other_spaces_independent()
-> Result<(), StoreError> {
    let cfg = config();
    let a = FoundationStore::open(&cfg)?;
    let b = FoundationStore::open(&cfg)?;
    let key = |space: u8, i: u32| [&[space; 16][..], &i.to_be_bytes()].concat();
    for i in [0, 128, 4095, 4999] {
        let result = a.write_attempt(&mut WriteRetry::default(), &mut |tx| {
            tx.get(MAP, &key(7, i))?;
            b.write(&mut |other| {
                other.prefetch(&mut (0..5000).map(|n| (MAP, key(7, n))))?;
                other.put(MAP, &key(7, i), b"published")
            })?;
            tx.put(MAP, b"stale", &[1])
        });
        assert!(
            matches!(result, Err(StoreError::Conflict)),
            "{i} {result:?}"
        );
    }
    a.write_attempt(&mut WriteRetry::default(), &mut |tx| {
        tx.prefetch(&mut (0..5000).map(|n| (MAP, key(7, n))))?;
        b.write(&mut |other| other.put(MAP, &key(8, 20), b"independent"))?;
        tx.put(MAP, &key(7, 20), b"successful")
    })
}

/// Request envelopes can hold many individually small log or keyring rows.
/// Exercise blind overwrites, scans, a capped page, prefetch and cleanup.
#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn aggregate_payloads_fit_one_logical_commit() -> Result<(), StoreError> {
    for (count, size) in [(256u32, 80_000usize), (4096, 8_000)] {
        let cfg = config();
        let db = FoundationStore::open(&cfg)?;
        let key = |i: u32| [&[33u8; 32][..], &i.to_be_bytes()].concat();
        let body = |i: u32, pass: u8| vec![(i % 251) as u8 ^ pass; size];
        for pass in [0, 1] {
            let started = std::time::Instant::now();
            db.write(&mut |tx| {
                for i in 0..count {
                    tx.put(MAP, &key(i), &body(i, pass))?;
                }
                assert_eq!(tx.get(MAP, &key(count - 1))?, Some(body(count - 1, pass)));
                Ok(())
            })?;
            let elapsed = started.elapsed();
            let peer = FoundationStore::open(&cfg)?;
            let reading = std::time::Instant::now();
            peer.read(&mut |tx| {
                let page = tx.scan_capped(
                    MAP,
                    KeyRange::all(),
                    count as usize,
                    Dir::Desc,
                    size * 2 + 1,
                )?;
                assert_eq!(page.len(), 2);
                assert_eq!(page[0].1, body(count - 1, pass));
                let page = tx.scan(MAP, KeyRange::all(), count as usize, Dir::Asc)?;
                assert_eq!(page.len(), count as usize);
                for (i, (k, v)) in (0..count).zip(page) {
                    assert_eq!(k, key(i));
                    assert_eq!(v, body(i, pass));
                }
                Ok(())
            })?;
            println!(
                "{count} x {size}, pass {pass}, commit {elapsed:?}, read {:?}",
                reading.elapsed()
            );
            peer.read(&mut |tx| {
                tx.prefetch(&mut (0..count).map(|i| (MAP, key(i))))?;
                for i in 0..count {
                    assert_eq!(tx.get(MAP, &key(i))?, Some(body(i, pass)));
                }
                Ok(())
            })?;
        }
        db.write(&mut |tx| tx.delete_range(MAP, KeyRange::all()))?;
        db.read(&mut |tx| {
            assert!(tx.scan(MAP, KeyRange::all(), 1, Dir::Asc)?.is_empty());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn mixed_prefetch_preserves_unframed_counters() -> Result<(), StoreError> {
    let db = FoundationStore::open(&config())?;
    db.write(&mut |tx| {
        tx.put(MAP, b"map", b"body")?;
        for i in 0..=255u8 {
            tx.add(COUNT, &[i], 256 + i64::from(i))?;
        }
        Ok(())
    })?;
    db.read(&mut |tx| {
        tx.prefetch(
            &mut (0..=255u8)
                .map(|i| (COUNT, vec![i]))
                .chain([(MAP, b"map".to_vec())]),
        )?;
        for i in 0..=255u8 {
            assert_eq!(tx.counter(COUNT, &[i])?, 256 + i64::from(i));
        }
        assert_eq!(tx.get(MAP, b"map")?.unwrap(), b"body");
        Ok(())
    })
}
