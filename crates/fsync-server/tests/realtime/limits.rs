//! Limits shared by all connections of a process: a group of clients that do not read must
//! not take the memory, or the service, of the others.

use std::sync::Arc;
use std::time::Instant;

use super::*;
use fsync_server::config::RealtimeConfig;
use fsync_server::http::realtime::RealtimeActivity;
use fsync_server::{Config, testing::TestOptions};
use futures_util::FutureExt;
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const MIB: usize = 1 << 20;

async fn start(realtime: RealtimeConfig) -> H {
    let config = Config {
        realtime,
        ..Config::default()
    };
    H::start_with(TestOptions {
        config: Some(config),
        ..TestOptions::default()
    })
    .await
}

fn activity(h: &H) -> RealtimeActivity {
    h.srv.server().state().realtime.activity()
}

async fn until(h: &H, what: &str, done: impl Fn(RealtimeActivity) -> bool) {
    let start = Instant::now();
    while !done(activity(h)) {
        let seen = activity(h);
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{what}: {seen:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A client with the smallest buffers there are, to keep it out of measurements.
async fn open_small(h: &H) -> Option<Ws> {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let addr = h.srv.url.strip_prefix("http://").unwrap().parse().unwrap();
    let tcp = MaybeTlsStream::Plain(socket.connect(addr).await.ok()?);
    let url = h.srv.url.replace("http://", "ws://") + "/v1/realtime";
    let mut req = url.into_client_request().unwrap();
    let protocol = "fsync.v1".parse().unwrap();
    req.headers_mut().insert("sec-websocket-protocol", protocol);
    let config = WebSocketConfig::default().read_buffer_size(1024);
    let ws = tokio_tungstenite::client_async_with_config(req, tcp, Some(config)).await;
    Some(Ws { s: ws.ok()?.0 })
}

async fn commit_len(h: &H, s: &Sess, sp: &mut Sp, a: &Acct, len: usize) {
    let batch = sp.batch(a, vec![big_tree_op(1, sp.cur_epoch(), len)]);
    let url = format!("/v1/spaces/{}/log", sp.hex());
    h.scbor(s, &url, batch.clone()).await.ok();
    sp.committed(&batch);
}

async fn next_seq(w: &mut Ws) -> u64 {
    match w.recv().await.frame {
        Frame::Batches(b) => b.records.last().unwrap().seq,
        f => panic!("unexpected {}", f.type_str()),
    }
}

/// Connections count from their upgrade, before they authenticate. Over the limit an
/// upgrade is refused with a time to retry.
#[tokio::test]
async fn upgrades_over_the_limit_are_refused() {
    let h = start(RealtimeConfig {
        max_connections: 2,
        ..RealtimeConfig::default()
    })
    .await;
    let (_a, s) = person(&h, "alice@example.org").await;
    let pending = Ws::open(&h).await;
    let mut w = Ws::login(&h, &s).await;
    let url = h.srv.url.replace("http://", "ws://") + "/v1/realtime";
    let mut req = url.into_client_request().unwrap();
    let protocol = "fsync.v1".parse().unwrap();
    req.headers_mut().insert("sec-websocket-protocol", protocol);
    match tokio_tungstenite::connect_async(req).await.unwrap_err() {
        tokio_tungstenite::tungstenite::Error::Http(r) => {
            assert_eq!(r.status().as_u16(), 503);
            assert_eq!(r.headers()["retry-after"], "10");
            let body = String::from_utf8(r.into_body().unwrap()).unwrap();
            assert!(body.contains("\"unavailable\""), "{body}");
        }
        e => panic!("unexpected {e}"),
    }
    // An invalid request takes no slot and is not counted.
    h.get("/v1/realtime").await.expect(400, "invalid_request");
    w.send(7, Frame::Ping).await;
    assert_eq!(w.recv().await.frame.type_str(), "PONG");
    let seen = activity(&h);
    assert_eq!((seen.connections, seen.connections_limit), (2, 2));
    assert_eq!((seen.connections_peak, seen.connections_rejected), (2, 1));
    drop(pending);
    until(&h, "released", |a| a.connections == 1).await;
    Ws::login(&h, &s).await;
}

/// Subscriptions are limited over all connections. A request that does not fit ends its
/// connection, so the client retries, and leaves the others alone.
#[tokio::test]
async fn subscriptions_over_the_limit_end_their_connection() {
    let h = start(RealtimeConfig {
        max_subscriptions: 10_000,
        ..RealtimeConfig::default()
    })
    .await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let mut kept = Ws::login(&h, &s).await;
    // Resubscribing replaces the subscription, and its slot.
    for id in 3..6 {
        assert!(is_ack(&kept.subscribe(id, &sp, 0, 1).await, id));
    }
    assert_eq!(activity(&h).subscriptions, 1);
    let one = SubscribeSpace {
        space_id: SpaceId(sp.id),
        seq: 0,
        keyring_n: 1,
    };
    // As many as fit in one message, for the same space: each takes a slot meanwhile.
    let mut others = Vec::new();
    for _ in 0..12 {
        let mut w = Ws::login(&h, &s).await;
        let spaces = vec![one; 1000];
        w.send(3, Frame::Subscribe(Subscribe { spaces })).await;
        others.push(w);
    }
    let mut refused = 0;
    for w in &mut others {
        match w.next(Duration::from_secs(20)).await.unwrap() {
            Got::Msg(m) => assert!(is_ack(&m, 3)),
            Got::Closed(code) => {
                assert_eq!(code, Some(1001));
                refused += 1;
            }
        }
    }
    assert_eq!(activity(&h).connections_shed, refused);
    commit(&h, &s, &mut sp, &a, 1).await;
    assert_eq!(next_seq(&mut kept).await, 1);
    drop((kept, others));
    until(&h, "released", |a| a.subscriptions == 0).await;
}

/// The largest messages are accepted, charged while they arrive and released before the
/// reply, whether they are valid or not.
#[tokio::test]
async fn large_messages_are_charged_and_released() {
    let h = start(RealtimeConfig {
        max_connections: 1024,
        queue_bytes: 64 << 20,
        ..RealtimeConfig::default()
    })
    .await;
    let (_a, s) = person(&h, "alice@example.org").await;
    let mut w = Ws::login(&h, &s).await;
    // A byte string as the body: not a KEYRING_APPEND.
    let mut body = vec![0x5a, 0x02, 0x00, 0x00, 0x00];
    body.resize(body.len() + (32 << 20), 0);
    for id in 5..8 {
        let m = fsync_proto::realtime::message_bytes("KEYRING_APPEND", id, &body);
        w.raw(m).await;
        let m = w.recv().await;
        assert_eq!((m.id, reject_code(&m).as_str()), (id, "invalid_request"));
    }
    let seen = activity(&h);
    assert!(seen.queue_bytes_peak >= 20 * MIB, "{seen:?}");
    until(&h, "released", |a| a.queue_bytes == 0).await;
}

/// Many clients that never read hold no more than the configured bytes, and others still
/// get small messages at once and large ones after a short wait.
#[tokio::test(flavor = "multi_thread")]
async fn stalled_clients_do_not_starve_others() {
    let h = start(RealtimeConfig {
        max_connections: 256,
        queue_bytes: 64 << 20,
        ..RealtimeConfig::default()
    })
    .await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut noisy = create(&h, &a, &s, &[]).await;
    let mut calm = create(&h, &a, &s, &[]).await;
    for _ in 0..12 {
        commit_len(&h, &s, &mut noisy, &a, 900 << 10).await;
    }
    let mut healthy = Ws::login(&h, &s).await;
    assert!(is_ack(&healthy.subscribe(3, &calm, 0, 1).await, 3));
    let mut stalled = Vec::new();
    for _ in 0..100 {
        let mut w = open_small(&h).await.unwrap();
        w.handshake(&s, 1).await;
        // The reply is not read either.
        let spaces = vec![SubscribeSpace {
            space_id: SpaceId(noisy.id),
            seq: 0,
            keyring_n: 1,
        }];
        w.send(3, Frame::Subscribe(Subscribe { spaces })).await;
        stalled.push(w);
    }
    until(&h, "exhausted", |a| a.queue_waiting > 0).await;
    let mut slowest = Duration::ZERO;
    for seq in 1..=20 {
        commit(&h, &s, &mut calm, &a, 1).await;
        let start = Instant::now();
        assert_eq!(next_seq(&mut healthy).await, seq);
        slowest = slowest.max(start.elapsed());
    }
    assert!(slowest < Duration::from_secs(1), "{slowest:?}");
    commit_len(&h, &s, &mut calm, &a, 900 << 10).await;
    let large = healthy.next(Duration::from_secs(20)).await;
    assert!(matches!(large, Some(Got::Msg(_))));
    let seen = activity(&h);
    assert!(seen.connections_shed > 0);
    assert!(seen.queue_bytes_peak <= seen.queue_bytes_limit, "{seen:?}");
    drop((stalled, healthy));
    until(&h, "released", |a| {
        (a.connections, a.queue_bytes, a.subscriptions) == (0, 0, 0)
    })
    .await;
}

fn status_mib(field: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with(field)).unwrap();
    let kib: f64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kib / 1024.0
}

/// Memory of all TCP sockets of this machine.
fn tcp_mib() -> f64 {
    let stat = std::fs::read_to_string("/proc/net/sockstat").unwrap();
    let line = stat.lines().find(|l| l.starts_with("TCP:")).unwrap();
    let pages: f64 = line.split_whitespace().last().unwrap().parse().unwrap();
    pages * 4096.0 / MIB as f64
}

fn setting(name: &str, default: usize) -> usize {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

fn limits_from_env() -> RealtimeConfig {
    let mut config = RealtimeConfig::default();
    config.apply_env(|k| std::env::var(k).ok()).unwrap();
    config
}

/// Memory of open connections that are idle, then after each received a large backlog. Run
/// alone, with enough file descriptors for both ends: `cargo test --release -p fsync-server
/// --test realtime idle_connections_memory -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "memory benchmark"]
async fn idle_connections_memory() {
    let n = setting("RT_BENCH_CONNECTIONS", 2000);
    let spaces = setting("RT_BENCH_SPACES", 1);
    let h = start(limits_from_env()).await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    for _ in 0..4 {
        commit_len(&h, &s, &mut sp, &a, 900 << 10).await;
    }
    let mut all = vec![SpaceId(sp.id)];
    for _ in 1..spaces {
        all.push(SpaceId(
            storage_util::seed_space(&h, &a, storage_util::NS).await,
        ));
    }
    let (rss, tcp) = (status_mib("VmRSS:"), tcp_mib());
    let mut open = Vec::new();
    for _ in 0..n {
        let mut w = open_small(&h).await.expect("refused");
        w.handshake(&s, 1).await;
        open.push(w);
    }
    let report = |what: &str| {
        let used = status_mib("VmRSS:") - rss;
        println!(
            "IDLE {what} connections={n} spaces={spaces} rss_mib={used:.0} \
             per_connection_kib={:.0} tcp_mib={:.0}",
            used * 1024.0 / n as f64,
            tcp_mib() - tcp
        );
    };
    report("connected");
    for w in &mut open {
        let spaces = all.iter().map(|id| SubscribeSpace {
            space_id: *id,
            seq: if *id == all[0] { 4 } else { 0 },
            keyring_n: 1,
        });
        let spaces = spaces.collect();
        w.send(3, Frame::Subscribe(Subscribe { spaces })).await;
        assert!(is_ack(&w.recv().await, 3));
    }
    report("subscribed");
    for w in &mut open {
        assert!(is_ack(&w.subscribe(4, &sp, 0, 1).await, 4));
        while next_seq(w).await < 4 {}
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    report("after_backlog");
    println!("{:?}", activity(&h));
}

/// Clients that read, while a crowd that does not keeps asking for a large backlog. The
/// crowd reconnects after `RT_BENCH_HOLD` seconds. Run like [`idle_connections_memory`].
#[tokio::test(flavor = "multi_thread")]
#[ignore = "overload benchmark"]
async fn overload() {
    let crowd = setting("RT_BENCH_STALLED", 1900);
    let seconds = setting("RT_BENCH_SECONDS", 30);
    let hold = Duration::from_secs(setting("RT_BENCH_HOLD", 8) as u64);
    let h = Arc::new(start(limits_from_env()).await);
    let (a, s) = person(&h, "alice@example.org").await;
    let s = Arc::new(s);
    let mut noisy = create(&h, &a, &s, &[]).await;
    for _ in 0..24 {
        commit_len(&h, &s, &mut noisy, &a, 900 << 10).await;
    }
    let mut calm = create(&h, &a, &s, &[]).await;
    let mut readers = Vec::new();
    for _ in 0..20 {
        let mut w = Ws::login(&h, &s).await;
        assert!(is_ack(&w.subscribe(3, &calm, 0, 1).await, 3));
        readers.push(w);
    }
    let (rss, tcp) = (status_mib("VmRSS:"), tcp_mib());
    let noisy = SpaceId(noisy.id);
    let stalled: Vec<_> = (0..crowd)
        .map(|i| {
            let (h, s) = (h.clone(), s.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(i as u64)).await;
                loop {
                    if let Some(mut w) = open_small(&h).await {
                        // Too busy to answer in time: try again.
                        let shake = std::panic::AssertUnwindSafe(w.handshake(&s, 1));
                        if shake.catch_unwind().await.is_err() {
                            continue;
                        }
                        let spaces = vec![SubscribeSpace {
                            space_id: noisy,
                            seq: 0,
                            keyring_n: 1,
                        }];
                        w.send(3, Frame::Subscribe(Subscribe { spaces })).await;
                        tokio::time::sleep(hold).await;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
        })
        .collect();
    let peaks = tokio::spawn(async move {
        let (mut most, mut most_tcp) = (0f64, 0f64);
        for _ in 0..seconds * 20 {
            most = most.max(status_mib("VmRSS:"));
            most_tcp = most_tcp.max(tcp_mib());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        (most - rss, most_tcp - tcp)
    });
    let start = Instant::now();
    let mut seq = 0;
    let mut seen: [Vec<f64>; 4] = Default::default();
    while start.elapsed().as_secs() < seconds as u64 {
        for (kind, len) in [1 << 10, 64 << 10, 900 << 10].into_iter().enumerate() {
            let sent = Instant::now();
            commit_len(&h, &s, &mut calm, &a, len).await;
            seen[3].push(sent.elapsed().as_secs_f64() * 1000.0);
            seq += 1;
            let sent = Instant::now();
            let reads = readers.iter_mut().map(|w| async move {
                let m = w.next(Duration::from_secs(60)).await.expect("starved");
                let Got::Msg(m) = m else {
                    panic!("a reader was disconnected")
                };
                match m.frame {
                    Frame::Batches(b) => assert_eq!(b.records.last().unwrap().seq, seq),
                    Frame::Ping => {
                        let m = w.next(Duration::from_secs(60)).await.expect("starved");
                        assert!(matches!(m, Got::Msg(_)), "a reader was disconnected");
                    }
                    f => panic!("unexpected {}", f.type_str()),
                }
                sent.elapsed().as_secs_f64() * 1000.0
            });
            seen[kind].extend(futures_util::future::join_all(reads).await);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for (name, times) in ["1KiB", "64KiB", "900KiB", "commit"]
        .into_iter()
        .zip(&mut seen)
    {
        times.sort_by(f64::total_cmp);
        let at = |q: f64| times[((times.len() - 1) as f64 * q) as usize];
        println!(
            "OVERLOAD {name} samples={} p50_ms={:.1} p99_ms={:.1} max_ms={:.1}",
            times.len(),
            at(0.5),
            at(0.99),
            at(1.0)
        );
    }
    let (rss, tcp) = peaks.await.unwrap();
    println!("OVERLOAD stalled={crowd} rss_peak_mib={rss:.0} tcp_peak_mib={tcp:.0}");
    println!("{:?}", activity(&h));
    for t in stalled {
        t.abort();
    }
}
