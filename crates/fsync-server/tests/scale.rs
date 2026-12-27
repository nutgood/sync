//! Opt-in load test on loopback. See docs/scale.md. Uses real session
//! authentication, signed batches, server authorization and storage. Data
//! chunks are random opaque bytes, so this isolates the API from the client
//! encryption and content-defined chunking measured in the browser tests.

mod common;
#[path = "support/inline.rs"]
mod inline;
mod storage_util;
mod support;

use std::{
    fs::OpenOptions,
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};

#[path = "support/load.rs"]
mod load;
use common::H;
use fsync_server::{Config, DatabaseConfig, blob::S3Config, testing::TestOptions};
use load::User;
use serde_json::json;

fn option(name: &str, fallback: &str) -> String {
    std::env::var(format!("FSYNC_BENCH_{name}")).unwrap_or_else(|_| fallback.into())
}

async fn start(backend: &str, count: usize, mut cfg: Config) -> Vec<H> {
    let hosted = matches!(backend, "foundationdb" | "foundationdb-cluster");
    assert!(hosted || matches!(backend, "sqlite" | "postgres" | "s3" | "cluster"));
    if hosted {
        cfg.foundationdb.cluster_file = Some(
            std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
                .expect("supply a disposable FDB cluster")
                .into(),
        );
        cfg.foundationdb.prefix =
            Some(std::env::var("FSYNC_TEST_FDB_PREFIX").expect("supply a fresh FDB subspace"));
    } else if backend != "sqlite" {
        cfg.database = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .expect("supply a fresh disposable test database")
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size: option("POOL", "12").parse().unwrap(),
            partitions: std::env::var("FSYNC_BENCH_PARTITIONS")
                .ok()
                .map(|v| v.parse().unwrap()),
            ..Default::default()
        };
    }
    if hosted || matches!(backend, "s3" | "cluster") {
        S3Config::apply_env(&mut cfg.s3, |key| {
            let suffix = key.strip_prefix("FSYNC_S3_")?;
            std::env::var(format!("FSYNC_TEST_S3_{suffix}")).ok()
        })
        .unwrap();
        assert!(
            std::env::var("FSYNC_TEST_S3_PREFIX")
                .is_ok_and(|v| !v.trim_matches('/').trim().is_empty())
                && cfg.s3.as_ref().is_some_and(|s| !s.prefix.is_empty()),
            "supply a disposable bucket and unique FSYNC_TEST_S3_PREFIX"
        );
    }
    cfg.cluster = matches!(backend, "cluster" | "foundationdb-cluster");
    assert!((1..=32).contains(&count) && (count == 1 || cfg.cluster));
    let mut nodes = Vec::new();
    for _ in 0..count {
        nodes.push(
            H::start_with(TestOptions {
                config: Some(cfg.clone()),
                rate_limits: true,
                ..Default::default()
            })
            .await,
        );
    }
    nodes
}

#[derive(Clone, Copy)]
enum Work {
    Read,
    Append,
    CompactAppend,
    Inline { compact: bool },
    Upload,
    Download,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "load test, requires FSYNC_BENCH_OUTPUT and disposable backends"]
async fn signed_api_load() {
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(std::env::var_os("FSYNC_BENCH_OUTPUT").expect("supply a fresh JSONL file"))
        .unwrap();
    let backend = option("STORE", "sqlite");
    let replicas = option("REPLICAS", "1").parse().unwrap();
    let seconds: u64 = option("SECONDS", "5").parse().unwrap();
    let trials: u32 = option("TRIALS", "3").parse().unwrap();
    let bytes: usize = option("BYTES", "262144").parse().unwrap();
    assert!((1..=300).contains(&seconds) && (1..=20).contains(&trials));
    assert!((1024..=4_194_304).contains(&bytes));
    let chunks: usize = option("CHUNKS", "1").parse().unwrap();
    assert!((1..=128).contains(&chunks) && bytes * chunks <= 64 * 1024 * 1024);
    let mut cfg = Config::default();
    // Exercise quota accounting, but allow enough headroom for fast
    // loopback clients. A 429 would invalidate these throughput results.
    cfg.rate_limit.per_ip_rps = 50_000;
    cfg.rate_limit.per_ip_burst = 50_000;
    cfg.rate_limit.per_account_rps = 50_000;
    cfg.rate_limit.per_account_burst = 50_000;
    let nodes = Arc::new(start(&backend, replicas, cfg).await);
    let database = &nodes[0].srv.server().state().cfg.database;
    let pool = database.enabled().then_some(database.pool_size);
    let partitions = database.partitions;
    let mut users = Vec::new();
    for raw in option("CLIENTS", "1,8,32").split(',') {
        let clients: usize = raw.parse().unwrap();
        assert!((1..=1024).contains(&clients));
        assert!(
            clients * chunks * bytes <= 1 << 30,
            "limit retained data to 1 GiB"
        );
        while users.len() < clients {
            let h = &nodes[users.len() % replicas];
            users.push(User::create(h).await);
        }
        for trial in 1..=trials {
            for label in option("WORK", "append,read,upload,download").split(',') {
                let mixed = label == "mixed";
                assert!(
                    !mixed || clients >= 2,
                    "mixed traffic requires at least two clients"
                );
                let work = match label {
                    "read" => Work::Read,
                    "append" => Work::Append,
                    "commit-append" => Work::CompactAppend,
                    "inline" | "commit-inline" => Work::Inline {
                        compact: label == "commit-inline",
                    },
                    "upload" | "mixed" => Work::Upload,
                    "download" => Work::Download,
                    _ => panic!("unknown workload"),
                };
                if mixed || matches!(work, Work::Download) {
                    for (i, user) in users[..clients].iter_mut().enumerate() {
                        if user.file.is_none() {
                            user.upload(&nodes[i % replicas], bytes, chunks).await;
                        }
                    }
                }
                // One sequential stream per independent user. Alternate
                // replicas after every operation for read-after-write checks.
                let metrics = || {
                    nodes
                        .iter()
                        .filter_map(|node| {
                            node.srv
                                .server()
                                .state()
                                .meta
                                .cluster_store()
                                .map(|db| db.activity())
                        })
                        .collect::<Vec<_>>()
                };
                let transfers = || {
                    nodes
                        .iter()
                        .map(|h| h.srv.server().state().uploads.activity().objects)
                        .collect::<Vec<_>>()
                };
                let initial = transfers();
                let api_timings = || {
                    nodes
                        .iter()
                        .map(|h| h.srv.server().state().stages.activity())
                        .collect::<Vec<_>>()
                };
                let before_stages = api_timings();
                let before = metrics();
                let start = Instant::now();
                let end = start + Duration::from_secs(seconds);
                let mut jobs = Vec::new();
                for (i, mut user) in users.drain(..clients).enumerate() {
                    let nodes = nodes.clone();
                    // Report each direction separately. A slow final PUT
                    // should not reduce the throughput of a finished reader.
                    let reader = mixed && i % 2 == 1;
                    let work = if reader { Work::Download } else { work };
                    jobs.push(tokio::spawn(async move {
                        let mut times = Vec::new();
                        let mut stages = Vec::new();
                        loop {
                            let h = &nodes[(i + times.len()) % nodes.len()];
                            let t = Instant::now();
                            match work {
                                Work::Read => user.read(h).await,
                                Work::Append => user.append(h).await,
                                Work::CompactAppend => user.compact_append(h).await,
                                Work::Inline { compact } => user.inline(h, compact).await,
                                Work::Upload => {
                                    stages.push(user.profile_upload(h, bytes, chunks).await)
                                }
                                Work::Download => user.download(h).await,
                            }
                            times.push(t.elapsed().as_micros() as u64);
                            if Instant::now() >= end {
                                break;
                            }
                        }
                        (user, times, stages, reader, start.elapsed().as_secs_f64())
                    }));
                }
                let mut samples = Vec::new();
                let mut stages = Vec::new();
                let mut downloads = Vec::new();
                let (mut duration, mut read_time) = (0_f64, 0_f64);
                for job in jobs {
                    let (user, times, parts, reader, elapsed) = job.await.unwrap();
                    if reader {
                        downloads.extend(times);
                        read_time = read_time.max(elapsed);
                    } else {
                        samples.extend(times);
                        duration = duration.max(elapsed);
                    }
                    stages.extend(parts);
                    users.push(user);
                }
                let concurrent = if mixed {
                    downloads.sort_unstable();
                    let n = downloads.len();
                    let at = |p: usize| downloads[n * p / 100] as f64 / 1000.;
                    Some(json!({"work":"download","clients":clients / 2,
                        "seconds":read_time,"n":n,"ops_per_sec":n as f64 / read_time,
                        "median_ms":at(50),"p95_ms":at(95),"p99_ms":at(99)}))
                } else {
                    None
                };
                samples.sort_unstable();
                let count = samples.len();
                let at = |p: usize| samples[count * p / 100] as f64 / 1000.;
                let (body, parts) = match work {
                    Work::Upload | Work::Download => (bytes * chunks, chunks),
                    Work::Inline { .. } => (inline::MANIFEST_BYTES, 0),
                    _ => (0, 0),
                };
                let mut upload_stages = serde_json::Map::new();
                if !stages.is_empty() {
                    for (i, stage) in ["prepare", "reserve", "put", "edges", "commit"]
                        .into_iter()
                        .enumerate()
                    {
                        let mut t: Vec<_> = stages.iter().map(|parts| parts[i]).collect();
                        t.sort_unstable();
                        let at = |p: usize| t[t.len() * p / 100] as f64 / 1000.;
                        upload_stages.insert(
                            stage.into(),
                            json!({
                                "mean_ms":t.iter().sum::<u64>() as f64 / t.len() as f64 / 1000.,
                                "median_ms":at(50), "p95_ms":at(95), "p99_ms":at(99)
                            }),
                        );
                    }
                }
                let summary = json!({
                    "upload_stages":upload_stages, "concurrent":concurrent,
                    "objects":{"before":initial,"after":transfers()},
                    "backend":backend,"replicas":replicas,"clients":clients,
                    "pool_per_replica":pool,"requested_partitions":partitions,
                    "trial":trial,"work":label,"n":count,"seconds":duration,
                    "ops_per_sec":count as f64/duration,"data_bytes_per_op":body,"chunks_per_file":parts,
                    "median_ms":at(50),"p95_ms":at(95),"p99_ms":at(99),
                    "database":{"before":before,"after":metrics()},
                    "stages":{"before":before_stages,"after":api_timings()}
                });
                if matches!(work, Work::Inline { .. } | Work::CompactAppend) {
                    for (i, user) in users[users.len() - clients..].iter().enumerate() {
                        let replica = &nodes[(i + 1) % replicas];
                        user.read(replica).await;
                        if matches!(work, Work::Inline { .. }) {
                            user.check_inline(replica).await;
                        }
                    }
                }
                println!("{summary}");
                writeln!(output, "{summary}").unwrap();
                output.flush().unwrap();
                for (i, user) in users.iter().enumerate() {
                    let peer = &nodes[(i + 1) % replicas];
                    user.read(peer).await;
                    if matches!(work, Work::Upload) {
                        user.download(peer).await;
                    }
                }
            }
        }
    }
}

/// A fixed burst well inside one default account allowance. Unlike the
/// saturation test, the readers all share one session and one object.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "load test, requires fresh FoundationDB + S3 and FSYNC_BENCH_OUTPUT"]
async fn signed_account_reads() {
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(std::env::var_os("FSYNC_BENCH_OUTPUT").expect("supply a fresh JSONL file"))
        .unwrap();
    let backend = "foundationdb-cluster";
    let account_mode = option("ACCOUNT_MODE", "alternate");
    let (replicas, paced, busy) = match account_mode.as_str() {
        "alternate" => (2, false, false),
        "random" => (4, false, false),
        "steady" => (4, true, false),
        "busy" => (4, false, true),
        _ => panic!("expected alternate, random, steady or busy"),
    };
    let bytes: usize = option("BYTES", "262144").parse().unwrap();
    let trials: u32 = option("TRIALS", "3").parse().unwrap();
    assert!((1..=20).contains(&trials) && (1024..=4_194_304).contains(&bytes));
    let nodes = Arc::new(start(backend, replicas, Config::default()).await);
    let limits = &nodes[0].srv.server().state().cfg.rate_limit;
    assert!(limits.enabled);
    let n = 128;
    assert!(n <= limits.per_account_burst as usize);
    let activity = || {
        let mut counters = [0u64; 4];
        for h in nodes.iter() {
            let state = h.srv.server().state();
            let db = state.meta.cluster_store().unwrap().activity();
            let steps = state.stages.activity();
            let budget = steps.iter().find(|x| x.step == "session_budget").unwrap();
            counters[0] += db.traffic_grants;
            counters[1] += db.traffic_commits;
            counters[2] += db.prepaid_grants;
            counters[3] += budget.elapsed_us;
        }
        counters
    };
    for trial in 1..=trials {
        for parallel in [1, 4, 8] {
            let mut user = User::create(&nodes[0]).await;
            user.upload(&nodes[0], bytes, 1).await;
            user.download(&nodes[1]).await;
            let user = Arc::new(user);
            // Let setup permits expire and restore the default burst.
            tokio::time::sleep(Duration::from_millis(750)).await;
            if busy {
                // Seed the real account bucket below 75% via one non-unit
                // debit. Keep enough headroom for all 128 measured reads.
                let api = nodes[0].srv.server().state();
                let db = api.meta.clone();
                let rate = api.rate.account_rate();
                let key = format!("a:{}", hex::encode(user.account.id));
                tokio::task::spawn_blocking(move || {
                    let db = db.cluster_store().unwrap();
                    let before = db.activity().traffic_grants;
                    let id = *blake3::hash(key.as_bytes()).as_bytes();
                    db.charge(
                        &mut [(id, rate)],
                        64.,
                        fsync_server::ratelimit::Budget::Traffic,
                        1,
                    )
                    .unwrap();
                    assert_eq!(db.activity().traffic_grants - before, 1);
                })
                .await
                .unwrap();
            }
            let before = activity();
            let mut tasks = tokio::task::JoinSet::new();
            let start = Instant::now();
            for lane in 0..parallel {
                let user = user.clone();
                let nodes = nodes.clone();
                tasks.spawn(async move {
                    let mut times = Vec::new();
                    // A repeatable pseudo-random route per lane keeps the
                    // same replica mix when comparing builds.
                    let mut seed = trial.wrapping_mul(86407) ^ (lane as u32).wrapping_mul(31337);
                    for index in 0..n / parallel {
                        let replica = if replicas == 2 {
                            (index + lane) % nodes.len()
                        } else {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            (seed >> 30) as usize
                        };
                        if paced {
                            let due = start
                                + Duration::from_millis(25 * (index * parallel + lane) as u64);
                            tokio::time::sleep_until(due.into()).await;
                        }
                        let t = Instant::now();
                        user.download(&nodes[replica]).await;
                        times.push(t.elapsed().as_secs_f64() * 1e3);
                    }
                    times
                });
            }
            let mut times = Vec::with_capacity(n);
            while let Some(group) = tasks.join_next().await {
                times.extend(group.unwrap());
            }
            let elapsed = start.elapsed().as_secs_f64();
            let after = activity();
            let [grants, commits, prepaid, wait] = core::array::from_fn(|i| after[i] - before[i]);
            assert_eq!(times.len(), n);
            assert_eq!(
                grants, n as u64,
                "every verified body needs one traffic grant"
            );
            assert!((1..=grants - prepaid).contains(&commits));
            times.sort_unstable_by(f64::total_cmp);
            let at = |percent: usize| times[(n * percent).div_ceil(100) - 1];
            let summary = json!({
                "backend":backend, "replicas":replicas, "work":"download", "accounts":1, "parallel":parallel,
                "account_mode":account_mode,
                "rate":limits.per_account_rps, "burst":limits.per_account_burst,
                "trial":trial,"n":n,"seconds":elapsed,"data_bytes_per_op":bytes,
                "ops_per_sec":n as f64/elapsed,"median_ms":at(50),"p95_ms":at(95),"p99_ms":at(99),
                "traffic_commits":commits, "prepaid_grants":prepaid,
                "mean_budget_ms":wait as f64/grants as f64/1000.,
            });
            println!("{summary}");
            writeln!(output, "{summary}").unwrap();
            output.flush().unwrap();
        }
    }
}
