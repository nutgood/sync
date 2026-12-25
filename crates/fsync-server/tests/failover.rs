//! Orchestrated by scripts/test-{postgres,foundationdb}-failover.py on
//! isolated databases. Clients retain every acknowledged batch in memory
//! independently of the tested store and verify it on a fresh API.

mod common;
#[path = "failover/files.rs"]
mod files;
#[path = "support/load.rs"]
mod load;
mod storage_util;
mod support;

use common::H;
use fsync_proto::{api::LogAppendResponse, log::split_log_record};
use fsync_server::testing::TestOptions;
use load::User;
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

const WRITERS: usize = 8;
const AFTER: usize = 30;

fn options() -> TestOptions {
    let mut opts = H::cluster_options();
    opts.start_workers = true;
    opts.rate_limits = true;
    let cfg = opts.config.as_mut().unwrap();
    cfg.rate_limit.per_account_rps = 10_000;
    cfg.rate_limit.per_account_burst = 10_000;
    cfg.rate_limit.per_ip_rps = 20_000;
    cfg.rate_limit.per_ip_burst = 20_000;
    if cfg.database.enabled() {
        cfg.database.partitions = std::env::var("FSYNC_TEST_DATABASE_PARTITIONS")
            .ok()
            .map(|v| v.parse().unwrap());
    }
    opts
}

#[derive(Default)]
struct TestState {
    acks: AtomicUsize,
    per_api: [AtomicUsize; 2],
    recovered: AtomicBool,
}

struct History {
    user: User,
    initial: u64,
    entries: Vec<Vec<u8>>,
    failures: BTreeMap<u16, usize>,
    longest_gap: Duration,
    ack_times: Vec<Instant>,
}

impl History {
    async fn record(
        mut user: User,
        number: usize,
        peers: Arc<[H; 2]>,
        state: Arc<TestState>,
    ) -> Self {
        let path = format!("/v1/spaces/{}/log", user.space.hex());
        let initial = user.space.seq;
        let mut entries = Vec::new();
        let mut failures = BTreeMap::new();
        let mut turn = number;
        let mut last = Instant::now();
        let mut longest_gap = Duration::ZERO;
        let mut ack_times = Vec::new();
        let mut after = 0;
        while after < AFTER {
            let op = support::tree_op(1, user.space.cur_epoch());
            let bytes = user.space.batch(&user.account, vec![op]);
            // Resolve a missed reply by replaying precisely the same signed
            // batch (same device sequence), never by inventing a successor.
            let ack = loop {
                turn += 1;
                let h = &peers[turn % 2];
                let post = h.scbor(&user.session, &path, bytes.clone());
                let status = match timeout(Duration::from_secs(2), post).await {
                    Ok(r) if r.status == 200 => {
                        break serde_json::from_slice::<LogAppendResponse>(&r.body).unwrap();
                    }
                    Ok(r) => {
                        assert!(
                            matches!(r.status, 500 | 503),
                            "unexpected {} {}",
                            r.status,
                            r.code()
                        );
                        r.status
                    }
                    Err(_) => 0,
                };
                *failures.entry(status).or_default() += 1;
                sleep(Duration::from_millis(60)).await;
            };
            let now = Instant::now();
            longest_gap = longest_gap.max(now - last);
            last = now;
            ack_times.push(now);
            user.space.committed(&bytes);
            assert_eq!((ack.seq, ack.head.0), (user.space.seq, user.space.head));
            entries.push(bytes);
            state.per_api[turn % 2].fetch_add(1, SeqCst);
            state.acks.fetch_add(1, SeqCst);
            if state.recovered.load(SeqCst) {
                after += 1;
            }
        }
        Self {
            user,
            initial,
            entries,
            failures,
            longest_gap,
            ack_times,
        }
    }

    async fn verify(&mut self, h: &H) {
        let mut next = self.initial;
        while next < self.user.space.seq {
            let path = format!(
                "/v1/spaces/{}/log?after={next}&limit=512",
                self.user.space.hex()
            );
            let data = h.sget(&self.user.session, &path).await.ok_bytes();
            assert!(!data.is_empty(), "lost acknowledged log records");
            for record in support::split_seq(&data) {
                let (seq, _, batch) = split_log_record(&record).unwrap();
                assert_eq!(seq, next + 1);
                assert!(
                    batch == self.entries[(next - self.initial) as usize],
                    "changed log record at {seq}"
                );
                next = seq;
            }
        }
        assert_eq!(next, self.user.space.seq);
        self.user.last = self.entries.last().unwrap().clone();
        self.user.read(h).await;
        self.user.download(h).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "use scripts/test-{postgres,foundationdb}-failover.py with disposable storage"]
async fn promotion_preserves_acknowledged_writes() {
    timeout(Duration::from_secs(300), drill())
        .await
        .expect("promotion test timed out");
}

async fn wait_for_api(api: &H) {
    timeout(Duration::from_secs(15), async {
        while !api.srv.server().state().serving() {
            sleep(Duration::from_millis(10)).await;
        }
        api.get("/.well-known/fsync.json").await.ok();
    })
    .await
    .expect("API did not become ready");
}

fn longest_silence(start: Instant, end: Instant, acks: &[Instant]) -> Duration {
    let mut prev = start;
    let mut gap = Duration::ZERO;
    for &t in acks {
        if t >= start && t <= end {
            gap = gap.max(t - prev);
            prev = t;
        }
    }
    gap.max(end - prev)
}

#[test]
fn silence_counts_only_the_requested_window() {
    let base = Instant::now();
    let at = |ms| base + Duration::from_millis(ms);
    let gap = |acks: &[Instant]| longest_silence(at(1), at(10), acks).as_millis();
    assert_eq!(gap(&[]), 9);
    assert_eq!(gap(&[at(0), at(11)]), 9);
    assert_eq!(gap(&[at(2), at(3), at(12)]), 7);
    assert_eq!(gap(&[at(7), at(9)]), 6);
    assert_eq!(gap(&[at(0), at(2), at(9), at(10)]), 7);
}

async fn drill() {
    let root = PathBuf::from(
        std::env::var_os("FSYNC_TEST_FAILOVER_DIR").expect("use the promotion test script"),
    );
    let ready = root.join("writing");
    let promoted = root.join("promoted");
    assert!(!ready.exists() && !promoted.exists());
    let peers = Arc::new([
        H::start_with(options()).await,
        H::start_with(options()).await,
    ]);
    let state = Arc::new(TestState::default());
    let leader_count = || {
        peers
            .iter()
            .filter(|h| h.srv.server().state().worker_leader())
            .count()
    };
    for h in peers.iter() {
        wait_for_api(h).await;
    }
    assert_eq!(leader_count(), 1);
    let mut users = Vec::new();
    for i in 0..WRITERS {
        let mut user = User::create(&peers[i % 2]).await;
        user.upload(&peers[i % 2], 262_144, 4).await;
        user.download(&peers[(i + 1) % 2]).await;
        users.push(user);
    }
    let mut writers = Vec::new();
    for (i, user) in users.into_iter().enumerate() {
        writers.push(tokio::spawn(History::record(
            user,
            i,
            peers.clone(),
            state.clone(),
        )));
    }
    while state.acks.load(SeqCst) < 100 {
        sleep(Duration::from_millis(10)).await;
    }
    let ready_at = Instant::now();
    std::fs::write(&ready, b"ready").unwrap();
    let mut single_loss_end = None;
    let mut offline_after_log_loss = [false; 2];
    if std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE").is_some() {
        // Keep writing across one transaction-log process loss first.
        // Only the second stage takes the entire database offline.
        while !root.join("lost-one").exists() {
            sleep(Duration::from_millis(10)).await;
        }
        let start = state.acks.load(SeqCst);
        let mut continued = false;
        while !root.join("stopping").exists() {
            for (n, h) in peers.iter().enumerate() {
                offline_after_log_loss[n] |= !h.srv.server().state().serving();
            }
            let count = state.acks.load(SeqCst);
            if !continued && count >= start + 100 {
                single_loss_end = Some(Instant::now());
                std::fs::write(root.join("continued"), count.to_string()).unwrap();
                continued = true;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
    // The orchestrator waits for this signal before stopping all processes.
    // A delayed database repair must not be counted in the restart gap.
    let restart_begin = if single_loss_end.is_some() {
        let begin = Instant::now();
        std::fs::write(root.join("stop-armed"), b"ready").unwrap();
        begin
    } else {
        ready_at
    };
    let mut disconnected = [false; 2];
    let mut before = 0;
    let mut first_disconnect = None;
    let mut moved_at = None;
    let mut at_promotion = [None; 2];
    let mut early = [0usize; 2];
    loop {
        let mut all = true;
        let moved = promoted.exists();
        if moved {
            moved_at.get_or_insert_with(Instant::now);
        }
        for (n, h) in peers.iter().enumerate() {
            let serving = h.srv.server().state().serving();
            if moved && !disconnected[n] {
                let count = state.per_api[n].load(SeqCst);
                let start = *at_promotion[n].get_or_insert(count);
                early[n] = count - start;
            }
            disconnected[n] |= !serving;
            all &= serving;
        }
        if before == 0 && disconnected.iter().any(|v| *v) {
            before = state.acks.load(SeqCst);
            first_disconnect = Some(Instant::now());
        }
        if moved && disconnected == [true, true] && all && leader_count() == 1 {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    // Re-open storage and the paired prefix while both APIs are writing.
    let return_time = first_disconnect.unwrap().elapsed();
    let since_move = moved_at.unwrap().elapsed();
    let opening = Instant::now();
    let new = H::start_with(options()).await;
    wait_for_api(&new).await;
    let opening = opening.elapsed();
    state.recovered.store(true, SeqCst);
    let mut histories = Vec::new();
    for writer in writers {
        histories.push(writer.await.unwrap());
    }
    let mut statuses = BTreeMap::<u16, usize>::new();
    let mut longest = Duration::ZERO;
    for (i, history) in histories.iter_mut().enumerate() {
        for (&status, &count) in &history.failures {
            *statuses.entry(status).or_default() += count;
        }
        longest = longest.max(history.longest_gap);
        history.verify(&new).await;
        history.verify(&peers[i % 2]).await;
        history.user.upload(&new, 262_144, 4).await;
        history.user.download(&peers[(i + 1) % 2]).await;
    }
    let after = state.acks.load(SeqCst);
    assert!(before >= 100 && after >= before + WRITERS * AFTER);
    assert_eq!(
        leader_count() + usize::from(new.srv.server().state().worker_leader()),
        1
    );
    assert!(
        !statuses.is_empty(),
        "promotion did not interrupt any client"
    );
    let unfenced = early.iter().sum::<usize>();
    // Keep the single-process interruption separate from the deliberately
    // timed whole-database outage. Count silence at both window boundaries
    // even for a writer that did not receive any responses in the interval.
    let loss_gap_ms = single_loss_end.map(|end| {
        histories
            .iter()
            .map(|h| longest_silence(ready_at, end, &h.ack_times).as_millis())
            .max()
            .unwrap()
    });
    let restart_gap_ms = histories
        .iter()
        .map(|h| {
            longest_silence(restart_begin, *h.ack_times.last().unwrap(), &h.ack_times).as_millis()
        })
        .max()
        .unwrap();
    let result = json!({"acks_before_readmission":unfenced, "before_readmission_by_api":early,"clients":WRITERS, "acknowledged":after, "before_disconnect":before,
        "both_readmitted_ms":return_time.as_millis(),"new_replica_ms":opening.as_millis(),
        "after_restart_signal_ms":since_move.as_millis(), "offline_after_log_loss":offline_after_log_loss,
        "verified":histories.iter().map(|h|h.entries.len()).sum::<usize>(),
        "single_loss_ack_gap_ms":loss_gap_ms, "restart_ack_gap_ms":restart_gap_ms,
        "retries_by_status":statuses,"longest_ack_gap_ms":longest.as_millis(),
        "files_checked":WRITERS*2,"api_replicas":3,"worker_leaders":1});
    assert_eq!(
        histories.iter().map(|h| h.entries.len()).sum::<usize>(),
        after
    );
    println!("{result}");
    std::fs::write(root.join("result.json"), result.to_string()).unwrap();
    assert!(
        !statuses.contains_key(&500),
        "unexpected internal failures on connection loss"
    );
    assert_eq!(
        unfenced, 0,
        "writes on the new primary before the corresponding API rejoined"
    );
}

#[cfg(feature = "foundationdb")]
#[path = "failover/foundation.rs"]
mod foundation;
