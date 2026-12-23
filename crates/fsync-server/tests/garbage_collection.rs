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
