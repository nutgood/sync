//! The realtime channel spoken raw (C-20.3 E-15) and long-poll mode (E-28).

use std::time::Duration;

use fsync_client::api::testing::RawRealtime;
use fsync_client::store::{SecretRecord, SessionSecret, secret_key, table};
use fsync_client::{LocalStore, Transport, TransportError};
use fsync_client_native::FileStore;
use fsync_crypto::secret::SessionKey;
use fsync_e2e::net::TamperRealtime;
use fsync_e2e::{
    DeviceOpts, Matcher, Pre, TamperHandle, TamperTransport, TestEnv, calls, coverage, run_local,
};
use fsync_proto::api::KeyringAppend;
use fsync_proto::codec::{Encode, from_slice};
use fsync_proto::ids::DeviceId;
use fsync_proto::live::Live;
use fsync_proto::log::Batch;
use fsync_proto::realtime::{Frame, Hello, Message, Prove, Subscribe, SubscribeSpace, Unsubscribe};

use crate::util::{capture, put, read};

/// The session a stopped device stored (C-7.1 step 6): `(token, key)`.
async fn stored_session(dir: &std::path::Path) -> (String, [u8; 32]) {
    let store = FileStore::open(dir).expect("open store");
    let rec = store
        .get(table::SECRETS, secret_key::SESSION)
        .await
        .expect("get")
        .expect("a session is stored");
    let rec: SecretRecord = from_slice(&rec).expect("secret record");
    let s: SessionSecret = from_slice(&rec.data.0).expect("session secret");
    (s.token.clone(), s.key)
}

fn rt_url(env: &TestEnv) -> String {
    format!("ws{}/v1/realtime", &env.server.url["http".len()..])
}

async fn connect(env: &TestEnv, net: &TamperHandle) -> RawRealtime<TamperRealtime> {
    // Through the C-20.2 wrapper, so the call log records `GET /v1/realtime`.
    let c = TamperTransport::new(net.clone())
        .connect_realtime(&rt_url(env))
        .await
        .expect("connect");
    RawRealtime::new(c)
}

/// The next message (10 s limit); `None` when the connection closed.
async fn next(rt: &RawRealtime<TamperRealtime>) -> Option<Message> {
    match tokio::time::timeout(Duration::from_secs(10), rt.recv()).await {
        Ok(Ok(m)) => m,
        Ok(Err(TransportError::Broken(_))) | Ok(Err(TransportError::Unavailable(_))) => None,
        Ok(Err(e)) => panic!("recv: {e}"),
        Err(_) => panic!("no realtime message within 10 s"),
    }
}

/// No `LIVE` message within `ms` (other pushes are skipped).
async fn no_live(rt: &RawRealtime<TamperRealtime>, ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    loop {
        match tokio::time::timeout_at(deadline, rt.recv()).await {
            Err(_) => return true,
            Ok(Ok(Some(m))) if matches!(m.frame, Frame::Live(_)) => return false,
            Ok(Ok(Some(_))) => {}
            Ok(_) => return true,
        }
    }
}

/// HELLO / CHALLENGE / PROVE / WELCOME (C-7.4) with `mac` (None = the right one).
async fn handshake(
    rt: &RawRealtime<TamperRealtime>,
    token: &str,
    key: &[u8; 32],
    wrong_mac: bool,
) -> Option<Message> {
    let client_nonce = [7u8; 32];
    rt.send(&Message::new(
        1,
        Frame::Hello(Hello {
            client_nonce,
            session_token: token.to_string(),
        }),
    ))
    .await
    .expect("send HELLO");
    let m = next(rt).await.expect("CHALLENGE");
    let Frame::Challenge(ch) = m.frame else {
        panic!("expected CHALLENGE, got {m:?}")
    };
    assert_eq!(m.id, 1);
    let mut mac = SessionKey::from_bytes(*key).connect_mac(&client_nonce, &ch.server_nonce);
    if wrong_mac {
        mac[0] ^= 1;
    }
    rt.send(&Message::new(2, Frame::Prove(Prove { mac })))
        .await
        .expect("send PROVE");
    next(rt).await
}

/// C-20.3 E-15 `realtime_raw_protocol`: API Realtime (C-7.4 handshake, server.md S-11.4:
/// SUBSCRIBE backlog, APPEND, KEYRING_APPEND, LIVE relay never stored, UNSUBSCRIBE, PING).
#[test]
fn realtime_raw_protocol() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env.account(&alice, "A1", DeviceOpts::http_only()).await;
        let s = d.sync.space("rt").await.expect("space");
        put(&s, "/f.txt", b"backlog").await;
        d.flush().await;
        let sid = s.id();
        // A genuine invite entry, captured and never delivered over HTTP.
        let keyring_bodies = capture(&d.net, Matcher::call(calls::KEYRING_APPEND));
        d.net.on_request(Matcher::call(calls::KEYRING_APPEND), |_| {
            Some(Pre::Fail(TransportError::Unavailable(
                "held by the test".into(),
            )))
        });
        let _ = s
            .share(
                "/",
                crate::sharing::opts(
                    "bob@example.org",
                    fsync_client::Role::Reader,
                    true,
                    fsync_client::Delivery::SelfDelivered,
                ),
            )
            .await;
        let invite_body = keyring_bodies
            .borrow()
            .first()
            .expect("captured")
            .body
            .clone();
        let invite: KeyringAppend = from_slice(&invite_body).expect("KeyringAppend");
        let st = d.sync.debug_state(sid).await.unwrap();
        let device = match d.sync.account_status() {
            fsync_client::AccountStatus::Ready { device_id, .. } => device_id,
            s => panic!("{s:?}"),
        };
        drop(s);
        let stopped = d.stop().await;
        let (token, key) = stored_session(stopped.dir.path()).await;

        // Raw connections go through their own call log.
        let raw_net = TamperHandle::default();
        // A wrong PROVE MAC closes the connection without WELCOME.
        let bad = connect(&env, &raw_net).await;
        let r = handshake(&bad, &token, &key, true).await;
        match r {
            None => {}
            Some(Message {
                frame: Frame::Reject(p),
                ..
            }) => {
                assert_eq!(p.code, fsync_proto::ErrorCode::Unauthorized);
                assert!(next(&bad).await.is_none(), "closed after REJECT");
            }
            Some(m) => panic!("expected the connection to close, got {m:?}"),
        }

        // The right MAC → WELCOME.
        let c1 = connect(&env, &raw_net).await;
        let w = handshake(&c1, &token, &key, false).await.expect("WELCOME");
        assert!(matches!(w.frame, Frame::Welcome(_)), "{w:?}");
        assert_eq!(w.id, 2);

        // SUBSCRIBE from nothing: ACK {}, then KEYRING backlog, then BATCHES backlog.
        c1.send(&Message::new(
            3,
            Frame::Subscribe(Subscribe {
                spaces: vec![SubscribeSpace {
                    space_id: sid,
                    seq: 0,
                    keyring_n: 0,
                }],
            }),
        ))
        .await
        .unwrap();
        let ack = next(&c1).await.expect("ACK");
        assert!(matches!(ack.frame, Frame::Ack(_)) && ack.id == 3, "{ack:?}");
        let kr = next(&c1).await.expect("KEYRING");
        let Frame::Keyring(k) = kr.frame else {
            panic!("expected KEYRING, got {kr:?}")
        };
        assert_eq!(kr.id, 0);
        assert_eq!(k.space_id, sid);
        assert_eq!(k.entries.first().map(|e| e.n), Some(1));
        let ba = next(&c1).await.expect("BATCHES");
        let Frame::Batches(b) = ba.frame else {
            panic!("expected BATCHES, got {ba:?}")
        };
        assert_eq!(b.records.len() as u64, st.seq);
        assert_eq!(b.records.last().map(|r| r.head), Some(st.head));

        // KEYRING_APPEND with the genuine invite entry → ACK; the subscriber gets the push.
        c1.send(&Message::new(4, Frame::KeyringAppend(invite)))
            .await
            .unwrap();
        let mut acked = false;
        let mut pushed = false;
        while !(acked && pushed) {
            let m = next(&c1).await.expect("ACK and KEYRING");
            match m.frame {
                Frame::Ack(a) if m.id == 4 => {
                    assert_eq!(a.spaces.len(), 1);
                    acked = true;
                }
                Frame::Keyring(k) if m.id == 0 => {
                    assert_eq!(k.space_id, sid);
                    pushed = true;
                }
                other => panic!("unexpected {other:?}"),
            }
        }

        // APPEND a genuinely signed batch (signed after the invite entry) → ACK {seq, head}.
        let d = stopped.start(&env).await;
        d.flush().await;
        let s = d.sync.space_by_id(sid).await.unwrap();
        let batch = s
            .debug_sign_batch_without_sending(vec![(
                fsync_tree::ROOT,
                "rt.note".into(),
                Some(fsync_client::MetaValue::Text("via APPEND".into())),
            )])
            .await
            .expect("signed batch");
        let seq_before = d.sync.debug_state(sid).await.unwrap().seq;
        drop(s);
        let stopped = d.stop().await;
        let b: Batch = from_slice(&batch).unwrap();
        c1.send(&Message::new(5, Frame::Append(b))).await.unwrap();
        let mut ack_seq = None;
        while ack_seq.is_none() {
            let m = next(&c1).await.expect("ACK");
            match m.frame {
                Frame::Ack(a) if m.id == 5 => ack_seq = a.seq,
                Frame::Batches(_) | Frame::Keyring(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(ack_seq, Some(seq_before + 1));

        // LIVE is relayed byte-identically to a second subscribed connection and not stored.
        let c2 = connect(&env, &raw_net).await;
        assert!(matches!(
            handshake(&c2, &token, &key, false).await.map(|m| m.frame),
            Some(Frame::Welcome(_))
        ));
        c2.send(&Message::new(
            3,
            Frame::Subscribe(Subscribe {
                spaces: vec![SubscribeSpace {
                    space_id: sid,
                    seq: seq_before + 1,
                    keyring_n: st.keyring_n as u32 + 1,
                }],
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            next(&c2).await.map(|m| m.frame),
            Some(Frame::Ack(_))
        ));
        let live = Live {
            ct: fsync_proto::codec::Bytes(vec![0x42; 64]),
            mac: [9; 32],
            seq: seq_before + 1,
            head: fsync_proto::ids::HEAD_0,
            epoch: 0,
            counter: 1,
            space_id: sid,
            device_id: DeviceId(device.0),
        };
        let sent = Message::new(0, Frame::Live(live.clone()));
        c1.send(&sent).await.unwrap();
        let got = loop {
            let m = next(&c2).await.expect("LIVE");
            if matches!(m.frame, Frame::Live(_)) {
                break m;
            }
        };
        assert_eq!(got.to_cbor(), sent.to_cbor(), "relayed byte-identical");
        assert!(no_live(&c1, 300).await, "not echoed to the sender");

        // UNSUBSCRIBE stops pushes.
        c2.send(&Message::new(
            4,
            Frame::Unsubscribe(Unsubscribe { spaces: vec![sid] }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            next(&c2).await.map(|m| m.frame),
            Some(Frame::Ack(_))
        ));
        let mut live2 = live.clone();
        live2.counter = 2;
        c1.send(&Message::new(0, Frame::Live(live2))).await.unwrap();
        assert!(no_live(&c2, 500).await, "no push after UNSUBSCRIBE");

        // PING → PONG.
        c2.send(&Message::new(9, Frame::Ping)).await.unwrap();
        let p = next(&c2).await.expect("PONG");
        assert!(matches!(p.frame, Frame::Pong) && p.id == 9, "{p:?}");

        // The log holds the APPEND batch but no LIVE message; the device verifies it all.
        let d = stopped.start(&env).await;
        d.flush().await;
        let after = d.sync.debug_state(sid).await.unwrap();
        assert_eq!(after.seq, seq_before + 1, "LIVE is never stored");
        let s = d.sync.space_by_id(sid).await.unwrap();
        assert_eq!(read(&s, "/f.txt").await.as_deref(), Some(&b"backlog"[..]));
        c1.close().await;
        c2.close().await;
        let mut all = d.calls();
        all.extend(raw_net.calls());
        assert_eq!(raw_net.count(calls::REALTIME), 3, "three raw connections");
        for c in coverage::E15 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-28 `long_poll_mode`: C-15.4 (devices without realtime sync with
/// `GET .../log?wait`).
#[test]
fn long_poll_mode() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d1 = env.account(&alice, "D1", DeviceOpts::http_only()).await;
        let d2 = env
            .second_device(
                &d1,
                "D2",
                DeviceOpts::http_only(),
                fsync_client::KeyChoice::Primary,
            )
            .await;
        let waits = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let w2 = waits.clone();
        d2.net
            .on_request(Matcher::call(calls::LOG_GET), move |req| {
                if fsync_e2e::net::query_u64(&req.url, "wait").is_some() {
                    w2.set(w2.get() + 1);
                }
                None
            });
        let s1 = d1.sync.space("lp").await.unwrap();
        d1.flush().await;
        let s2 = d2.sync.space("lp").await.unwrap();
        assert_eq!(s1.id(), s2.id());
        // D2 is idle in its run loop; D1 writes; D2 learns it by long-polling (no flush).
        put(&s1, "/x.txt", b"long poll").await;
        d1.flush().await;
        let got = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(b) = read(&s2, "/x.txt").await {
                    return b;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("D2 synced by long-poll within 20 s");
        assert_eq!(got, b"long poll");
        assert!(waits.get() >= 1, "GET .../log?wait was used");
        assert!(!d1.calls().iter().any(|c| c.1 == calls::REALTIME.template));
        assert!(!d2.calls().iter().any(|c| c.1 == calls::REALTIME.template));
        d2.assert_called(coverage::E28);
    });
}
