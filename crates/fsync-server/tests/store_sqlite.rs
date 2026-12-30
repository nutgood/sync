//! SqliteStore behaviour through the public MetaStore API (spec 3.1, server.md S-3, S-5).

use std::ops::Bound;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

use fsync_server::store::tables::{self, BlobRow, Empty};
use fsync_server::store::{
    Dir, K, KeyRange, MetaStore, SqliteOptions, SqliteStore, StoreError, Table, WriteTx, run_read,
    run_write,
};

fn open(dir: &tempfile::TempDir) -> SqliteStore {
    SqliteStore::open(dir.path().join("meta.sqlite3")).unwrap()
}

fn get(s: &dyn MetaStore, t: Table, k: &[u8]) -> Option<Vec<u8>> {
    let mut out = None;
    s.read(&mut |tx| {
        out = tx.get(t, k)?;
        Ok(())
    })
    .unwrap();
    out
}

fn counter(s: &dyn MetaStore, t: Table, k: &[u8]) -> i64 {
    let mut out = 0;
    s.read(&mut |tx| {
        out = tx.counter(t, k)?;
        Ok(())
    })
    .unwrap();
    out
}

fn scan(s: &dyn MetaStore, t: Table, r: KeyRange<'_>, limit: usize, dir: Dir) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    s.read(&mut |tx| {
        out = tx
            .scan(t, r, limit, dir)?
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        Ok(())
    })
    .unwrap();
    out
}

type Pair = (Option<Vec<u8>>, Option<Vec<u8>>);

#[derive(Debug, PartialEq)]
enum DomErr {
    Store(String),
    Conflict,
    Rule(&'static str),
}
impl From<StoreError> for DomErr {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Conflict => DomErr::Conflict,
            e => DomErr::Store(e.to_string()),
        }
    }
}

/// spec 3.1 / server.md S-3.1: get/put/overwrite/delete on Map tables; delete of a
/// missing key is a no-op.
#[test]
fn map_crud() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    assert_eq!(get(&s, Table::Blob, b"k"), None);
    s.write(&mut |tx| tx.put(Table::Blob, b"k", b"v1")).unwrap();
    assert_eq!(get(&s, Table::Blob, b"k"), Some(b"v1".to_vec()));
    s.write(&mut |tx| tx.put(Table::Blob, b"k", b"v2")).unwrap();
    assert_eq!(get(&s, Table::Blob, b"k"), Some(b"v2".to_vec()));
    // Same key in another table is independent.
    assert_eq!(get(&s, Table::BlobDelete, b"k"), None);
    s.write(&mut |tx| {
        tx.delete(Table::Blob, b"k")?;
        tx.delete(Table::Blob, b"missing")
    })
    .unwrap();
    assert_eq!(get(&s, Table::Blob, b"k"), None);
    // Empty key and empty value are valid.
    s.write(&mut |tx| tx.put(Table::Blob, b"", b"")).unwrap();
    assert_eq!(get(&s, Table::Blob, b""), Some(vec![]));
}

/// spec 3.1 "ordered range scans" / server.md S-3.1, S-5.3: byte-lexicographic order
/// (memcmp, then length), all bound kinds, both directions, limits.
#[test]
fn ordered_scans() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    let keys: Vec<Vec<u8>> = vec![
        vec![],
        vec![0x00],
        vec![0x00, 0x00],
        vec![0x01],
        vec![0x01, 0xFF],
        vec![0x01, 0xFF, 0xFF],
        vec![0x02],
        vec![0x7F],
        vec![0x80],
        vec![0xFF],
        vec![0xFF, 0x00],
        vec![0xFF, 0xFF],
    ];
    // Insert in a scrambled order.
    s.write(&mut |tx| {
        for (i, k) in keys.iter().enumerate().rev() {
            tx.put(Table::Space, k, &[i as u8])?;
        }
        Ok(())
    })
    .unwrap();
    let all = scan(&s, Table::Space, KeyRange::all(), 100, Dir::Asc);
    assert_eq!(all, keys, "memcmp order, shorter prefix first");
    let mut rev = keys.clone();
    rev.reverse();
    assert_eq!(scan(&s, Table::Space, KeyRange::all(), 100, Dir::Desc), rev);
    assert_eq!(
        scan(&s, Table::Space, KeyRange::all(), 3, Dir::Asc),
        keys[..3]
    );
    assert_eq!(
        scan(&s, Table::Space, KeyRange::all(), 2, Dir::Desc),
        vec![vec![0xFF, 0xFF], vec![0xFF, 0x00]]
    );

    let mut buf = Vec::new();
    assert_eq!(
        scan(
            &s,
            Table::Space,
            KeyRange::prefix(&[0x01, 0xFF], &mut buf),
            100,
            Dir::Asc
        ),
        vec![vec![0x01, 0xFF], vec![0x01, 0xFF, 0xFF]]
    );
    let mut buf = Vec::new();
    assert_eq!(
        scan(
            &s,
            Table::Space,
            KeyRange::prefix(&[0xFF], &mut buf),
            100,
            Dir::Desc
        ),
        vec![vec![0xFF, 0xFF], vec![0xFF, 0x00], vec![0xFF]]
    );
    let mut buf = Vec::new();
    assert_eq!(
        scan(
            &s,
            Table::Space,
            KeyRange::prefix(&[], &mut buf),
            100,
            Dir::Asc
        ),
        keys
    );
    assert_eq!(
        scan(
            &s,
            Table::Space,
            KeyRange::between(&[0x01], &[0x02]),
            100,
            Dir::Asc
        ),
        keys[3..6]
    );
    assert_eq!(
        scan(&s, Table::Space, KeyRange::after(&[0x7F]), 100, Dir::Asc),
        keys[8..]
    );
    let r = KeyRange::new(Bound::Excluded(&[0x00][..]), Bound::Included(&[0x02][..]));
    assert_eq!(scan(&s, Table::Space, r, 100, Dir::Asc), keys[2..7]);
    let r = KeyRange::new(Bound::Unbounded, Bound::Excluded(&[0x01][..]));
    assert_eq!(scan(&s, Table::Space, r, 100, Dir::Desc), {
        let mut v = keys[..3].to_vec();
        v.reverse();
        v
    });
    let r = KeyRange::new(Bound::Included(&[0x02][..]), Bound::Excluded(&[0x02][..]));
    assert!(scan(&s, Table::Space, r, 100, Dir::Asc).is_empty());
    let r = KeyRange::new(Bound::Included(&[0x09][..]), Bound::Excluded(&[0x02][..]));
    assert!(
        scan(&s, Table::Space, r, 100, Dir::Asc).is_empty(),
        "inverted range"
    );
}

/// server.md S-3.1: limit must be in 1..=10_000.
#[test]
fn scan_limit_bounds() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    for bad in [0usize, 10_001, usize::MAX] {
        let r = s.read(&mut |tx| {
            tx.scan(Table::Space, KeyRange::all(), bad, Dir::Asc)
                .map(|_| ())
        });
        assert!(matches!(r, Err(StoreError::Backend(_))), "{bad}");
        let r = s.read(&mut |tx| {
            tx.scan_counters(Table::NsUsed, KeyRange::all(), bad, Dir::Asc)
                .map(|_| ())
        });
        assert!(r.is_err());
    }
    s.write(&mut |tx| {
        for i in 0..10_050u32 {
            tx.put(Table::Space, &i.to_be_bytes(), b"")?;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        scan(&s, Table::Space, KeyRange::all(), 10_000, Dir::Asc).len(),
        10_000
    );
}

/// spec 3.1 "atomic counters", spec 10.4 "atomic ADD" / server.md S-3.1: ADD creates at 0,
/// accumulates, deletes the row at 0; overflow fails the transaction.
#[test]
fn counters() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    assert_eq!(counter(&s, Table::ChunkRef, b"c"), 0);
    s.write(&mut |tx| {
        tx.add(Table::ChunkRef, b"c", 5)?;
        tx.add(Table::ChunkRef, b"c", 2)?;
        assert_eq!(tx.counter(Table::ChunkRef, b"c")?, 7, "read your writes");
        tx.add(Table::ChunkRef, b"d", -3)?;
        tx.add(Table::ChunkRef, b"e", 0)
    })
    .unwrap();
    assert_eq!(counter(&s, Table::ChunkRef, b"c"), 7);
    assert_eq!(counter(&s, Table::ChunkRef, b"d"), -3);
    let mut rows = Vec::new();
    s.read(&mut |tx| {
        rows = tx.scan_counters(Table::ChunkRef, KeyRange::all(), 10, Dir::Asc)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        rows,
        vec![(b"c".to_vec(), 7), (b"d".to_vec(), -3)],
        "no row for 0"
    );

    // Reaching 0 deletes the row in the same transaction.
    s.write(&mut |tx| {
        tx.add(Table::ChunkRef, b"c", -7)?;
        let left = tx.scan_counters(Table::ChunkRef, KeyRange::all(), 10, Dir::Asc)?;
        assert_eq!(left, vec![(b"d".to_vec(), -3)]);
        Ok(())
    })
    .unwrap();
    assert_eq!(counter(&s, Table::ChunkRef, b"c"), 0);

    // Overflow: the error fails the transaction even if the closure swallows it.
    s.write(&mut |tx| tx.add(Table::NsUsed, b"o", i64::MAX))
        .unwrap();
    let r = s.write(&mut |tx| {
        tx.add(Table::NsUsed, b"other", 1)?;
        let e = tx.add(Table::NsUsed, b"o", 1);
        assert!(matches!(e, Err(StoreError::Backend(_))));
        Ok(())
    });
    assert!(matches!(r, Err(StoreError::Backend(_))));
    assert_eq!(counter(&s, Table::NsUsed, b"o"), i64::MAX);
    assert_eq!(counter(&s, Table::NsUsed, b"other"), 0, "rolled back");
    // Counters support delete and delete_range.
    s.write(&mut |tx| {
        tx.delete(Table::NsUsed, b"o")?;
        tx.delete_range(Table::ChunkRef, KeyRange::all())
    })
    .unwrap();
    assert_eq!(counter(&s, Table::NsUsed, b"o"), 0);
    assert_eq!(counter(&s, Table::ChunkRef, b"d"), 0);
}

/// server.md S-3.2: operations on the wrong table kind are `WrongKind`.
#[test]
fn wrong_kind() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    let w = |f: &mut dyn FnMut(&mut dyn WriteTx) -> Result<(), StoreError>| s.write(f);
    assert!(matches!(
        w(&mut |tx| tx.put(Table::ChunkRef, b"k", b"v")),
        Err(StoreError::WrongKind)
    ));
    assert!(matches!(
        w(&mut |tx| tx.add(Table::Blob, b"k", 1)),
        Err(StoreError::WrongKind)
    ));
    assert!(matches!(
        w(&mut |tx| tx.get(Table::ChunkRef, b"k").map(|_| ())),
        Err(StoreError::WrongKind)
    ));
    assert!(matches!(
        w(&mut |tx| tx.counter(Table::Blob, b"k").map(|_| ())),
        Err(StoreError::WrongKind)
    ));
    assert!(matches!(
        w(&mut |tx| tx
            .scan(Table::NsUsed, KeyRange::all(), 1, Dir::Asc)
            .map(|_| ())),
        Err(StoreError::WrongKind)
    ));
    assert!(matches!(
        w(&mut |tx| tx
            .scan_counters(Table::Blob, KeyRange::all(), 1, Dir::Asc)
            .map(|_| ())),
        Err(StoreError::WrongKind)
    ));
}

/// spec 3.1 "serializable multi-key transactions": all or nothing. A closure error rolls
/// back every write of the transaction.
#[test]
fn atomic_rollback_on_error() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    s.write(&mut |tx| tx.put(Table::Blob, b"a", b"1")).unwrap();
    let r = s.write(&mut |tx| {
        tx.put(Table::Blob, b"a", b"2")?;
        tx.put(Table::Blob, b"b", b"2")?;
        tx.add(Table::ChunkRef, b"a", 1)?;
        tx.delete_range(Table::Blob, KeyRange::all())?;
        Err(StoreError::Aborted)
    });
    assert!(matches!(r, Err(StoreError::Aborted)));
    assert_eq!(get(&s, Table::Blob, b"a"), Some(b"1".to_vec()));
    assert_eq!(get(&s, Table::Blob, b"b"), None);
    assert_eq!(counter(&s, Table::ChunkRef, b"a"), 0);
}

/// A swallowed operation error never commits a partial transaction.
#[test]
fn swallowed_error_does_not_commit() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    let r = s.write(&mut |tx| {
        tx.put(Table::Blob, b"x", b"1")?;
        let _ = tx.put(Table::ChunkRef, b"x", b"1"); // WrongKind, ignored
        Ok(())
    });
    assert!(matches!(r, Err(StoreError::WrongKind)));
    assert_eq!(get(&s, Table::Blob, b"x"), None);
}

/// A panic inside a transaction rolls it back; the store stays usable.
#[test]
fn panic_in_closure_rolls_back() {
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(open(&d));
    let s2 = Arc::clone(&s);
    let h = thread::spawn(move || {
        let _ = s2.write(&mut |tx| {
            tx.put(Table::Blob, b"p", b"1")?;
            panic!("boom");
        });
    });
    assert!(h.join().is_err());
    assert_eq!(get(&*s, Table::Blob, b"p"), None);
    s.write(&mut |tx| tx.put(Table::Blob, b"q", b"1")).unwrap();
    assert_eq!(get(&*s, Table::Blob, b"q"), Some(b"1".to_vec()));
    // Panicking readers return their connection to the pool: with a pool of one, later
    // reads still get a connection.
    let s1 = Arc::new(
        SqliteStore::open_with(
            d.path().join("meta.sqlite3"),
            SqliteOptions {
                readers: 1,
                ..SqliteOptions::default()
            },
        )
        .unwrap(),
    );
    for _ in 0..3 {
        let s3 = Arc::clone(&s1);
        let h = thread::spawn(move || {
            let _ = s3.read(&mut |tx| {
                tx.get(Table::Blob, b"q")?;
                panic!("boom")
            });
        });
        assert!(h.join().is_err());
    }
    assert_eq!(get(&*s1, Table::Blob, b"q"), Some(b"1".to_vec()));
}

/// server.md S-5.4: delete_range inside a transaction; reads see the transaction's own
/// writes.
#[test]
fn delete_range_and_read_your_writes() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    let space = [7u8; 16];
    s.write(&mut |tx| {
        for seq in 1..=20u64 {
            tables::log_head::T.put(
                tx,
                &tables::log_head::key(&space, seq),
                &tables::LogHeadRow {
                    head: [seq as u8; 32],
                },
            )?;
        }
        tables::log_head::T.put(
            tx,
            &tables::log_head::key(&[8u8; 16], 1),
            &tables::LogHeadRow { head: [0; 32] },
        )
    })
    .unwrap();
    s.write(&mut |tx| {
        let lo = tables::log_head::key(&space, 5);
        let hi = tables::log_head::key(&space, 15);
        tx.delete_range(Table::LogHead, KeyRange::between(&lo, &hi))?;
        let mut buf = Vec::new();
        let p = tables::log_head::prefix1(&space);
        let left = tables::log_head::T.scan(tx, KeyRange::prefix(&p, &mut buf), 100, Dir::Asc)?;
        let seqs: Vec<u64> = left
            .iter()
            .map(|(k, _)| tables::log_head::decode_key(k).unwrap().seq)
            .collect();
        assert_eq!(seqs, [1, 2, 3, 4, 15, 16, 17, 18, 19, 20]);
        Ok(())
    })
    .unwrap();
    let mut buf = Vec::new();
    let p = tables::log_head::prefix1(&[8u8; 16]);
    assert_eq!(
        scan(
            &s,
            Table::LogHead,
            KeyRange::prefix(&p, &mut buf),
            10,
            Dir::Asc
        )
        .len(),
        1,
        "other space untouched"
    );
}

/// server.md S-3.1: values up to 40 MiB MUST be accepted.
#[test]
fn large_values() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    let big: Vec<u8> = (0..40 * 1024 * 1024u32).map(|i| (i % 253) as u8).collect();
    s.write(&mut |tx| tx.put(Table::Log, b"big", &big)).unwrap();
    assert_eq!(get(&s, Table::Log, b"big").as_deref(), Some(&big[..]));
}

/// Durability across reopen (S-5.2 `synchronous = FULL`); reopening is idempotent and
/// keeps data.
#[test]
fn persists_across_reopen() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = open(&d);
        s.write(&mut |tx| {
            tx.put(Table::Account, b"a", b"1")?;
            tx.add(Table::NsSpaces, b"ns", 3)
        })
        .unwrap();
    }
    let s = open(&d);
    assert_eq!(get(&s, Table::Account, b"a"), Some(b"1".to_vec()));
    assert_eq!(counter(&s, Table::NsSpaces, b"ns"), 3);
}

/// Upgraded databases require writers that maintain the new secondary indexes.
#[test]
fn upgrade_v1_preserves_existing_rows_and_installs_the_new_catalogue() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("meta.sqlite3");
    drop(SqliteStore::open(&path).unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(
        "DROP TABLE due; DROP TABLE reservation_by_space;
        DROP TABLE link_token_by_space; UPDATE _schema SET version=1;
        INSERT INTO account (k,v) VALUES (x'61', x'31');",
    )
    .unwrap();
    drop(c);
    let db = SqliteStore::open(&path).unwrap();
    assert_eq!(get(&db, Table::Account, b"a"), Some(b"1".to_vec()));
    for t in [
        Table::Due,
        Table::LinkTokenBySpace,
        Table::ReservationBySpace,
    ] {
        assert_eq!(get(&db, t, b"a"), None);
    }
    let c = rusqlite::Connection::open(&path).unwrap();
    let v: i64 = c
        .query_row("SELECT version FROM _schema", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 2);
}

/// server.md S-5.3: a database whose schema version is newer than the binary's is
/// rejected at open.
#[test]
fn newer_schema_rejected() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("meta.sqlite3");
    drop(SqliteStore::open(&path).unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute("UPDATE _schema SET version = 3", []).unwrap();
    drop(c);
    let e = SqliteStore::open(&path).unwrap_err();
    assert!(
        matches!(e, StoreError::Backend(ref m) if m.contains("newer")),
        "{e}"
    );
    // A file that is not a database is an error, not a panic.
    let junk = d.path().join("junk.sqlite3");
    std::fs::write(&junk, vec![0x42u8; 8192]).unwrap();
    assert!(SqliteStore::open(&junk).is_err());
}

/// spec 3.1 "serializable": concurrent read-modify-write transactions never lose an
/// update.
#[test]
fn concurrent_read_modify_write_is_serializable() {
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(open(&d));
    let threads = 8;
    let per = 50;
    let mut hs = Vec::new();
    for t in 0..threads {
        let s = Arc::clone(&s);
        hs.push(thread::spawn(move || {
            for i in 0..per {
                s.write(&mut |tx| {
                    let cur = tx
                        .get(Table::Blob, b"ctr")?
                        .map(|v| u64::from_be_bytes(v.try_into().unwrap()))
                        .unwrap_or(0);
                    tx.put(Table::Blob, b"ctr", &(cur + 1).to_be_bytes())?;
                    // A multi-key invariant: per-thread log rows plus the total.
                    tx.put(Table::Space, &K::new().u32(t).u32(i).into_vec(), b"")?;
                    tx.add(Table::NsUsed, b"total", 1)
                })
                .unwrap();
            }
        }));
    }
    // Concurrent readers always see the invariant ctr == rows == total.
    let reader = {
        let s = Arc::clone(&s);
        thread::spawn(move || {
            for _ in 0..200 {
                s.read(&mut |tx| {
                    let ctr = tx
                        .get(Table::Blob, b"ctr")?
                        .map(|v| u64::from_be_bytes(v.try_into().unwrap()))
                        .unwrap_or(0);
                    let total = tx.counter(Table::NsUsed, b"total")?;
                    let rows = tx
                        .scan(Table::Space, KeyRange::all(), 10_000, Dir::Asc)?
                        .len();
                    assert_eq!(ctr as i64, total);
                    assert_eq!(rows as i64, total);
                    Ok(())
                })
                .unwrap();
            }
        })
    };
    for h in hs {
        h.join().unwrap();
    }
    reader.join().unwrap();
    let want = (threads * per) as i64;
    assert_eq!(counter(&*s, Table::NsUsed, b"total"), want);
    assert_eq!(
        get(&*s, Table::Blob, b"ctr"),
        Some((want as u64).to_be_bytes().to_vec())
    );
}

/// server.md S-5.4: a read transaction is one snapshot: writes committed after it began
/// are invisible to it.
#[test]
fn read_is_a_snapshot() {
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(open(&d));
    s.write(&mut |tx| tx.put(Table::Blob, b"x", b"old"))
        .unwrap();
    let (to_writer, writer_rx) = mpsc::channel::<()>();
    let (to_reader, reader_rx) = mpsc::channel::<()>();
    let w = {
        let s = Arc::clone(&s);
        thread::spawn(move || {
            writer_rx.recv().unwrap();
            s.write(&mut |tx| {
                tx.put(Table::Blob, b"x", b"new")?;
                tx.put(Table::Blob, b"y", b"new")
            })
            .unwrap();
            to_reader.send(()).unwrap();
        })
    };
    s.read(&mut |tx| {
        assert_eq!(tx.get(Table::Blob, b"x")?, Some(b"old".to_vec()));
        to_writer.send(()).unwrap();
        reader_rx.recv().unwrap(); // the writer has committed
        assert_eq!(tx.get(Table::Blob, b"x")?, Some(b"old".to_vec()));
        assert_eq!(tx.get(Table::Blob, b"y")?, None);
        assert_eq!(
            tx.scan(Table::Blob, KeyRange::all(), 10, Dir::Asc)?.len(),
            1
        );
        Ok(())
    })
    .unwrap();
    w.join().unwrap();
    assert_eq!(get(&*s, Table::Blob, b"x"), Some(b"new".to_vec()));
}

/// More concurrent readers than pool connections all complete; failed reads return
/// their connection to the pool.
#[test]
fn reader_pool_exhaustion_and_reuse() {
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(
        SqliteStore::open_with(
            d.path().join("meta.sqlite3"),
            SqliteOptions {
                readers: 2,
                ..SqliteOptions::default()
            },
        )
        .unwrap(),
    );
    for _ in 0..10 {
        assert!(matches!(
            s.read(&mut |_tx| Err(StoreError::Aborted)),
            Err(StoreError::Aborted)
        ));
    }
    let barrier = Arc::new(Barrier::new(16));
    let done = Arc::new(AtomicU32::new(0));
    let hs: Vec<_> = (0..16)
        .map(|_| {
            let s = Arc::clone(&s);
            let b = Arc::clone(&barrier);
            let done = Arc::clone(&done);
            thread::spawn(move || {
                b.wait();
                s.read(&mut |tx| {
                    tx.get(Table::Blob, b"x")?;
                    thread::sleep(Duration::from_millis(5));
                    Ok(())
                })
                .unwrap();
                done.fetch_add(1, Ordering::SeqCst);
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(done.load(Ordering::SeqCst), 16);
    assert!(
        SqliteStore::open_with(
            d.path().join("other.sqlite3"),
            SqliteOptions {
                readers: 0,
                ..SqliteOptions::default()
            }
        )
        .is_err()
    );
}

/// server.md S-5.4: `SQLITE_BUSY` maps to `Conflict` (here: another process holds the
/// write lock past the busy timeout); readers are not blocked by a writer (WAL).
#[test]
fn busy_maps_to_conflict() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("meta.sqlite3");
    let opts = SqliteOptions {
        busy_timeout_ms: 50,
        readers: 1,
        write_retries: 1,
    };
    let a = Arc::new(SqliteStore::open_with(&path, opts.clone()).unwrap());
    let b = SqliteStore::open_with(&path, opts).unwrap();
    a.write(&mut |tx| tx.put(Table::Blob, b"x", b"0")).unwrap();

    let (locked_tx, locked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let holder = {
        let a = Arc::clone(&a);
        thread::spawn(move || {
            a.write(&mut |tx| {
                tx.put(Table::Blob, b"x", b"held")?;
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        })
    };
    locked_rx.recv().unwrap();
    let calls = AtomicU32::new(0);
    let r = b.write(&mut |tx| {
        calls.fetch_add(1, Ordering::SeqCst);
        tx.put(Table::Blob, b"x", b"other")
    });
    assert!(matches!(r, Err(StoreError::Conflict)), "{r:?}");
    assert!(StoreError::Conflict.is_retryable());
    // BEGIN IMMEDIATE fails before the closure runs.
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // WAL: the second process can still read the last committed state.
    assert_eq!(get(&b, Table::Blob, b"x"), Some(b"0".to_vec()));
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(get(&b, Table::Blob, b"x"), Some(b"held".to_vec()));
    b.write(&mut |tx| tx.put(Table::Blob, b"x", b"other"))
        .unwrap();
}

/// server.md S-3.3: `run_write` retries Conflict and succeeds once the lock frees up;
/// domain errors roll back; `run_read` sees committed state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_write_retries_until_lock_released() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("meta.sqlite3");
    let opts = SqliteOptions {
        busy_timeout_ms: 20,
        readers: 2,
        write_retries: 0,
    };
    let a = Arc::new(SqliteStore::open_with(&path, opts.clone()).unwrap());
    let b: Arc<dyn MetaStore> = Arc::new(SqliteStore::open_with(&path, opts).unwrap());

    let (locked_tx, locked_rx) = mpsc::channel::<()>();
    let holder = {
        let a = Arc::clone(&a);
        thread::spawn(move || {
            a.write(&mut |tx| {
                tx.put(Table::Blob, b"x", b"held")?;
                locked_tx.send(()).unwrap();
                thread::sleep(Duration::from_millis(150));
                Ok(())
            })
            .unwrap();
        })
    };
    locked_rx.recv().unwrap();
    let attempts = Arc::new(AtomicU32::new(0));
    let at = Arc::clone(&attempts);
    let r: Result<u32, DomErr> = run_write(Arc::clone(&b), move |tx| {
        at.fetch_add(1, Ordering::SeqCst);
        tx.put(Table::Blob, b"y", b"after")?;
        Ok(42)
    })
    .await;
    assert_eq!(r, Ok(42));
    holder.join().unwrap();
    let v: Result<Pair, DomErr> = run_read(Arc::clone(&b), |tx| {
        Ok((tx.get(Table::Blob, b"x")?, tx.get(Table::Blob, b"y")?))
    })
    .await;
    assert_eq!(v, Ok((Some(b"held".to_vec()), Some(b"after".to_vec()))));

    let r: Result<(), DomErr> = run_write(Arc::clone(&b), |tx| {
        tx.put(Table::Blob, b"z", b"1")?;
        Err(DomErr::Rule("quota_exceeded"))
    })
    .await;
    assert_eq!(r, Err(DomErr::Rule("quota_exceeded")));
    let v: Result<Option<Vec<u8>>, DomErr> = run_read(b, |tx| Ok(tx.get(Table::Blob, b"z")?)).await;
    assert_eq!(v, Ok(None));
}

/// server.md S-3.3: run_write gives up with Conflict when the lock is never released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_write_reports_conflict_when_budget_exhausted() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("meta.sqlite3");
    let opts = SqliteOptions {
        busy_timeout_ms: 1,
        readers: 1,
        write_retries: 0,
    };
    let a = Arc::new(SqliteStore::open_with(&path, opts.clone()).unwrap());
    let b: Arc<dyn MetaStore> = Arc::new(SqliteStore::open_with(&path, opts).unwrap());
    let (locked_tx, locked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let holder = {
        let a = Arc::clone(&a);
        thread::spawn(move || {
            a.write(&mut |tx| {
                tx.put(Table::Blob, b"x", b"held")?;
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        })
    };
    locked_rx.recv().unwrap();
    let r: Result<(), DomErr> = run_write(Arc::clone(&b), |tx| {
        tx.put(Table::Blob, b"y", b"1")?;
        Ok(())
    })
    .await;
    assert_eq!(r, Err(DomErr::Conflict));
    release_tx.send(()).unwrap();
    holder.join().unwrap();
}

/// spec 10.4 "atomic ADD" under concurrency from many async tasks via run_write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_counter_adds() {
    let d = tempfile::tempdir().unwrap();
    let s: Arc<dyn MetaStore> = Arc::new(open(&d));
    let owner = [1u8; 32];
    let chunk = [2u8; 32];
    let key = tables::chunk_ref::key(&owner, &chunk);
    let mut tasks = Vec::new();
    for i in 0..64 {
        let s = Arc::clone(&s);
        let key = key.clone();
        tasks.push(tokio::spawn(async move {
            let delta = if i % 4 == 0 { -1 } else { 2 };
            run_write::<_, DomErr, _>(s, move |tx| {
                tables::chunk_ref::T.add(tx, &key, delta)?;
                Ok(())
            })
            .await
        }));
    }
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    let want = -16 + 48 * 2;
    let got: Result<i64, DomErr> =
        run_read(s, move |tx| Ok(tables::chunk_ref::T.get(tx, &key)?)).await;
    assert_eq!(got, Ok(want));
}

/// Typed handles over SQLite: CBOR rows, `{}` values, fixed-size raw values (a wrong
/// length in storage is `Corrupt`), and a tampered CBOR value is `Corrupt`.
#[test]
fn typed_tables_over_sqlite() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    let c = [9u8; 32];
    let o = [1u8; 32];
    let m = [3u8; 32];
    s.write(&mut |tx| {
        tables::blob::T.put(
            tx,
            &tables::blob::key(&c),
            &BlobRow {
                placement: None,
                object: None,
                size: 10,
                owners: 2,
            },
        )?;
        tables::blob_delete::T.put(tx, &tables::blob_delete::key(&c), &Default::default())?;
        tables::medge::T.put(tx, &tables::medge::key(&o, &m, 0), &c)?;
        tables::chain::T.put(tx, &tables::chain::key(&o, 0), b"\x84raw-chain-entry")
    })
    .unwrap();
    assert_eq!(
        get(&s, Table::BlobDelete, &tables::blob_delete::key(&c)),
        Some(vec![0xa0])
    );
    s.read(&mut |tx| {
        assert_eq!(
            tables::blob::T.get(tx, &tables::blob::key(&c))?,
            Some(BlobRow {
                placement: None,
                object: None,
                size: 10,
                owners: 2
            })
        );
        assert!(tables::blob_delete::T.exists(tx, &tables::blob_delete::key(&c))?);
        assert_eq!(
            tables::medge::T.get(tx, &tables::medge::key(&o, &m, 0))?,
            Some(c)
        );
        assert_eq!(
            tables::chain::T
                .get(tx, &tables::chain::key(&o, 0))?
                .as_deref(),
            Some(&b"\x84raw-chain-entry"[..])
        );
        Ok(())
    })
    .unwrap();
    // Tamper with stored bytes.
    s.write(&mut |tx| {
        tx.put(Table::Medge, &tables::medge::key(&o, &m, 1), &[0u8; 31])?;
        tx.put(Table::Blob, &tables::blob::key(&o), &[0xa1, 0x61])
    })
    .unwrap();
    let r = s.read(&mut |tx| {
        tables::medge::T
            .get(tx, &tables::medge::key(&o, &m, 1))
            .map(|_| ())
    });
    assert!(matches!(r, Err(StoreError::Corrupt { table: "medge", .. })));
    let r = s.read(&mut |tx| tables::blob::T.get(tx, &tables::blob::key(&o)).map(|_| ()));
    assert!(matches!(r, Err(StoreError::Corrupt { table: "blob", .. })));
}

/// server-store-1 (S-4.1 amendment): a prefix scan over `invite_by_email` for one
/// address never returns rows of a different address that extends it with NUL.
#[test]
fn string_prefix_scans_are_exact() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    s.write(&mut |tx| {
        for (email, id) in [
            ("a@x.org", 1u8),
            ("a@x.org\0evil", 2),
            ("a@x.orgz", 3),
            ("a@x.or", 4),
            ("a@x.org", 5),
        ] {
            tables::invite_by_email::T.put(
                tx,
                &tables::invite_by_email::key(email, &[id; 16]),
                &Empty {},
            )?;
        }
        Ok(())
    })
    .unwrap();
    let p = tables::invite_by_email::prefix1("a@x.org");
    let mut buf = Vec::new();
    let ids: Vec<u8> = scan(
        &s,
        Table::InviteByEmail,
        KeyRange::prefix(&p, &mut buf),
        100,
        Dir::Asc,
    )
    .iter()
    .map(|k| tables::invite_by_email::decode_key(k).unwrap().invite_id[0])
    .collect();
    assert_eq!(ids, [1, 5]);
    // Full order is the component-wise order.
    let all: Vec<String> = scan(&s, Table::InviteByEmail, KeyRange::all(), 100, Dir::Asc)
        .iter()
        .map(|k| tables::invite_by_email::decode_key(k).unwrap().email_lc)
        .collect();
    assert_eq!(
        all,
        ["a@x.or", "a@x.org", "a@x.org", "a@x.org\0evil", "a@x.orgz"]
    );
}

/// Review fix (S-5.4): the scan limit is bound, so paginated scans with different limits
/// share one cached statement per table, bound shape and direction, and still return
/// exactly `limit` rows in order.
#[test]
fn scans_with_varying_limits() {
    let d = tempfile::tempdir().unwrap();
    let s = open(&d);
    s.write(&mut |tx| {
        for i in 0u8..10 {
            tx.put(Table::BlobDelete, &[i], &[0xa0])?;
        }
        Ok(())
    })
    .unwrap();
    for limit in [1usize, 3, 7, 10_000, 2] {
        let got = scan(&s, Table::BlobDelete, KeyRange::all(), limit, Dir::Desc);
        let want: Vec<Vec<u8>> = (0u8..10).rev().take(limit).map(|i| vec![i]).collect();
        assert_eq!(got, want, "limit {limit}");
        let got = scan(
            &s,
            Table::BlobDelete,
            KeyRange::after(&[2]),
            limit,
            Dir::Asc,
        );
        let want: Vec<Vec<u8>> = (3u8..10).take(limit).map(|i| vec![i]).collect();
        assert_eq!(got, want, "limit {limit}");
        let got = scan(
            &s,
            Table::BlobDelete,
            KeyRange::between(&[1], &[8]),
            limit,
            Dir::Desc,
        );
        let want: Vec<Vec<u8>> = (1u8..8).rev().take(limit).map(|i| vec![i]).collect();
        assert_eq!(got, want, "limit {limit}");
    }
}
