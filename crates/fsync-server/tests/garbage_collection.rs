//! Opt-in PostgreSQL garbage collection test. Uses synthetic metadata for
//! already retired chunks on a disposable deployment. No payload PUTs or
//! object DELETEs are included. See docs/scale.md.
mod common;
use common::{H, rand32};
use fsync_server::{
    store::{Dir, KeyRange, MetaStore, StoreError, Table, WriteTx, run_read, run_write, tables},
    workers::storage::{GC_GRACE_MS, run_gc},
};
use std::{
    fs::OpenOptions,
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

const SEED: usize = 512;
type Db = Arc<dyn MetaStore>;
struct Retired {
    chunk: [u8; 32],
    owner: [u8; 32],
    space: [u8; 16],
    physical: [u8; 32],
}

fn seed(tx: &mut dyn WriteTx, rows: &[Retired], now: i64) -> Result<(), StoreError> {
    use tables::*;
    let start = now - GC_GRACE_MS - 1;
    tx.prefetch_for_update(&mut rows.iter().flat_map(|r| {
        [
            (Table::Blob, blob::key(&r.chunk)),
            (Table::OwnerChunk, owner_chunk::key(&r.owner, &r.chunk)),
            (Table::ChunkOwner, chunk_owner::key(&r.chunk, &r.owner)),
            (
                Table::OwnerChunkDel,
                owner_chunk_del::key(start, &r.owner, &r.chunk),
            ),
            (Table::SpaceChunk, space_chunk::key(&r.space, &r.chunk)),
            (Table::ChunkSpace, chunk_space::key(&r.chunk, &r.space)),
        ]
    }))?;
    for r in rows {
        let size = 256 * 1024;
        blob::T.put(
            tx,
            &blob::key(&r.chunk),
            &BlobRow {
                placement: None,
                size,
                owners: 1,
                object: Some(r.physical),
            },
        )?;
        owner_chunk::T.put(
            tx,
            &owner_chunk::key(&r.owner, &r.chunk),
            &OwnerChunkRow {
                size,
                space_id: r.space,
                namespace: "files".into(),
                writer: r.owner,
                staged_ms: start - 1,
                del_ms: Some(start),
            },
        )?;
        chunk_owner::T.put(tx, &chunk_owner::key(&r.chunk, &r.owner), &Empty {})?;
        owner_chunk_del::T.put(
            tx,
            &owner_chunk_del::key(start, &r.owner, &r.chunk),
            &Empty {},
        )?;
        space_chunk::T.put(tx, &space_chunk::key(&r.space, &r.chunk), &Empty {})?;
        chunk_space::T.put(tx, &chunk_space::key(&r.chunk, &r.space), &Empty {})?;
    }
    Ok(())
}

async fn count(db: Db, table: Table) -> usize {
    run_read::<_, StoreError, _>(db, move |tx| {
        let mut n = 0;
        let mut cursor = None::<Vec<u8>>;
        loop {
            let range = cursor
                .as_deref()
                .map_or_else(KeyRange::all, KeyRange::after);
            let keys = tx.scan(table, range, 5000, Dir::Asc)?;
            n += keys.len();
            if keys.len() < 5000 {
                break;
            }
            cursor = keys.last().map(|(k, _)| k.clone());
        }
        Ok(n)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "fresh disposable PG and object namespace, see docs/scale.md"]
async fn retired_chunks_under_load() {
    let get = |name: &str, fallback: usize| {
        std::env::var(name)
            .ok()
            .map_or(fallback, |s| s.parse().unwrap())
    };
    let n = get("FSYNC_BENCH_CHUNKS", 100_000);
    let owners = get("FSYNC_BENCH_OWNERS", 32);
    let min_rate = get("FSYNC_BENCH_MIN_CHUNKS", 500);
    let max_stall = get("FSYNC_BENCH_STALL_MS", 1000);
    assert!(owners > 0 && n > 0);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(std::env::var_os("FSYNC_BENCH_OUTPUT").unwrap())
        .unwrap();
    let (a, b) = H::cluster_pair().await;
    let state = a.srv.server().state();
    let db = state.meta.clone();
    assert_eq!(
        count(db.clone(), Table::Blob).await,
        0,
        "use a new database"
    );
    let people: Vec<_> = (0..owners)
        .map(|_| (rand32(), rand32()[..16].try_into().unwrap()))
        .collect();
    let now = state.now_ms();
    let seed_start = Instant::now();
    for base in (0..n).step_by(SEED) {
        let rows = (base..n.min(base + SEED))
            .map(|i| {
                let (owner, space) = people[i % owners];
                Retired {
                    chunk: rand32(),
                    owner,
                    space,
                    physical: rand32(),
                }
            })
            .collect::<Vec<_>>();
        run_write::<_, StoreError, _>(db.clone(), move |tx| seed(tx, &rows, now))
            .await
            .unwrap();
    }
    let seed_secs = seed_start.elapsed().as_secs_f64();
    println!("Seeded {n} retired chunks in {seed_secs:.2}s");
    let done = Arc::new(AtomicBool::default());
    let mut writers = vec![];
    for _ in 0..4 {
        let done = done.clone();
        let db = b.srv.server().state().meta.clone();
        let key = tables::ns_used::key(&rand32(), "files");
        writers.push(tokio::spawn(async move {
            let mut samples = Vec::new();
            while !done.load(Ordering::Relaxed) {
                let k = key.clone();
                let t = Instant::now();
                run_write::<_, StoreError, _>(db.clone(), move |tx| {
                    tables::ns_used::T.add(tx, &k, 1)
                })
                .await
                .unwrap();
                samples.push(t.elapsed().as_micros() as u64);
            }
            samples
        }));
    }
    let before = state.activity().database.unwrap();
    let start = Instant::now();
    let deleted = run_gc(state).await.unwrap();
    let secs = start.elapsed().as_secs_f64();
    let after = state.activity().database.unwrap();
    done.store(true, Ordering::Relaxed);
    let mut samples = Vec::new();
    for writer in writers {
        samples.extend(writer.await.unwrap());
    }
    samples.sort_unstable();
    assert_eq!(deleted, n as u64);
    for table in [
        Table::OwnerChunkDel,
        Table::OwnerChunk,
        Table::Blob,
        Table::ChunkSpace,
        Table::SpaceChunk,
        Table::ChunkOwner,
    ] {
        assert_eq!(count(db.clone(), table).await, 0, "{:?}", table);
    }
    assert_eq!(count(db.clone(), Table::ObjectReap).await, n);
    assert_eq!(run_gc(state).await.unwrap(), 0);
    let rate = n as f64 / secs;
    let ms = |p: usize| samples[((samples.len() - 1) * p).div_ceil(100)] as f64 / 1000.;
    let result = serde_json::json!({
        "chunks":n,"owners":owners,"seed_seconds":seed_secs,"seconds":secs,"chunks_per_sec":rate,
        "commits":after.commits-before.commits,"retries":after.retries-before.retries,
        "exclusive_tables":after.table_writes-before.table_writes,
        "other_writes":samples.len(),"median_ms":ms(50),"p99_ms":ms(99),"worst_ms":ms(100)
    });
    println!("{result}");
    writeln!(file, "{result}").unwrap();
    assert!(rate >= min_rate as f64, "{result}");
    assert!(max_stall == 0 || ms(99) < max_stall as f64, "{result}");
    assert_eq!(after.table_writes, before.table_writes);
}

/// A damaged index target leaves only that entry due. Restoring the
/// affected row makes it eligible again, including across restarts.
#[tokio::test]
async fn one_corrupt_owner_row_does_not_block_other_due_chunks() {
    use tables::*;
    let h = H::start().await;
    let state = h.srv.server().state();
    let db = state.meta.clone();
    let now = state.now_ms();
    let owner = rand32();
    let chunk = [0; 32];
    let key = owner_chunk::key(&owner, &chunk);
    let original = run_write::<_, StoreError, _>(db.clone(), {
        let key = key.clone();
        move |tx| {
            let rows = (0..70u8)
                .map(|i| Retired {
                    owner,
                    chunk: [i; 32],
                    space: [0; 16],
                    physical: rand32(),
                })
                .collect::<Vec<_>>();
            seed(tx, &rows, now)?;
            let original = tx.get(Table::OwnerChunk, &key)?.unwrap();
            tx.put(Table::OwnerChunk, &key, b"broken")?;
            Ok(original)
        }
    })
    .await
    .unwrap();
    assert!(run_gc(state).await.is_err());
    assert_eq!(count(db.clone(), Table::OwnerChunkDel).await, 1);
    assert_eq!(count(db.clone(), Table::Blob).await, 1);
    assert_eq!(count(db.clone(), Table::ObjectReap).await, 69);
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        tx.put(Table::OwnerChunk, &key, &original)
    })
    .await
    .unwrap();
    assert_eq!(run_gc(state).await.unwrap(), 1);
    assert_eq!(count(db, Table::ObjectReap).await, 70);
}

#[tokio::test]
async fn popular_chunk_keeps_other_owners_and_only_retires_on_last_release() {
    use tables::*;
    let h = H::start().await;
    let state = h.srv.server().state();
    let db = state.meta.clone();
    let now = state.now_ms();
    let first = rand32();
    let other = rand32();
    let chunk = rand32();
    let physical = rand32();
    let staged = now - GC_GRACE_MS - 2;
    let marked = staged + 1;
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        let selected = [
            Retired {
                owner: first,
                chunk,
                space: [0; 16],
                physical,
            },
            Retired {
                owner: other,
                chunk,
                space: 1u128.to_be_bytes(),
                physical,
            },
        ];
        seed(tx, &selected, now)?;
        let key = owner_chunk::key(&other, &chunk);
        let mut row = owner_chunk::T.get(tx, &key)?.unwrap();
        row.del_ms = None;
        owner_chunk::T.put(tx, &key, &row)?;
        blob::T.put(
            tx,
            &blob::key(&chunk),
            &BlobRow {
                placement: None,
                size: row.size,
                owners: 2,
                object: Some(physical),
            },
        )?;
        // More than the initial page and one continuation. Interleave
        // the two owners so that all pages contain rows that must stay.
        for i in 0..1060u128 {
            let space = i.to_be_bytes();
            let owner = if i % 2 == 0 { first } else { other };
            space::T.put(
                tx,
                &space::key(&space),
                &SpaceRow {
                    confidentiality: Default::default(),
                    namespace: "files".into(),
                    owner,
                    parent: None,
                    region: "default".into(),
                    status: "active".into(),
                    created_ms: staged,
                    deleted_ms: None,
                    min_suite: 1,
                },
            )?;
            chunk_space::T.put(tx, &chunk_space::key(&chunk, &space), &Empty {})?;
            space_chunk::T.put(tx, &space_chunk::key(&space, &chunk), &Empty {})?;
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(run_gc(state).await.unwrap(), 1);
    assert_eq!(count(db.clone(), Table::ChunkSpace).await, 530);
    assert_eq!(count(db.clone(), Table::SpaceChunk).await, 530);
    assert_eq!(count(db.clone(), Table::ObjectReap).await, 0);
    assert_eq!(count(db.clone(), Table::OwnerChunkDel).await, 0);
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        let key = owner_chunk::key(&other, &chunk);
        let mut row = owner_chunk::T.get(tx, &key)?.unwrap();
        row.del_ms = Some(marked);
        owner_chunk::T.put(tx, &key, &row)?;
        owner_chunk_del::T.put(tx, &owner_chunk_del::key(marked, &other, &chunk), &Empty {})
    })
    .await
    .unwrap();
    assert_eq!(run_gc(state).await.unwrap(), 1);
    assert_eq!(count(db.clone(), Table::ChunkSpace).await, 0);
    assert_eq!(count(db.clone(), Table::SpaceChunk).await, 0);
    assert_eq!(count(db.clone(), Table::ObjectReap).await, 1);
    assert_eq!(count(db, Table::Blob).await, 0);
}

/// Treat the file queue as a retry log. One prefix is read-only and a
/// different file has been uploaded again before the pass starts.
#[tokio::test]
async fn file_errors_do_not_starve_later_pages_or_housekeeping() {
    use bytes::Bytes;
    use fsync_server::{BlobError, BlobKey, BlobStore, blob::BoxFut, testing::TestServer};
    use tables::*;
    struct FailFirst {
        inner: Arc<dyn BlobStore>,
        failed: AtomicBool,
    }
    impl BlobStore for FailFirst {
        fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
            if key.0 == [0; 32] && !self.failed.swap(true, Ordering::Relaxed) {
                return Box::pin(async { Err(BlobError::Unavailable("delete")) });
            }
            self.inner.delete(key)
        }
        fn get_range(&self, k: BlobKey, o: u64, n: u64) -> BoxFut<'_, Result<Bytes, BlobError>> {
            self.inner.get_range(k, o, n)
        }
        fn len(&self, k: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
            self.inner.len(k)
        }
        fn put(&self, k: BlobKey, b: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
            self.inner.put(k, b)
        }
    }
    let server = TestServer::with_blob_layer(Default::default(), |inner| {
        Arc::new(FailFirst {
            inner,
            failed: AtomicBool::new(false),
        })
    })
    .await
    .unwrap();
    let state = server.server().state();
    let db = state.meta.clone();
    let id = |i: u32| {
        let mut key = [0; 32];
        key[28..].copy_from_slice(&i.to_be_bytes());
        key
    };
    for i in [0, 1, 1024] {
        state
            .blobs
            .put(BlobKey(id(i)), Bytes::from_static(b"data"))
            .await
            .unwrap();
    }
    run_write::<_, StoreError, _>(db.clone(), move |tx| {
        for i in 0..=1024 {
            blob_delete::T.put(tx, &blob_delete::key(&id(i)), &Default::default())?;
        }
        blob::T.put(
            tx,
            &blob::key(&id(1)),
            &BlobRow {
                placement: None,
                size: 4,
                owners: 1,
                object: None,
            },
        )?;
        session::T.put(
            tx,
            &session::key(&[7; 32]),
            &SessionRow {
                session_id: "expired".into(),
                account_id: [2; 32],
                device_id: [3; 16],
                session_key: [4; 32].into(),
                created_ms: 0,
                expires_ms: 1,
                email: None,
            },
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(server.workers.run_all_once().await.is_err());
    assert_eq!(count(db.clone(), Table::Session).await, 0);
    assert_eq!(count(db.clone(), Table::BlobDelete).await, 1);
    let len = |i| state.blobs.len(BlobKey(id(i)));
    assert_eq!(len(0).await.unwrap(), Some(4));
    assert_eq!(len(1).await.unwrap(), Some(4));
    assert_eq!(len(1024).await.unwrap(), None);
    server.workers.run_all_once().await.unwrap();
    assert_eq!(len(0).await.unwrap(), None);
    assert_eq!(len(1).await.unwrap(), Some(4));
    assert_eq!(count(db, Table::BlobDelete).await, 0);
}

/// Losing the maintenance lease can cancel this pass after a filesystem
/// worker has accepted an unlink. A replacement upload must wait for it.
#[tokio::test]
async fn cancelling_deletion_keeps_the_file_locked_through_acknowledgement() {
    use bytes::Bytes;
    use fsync_server::{
        BlobError, BlobKey, BlobStore, blob::BoxFut, testing::TestServer,
        workers::storage::run_blob_deletes,
    };
    use futures_util::FutureExt;
    use tables::blob_delete;
    use tokio::sync::Notify;
    use tokio::time::{Duration, timeout};

    struct Pause {
        inner: Arc<dyn BlobStore>,
        started: Arc<Notify>,
        resume: Arc<Notify>,
    }
    impl BlobStore for Pause {
        fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
            Box::pin(async move {
                self.started.notify_one();
                self.resume.notified().await;
                self.inner.delete(key).await
            })
        }
        fn get_range(&self, k: BlobKey, o: u64, n: u64) -> BoxFut<'_, Result<Bytes, BlobError>> {
            self.inner.get_range(k, o, n)
        }
        fn len(&self, k: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
            self.inner.len(k)
        }
        fn put(&self, k: BlobKey, b: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
            self.inner.put(k, b)
        }
    }
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let server = TestServer::with_blob_layer(Default::default(), |inner| {
        Arc::new(Pause {
            inner,
            started: started.clone(),
            resume: resume.clone(),
        })
    })
    .await
    .unwrap();
    let state = server.server().state();
    let id = BlobKey([8; 32]);
    let bytes = Bytes::from_static(b"data");
    state.blobs.put(id, bytes.clone()).await.unwrap();
    run_write(state.meta.clone(), move |tx| {
        blob_delete::T.put(tx, &blob_delete::key(&id.0), &Default::default())
    })
    .await
    .unwrap();
    let task = tokio::spawn({
        let state = state.clone();
        async move { run_blob_deletes(&state).await }
    });
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(state.chunk_locks.lock(&id.0).now_or_never().is_none());
    resume.notify_one();
    let _guard = timeout(Duration::from_secs(5), state.chunk_locks.lock(&id.0))
        .await
        .unwrap();
    assert_eq!(state.blobs.len(id).await.unwrap(), None);
    assert_eq!(count(state.meta.clone(), Table::BlobDelete).await, 0);
    state.blobs.put(id, bytes.clone()).await.unwrap();
    assert_eq!(state.blobs.get_range(id, 0, 4).await.unwrap(), bytes);
}

#[tokio::test]
async fn undecodable_manifest_does_not_repeat_the_first_page() {
    use tables::*;
    let h = H::start().await;
    let state = h.srv.server().state();
    let db = state.meta.clone();
    run_write::<_, StoreError, _>(db.clone(), |tx| {
        tx.put(
            Table::ManifestDrop,
            &manifest_drop::key(&[0; 32], &[0; 32]),
            b"bad",
        )?;
        for i in 1..=7 {
            manifest_drop::T.put(
                tx,
                &manifest_drop::key(&[i; 32], &[i; 32]),
                &ManifestDropRow {
                    enqueued_ms: 1,
                    next_index: 0,
                },
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fsync_server::workers::storage::run_manifest_drops(state),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(count(db, Table::ManifestDrop).await, 1);
}
