//! The peer is a separate OS process, including its own DB network thread.
//! The test controller owns both namespaces and kills the peer without
//! calling its graceful-shutdown path before it takes the backup.
use super::*;
use fsync_server::{
    AppState, StoreError, Table,
    ratelimit::Rate,
    store::{FoundationStore, WriteRetry},
};
use std::{fs, net::SocketAddr, path::Path};

const LIMIT: &str = "backup-test:consumed";
const ONCE: Rate = Rate::new(1. / 86_400., 1.);
const UNPUBLISHED: &[u8] = b"drill/unpublished";

fn root() -> PathBuf {
    PathBuf::from(std::env::var_os("FSYNC_TEST_FAILOVER_DIR").unwrap())
}

fn address() -> SocketAddr {
    let addr: SocketAddr = std::env::var("FSYNC_TEST_RESTART_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    assert!(addr.ip().is_loopback());
    addr
}

fn mark(name: &str) {
    fs::write(root().join(name), b"ready").unwrap();
}

async fn until(what: &str, seconds: u64, done: impl Fn() -> bool) {
    timeout(Duration::from_secs(seconds), async {
        while !done() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn replicated(state: &AppState) -> usize {
    state.replicas().unwrap().len()
}

// Force a real publication conflict after staging the body. There should
// be an orphan to reclaim in the restored database, but no visible head.
fn orphan(state: &AppState) {
    let db = &state.meta;
    let result = db.write_attempt(&mut WriteRetry::default(), &mut |tx| {
        tx.get(Table::Host, b"drill/conflict")?;
        db.write(&mut |other| other.put(Table::Host, b"drill/conflict", b"other"))?;
        // Exceed the 8,000,000-byte in-transaction body budget so the
        // generation survives the rejected parent. Keep the complete test
        // keyspace below the native transaction cap for the raw import.
        tx.put(Table::Host, UNPUBLISHED, &vec![1; 8 * 1024 * 1024])
    });
    assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "started as an isolated API process by the FoundationDB drill"]
async fn source_replica() {
    let mut opts = options();
    opts.config.as_mut().unwrap().foundationdb.live_addr = Some(address());
    let h = H::start_with(opts).await;
    wait_for_api(&h).await;
    let state = h.srv.server().state();
    assert!(state.worker_leader());
    fs::write(root().join("peer-url"), h.srv.origin()).unwrap();
    mark("peer-ready");
    until("return from suspension", 120, || {
        root().join("resume").exists()
    })
    .await;
    until("re-admission as follower", 45, || {
        state.serving() && !state.worker_leader()
    })
    .await;
    mark("peer-back");
    until("local API drain", 60, || {
        root().join("local-stopped").exists()
    })
    .await;
    until("peer leader", 15, || state.worker_leader()).await;
    assert_eq!(replicated(state), 1);
    state.limits().check(LIMIT, ONCE).await.unwrap();
    orphan(state);
    mark("quiesced");
    std::future::pending::<()>().await;
}

async fn read_from_peer(path: &Path, h: &mut H, users: &[User]) {
    let url = fs::read_to_string(path.join("peer-url")).unwrap();
    let port = url
        .strip_prefix("http://127.0.0.1:")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let own = std::mem::replace(&mut h.srv.url, format!("http://127.0.0.1:{port}"));
    for user in users {
        user.read(h).await;
        user.download(h).await;
    }
    h.srv.url = own;
}

// A native restore advances the database version. A raw KV import need
// not. Copy all actual rows of the small, stopped test installation into
// a third, empty cluster with its own lower clock. Never clear the target.
async fn verify_import_fence(cfg: &fsync_server::store::FoundationConfig) {
    use foundationdb::{Database, RangeOption};
    let mut other = cfg.clone();
    other.cluster_file = Some(std::env::var_os("FSYNC_TEST_FDB_IMPORT").unwrap().into());
    let db = |c: &fsync_server::store::FoundationConfig| {
        Database::from_path(c.cluster_file.as_ref().unwrap().to_str().unwrap()).unwrap()
    };
    let from = db(cfg);
    let into = db(&other);
    let src = from.create_trx().unwrap();
    let dst = into.create_trx().unwrap();
    assert!(dst.get_read_version().await.unwrap() < src.get_read_version().await.unwrap());
    let empty = RangeOption {
        limit: Some(1),
        ..RangeOption::from((Vec::new(), vec![0xff]))
    };
    assert!(dst.get_range(&empty, 1, false).await.unwrap().is_empty());
    let mut lo = b"\x02sy".to_vec();
    lo.extend(hex::decode(cfg.prefix.as_deref().unwrap()).unwrap());
    let mut hi = lo.clone();
    hi.push(0xff);
    let mut range = RangeOption::from((lo, hi));
    let mut iteration = 1;
    loop {
        let rows = src.get_range(&range, iteration, true).await.unwrap();
        for row in rows.iter() {
            dst.set(row.key(), row.value());
        }
        let Some(next) = range.next_range(&rows) else {
            break;
        };
        range = next;
        iteration += 1;
    }
    dst.commit().await.unwrap();
    assert!(matches!(FoundationStore::open(&other),
        Err(StoreError::Backend(m)) if m.contains("behind the source")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "use scripts/test-foundationdb-failover.py"]
async fn restore_foundationdb_and_objects() {
    let path = root();
    let mut opts = options();
    let mut original = H::start_with(opts.clone()).await;
    wait_for_api(&original).await;
    assert!(!original.srv.server().state().worker_leader());
    let mut users = Vec::new();
    for _ in 0..4 {
        let mut user = User::create(&original).await;
        user.upload(&original, 524_288, 5).await;
        users.push(user);
    }
    read_from_peer(&path, &mut original, &users).await;
    mark("pause-peer");
    until("independent leader election", 35, || {
        original.srv.server().state().worker_leader()
    })
    .await;
    assert_eq!(replicated(original.srv.server().state()), 1);
    for user in &mut users {
        user.append(&original).await;
    }
    mark("survived");
    until("peer to reconnect", 60, || path.join("peer-back").exists()).await;
    read_from_peer(&path, &mut original, &users).await;
    original.srv.shutdown().await;
    mark("local-stopped");

    // The other process still holds the leadership ticket when killed.
    until("source crash", 90, || path.join("crashed").exists()).await;
    let cfg = opts.config.as_mut().unwrap();
    verify_import_fence(&cfg.foundationdb).await;
    mark("rejected");
    cfg.foundationdb.cluster_file =
        Some(std::env::var_os("FSYNC_TEST_FDB_RESTORE").unwrap().into());
    cfg.s3.as_mut().unwrap().prefix = std::env::var("FSYNC_TEST_S3_RESTORE_PREFIX").unwrap();
    cfg.foundationdb.live_addr = Some(address());
    until("native restore", 360, || path.join("restored").exists()).await;

    let start = Instant::now();
    let reopened = H::start_with(opts.clone()).await;
    wait_for_api(&reopened).await;
    let rejoin = start.elapsed();
    let state = reopened.srv.server().state();
    assert!(state.worker_leader());
    assert_eq!(replicated(state), 1);
    assert_eq!(
        *state.limits().check(LIMIT, ONCE).await.unwrap_err().code(),
        fsync_proto::ErrorCode::RateLimited
    );
    state
        .limits()
        .check("backup-test:fresh", ONCE)
        .await
        .unwrap();
    state
        .meta
        .read(&mut |tx| {
            assert!(tx.get(Table::Host, UNPUBLISHED)?.is_none());
            Ok(())
        })
        .unwrap();
    opts.config.as_mut().unwrap().foundationdb.live_addr = None;
    let second = H::start_with(opts).await;
    wait_for_api(&second).await;
    let peer = second.srv.server().state();
    assert!(state.worker_leader() && !peer.worker_leader());
    for mut user in users {
        user.read(&reopened).await;
        user.download(&second).await;
        user.upload(&reopened, 262_144, 2).await;
        user.download(&second).await;
    }
    let reclaimed = || {
        [state, peer]
            .into_iter()
            .map(|s| {
                s.meta
                    .cluster_store()
                    .unwrap()
                    .activity()
                    .reclaimed_generations
            })
            .sum::<u64>()
    };
    until("orphan reaper after restore", 90, || reclaimed() > 0).await;
    fs::write(
        path.join("restore.json"),
        json!({
            "restored_users":4, "restored_files":4, "new_files":4,
            "verified_payload_bytes":4 * (524_288 * 5 + 262_144 * 2),
            "stale_leader_replaced_ms":rejoin.as_millis(),
            "worker_leaders":1, "reclaimed_generations":reclaimed(),
            "restored_budget":true,"regression_rejected":true
        })
        .to_string(),
    )
    .unwrap();
}
