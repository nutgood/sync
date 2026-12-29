//! Requests that stall, repeat or disconnect: their use of shared capacity, of the rate
//! limits and of their idempotency claim (server.md S-7.2, S-7.10, S-7.12).

mod common;
mod support;

use std::time::Duration;

use common::*;
use fsync_server::testing::TestOptions;
use fsync_server::{ApiError, Config, Table, run_write, store::tables};
use reqwest::Method;
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const CBOR: &str = "content-type: application/cbor";

fn options(rate_limits: bool, idle_timeout_secs: u64) -> TestOptions {
    let mut config = Config::default();
    config.uploads.idle_timeout_secs = idle_timeout_secs;
    TestOptions {
        rate_limits,
        config: Some(config),
        ..Default::default()
    }
}

async fn person(h: &H, email: &str) -> (Acct, Sess) {
    let a = h.create_person(email).await;
    let s = h.session(&a).await;
    (a, s)
}

async fn create(h: &H, a: &Acct, s: &Sess) -> Sp {
    let (mut sp, genesis) = Sp::genesis(a, &[]);
    let epoch = sp.epoch(a, false);
    h.scbor(s, "/v1/spaces", space_create(&genesis, &epoch))
        .await
        .ok();
    sp
}

/// The status line's code, or `None` while there is no response within `wait`.
async fn status(conn: &mut TcpStream, wait: Duration) -> Option<u16> {
    let mut head = [0; 12];
    tokio::time::timeout(wait, conn.read_exact(&mut head))
        .await
        .ok()?
        .unwrap();
    std::str::from_utf8(&head[9..]).unwrap().parse().ok()
}

/// A session with a well-formed token that the server never issued.
async fn forged(h: &H, a: &Acct) -> Sess {
    let mut s = h.session(a).await;
    s.token = fsync_proto::json::b64_encode(&rand32());
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_tokens_cannot_take_every_commit_slot() {
    let h = H::start_with(options(false, 30)).await;
    let (a, s) = person(&h, "alice@example.org").await;
    let sp = create(&h, &a, &s).await;
    let target = format!("/v1/spaces/{}/commit", sp.hex());
    let fake = forged(&h, &a).await;
    let mut conns = tokio::task::JoinSet::new();
    for _ in 0..256 {
        let mut conn = h
            .raw_part(&fake, "POST", &target, &[0xa0; 100], CBOR, 1)
            .await;
        conns.spawn(async move { (status(&mut conn, Duration::from_secs(25)).await, conn) });
    }
    // Half of them wait for their body. The others are refused before it.
    let mut refused = Vec::new();
    while refused.len() < 128 {
        let (status, conn) = conns.join_next().await.unwrap().unwrap();
        assert_eq!(status, Some(401));
        refused.push(conn);
    }
    let r = h.scbor(&s, &target, vec![0xa0]).await;
    r.expect(400, "invalid_request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_commit_is_charged() {
    let h = H::start_with(options(true, 1)).await;
    let (a, s) = person(&h, "alice@example.org").await;
    let sp = create(&h, &a, &s).await;
    let target = format!("/v1/spaces/{}/commit", sp.hex());
    let fake = forged(&h, &a).await;
    let mut held = Vec::new();
    for _ in 0..100 {
        held.push(
            h.raw_part(&fake, "POST", &target, &[0xa0; 100], CBOR, 1)
                .await,
        );
    }
    let mut limited = 0;
    for conn in &mut held {
        match status(conn, Duration::from_secs(10)).await {
            Some(401) => {}
            Some(429) => limited += 1,
            other => panic!("{other:?}"),
        }
    }
    // The IP's burst is 50.
    assert!(limited > 0);
}

// A valid client must be able to retry a stalled body without unblocking
// the outbox by hand. A malformed *complete* body remains a 400.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authenticated_stalled_commit_is_retryable() {
    let h = H::start_with(options(true, 1)).await;
    let (a, s) = person(&h, "alice@example.org").await;
    let sp = create(&h, &a, &s).await;
    let target = format!("/v1/spaces/{}/commit", sp.hex());
    let mut conn = h.raw_part(&s, "POST", &target, &[0xa0; 100], CBOR, 1).await;
    assert_eq!(status(&mut conn, Duration::from_secs(10)).await, Some(503));
    h.scbor(&s, &target, vec![0xa0])
        .await
        .expect(400, "invalid_request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_body_times_out() {
    let h = H::start_with(options(false, 1)).await;
    let (_, s) = person(&h, "alice@example.org").await;
    for key in ["", "\r\nidempotency-key: k"] {
        let headers = format!("{CBOR}{key}");
        let mut conn = h
            .raw_part(&s, "POST", "/v1/keyring", &[0; 100], &headers, 1)
            .await;
        assert_eq!(status(&mut conn, Duration::from_secs(10)).await, Some(503));
    }
}

/// S-7.10: the key changes neither what a request costs nor when it is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idempotency_key_does_not_skip_admission() {
    let h = H::start_with(options(true, 30)).await;
    let (a, s) = person(&h, "alice@example.org").await;
    let fake = forged(&h, &a).await;
    // Refused from its headers, with 31 MiB still to come.
    let head = h
        .signed_at(&fake, Method::POST, "/v1/keyring", vec![], None, h.ts())
        .build()
        .unwrap();
    let mut conn = TcpStream::connect(h.host()).await.unwrap();
    let mut request = format!("POST /v1/keyring HTTP/1.1\r\nhost: {}\r\n", h.host());
    for (name, value) in head.headers() {
        request += &format!("{name}: {}\r\n", value.to_str().unwrap());
    }
    request += &format!("content-length: {}\r\nidempotency-key: k\r\n\r\n", 31 << 20);
    conn.write_all(request.as_bytes()).await.unwrap();
    assert_eq!(status(&mut conn, Duration::from_secs(5)).await, Some(401));

    let send = |key: String| {
        let target = "/v1/me/reset";
        let r = h.signed_at(&s, Method::DELETE, target, vec![], None, h.ts());
        h.send(r.header("idempotency-key", key))
    };
    // One token each: a burst of 200 covers 150 calls, but would not cover twice as many.
    let fresh = futures_util::future::join_all((0..150).map(|i| send(format!("k{i}")))).await;
    assert!(fresh.iter().all(|r| r.status == 204));
    let replays = futures_util::future::join_all((0..400).map(|_| send("same".into()))).await;
    let limited = replays.iter().filter(|r| r.status == 429).count();
    assert!(replays.iter().any(|r| r.status == 204));
    assert!(limited > 0, "replays were not charged");
    assert!(replays.iter().all(|r| matches!(r.status, 204 | 429)));
}

/// S-7.10: a client that disconnects can repeat its request at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disconnect_does_not_strand_the_claim() {
    let h = H::start().await;
    let (_, s) = person(&h, "alice@example.org").await;
    let writer = h.hold_writer().await;
    let conn = h
        .raw(&s, "DELETE", "/v1/me/reset", b"", "idempotency-key: again")
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(conn);
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(writer);
    let r = h.signed_at(&s, Method::DELETE, "/v1/me/reset", vec![], None, h.ts());
    let r = h.send(r.header("idempotency-key", "again")).await;
    assert_eq!(r.status, 204);
}

/// An invitation that cannot be read is not one that does not exist.
#[tokio::test]
async fn the_invite_page_reports_a_store_failure() {
    let h = H::start().await;
    let id = [7; 16];
    let path = format!("/invite/{}", hex::encode(id));
    assert_eq!(h.get(&path).await.status, 404);
    run_write(h.srv.server().state().meta.clone(), move |tx| {
        tx.put(Table::Invite, &tables::invite::key(&id), b"unreadable")?;
        Ok::<_, ApiError>(())
    })
    .await
    .unwrap();
    let r = h.get(&path).await;
    assert_eq!(r.status, 503);
    let page = String::from_utf8(r.body).unwrap();
    assert!(page.contains("Temporarily unavailable"), "{page}");
}
