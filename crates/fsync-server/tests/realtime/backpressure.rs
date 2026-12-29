//! Clients that read slowly or not at all: memory stays bounded, and what they miss is
//! recovered in order or by reconnecting (server.md S-11.5, S-11.6).

use std::time::Instant;

use super::*;
use fsync_server::hub::SpaceEvent;

const MIB: usize = 1 << 20;
/// Batches of [`BATCH`] bytes, together far more than the kernel and the server queue.
const COUNT: u64 = 48;
const BATCH: usize = 900 << 10;

async fn commit_big(h: &H, s: &Sess, sp: &mut Sp, a: &Acct) {
    let batch = sp.batch(a, vec![big_tree_op(1, sp.cur_epoch(), BATCH)]);
    let url = format!("/v1/spaces/{}/log", sp.hex());
    h.scbor(s, &url, batch.clone()).await.ok();
    sp.committed(&batch);
}

/// Reads batches from `after` up to `last`, which must arrive in order without a gap.
/// Returns the number of `LIVE` frames in between.
async fn read_batches(w: &mut Ws, mut after: u64, last: u64) -> usize {
    let mut live = 0;
    while after < last {
        match w.recv().await.frame {
            Frame::Batches(b) => {
                for r in b.records {
                    assert_eq!(r.seq, after + 1);
                    after = r.seq;
                }
            }
            Frame::Live(_) => live += 1,
            f => panic!("unexpected {}", f.type_str()),
        }
    }
    assert_eq!(after, last);
    live
}

fn live(sp: &Sp, device: [u8; 16], len: usize) -> Vec<u8> {
    let frame = Live {
        ct: CBytes(vec![7; len]),
        mac: [1; 32],
        seq: 0,
        head: Head([0; 32]),
        epoch: 0,
        counter: 1,
        space_id: SpaceId(sp.id),
        device_id: DeviceId(device),
    };
    fsync_proto::realtime::message_bytes("LIVE", 0, &frame.to_cbor())
}

/// A client that stops reading loses `LIVE` frames only, does not delay another client,
/// and gets live pushes again once it caught up. One that reconnects half way resumes.
#[tokio::test(flavor = "multi_thread")]
async fn slow_reader_catches_up_in_order() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let mut slow = Ws::login(&h, &s).await;
    let mut leaver = Ws::login(&h, &s).await;
    let mut fast = Ws::login(&h, &s).await;
    for w in [&mut slow, &mut leaver, &mut fast] {
        assert!(is_ack(&w.subscribe(3, &sp, 0, 1).await, 3));
    }
    let hub = h.srv.server().state().hub.clone();
    let frame = bytes::Bytes::from(live(&sp, a.dev.id, 60_000));
    let mut sent = 0;
    for seq in 1..=COUNT {
        commit_big(&h, &s, &mut sp, &a).await;
        read_batches(&mut fast, seq - 1, seq).await;
        for _ in 0..8 {
            let frame = frame.clone();
            hub.publish_space(sp.id, SpaceEvent::Live { from: 0, frame });
            sent += 1;
            assert!(matches!(fast.recv().await.frame, Frame::Live(_)));
        }
    }
    let got = read_batches(&mut slow, 0, COUNT).await;
    assert!(got < sent, "{got} of {sent} LIVE frames were queued");
    commit(&h, &s, &mut sp, &a, 2).await;
    read_batches(&mut slow, COUNT, COUNT + 1).await;

    read_batches(&mut leaver, 0, 1).await;
    drop(leaver);
    let mut again = Ws::login(&h, &s).await;
    assert!(is_ack(&again.subscribe(3, &sp, 1, 1).await, 3));
    read_batches(&mut again, 1, COUNT + 1).await;
}

/// Ending the session closes a stalled connection at once and drops what is queued for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_connection_ends_with_its_session() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let writer = h.session(&a).await;
    let mut sp = create(&h, &a, &writer, &[]).await;
    let mut w = Ws::login(&h, &s).await;
    assert!(is_ack(&w.subscribe(3, &sp, 0, 1).await, 3));
    for _ in 0..COUNT {
        commit_big(&h, &writer, &mut sp, &a).await;
    }
    let hub = h.srv.server().state().hub.clone();
    assert_eq!(hub.connection_count(), 1);
    let url = "/v1/sessions/current";
    let r = h.sreq(&s, Method::DELETE, url, Vec::new(), None).await;
    assert_eq!(r.status, 204);
    let start = Instant::now();
    while hub.connection_count() != 0 {
        assert!(start.elapsed() < Duration::from_secs(3), "still registered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut seen = 0;
    let code = loop {
        match w.next(Duration::from_secs(5)).await.expect("not closed") {
            Got::Closed(code) => break code,
            Got::Msg(m) => match m.frame {
                Frame::Batches(b) => seen += b.records.len() as u64,
                f => panic!("unexpected {}", f.type_str()),
            },
        }
    };
    assert_eq!(code, Some(4401));
    assert!(seen < COUNT, "everything was sent after the revocation");
}

/// A removal behind a full queue reaches the client: as its KEYRING entry, or by a close
/// that makes it reconnect and be refused. Later batches never do.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reader_learns_of_its_removal() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let mut w = Ws::login(&h, &bs).await;
    assert!(is_ack(&w.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    for _ in 0..COUNT {
        commit_big(&h, &s, &mut sp, &a).await;
    }
    let rm = sp.remove_member(MemberId(b.id), &a);
    let epoch = sp.epoch(&a, true);
    let batch = sp.batch(&a, vec![tree_op(1, sp.cur_epoch())]);
    let body = keyring_append(vec![rm, epoch], vec![batch], vec![], None);
    h.scbor(&s, "/v1/keyring", body).await.ok();
    let mut last = 0;
    loop {
        match w.next(Duration::from_secs(5)).await.expect("not told") {
            Got::Closed(code) => break assert_eq!(code, Some(1001)),
            Got::Msg(m) => match m.frame {
                Frame::Batches(b) => {
                    for r in b.records {
                        assert_eq!(r.seq, last + 1);
                        last = r.seq;
                    }
                }
                Frame::Keyring(k) => {
                    assert_eq!(k.entries.len(), 2);
                    break w.quiet(Duration::from_millis(400)).await;
                }
                f => panic!("unexpected {}", f.type_str()),
            },
        }
    }
    assert!(last <= COUNT, "a batch after the removal was sent");
    let mut again = Ws::login(&h, &bs).await;
    let m = again.subscribe(3, &sp, last, sp.len() - 3).await;
    assert_eq!(reject_code(&m), "not_member");
}

/// A machine's shortened expiry applies even when a slow client gets its entry from the
/// store, before the event.
#[tokio::test(flavor = "multi_thread")]
async fn catch_up_applies_a_machine_expiry() {
    let h = H::start().await;
    let (mut a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let m = h.create_machine(&mut a, &s).await;
    let now_s = (h.now_ms() / 1000) as u64;
    let mut rec = record(&m, Role::Writer, false);
    rec.expires = Some(now_s + 3600);
    let add = sp.add_member(rec.clone(), &a, None);
    let append = |entry| keyring_append(vec![entry], vec![], vec![], None);
    h.scbor(&s, "/v1/keyring", append(add)).await.ok();
    let ms = h.session_for(&m.id, &m.dev, None).await;
    let mut w = Ws::login(&h, &ms).await;
    assert!(is_ack(&w.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    for _ in 0..COUNT {
        commit_big(&h, &s, &mut sp, &a).await;
    }
    // Sending the backlog may itself take seconds on a busy runner.
    // Start the shorter lease here so the test controls when it expires.
    rec.expires = Some((h.now_ms() / 1000) as u64 + 60);
    let change = sp.change_member(rec, &a);
    h.scbor(&s, "/v1/keyring", append(change)).await.ok();
    let (mut last, mut entries) = (0, 0);
    while (last, entries) != (COUNT, 1) {
        match w.recv().await.frame {
            Frame::Batches(b) => last = b.records.last().unwrap().seq,
            Frame::Keyring(k) => entries += k.entries.len(),
            f => panic!("unexpected {}", f.type_str()),
        }
    }
    h.advance_secs(70);
    commit(&h, &s, &mut sp, &a, 1).await;
    w.quiet(Duration::from_millis(400)).await;
}

fn rss_mib() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    let kib: f64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kib / 1024.0
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

/// Memory held for connections that stopped reading. Run it alone:
/// `cargo test --release -p fsync-server --test realtime stalled_readers_memory --
/// --ignored --nocapture`, with `RT_BENCH_READERS` and `RT_BENCH_BATCHES` (900 KiB each).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "memory benchmark"]
async fn stalled_readers_memory() {
    let readers = setting("RT_BENCH_READERS", 32);
    let batches = setting("RT_BENCH_BATCHES", 100);
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    // Warm the write path up, so its memory is not attributed to the readers.
    for _ in 0..8 {
        commit_big(&h, &s, &mut sp, &a).await;
    }
    let mut stalled = Vec::new();
    for _ in 0..readers {
        let mut w = Ws::login(&h, &s).await;
        assert!(is_ack(&w.subscribe(3, &sp, 8, 1).await, 3));
        stalled.push(w);
    }
    let before = rss_mib();
    let mut peak = before;
    for _ in 0..batches {
        commit_big(&h, &s, &mut sp, &a).await;
        peak = peak.max(rss_mib());
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let held = rss_mib() - before;
    let start = Instant::now();
    let reads = stalled.into_iter().map(|mut w| async move {
        read_batches(&mut w, 8, 8 + batches).await;
        w
    });
    let open = futures_util::future::join_all(reads).await;
    println!(
        "STALLED readers={readers} pushed_mib={} held_mib={held:.0} per_reader_mib={:.1} \
         peak_mib={:.0} drained_s={:.2} after_drain_mib={:.0}",
        batches as usize * BATCH / MIB,
        held / readers as f64,
        peak - before,
        start.elapsed().as_secs_f64(),
        rss_mib() - before,
    );
    drop(open);
}

/// Throughput to a client that keeps up: events pushed straight from the hub, then a
/// backlog read from the store. Run it like [`stalled_readers_memory`].
#[tokio::test(flavor = "multi_thread")]
#[ignore = "throughput benchmark"]
async fn push_throughput() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let hub = h.srv.server().state().hub.clone();
    for (len, count) in [(200, 200_000u64), (16 << 10, 40_000), (BATCH, 2_000)] {
        let sp = create(&h, &a, &s, &[]).await;
        let mut w = Ws::login(&h, &s).await;
        assert!(is_ack(&w.subscribe(3, &sp, 0, 1).await, 3));
        let payload = bytes::Bytes::from(vec![0u8; len]);
        // Unread events stay well within every queue, as with a client that keeps up.
        let window = (2 * MIB / len).clamp(1, 512) as u64;
        let start = Instant::now();
        let (mut sent, mut got) = (0, 0);
        while got < count {
            while sent < count && sent - got < window {
                sent += 1;
                let records = vec![(sent, [0; 32], payload.clone())];
                hub.publish_space(sp.id, SpaceEvent::Batches { records });
            }
            // One message per event. Undecoded: the payload is not a batch.
            let m = tokio::time::timeout(Duration::from_secs(5), w.s.next()).await;
            assert!(m.unwrap().unwrap().unwrap().len() > len);
            got += 1;
        }
        let t = start.elapsed().as_secs_f64();
        println!(
            "LIVE_PUSH bytes={len} events_per_s={:.0} mib_per_s={:.0}",
            count as f64 / t,
            (count as usize * len / MIB) as f64 / t
        );
    }
    let mut sp = create(&h, &a, &s, &[]).await;
    let batches = setting("RT_BENCH_BATCHES", 300);
    for _ in 0..batches {
        commit_big(&h, &s, &mut sp, &a).await;
    }
    for round in 1..=3 {
        let mut w = Ws::login(&h, &s).await;
        let start = Instant::now();
        assert!(is_ack(&w.subscribe(3, &sp, 0, 1).await, 3));
        let mut bytes = 0;
        while bytes < batches as usize * BATCH {
            let m = tokio::time::timeout(Duration::from_secs(5), w.s.next()).await;
            bytes += m.unwrap().unwrap().unwrap().len();
        }
        let t = start.elapsed().as_secs_f64();
        println!(
            "BACKLOG round={round} mib={} mib_per_s={:.0}",
            bytes / MIB,
            (bytes / MIB) as f64 / t
        );
    }
}
