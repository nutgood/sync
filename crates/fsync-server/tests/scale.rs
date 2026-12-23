//! Opt-in load test on loopback. See docs/scale.md. Uses real session
//! authentication, signed batches, server authorization and storage. Data
//! chunks are random opaque bytes, so this isolates the API from the client
//! encryption and content-defined chunking measured in the browser tests.

mod common;
mod storage_util;
mod support;

use std::{
    fs::OpenOptions,
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};

use common::{Acct, H, Sess};
use fsync_crypto::chunk::chunk_id;
use fsync_proto::ids::{ChunkId, edges_hash};
use fsync_server::{Config, DatabaseConfig, blob::S3Config, testing::TestOptions};
use serde_json::json;
use storage_util as storage;
use support::{Sp, space_create, tree_op, version_id_of, version_op};

impl common::R {
    fn ok_bytes(self) -> Vec<u8> {
        assert_eq!(self.status, 200, "unexpected response ({})", self.code());
        self.body
    }
}

fn option(name: &str, fallback: &str) -> String {
    std::env::var(format!("FSYNC_BENCH_{name}")).unwrap_or_else(|_| fallback.into())
}

async fn start(backend: &str, count: usize) -> Vec<H> {
    let mut cfg = Config::default();
    // Exercise quota accounting, but allow enough headroom for fast
    // loopback clients. A 429 would invalidate these throughput results.
    cfg.rate_limit.per_ip_rps = 50_000;
    cfg.rate_limit.per_ip_burst = 50_000;
    cfg.rate_limit.per_account_rps = 50_000;
    cfg.rate_limit.per_account_burst = 50_000;
    assert!(matches!(backend, "sqlite" | "postgres" | "s3" | "cluster"));
    if backend != "sqlite" {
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
    if matches!(backend, "s3" | "cluster") {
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
    cfg.cluster = backend == "cluster";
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

struct File {
    data: Vec<u8>,
    chunks: Vec<[u8; 32]>,
    manifest: [u8; 32],
    version: [u8; 32],
}

struct User {
    account: Acct,
    session: Sess,
    space: Sp,
    last: Vec<u8>,
    file: Option<File>,
}

impl User {
    async fn create(h: &H) -> Self {
        let email = format!("bench-{}@example.org", hex::encode(common::rand32()));
        let account = h.create_person(&email).await;
        let session = h.session(&account).await;
        let (mut space, genesis) = Sp::genesis(&account, &[]);
        let epoch = space.epoch(&account, false);
        h.scbor(&session, "/v1/spaces", space_create(&genesis, &epoch))
            .await
            .ok();
        let mut user = Self {
            account,
            session,
            space,
            last: Vec::new(),
            file: None,
        };
        user.append(h).await;
        user
    }

    async fn commit(&mut self, h: &H, batch: Vec<u8>) {
        let path = format!("/v1/spaces/{}/log", self.space.hex());
        h.scbor(&self.session, &path, batch.clone()).await.ok();
        self.space.committed(&batch);
        self.last = batch;
    }

    async fn append(&mut self, h: &H) {
        let op = tree_op(1, self.space.cur_epoch());
        let batch = self.space.batch(&self.account, vec![op]);
        self.commit(h, batch).await;
    }

    async fn read(&self, h: &H) {
        let path = format!(
            "/v1/spaces/{}/log?after={}&limit=1",
            self.space.hex(),
            self.space.seq - 1
        );
        let reply = h.sget(&self.session, &path).await.ok_bytes();
        let (_, _, batch) = fsync_proto::log::split_log_record(&reply).unwrap();
        assert!(batch == self.last, "stale or incorrect log response");
    }

    async fn upload(&mut self, h: &H, size: usize, count: usize) {
        let mut data = vec![0; size * count];
        getrandom::fill(&mut data).unwrap();
        for chunk in data.chunks_exact_mut(size) {
            chunk[0] = 1;
        }
        let mut metadata = [0; 512];
        getrandom::fill(&mut metadata).unwrap();
        metadata[0] = 1;
        let chunks: Vec<_> = data.chunks_exact(size).map(chunk_id).collect();
        let manifest = chunk_id(&metadata);
        let contents: Vec<_> = data
            .chunks_exact(size)
            .chain([metadata.as_slice()])
            .collect();
        let reply = storage::upload(h, &self.session, &self.space.id, &contents).await;
        assert_eq!(
            reply["staged"].as_array().unwrap().len(),
            count + 1,
            "partial upload: {reply}"
        );
        storage::register(h, &self.session, &self.space.id, &manifest, &chunks).await;
        let hash = edges_hash(&chunks.iter().copied().map(ChunkId).collect::<Vec<_>>()).0;
        let parents = self.file.iter().map(|f| f.version).collect();
        let op = version_op(2, manifest, hash, parents, self.space.cur_epoch());
        let version = version_id_of(&op);
        let batch = self.space.batch(&self.account, vec![op]);
        self.commit(h, batch).await;
        self.file = Some(File {
            data,
            chunks,
            manifest,
            version,
        });
    }

    async fn download(&self, h: &H) {
        let file = self.file.as_ref().unwrap();
        let body = json!({"manifest_id":hex::encode(file.manifest),
            "chunks":file.chunks.iter().map(|id| json!({"chunk_id":hex::encode(id)})).collect::<Vec<_>>()});
        let reply = storage::read_raw(h, &self.session, &self.space.id, &body)
            .await
            .ok_bytes();
        let values = storage::decode_reads(&reply);
        assert_eq!(values.len(), file.chunks.len());
        for ((id, bytes), (expected, data)) in values.iter().zip(
            file.chunks
                .iter()
                .zip(file.data.chunks_exact(file.data.len() / file.chunks.len())),
        ) {
            assert_eq!(id, expected);
            assert!(bytes.as_slice() == data, "wrong object response");
        }
    }
}

#[derive(Clone, Copy)]
enum Work {
    Read,
    Append,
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
    let nodes = Arc::new(start(&backend, replicas).await);
    let database = &nodes[0].srv.server().state().cfg.database;
    let pool = (backend != "sqlite").then_some(database.pool_size);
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
                let work = match label {
                    "read" => Work::Read,
                    "append" => Work::Append,
                    "upload" => Work::Upload,
                    "download" => Work::Download,
                    _ => panic!("unknown workload"),
                };
                if matches!(work, Work::Download) {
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
                                .postgres()
                                .map(|pg| pg.activity())
                        })
                        .collect::<Vec<_>>()
                };
                let before = metrics();
                let start = Instant::now();
                let end = start + Duration::from_secs(seconds);
                let mut jobs = Vec::new();
                for (i, mut user) in users.drain(..clients).enumerate() {
                    let nodes = nodes.clone();
                    jobs.push(tokio::spawn(async move {
                        let mut times = Vec::new();
                        loop {
                            let h = &nodes[(i + times.len()) % nodes.len()];
                            let t = Instant::now();
                            match work {
                                Work::Read => user.read(h).await,
                                Work::Append => user.append(h).await,
                                Work::Upload => user.upload(h, bytes, chunks).await,
                                Work::Download => user.download(h).await,
                            }
                            times.push(t.elapsed().as_micros() as u64);
                            if Instant::now() >= end {
                                break;
                            }
                        }
                        (user, times)
                    }));
                }
                let mut samples = Vec::new();
                for job in jobs {
                    let (user, times) = job.await.unwrap();
                    samples.extend(times);
                    users.push(user);
                }
                let duration = start.elapsed().as_secs_f64();
                samples.sort_unstable();
                let count = samples.len();
                let at = |p: usize| samples[count * p / 100] as f64 / 1000.;
                let body = if matches!(work, Work::Upload | Work::Download) {
                    bytes * chunks
                } else {
                    0
                };
                let summary = json!({
                    "backend":backend,"replicas":replicas,"clients":clients,
                    "pool_per_replica":pool,"requested_partitions":partitions,
                    "trial":trial,"work":label,"n":count,"seconds":duration,
                    "ops_per_sec":count as f64/duration,"data_bytes_per_op":body,"chunks_per_file":chunks,
                    "median_ms":at(50),"p95_ms":at(95),"p99_ms":at(99),
                    "database":{"before":before,"after":metrics()}
                });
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
