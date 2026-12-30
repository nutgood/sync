//! Database transaction latency under unrelated writes. See docs/scale.md.
//! Uses the same domain functions as the API. No object traffic or HTTP.
use fsync_proto::{
    api::EdgesRequest,
    ids::{ChunkId, edges_hash},
};
use fsync_server::{
    domain::manifests::{StageCtx, register_edges_tx, stage_chunk},
    store::{
        DatabaseConfig, MetaStore, PostgresStore, StoreError, Table, run_read, run_write,
        tables::{self, *},
    },
};
use serde_json::json;
use std::{
    fs::OpenOptions,
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

type Db = Arc<dyn MetaStore>;

fn id() -> [u8; 32] {
    fsync_crypto::rng::random32().unwrap()
}

fn open() -> Db {
    #[cfg(feature = "foundationdb")]
    if let Some(path) = std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE") {
        use fsync_server::store::{FoundationConfig, FoundationStore};
        return Arc::new(
            FoundationStore::open(&FoundationConfig {
                cluster_file: Some(path.into()),
                prefix: Some(
                    std::env::var("FSYNC_TEST_FDB_PREFIX").expect("disposable FDB prefix"),
                ),
                ..Default::default()
            })
            .unwrap(),
        );
    }
    Arc::new(
        PostgresStore::open(&DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .expect("supply a disposable database")
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            ..Default::default()
        })
        .unwrap(),
    )
}

#[derive(Default)]
struct Stats {
    attempts: AtomicUsize,
    committed: AtomicUsize,
    failures: AtomicUsize,
}

/// Use the real reservation and staging transactions for the hot owner.
async fn reservations(db: Db, owner: [u8; 32], space: [u8; 16]) -> Vec<StageCtx> {
    run_write(db, move |tx| {
        let mut contexts = Vec::new();
        for _ in 0..32 {
            let rid = hex::encode(id());
            reservation::T.put(
                tx,
                &reservation::key(&rid),
                &ReservationRow {
                    space_id: space,
                    owner,
                    writer: owner,
                    namespace: "test".into(),
                    bytes: 1 << 25,
                    consumed: 0,
                    expires_ms: i64::MAX,
                },
            )?;
            contexts.push(StageCtx {
                placement: None,
                reservation_id: rid,
                space_id: space,
                writer: owner,
            });
        }
        acct_reserved::T.add(tx, &acct_reserved::key(&owner), 1 << 30)?;
        ns_reserved::T.add(tx, &ns_reserved::key(&owner, "test"), 1 << 30)?;
        writer_reserved::T.add(tx, &writer_reserved::key(&space, &owner), 1 << 30)?;
        Ok::<_, StoreError>(contexts)
    })
    .await
    .unwrap()
}

async fn hot_owner(db: Db, second: Option<Db>, stats: Arc<Stats>, contexts: Vec<StageCtx>) {
    let until = Instant::now() + Duration::from_secs(5);
    let mut jobs = Vec::new();
    for (i, ctx) in contexts.into_iter().enumerate() {
        let db = if i % 2 == 0 {
            &db
        } else {
            second.as_ref().unwrap_or(&db)
        }
        .clone();
        let stats = stats.clone();
        jobs.push(tokio::spawn(async move {
            while Instant::now() < until {
                let ctx = ctx.clone();
                let key = id();
                let s = stats.clone();
                let before = stats.committed.load(Ordering::Relaxed);
                let started = Instant::now();
                let result = run_write(db.clone(), move |tx| {
                    s.attempts.fetch_add(1, Ordering::Relaxed);
                    stage_chunk(tx, &ctx, &key, 1024, 1_000_000)
                })
                .await;
                match result {
                    Ok(true) => {
                        stats.committed.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(false) => panic!("new chunk was unexpectedly deduplicated"),
                    Err(err) => {
                        let others = stats.committed.load(Ordering::Relaxed) - before;
                        eprintln!(
                            "stage_chunk failed with {} after {:?} while {others} other uploads committed",
                            err.status(),
                            started.elapsed(),
                        );
                        stats.failures.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    for job in jobs {
        job.await.unwrap();
    }
}

async fn seed(db: Db, owner: [u8; 32], space: [u8; 16], chunks: Vec<ChunkId>, reused: bool) {
    let parent = id();
    let source = if reused {
        id()[..16].try_into().unwrap()
    } else {
        space
    };
    run_write(db, move |tx| {
        if reused {
            // Each leaf can only be reached through a retained manifest
            // registered in another space. Seed only the rows consulted by
            // edge registration, outside the measurement.
            mstate::T.put(
                tx,
                &mstate::key(&owner, &parent),
                &MStateRow {
                    edges_hash: edges_hash(&chunks).0,
                    received: chunks.len() as u32,
                    complete: true,
                    live: true,
                    space_id: source,
                    created_ms: 1_000_000,
                },
            )?;
            space_manifest::T.add(tx, &space_manifest::key(&space, &parent), 1)?;
            tx.prefetch_for_update(&mut chunks.iter().flat_map(|k| {
                [
                    (Table::MedgeRev, medge_rev::key(&owner, &k.0, &parent)),
                    (Table::ChunkRef, chunk_ref::key(&owner, &k.0)),
                ]
            }))?;
        }
        for (i, key) in chunks.iter().enumerate() {
            let ms = 1_000_000 + i as i64;
            let row = OwnerChunkRow {
                size: 1,
                space_id: source,
                namespace: "test".into(),
                writer: owner,
                staged_ms: ms,
                del_ms: None,
            };
            owner_chunk::T.put(tx, &owner_chunk::key(&owner, &key.0), &row)?;
            space_chunk::T.put(tx, &space_chunk::key(&source, &key.0), &tables::Empty {})?;
            if reused {
                medge_rev::T.add(tx, &medge_rev::key(&owner, &key.0, &parent), 1)?;
                chunk_ref::T.add(tx, &chunk_ref::key(&owner, &key.0), 1)?;
                continue;
            }
            owner_chunk_staged::T.put(
                tx,
                &owner_chunk_staged::key(ms, &owner, &key.0),
                &tables::Empty {},
            )?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
}

async fn manifest(
    db: Db,
    stats: Arc<Stats>,
    owner: [u8; 32],
    space: [u8; 16],
    chunks: Vec<ChunkId>,
    reused: bool,
) {
    let manifest = id();
    let request = EdgesRequest {
        offset: 0,
        r#final: false,
        edges_hash: Some(edges_hash(&chunks)),
        chunk_ids: chunks,
    };
    let counter = stats.clone();
    let count = request.chunk_ids.len() as u64;
    let first = request.chunk_ids[0].0;
    let result = run_write(db.clone(), move |tx| {
        counter.attempts.fetch_add(1, Ordering::Relaxed);
        register_edges_tx(tx, &owner, &space, &manifest, &request, &owner, 2_000_000)
    })
    .await;
    match result {
        Ok(Ok(state)) => {
            assert_eq!(state.received, count);
            run_read::<_, StoreError, _>(db, move |tx| {
                assert!(space_chunk::T.exists(tx, &space_chunk::key(&space, &first))?);
                if reused {
                    assert!(chunk_space::T.exists(tx, &chunk_space::key(&first, &space))?);
                }
                Ok(())
            })
            .await
            .unwrap();
            stats.committed.fetch_add(1, Ordering::Relaxed);
        }
        other => {
            eprintln!("manifest registration failed: {other:?}");
            stats.failures.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Keep independent owners writing to a second API pool during both tests.
async fn probes(other: Db, done: Arc<AtomicBool>) -> Vec<u64> {
    let owner = id();
    let mut samples = Vec::new();
    while !done.load(Ordering::Acquire) {
        let now = Instant::now();
        run_write(other.clone(), move |tx| {
            let key = ns_used::key(&owner, "probe");
            let _ = ns_used::T.get(tx, &key)?;
            ns_used::T.add(tx, &key, 1)
        })
        .await
        .unwrap();
        samples.push(now.elapsed().as_micros() as u64);
    }
    samples
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires a disposable database and fresh JSONL output"]
async fn tenant_isolation() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(std::env::var_os("FSYNC_BENCH_OUTPUT").expect("supply a new output path"))
        .unwrap();
    let limit: f64 = std::env::var("FSYNC_BENCH_STALL_MS")
        .unwrap_or_else(|_| "1000".into())
        .parse()
        .unwrap();
    let (db, other) = tokio::task::spawn_blocking(|| (open(), open()))
        .await
        .unwrap();
    let cases =
        std::env::var("FSYNC_BENCH_CASES").unwrap_or_else(|_| "hot_owner,manifest,reuse".into());
    for workload in cases.split(',') {
        assert!(matches!(
            workload,
            "hot_owner" | "two_pools" | "manifest" | "reuse"
        ));
        let hot = matches!(workload, "hot_owner" | "two_pools");
        let owner = id();
        let space = id()[..16].try_into().unwrap();
        let chunks = (0..5000).map(|_| ChunkId(id())).collect::<Vec<_>>();
        let contexts = if hot {
            reservations(db.clone(), owner, space).await
        } else {
            seed(
                db.clone(),
                owner,
                space,
                chunks.clone(),
                workload == "reuse",
            )
            .await;
            Vec::new()
        };
        let stats = Arc::new(Stats::default());
        let done = Arc::new(AtomicBool::new(false));
        let jobs = (0..4)
            .map(|_| tokio::spawn(probes(other.clone(), done.clone())))
            .collect::<Vec<_>>();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let start = Instant::now();
        if hot {
            hot_owner(
                db.clone(),
                (workload == "two_pools").then(|| other.clone()),
                stats.clone(),
                contexts,
            )
            .await;
        } else {
            manifest(
                db.clone(),
                stats.clone(),
                owner,
                space,
                chunks,
                workload == "reuse",
            )
            .await;
        }
        let elapsed = start.elapsed().as_secs_f64();
        done.store(true, Ordering::Release);
        let mut times = Vec::new();
        for job in jobs {
            times.extend(job.await.unwrap());
        }
        times.sort_unstable();
        let ms = |p: usize| times[((times.len() - 1) * p).div_ceil(100)] as f64 / 1000.;
        let committed = stats.committed.load(Ordering::Relaxed);
        let failures = stats.failures.load(Ordering::Relaxed);
        if hot {
            let used = run_read(other.clone(), move |tx| {
                ns_used::T.get(tx, &ns_used::key(&owner, "test"))
            })
            .await
            .unwrap();
            assert_eq!(used, committed as i64 * 1024);
        }
        let result = json!({
            "work":workload, "seconds":elapsed, "attempts":stats.attempts.load(Ordering::Relaxed),
            "committed":committed, "failed":failures, "other_writes":times.len(),
            "median_ms":ms(50), "p95_ms":ms(95), "p99_ms":ms(99), "worst_ms":ms(100),
        });
        println!("{result}");
        writeln!(output, "{result}").unwrap();
        if limit > 0. {
            assert_eq!(failures, 0);
            assert!(
                committed > 0 && ms(99) < limit / 2. && ms(100) < limit,
                "{result}"
            );
        }
    }
}

/// Simulate concurrent first references to large, previously retained files
/// in different spaces. No owner, chunk, space or manifest is shared between
/// clients. Each group uses an independent connection pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires a dedicated database and fresh JSONL output"]
async fn concurrent_manifest_reuse() {
    let read = |var: &str, default| -> usize {
        std::env::var(var).map_or(default, |s| s.parse().unwrap())
    };
    let clients = read("FSYNC_BENCH_WRITERS", 32);
    let keys = read("FSYNC_BENCH_EDGES", 5000);
    assert!((1..=64).contains(&clients));
    assert!((1..=5000).contains(&keys));
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(std::env::var_os("FSYNC_BENCH_OUTPUT").expect("supply a new output path"))
        .unwrap();
    let pools = tokio::task::spawn_blocking(move || {
        (0..clients.div_ceil(8)).map(|_| open()).collect::<Vec<_>>()
    })
    .await
    .unwrap();
    let stats = Arc::new(Stats::default());
    let barrier = Arc::new(tokio::sync::Barrier::new(clients + 1));
    let mut jobs = Vec::new();
    for i in 0..clients {
        let db = pools[i % pools.len()].clone();
        let stats = stats.clone();
        let barrier = barrier.clone();
        jobs.push(tokio::spawn(async move {
            let owner = id();
            let space = id()[..16].try_into().unwrap();
            let chunks = (0..keys).map(|_| ChunkId(id())).collect::<Vec<_>>();
            seed(db.clone(), owner, space, chunks.clone(), true).await;
            barrier.wait().await;
            let start = Instant::now();
            manifest(db, stats, owner, space, chunks, true).await;
            start.elapsed()
        }));
    }
    tokio::time::timeout(Duration::from_secs(90), barrier.wait())
        .await
        .unwrap();
    let mut times = Vec::new();
    for job in jobs {
        times.push(job.await.unwrap());
    }
    times.sort_unstable();
    let committed = stats.committed.load(Ordering::Relaxed);
    let failures = stats.failures.load(Ordering::Relaxed);
    let result = json!({
        "work":"concurrent_reuse","clients":clients,"edges":keys,"pools":pools.len(),
        "seconds":times.last().unwrap().as_secs_f64(),
        "median_ms":times[(clients-1)/2].as_secs_f64()*1000.,
        "attempts":stats.attempts.load(Ordering::Relaxed),
        "committed":committed,"failed":failures,
    });
    println!("{result}");
    writeln!(output, "{result}").unwrap();
    assert_eq!(committed, clients, "{result}");
}

/// A maximum-size slice must coexist with unrelated staged chunks in the
/// *same* account and space. Exercise every last-reference transition too.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires two pools on one disposable database"]
async fn busy_owner_manifest_lifecycle() {
    use fsync_server::domain::manifests::{DropStep, drop_manifest_step, enqueue_drop};
    let (db, other) = tokio::task::spawn_blocking(|| (open(), open()))
        .await
        .unwrap();
    let owner = id();
    let space = id()[..16].try_into().unwrap();
    let m = id();
    let chunks = (0..5000).map(|_| ChunkId(id())).collect::<Vec<_>>();
    seed(db.clone(), owner, space, chunks.clone(), false).await;
    let mut contexts = reservations(other.clone(), owner, space).await;
    let ctx = contexts.pop().unwrap();
    let stopping = Arc::new(AtomicBool::new(false));
    let stop = stopping.clone();
    let uploaded = Arc::new(AtomicUsize::default());
    let finished = uploaded.clone();
    let uploads = tokio::spawn(async move {
        while !stop.load(Ordering::Acquire) {
            let c = id();
            let ctx = ctx.clone();
            assert!(
                run_write(other.clone(), move |tx| stage_chunk(
                    tx, &ctx, &c, 1024, 1_000_000
                ))
                .await
                .unwrap()
            );
            finished.fetch_add(1, Ordering::Release);
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while uploaded.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let req = EdgesRequest {
        offset: 0,
        r#final: false,
        edges_hash: Some(edges_hash(&chunks)),
        chunk_ids: chunks.clone(),
    };
    let start = Instant::now();
    let before = uploaded.load(Ordering::Acquire);
    let registered = run_write(db.clone(), move |tx| {
        register_edges_tx(tx, &owner, &space, &m, &req, &owner, 2_000_000)
    })
    .await;
    let during = uploaded.load(Ordering::Acquire) - before;
    stopping.store(true, Ordering::Release);
    uploads.await.unwrap();
    println!(
        "registered 5000 edges during {during} uploads in {:?}",
        start.elapsed()
    );
    assert_eq!(registered.unwrap().unwrap().received, 5000);
    assert!(during > 0);
    assert!(
        run_write(db.clone(), move |tx| enqueue_drop(
            tx, &owner, &m, 3_000_000
        ))
        .await
        .unwrap()
    );
    let mut pages = 0;
    loop {
        pages += 1;
        assert!(pages <= 5001);
        match run_write(db.clone(), move |tx| {
            drop_manifest_step(tx, &owner, &m, 4_000_000)
        })
        .await
        .unwrap()
        {
            DropStep::Done => break,
            DropStep::Progress(n) if n > 0 => {}
            other => panic!("drop did not progress: {other:?}"),
        }
    }
    println!("released 5000 final references in {pages} transactions");
    run_read::<_, StoreError, _>(db, move |tx| {
        assert!(!manifest_drop::T.exists(tx, &manifest_drop::key(&owner, &m))?);
        assert!(!mstate::T.exists(tx, &mstate::key(&owner, &m))?);
        tx.prefetch(&mut chunks.iter().flat_map(|c| {
            [
                (Table::OwnerChunk, owner_chunk::key(&owner, &c.0)),
                (Table::ChunkRef, chunk_ref::key(&owner, &c.0)),
                (
                    Table::OwnerChunkDel,
                    owner_chunk_del::key(4_000_000, &owner, &c.0),
                ),
            ]
        }))?;
        for c in &chunks {
            assert_eq!(chunk_ref::T.get(tx, &chunk_ref::key(&owner, &c.0))?, 0);
            assert_eq!(
                owner_chunk::T
                    .get(tx, &owner_chunk::key(&owner, &c.0))?
                    .unwrap()
                    .del_ms,
                Some(4_000_000)
            );
            assert!(owner_chunk_del::T.exists(tx, &owner_chunk_del::key(4_000_000, &owner, &c.0))?);
        }
        Ok(())
    })
    .await
    .unwrap();
}
