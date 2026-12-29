//! The realtime channel (API "Realtime channel"; server.md S-11; spec 12.1, 12.2, 6.6).

#[path = "realtime/backpressure.rs"]
mod backpressure;
mod common;
#[path = "realtime/lifecycle.rs"]
mod lifecycle;
#[path = "realtime/limits.rs"]
mod limits;
#[path = "realtime/reconnect.rs"]
mod reconnect;
mod storage_util;
mod support;

use std::time::Duration;

use common::{Acct, H, Sess};
use fsync_proto::codec::{Bytes as CBytes, Encode};
use fsync_proto::ids::{DeviceId, Head, MemberId, SpaceId};
use fsync_proto::keyring::Role;
use fsync_proto::live::Live;
use fsync_proto::realtime::{Frame, Hello, Message, Prove, Subscribe, SubscribeSpace, Unsubscribe};
use futures_util::{SinkExt, StreamExt};
use reqwest::Method;
use support::*;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

type Stream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Ws {
    s: Stream,
}

enum Got {
    Msg(Box<Message>),
    Closed(Option<u16>),
}

impl Ws {
    async fn open(h: &H) -> Ws {
        let url = h.srv.url.replace("http://", "ws://") + "/v1/realtime";
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("sec-websocket-protocol", "fsync.v1".parse().unwrap());
        let (s, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
        assert_eq!(
            resp.headers()
                .get("sec-websocket-protocol")
                .unwrap()
                .to_str()
                .unwrap(),
            "fsync.v1"
        );
        Ws { s }
    }

    async fn send(&mut self, id: u64, f: Frame) {
        self.raw(Message::new(id, f).to_cbor()).await;
    }

    async fn raw(&mut self, b: Vec<u8>) {
        self.s.send(WsMsg::Binary(b.into())).await.unwrap();
    }

    async fn next(&mut self, within: Duration) -> Option<Got> {
        loop {
            let m = tokio::time::timeout(within, self.s.next()).await.ok()?;
            match m {
                None | Some(Err(_)) => return Some(Got::Closed(None)),
                Some(Ok(WsMsg::Binary(b))) => {
                    return Some(Got::Msg(Box::new(
                        fsync_proto::from_slice::<Message>(&b).unwrap(),
                    )));
                }
                Some(Ok(WsMsg::Close(c))) => {
                    return Some(Got::Closed(c.map(|c| u16::from(c.code))));
                }
                Some(Ok(_)) => continue,
            }
        }
    }

    /// The next message that is not a PING.
    async fn recv(&mut self) -> Message {
        self.recv_with_timeout(Duration::from_secs(5)).await
    }

    async fn recv_with_timeout(&mut self, within: Duration) -> Message {
        loop {
            match self.next(within).await {
                Some(Got::Msg(m)) if matches!(m.frame, Frame::Ping) => continue,
                Some(Got::Msg(m)) => return *m,
                Some(Got::Closed(c)) => panic!("closed: {c:?}"),
                None => panic!("timed out"),
            }
        }
    }

    async fn closed_with(&mut self) -> Option<u16> {
        loop {
            match self.next(Duration::from_secs(5)).await {
                Some(Got::Closed(c)) => return c,
                Some(Got::Msg(_)) => continue,
                None => panic!("not closed"),
            }
        }
    }

    /// Nothing but PINGs arrives within `d`.
    async fn quiet(&mut self, d: Duration) {
        loop {
            match self.next(d).await {
                None => return,
                Some(Got::Msg(m)) if matches!(m.frame, Frame::Ping) => continue,
                Some(Got::Msg(m)) => panic!("unexpected {:?}", m.frame.type_str()),
                Some(Got::Closed(c)) => panic!("closed {c:?}"),
            }
        }
    }

    /// S-11.2 handshake with `sess`.
    async fn login(h: &H, sess: &Sess) -> Ws {
        let mut w = Ws::open(h).await;
        w.handshake(sess, 1).await;
        w
    }

    async fn handshake(&mut self, sess: &Sess, id: u64) {
        let nonce = common::rand32();
        self.send(
            id,
            Frame::Hello(Hello {
                client_nonce: nonce,
                session_token: sess.token.clone(),
            }),
        )
        .await;
        let m = self.recv().await;
        assert_eq!(m.id, id);
        let Frame::Challenge(c) = m.frame else {
            panic!("expected CHALLENGE, got {}", m.frame.type_str());
        };
        let mac = sess.key.connect_mac(&nonce, &c.server_nonce);
        self.send(id + 1, Frame::Prove(Prove { mac })).await;
        let m = self.recv().await;
        assert_eq!(m.id, id + 1);
        assert!(
            matches!(m.frame, Frame::Welcome(_)),
            "{}",
            m.frame.type_str()
        );
    }

    async fn subscribe(&mut self, id: u64, sp: &Sp, seq: u64, keyring_n: u32) -> Message {
        self.send(
            id,
            Frame::Subscribe(Subscribe {
                spaces: vec![SubscribeSpace {
                    space_id: SpaceId(sp.id),
                    seq,
                    keyring_n,
                }],
            }),
        )
        .await;
        self.recv().await
    }
}

async fn person(h: &H, email: &str) -> (Acct, Sess) {
    let a = h.create_person(email).await;
    let s = h.session(&a).await;
    (a, s)
}

async fn create(h: &H, a: &Acct, s: &Sess, others: &[(&Acct, Role)]) -> Sp {
    let (mut sp, g) = Sp::genesis(a, others);
    let e0 = sp.epoch(a, false);
    h.scbor(s, "/v1/spaces", space_create(&g, &e0)).await.ok();
    sp
}

/// The account notification can reach a replica after the HTTP response,
/// even after a new subscription's ACK. Register first and check that
/// notification explicitly before expecting space events on this socket.
async fn create_with_owner_socket(writer: &H, reader: &H, a: &Acct, s: &Sess) -> (Sp, Ws) {
    let mut socket = Ws::login(reader, s).await;
    // WELCOME is queued before the connection joins the account bus.
    socket.send(3, Frame::Ping).await;
    let pong = socket.recv().await;
    assert_eq!((pong.id, pong.frame.type_str()), (3, "PONG"));
    let sp = create(writer, a, s, &[]).await;
    let frame = socket.recv().await.frame;
    let Frame::Notify(note) = frame else {
        panic!("expected space notification, got {}", frame.type_str())
    };
    assert_eq!(note.kind, "space_added");
    assert_eq!(note.r#ref, sp.hex());
    (sp, socket)
}

async fn commit(h: &H, s: &Sess, sp: &mut Sp, a: &Acct, node: u8) -> Vec<u8> {
    let b = sp.batch(a, vec![tree_op(node, sp.cur_epoch())]);
    h.scbor(s, &format!("/v1/spaces/{}/log", sp.hex()), b.clone())
        .await
        .ok();
    sp.committed(&b);
    b
}

fn is_ack(m: &Message, id: u64) -> bool {
    m.id == id && matches!(m.frame, Frame::Ack(_))
}

fn reject_code(m: &Message) -> String {
    match &m.frame {
        Frame::Reject(p) => p.code.as_str().to_string(),
        f => panic!("expected REJECT, got {}", f.type_str()),
    }
}

/// server.md S-11.1: the upgrade requires the `fsync.v1` subprotocol.
#[tokio::test]
async fn upgrade_requires_subprotocol() {
    let h = H::start().await;
    let url = h.srv.url.replace("http://", "ws://") + "/v1/realtime";
    let req = url.into_client_request().unwrap();
    let err = tokio_tungstenite::connect_async(req).await.unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(r) => assert_eq!(r.status().as_u16(), 400),
        e => panic!("unexpected {e}"),
    }
    // A plain GET is invalid_request too.
    h.get("/v1/realtime").await.expect(400, "invalid_request");
}

/// spec 12.1 / server.md S-11.2: handshake failures — not HELLO (4400), unknown token
/// (REJECT unauthorized, 4401), bad MAC (REJECT unauthorized, 4401), text (1003).
#[tokio::test]
async fn handshake_failures() {
    let h = H::start().await;
    let (_a, s) = person(&h, "alice@example.org").await;

    let mut w = Ws::open(&h).await;
    w.send(3, Frame::Ping).await;
    assert_eq!(w.closed_with().await, Some(4400));

    let mut w = Ws::open(&h).await;
    w.send(
        1,
        Frame::Hello(Hello {
            client_nonce: [1; 32],
            session_token: "nope".into(),
        }),
    )
    .await;
    let m = w.recv().await;
    assert_eq!(m.id, 1);
    assert_eq!(reject_code(&m), "unauthorized");
    assert_eq!(w.closed_with().await, Some(4401));

    let mut w = Ws::open(&h).await;
    w.send(
        1,
        Frame::Hello(Hello {
            client_nonce: [1; 32],
            session_token: s.token.clone(),
        }),
    )
    .await;
    assert!(matches!(w.recv().await.frame, Frame::Challenge(_)));
    w.send(2, Frame::Prove(Prove { mac: [0; 32] })).await;
    let m = w.recv().await;
    assert_eq!(reject_code(&m), "unauthorized");
    assert_eq!(w.closed_with().await, Some(4401));

    let mut w = Ws::open(&h).await;
    w.s.send(WsMsg::Text("hello".into())).await.unwrap();
    assert_eq!(w.closed_with().await, Some(1003));
}

/// server.md S-11.4/S-11.5, SI-7: SUBSCRIBE is answered with `ACK {}`, then the backlog
/// (`KEYRING` entries after `keyring_n`, then `BATCHES` after `seq`), then live pushes in
/// commit order; PING → PONG; unknown types → REJECT, the connection stays open.
#[tokio::test]
async fn subscribe_backlog_and_pushes() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let b1 = commit(&h, &s, &mut sp, &a, 1).await;
    let b2 = commit(&h, &s, &mut sp, &a, 2).await;
    let mut w = Ws::login(&h, &s).await;

    w.send(7, Frame::Ping).await;
    let m = w.recv().await;
    assert_eq!((m.id, m.frame.type_str()), (7, "PONG"));
    w.raw(fsync_proto::realtime::message_bytes("BOGUS", 8, &[0xf6]))
        .await;
    let m = w.recv().await;
    assert_eq!((m.id, reject_code(&m).as_str()), (8, "invalid_request"));

    let m = w.subscribe(9, &sp, 0, 0).await;
    assert!(is_ack(&m, 9), "{}", m.frame.type_str());
    let m = w.recv().await;
    let Frame::Keyring(k) = m.frame else {
        panic!("expected KEYRING")
    };
    assert_eq!(m.id, 0);
    assert_eq!(k.entries.len(), 1);
    assert_eq!(k.entries[0].to_cbor(), sp.entries[1]);
    let m = w.recv().await;
    let Frame::Batches(bs) = m.frame else {
        panic!("expected BATCHES")
    };
    assert_eq!(bs.records.len(), 2);
    assert_eq!(bs.records[0].batch.to_cbor(), b1);
    assert_eq!(bs.records[1].batch.to_cbor(), b2);
    assert_eq!(bs.records[1].head, Head(sp.head));

    // Live pushes.
    let b3 = commit(&h, &s, &mut sp, &a, 3).await;
    let m = w.recv().await;
    let Frame::Batches(bs) = m.frame else {
        panic!("expected BATCHES")
    };
    assert_eq!((bs.records.len(), bs.records[0].seq), (1, 3));
    assert_eq!(bs.records[0].batch.to_cbor(), b3);
    let exp = (h.now_ms() / 1000) as u64 + 3600;
    let inv = sp.invite([4; 16], "z@example.org", Role::Reader, exp, &a);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![inv.clone()], vec![], vec![], None),
    )
    .await
    .ok();
    let m = w.recv().await;
    let Frame::Keyring(k) = m.frame else {
        panic!("expected KEYRING")
    };
    assert_eq!(k.entries[0].to_cbor(), inv);

    // UNSUBSCRIBE stops pushes.
    w.send(
        10,
        Frame::Unsubscribe(Unsubscribe {
            spaces: vec![SpaceId(sp.id)],
        }),
    )
    .await;
    assert!(is_ack(&w.recv().await, 10));
    commit(&h, &s, &mut sp, &a, 4).await;
    w.quiet(Duration::from_millis(400)).await;
}

/// server.md S-11.4: SUBSCRIBE validation is all-or-nothing: a space the caller is not a
/// member of, or a position beyond the head, rejects the whole message with `space_id`.
#[tokio::test]
async fn subscribe_validation() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let sp = create(&h, &a, &s, &[]).await;
    let mine = create(&h, &b, &bs, &[]).await;
    let mut w = Ws::login(&h, &bs).await;
    w.send(
        1,
        Frame::Subscribe(Subscribe {
            spaces: vec![
                SubscribeSpace {
                    space_id: SpaceId(mine.id),
                    seq: 0,
                    keyring_n: 1,
                },
                SubscribeSpace {
                    space_id: SpaceId(sp.id),
                    seq: 0,
                    keyring_n: 0,
                },
            ],
        }),
    )
    .await;
    let m = w.recv().await;
    assert_eq!(reject_code(&m), "not_member");
    let Frame::Reject(p) = &m.frame else {
        unreachable!()
    };
    assert_eq!(p.space_id, Some(SpaceId(sp.id)));
    // Nothing was subscribed: a commit in `mine` is not pushed.
    let mut mine2 = mine.clone();
    commit(&h, &bs, &mut mine2, &b, 1).await;
    w.quiet(Duration::from_millis(400)).await;
    // Beyond the head.
    let m = w.subscribe(2, &mine2, 5, 1).await;
    assert_eq!(reject_code(&m), "invalid_request");
    let m = w.subscribe(3, &mine2, 0, 2).await;
    assert_eq!(reject_code(&m), "invalid_request");
}

/// spec 12.2 / server.md S-11.4: APPEND and KEYRING_APPEND behave as their HTTP calls
/// (ACK bodies of S-11.3); other subscribers get the pushes.
#[tokio::test]
async fn append_and_keyring_append() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let mut wa = Ws::login(&h, &s).await;
    let mut wb = Ws::login(&h, &bs).await;
    assert!(is_ack(&wa.subscribe(3, &sp, 0, 1).await, 3));
    assert!(is_ack(&wb.subscribe(3, &sp, 0, 1).await, 3));

    let batch = sp.batch(&b, vec![tree_op(1, sp.cur_epoch())]);
    wb.raw(fsync_proto::realtime::message_bytes("APPEND", 4, &batch))
        .await;
    // B gets its ACK (and its own push); A gets the push.
    let mut acked = false;
    let mut pushed = false;
    for _ in 0..2 {
        let m = wb.recv().await;
        match m.frame {
            Frame::Ack(ack) => {
                assert_eq!(m.id, 4);
                assert_eq!(ack.seq, Some(1));
                acked = true;
            }
            Frame::Batches(_) => pushed = true,
            f => panic!("{}", f.type_str()),
        }
    }
    assert!(acked && pushed);
    sp.committed(&batch);
    let m = wa.recv().await;
    let Frame::Batches(bs_) = m.frame else {
        panic!("expected BATCHES")
    };
    assert_eq!(bs_.records[0].batch.to_cbor(), batch);
    // A rejected APPEND (replayed device_seq with other content) stays a REJECT.
    let again = sp.batch_with(
        &b,
        1,
        sp.len(),
        (sp.seq, sp.head),
        vec![tree_op(2, sp.cur_epoch())],
    );
    wb.raw(fsync_proto::realtime::message_bytes("APPEND", 5, &again))
        .await;
    let m = wb.recv().await;
    assert_eq!((m.id, reject_code(&m).as_str()), (5, "bad_device_seq"));

    // KEYRING_APPEND with an entry and a batch.
    let exp = (h.now_ms() / 1000) as u64 + 3600;
    let inv = sp.invite([6; 16], "z@example.org", Role::Reader, exp, &a);
    let kb = sp.batch(&a, vec![tree_op(3, sp.cur_epoch())]);
    let body = keyring_append(vec![inv.clone()], vec![kb.clone()], vec![], None);
    wa.raw(fsync_proto::realtime::message_bytes(
        "KEYRING_APPEND",
        6,
        &body,
    ))
    .await;
    let mut got_ack = None;
    let mut kinds = Vec::new();
    for _ in 0..3 {
        let m = wa.recv().await;
        kinds.push(m.frame.type_str());
        if let Frame::Ack(a) = m.frame {
            assert_eq!(m.id, 6);
            got_ack = Some(a);
        }
    }
    let ack = got_ack.unwrap();
    assert_eq!(ack.spaces[0].space_id, SpaceId(sp.id));
    assert_eq!(ack.spaces[0].keyring_n, sp.len() - 1);
    assert_eq!(ack.batches[0].seq, 2);
    // Pushes follow commit order: KEYRING before BATCHES (S-9.3 step 11).
    let ki = kinds.iter().position(|k| *k == "KEYRING").unwrap();
    let bi = kinds.iter().position(|k| *k == "BATCHES").unwrap();
    assert!(ki < bi);
    let m = wb.recv().await;
    assert_eq!(m.frame.type_str(), "KEYRING");
    let m = wb.recv().await;
    assert_eq!(m.frame.type_str(), "BATCHES");
    // An oversized KEYRING_APPEND is a REJECT; the connection stays open.
    wa.raw(fsync_proto::realtime::message_bytes(
        "KEYRING_APPEND",
        7,
        &[0xa0],
    ))
    .await;
    assert_eq!(reject_code(&wa.recv().await), "invalid_request");
    wa.send(8, Frame::Ping).await;
    assert_eq!(wa.recv().await.frame.type_str(), "PONG");
}

/// spec 6.6 / server.md S-11.4, SI-43: LIVE is relayed byte for byte to the space's other
/// subscribers, not echoed, never stored; unsubscribed → `not_member`; another device id →
/// `invalid_request`; oversized ciphertext → `invalid_request`.
#[tokio::test]
async fn live_relay() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let mut wa = Ws::login(&h, &s).await;
    let mut wb = Ws::login(&h, &bs).await;
    let live = |dev: [u8; 16], ct: usize| Live {
        ct: CBytes(vec![7; ct]),
        mac: [1; 32],
        seq: 0,
        head: Head([0; 32]),
        epoch: 0,
        counter: 1,
        space_id: SpaceId(sp.id),
        device_id: DeviceId(dev),
    };
    wa.send(1, Frame::Live(live(a.dev.id, 64))).await;
    let m = wa.recv().await;
    assert_eq!((m.id, reject_code(&m).as_str()), (1, "not_member"));
    assert!(is_ack(&wa.subscribe(2, &sp, 0, 1).await, 2));
    assert!(is_ack(&wb.subscribe(2, &sp, 0, 1).await, 2));
    let body = live(a.dev.id, 64).to_cbor();
    wa.raw(fsync_proto::realtime::message_bytes("LIVE", 3, &body))
        .await;
    let m = wb.recv().await;
    assert_eq!(m.id, 0);
    let Frame::Live(l) = m.frame else {
        panic!("expected LIVE")
    };
    assert_eq!(l.to_cbor(), body);
    wa.quiet(Duration::from_millis(300)).await;
    wa.send(4, Frame::Live(live(b.dev.id, 64))).await;
    assert_eq!(reject_code(&wa.recv().await), "invalid_request");
    wa.send(5, Frame::Live(live(a.dev.id, 65_536 + 64))).await;
    assert_eq!(reject_code(&wa.recv().await), "invalid_request");
    // Never stored.
    let r = h.sget(&s, &format!("/v1/spaces/{}/log", sp.hex())).await;
    assert!(r.body.is_empty());
}

/// server.md S-11.5 / S-9.3.1 `member` remove: after the KEYRING that removes the
/// account, pushes stop; `space_added` is notified to added members.
#[tokio::test]
async fn notifications_and_removal() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let mut wb = Ws::login(&h, &bs).await;
    let add = sp.add_member(record(&b, Role::Writer, false), &a, None);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![add], vec![], vec![], None),
    )
    .await
    .ok();
    let m = wb.recv().await;
    let Frame::Notify(n) = m.frame else {
        panic!("expected NOTIFY, got {}", m.frame.type_str())
    };
    assert_eq!(
        (n.kind.as_str(), n.r#ref.as_str()),
        ("space_added", sp.hex().as_str())
    );

    assert!(is_ack(&wb.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    let rm = sp.remove_member(MemberId(b.id), &a);
    let ep = sp.epoch(&a, true);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![rm, ep], vec![], vec![], None),
    )
    .await
    .ok();
    let m = wb.recv().await;
    let Frame::Keyring(k) = m.frame else {
        panic!("expected KEYRING")
    };
    assert_eq!(k.entries.len(), 2);
    commit(&h, &s, &mut sp, &a, 1).await;
    wb.quiet(Duration::from_millis(400)).await;
}

/// server.md S-11.5 / S-9.3 step 11: a removed member's connection receives the KEYRING
/// with its removal and then nothing, not even the batches committed in the same request.
#[tokio::test]
async fn removal_hides_batches_of_the_same_request() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let mut wb = Ws::login(&h, &bs).await;
    assert!(is_ack(&wb.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    let rm = sp.remove_member(MemberId(b.id), &a);
    let ep = sp.epoch(&a, true);
    let batch = sp.batch(&a, vec![tree_op(1, sp.cur_epoch())]);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![rm, ep], vec![batch], vec![], None),
    )
    .await
    .ok();
    let m = wb.recv().await;
    let Frame::Keyring(k) = m.frame else {
        panic!("expected KEYRING, got {}", m.frame.type_str())
    };
    assert_eq!(k.entries.len(), 2);
    wb.quiet(Duration::from_millis(400)).await;
}

/// spec 12.1 step 4 / server.md S-11.2: the connection ends at session expiry unless the
/// client refreshes with a new HELLO of the same device; session deletion closes it.
#[tokio::test]
async fn session_expiry_refresh_and_kill() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (_b, bs) = person(&h, "bob@example.org").await;

    // Refresh with another session of the same device.
    let mut w = Ws::login(&h, &s).await;
    let s2 = h.session(&a).await;
    w.handshake(&s2, 10).await;
    w.send(12, Frame::Ping).await;
    assert_eq!(w.recv().await.frame.type_str(), "PONG");
    // A refresh with another account's session → REJECT + 4401.
    let nonce = common::rand32();
    w.send(
        13,
        Frame::Hello(Hello {
            client_nonce: nonce,
            session_token: bs.token.clone(),
        }),
    )
    .await;
    assert_eq!(reject_code(&w.recv().await), "unauthorized");
    assert_eq!(w.closed_with().await, Some(4401));

    // Expiry.
    let mut w = Ws::login(&h, &s).await;
    h.advance_secs(3601);
    assert_eq!(w.closed_with().await, Some(4401));

    // Deleting the session closes its connections (S-10.2.3).
    let s3 = h.session(&a).await;
    let mut w = Ws::login(&h, &s3).await;
    let r = h
        .sreq(
            &s3,
            Method::DELETE,
            "/v1/sessions/current",
            Vec::new(),
            None,
        )
        .await;
    assert_eq!(r.status, 204);
    assert_eq!(w.closed_with().await, Some(4401));
}

/// server.md S-11.1: an inbound message above 33,619,968 bytes closes with 1009.
#[tokio::test]
async fn oversized_message_closes_1009() {
    let h = H::start().await;
    let (_a, s) = person(&h, "alice@example.org").await;
    let mut w = Ws::login(&h, &s).await;
    let _ =
        w.s.send(WsMsg::Binary(vec![0u8; 33_554_432 + 65_536 + 1].into()))
            .await;
    assert_eq!(w.closed_with().await, Some(1009));
}

/// Registers a complete, edge-less manifest owned by `a` through `sp` directly in the
/// store; returns `(manifest_id, edges_hash)`.
async fn register_manifest(h: &H, a: &Acct, sp: &Sp) -> ([u8; 32], [u8; 32]) {
    use fsync_server::store::tables::{self, MStateRow};
    let m: [u8; 32] = common::rand32();
    let eh = fsync_proto::ids::edges_hash(&[]).0;
    let (owner, space, now) = (a.id, sp.id, h.now_ms());
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        tables::mstate::T.put(
            tx,
            &tables::mstate::key(&owner, &m),
            &MStateRow {
                edges_hash: eh,
                received: 0,
                complete: true,
                live: false,
                space_id: space,
                created_ms: now,
            },
        )?;
        tables::manifest_space::T.put(
            tx,
            &tables::manifest_space::key(&owner, &m, &space),
            &tables::Empty {},
        )?;
        Ok::<_, fsync_server::ApiError>(())
    })
    .await
    .unwrap();
    (m, eh)
}

fn expect_keyring(m: &Message) {
    assert!(
        matches!(m.frame, Frame::Keyring(_)),
        "expected KEYRING, got {}",
        m.frame.type_str()
    );
}

/// spec 14.2 ("a device reaches a space only if ... the device holds the account key that
/// membership names") / AUTHZ-2: a subscription ends when an `account-key` entry moves the
/// membership to a key the device does not hold, and when the account chain stops
/// granting the device that key (rotate-key); later batches are not pushed.
#[tokio::test]
async fn subscriptions_follow_key_holding() {
    use fsync_crypto::kem::KemKeyPair;
    use fsync_proto::chain::{AddKeyBody, ChainBody, HolderGrant, RotateKeyBody, Signer};
    use fsync_proto::keyring::{AccountKeyBody, KeyringBody};
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (mut b, bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let d2 = common::Dev::new();
    let d3 = common::Dev::new();
    for d in [&d2, &d3] {
        let e = b.entry(
            common::enroll_body(d),
            Signer::Device(DeviceId(b.dev.id)),
            &b.dev.sig,
        );
        h.append(&bs, &mut b, e).await.ok();
    }
    // An app key K2 held by D2 and D3 only.
    let k2 = KemKeyPair::generate().unwrap();
    let k2pub = k2.public_key().as_bytes().to_vec();
    let k2id = fsync_proto::ids::key_id(&k2pub);
    let mut holders = [d2.id, d3.id];
    holders.sort();
    let add = ChainBody::AddKey(AddKeyBody {
        label: "app".into(),
        grants: holders
            .iter()
            .map(|d| HolderGrant {
                device_id: DeviceId(*d),
                wrapped_private: common::fake_kem_wrap(),
            })
            .collect(),
        key_id: k2id,
        public: CBytes(k2pub.clone()),
        recoverable: false,
        wrapped_to_primary: None,
    });
    let e = b.entry(add, Signer::Device(DeviceId(b.dev.id)), &b.dev.sig);
    h.append(&bs, &mut b, e).await.ok();

    // D1 (primary only) subscribes; the membership moves to K2.
    let mut w1 = Ws::login(&h, &bs).await;
    assert!(is_ack(&w1.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    let ak = sp.entry(
        KeyringBody::AccountKey(AccountKeyBody {
            key_id: k2id,
            public: CBytes(k2pub),
            key_gen: 0,
            chain_len: b.len,
        }),
        &b,
    );
    h.scbor(
        &bs,
        "/v1/keyring",
        keyring_append(vec![ak], vec![], vec![], None),
    )
    .await
    .ok();
    expect_keyring(&w1.recv().await);
    commit(&h, &s, &mut sp, &a, 1).await;
    w1.quiet(Duration::from_millis(400)).await;
    h.sget(&bs, &format!("/v1/spaces/{}/log", sp.hex()))
        .await
        .expect(403, "key_not_held");

    // D2 holds K2 and subscribes; a rotation of K2 to D3 alone ends D2's subscription.
    let s2 = h
        .session_for(&b.id, &d2, Some(h.srv.issue_id_token(&b.email)))
        .await;
    let mut w2 = Ws::login(&h, &s2).await;
    assert!(is_ack(&w2.subscribe(2, &sp, sp.seq, sp.len() - 1).await, 2));
    let rot = ChainBody::RotateKey(RotateKeyBody {
        grants: vec![HolderGrant {
            device_id: DeviceId(d3.id),
            wrapped_private: common::fake_kem_wrap(),
        }],
        key_id: k2id,
        public: CBytes(
            KemKeyPair::generate()
                .unwrap()
                .public_key()
                .as_bytes()
                .to_vec(),
        ),
        rewraps: vec![],
        generation: 1,
        wrapped_to_primary: None,
    });
    let e = b.entry(rot, Signer::Device(DeviceId(d3.id)), &d3.sig);
    h.append(&bs, &mut b, e).await.ok();
    commit(&h, &s, &mut sp, &a, 2).await;
    w2.quiet(Duration::from_millis(400)).await;
}

/// spec 7.9 ("The server MUST reject the machine account's batches and reads after it") /
/// AUTHZ-2: a `member` change that shortens a machine's expiry applies to its open
/// subscription; after it, LIVE is refused and batches are not pushed.
#[tokio::test]
async fn machine_expiry_change_ends_subscription() {
    let h = H::start().await;
    let (mut a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let m = h.create_machine(&mut a, &s).await;
    let now_s = (h.now_ms() / 1000) as u64;
    let mut rec = record(&m, Role::Writer, false);
    rec.expires = Some(now_s + 3600);
    let add = sp.add_member(rec.clone(), &a, None);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![add], vec![], vec![], None),
    )
    .await
    .ok();
    let ms = h.session_for(&m.id, &m.dev, None).await;
    let mut wm = Ws::login(&h, &ms).await;
    assert!(is_ack(&wm.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    rec.expires = Some(now_s + 10);
    let ch = sp.change_member(rec, &a);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![ch], vec![], vec![], None),
    )
    .await
    .ok();
    expect_keyring(&wm.recv().await);
    h.advance_secs(20);
    let live = Live {
        ct: CBytes(vec![7; 64]),
        mac: [1; 32],
        seq: 0,
        head: Head([0; 32]),
        epoch: 0,
        counter: 1,
        space_id: SpaceId(sp.id),
        device_id: DeviceId(m.dev.id),
    };
    wm.send(3, Frame::Live(live)).await;
    let r = wm.recv().await;
    assert_eq!((r.id, reject_code(&r).as_str()), (3, "not_member"));
    commit(&h, &s, &mut sp, &a, 1).await;
    wm.quiet(Duration::from_millis(400)).await;
}

/// spec 14.2 (machine sessions need an active owner) / AUTHZ-3: when the owner's reset
/// takes effect, its machines' sessions end and their connections close (4401).
#[tokio::test]
async fn owner_reset_closes_machine_connections() {
    let h = H::start().await;
    let (mut a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let m = h.create_machine(&mut a, &s).await;
    let mut rec = record(&m, Role::Writer, false);
    rec.expires = Some((h.now_ms() / 1000) as u64 + 3600);
    let add = sp.add_member(rec, &a, None);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![add], vec![], vec![], None),
    )
    .await
    .ok();
    let ms = h.session_for(&m.id, &m.dev, None).await;
    let mut wm = Ws::login(&h, &ms).await;
    assert!(is_ack(&wm.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    // The owner's reset becomes due now.
    let (owner, now) = (a.id, h.now_ms());
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        use fsync_server::store::tables;
        let k = tables::account::key(&owner);
        let mut row = tables::account::T.get(tx, &k)?.unwrap();
        row.reset_requested_ms = Some(now - 1000);
        row.reset_effective_ms = Some(now - 1);
        tables::account::T.put(tx, &k, &row)?;
        Ok::<_, fsync_server::ApiError>(())
    })
    .await
    .unwrap();
    h.srv.run_maintenance_once().await;
    assert_eq!(wm.closed_with().await, Some(4401));
    h.sget(&ms, "/v1/me").await.expect(401, "unauthorized");
}

/// spec 6.7 objections / DOS-3: a batch with several objection ops naming one checkpoint
/// sends each member one `checkpoint_objection`.
#[tokio::test]
async fn one_objection_notify_per_batch() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let (mid, eh) = register_manifest(&h, &a, &sp).await;
    let ck = sp.checkpoint(0, [0; 32], mid, eh, &a);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![ck], vec![], vec![], None),
    )
    .await
    .ok();
    let n = sp.len() - 1;
    let mut wb = Ws::login(&h, &bs).await;
    let e = sp.cur_epoch();
    let ops = vec![objection_op(n, e), objection_op(n, e), objection_op(n, e)];
    let bt = sp.batch(&a, ops);
    h.scbor(&s, &format!("/v1/spaces/{}/log", sp.hex()), bt.clone())
        .await
        .ok();
    sp.committed(&bt);
    let m = wb.recv().await;
    let Frame::Notify(nf) = m.frame else {
        panic!("expected NOTIFY, got {}", m.frame.type_str())
    };
    assert_eq!(nf.kind, "checkpoint_objection");
    wb.quiet(Duration::from_millis(400)).await;
}

/// DOS-4 (implementation note server-review-1): before WELCOME only small messages are
/// accepted; a large first message closes with 1009 without being processed.
#[tokio::test]
async fn large_pre_hello_message_closes_1009() {
    let h = H::start().await;
    let mut w = Ws::open(&h).await;
    let _ = w.s.send(WsMsg::Binary(vec![0u8; 65_536].into())).await;
    assert_eq!(w.closed_with().await, Some(1009));
}

/// Validate all positions before writing the first page. Then exercise
/// an unchanged backlog, catch-up on the last space and the next live event.
async fn resume_spaces(writer: &H, reader: &H, n: usize) {
    use fsync_server::store::tables::position;
    use storage_util::{NS, r, seed_space};
    let (a, s) = person(writer, "subscriber@example.org").await;
    let mut spaces = Vec::with_capacity(n);
    for _ in 1..n {
        spaces.push(SubscribeSpace {
            space_id: SpaceId(seed_space(writer, &a, NS).await),
            seq: 0,
            keyring_n: 1,
        });
    }
    let (mut sp, mut ws) = create_with_owner_socket(writer, reader, &a, &s).await;
    spaces.push(SubscribeSpace {
        space_id: SpaceId(sp.id),
        seq: 1,
        keyring_n: 1,
    });
    ws.send(
        3,
        Frame::Subscribe(Subscribe {
            spaces: spaces.clone(),
        }),
    )
    .await;
    let rejected = ws.recv().await;
    assert_eq!(reject_code(&rejected), "invalid_request");
    let first = spaces[0].space_id.0;
    let last = sp.id;
    let device = a.dev.id;
    let recorded = |space| {
        r(reader, move |tx| {
            Ok(position::T.get(tx, &position::key(&space, &device))?)
        })
    };
    assert!(recorded(first).await.is_none());
    commit(writer, &s, &mut sp, &a, 1).await;
    spaces.last_mut().unwrap().seq = 0;
    let start = std::time::Instant::now();
    ws.send(4, Frame::Subscribe(Subscribe { spaces })).await;
    assert!(is_ack(&ws.recv().await, 4));
    let ack = start.elapsed();
    let Frame::Batches(batch) = ws.recv().await.frame else {
        panic!("expected backlog")
    };
    assert_eq!(batch.records[0].seq, 1);
    eprintln!(
        "SUBSCRIBED spaces={n} ack_ms={:.2} backlog_ms={:.2}",
        ack.as_secs_f64() * 1000.0,
        start.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(recorded(first).await.unwrap().seq, 0);
    assert_eq!(recorded(last).await.unwrap().seq, 0);
    commit(writer, &s, &mut sp, &a, 2).await;
    let Frame::Batches(batch) = ws.recv().await.frame else {
        panic!("expected live update")
    };
    assert_eq!(batch.records[0].seq, 2);
}

#[tokio::test]
async fn resume_across_position_pages() {
    let h = H::start().await;
    // Put the invalid position and later backlog beyond the first page.
    resume_spaces(&h, &h, 257).await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL or FoundationDB database and S3"]
async fn resume_maximum_message_across_replicas() {
    let (writer, reader) = H::cluster_pair().await;
    resume_spaces(&writer, &reader, 1_000).await;
}

/// Two independent database clients, listeners, hubs and object clients.
/// Only the first node issues test identities. The second must authenticate
/// sessions, relay LIVE and enforce revocations using shared state alone.
#[tokio::test]
#[ignore = "requires a disposable PostgreSQL or FoundationDB database and S3"]
async fn live_cluster_realtime_across_replicas() {
    let (writer, reader) = H::cluster_pair().await;
    let (a, s) = person(&writer, "owner@example.org").await;
    let (b, bs) = person(&writer, "editor@example.org").await;
    let (mut sp, mut wa) = create_with_owner_socket(&writer, &writer, &a, &s).await;
    let mut wb = Ws::login(&reader, &bs).await;
    let add = sp.add_member(record(&b, Role::Writer, false), &a, None);
    writer
        .scbor(
            &s,
            "/v1/keyring",
            keyring_append(vec![add], vec![], vec![], None),
        )
        .await
        .ok();
    let Frame::Notify(note) = wb.recv().await.frame else {
        panic!("missing remote invitation")
    };
    assert_eq!(note.kind, "space_added");
    assert_eq!(note.r#ref, sp.hex());
    for w in [&mut wa, &mut wb] {
        let response = w.subscribe(1, &sp, 0, sp.len() - 1).await;
        assert!(
            is_ack(&response, 1),
            "unexpected subscription response {:?}",
            response.frame
        );
    }

    // Both connections are number one on their own node. Suppress only
    // the local echo. The largest frame spans multiple notifications.
    for n in [32, 64, 65_536] {
        let frame = Live {
            ct: CBytes(vec![7; n]),
            mac: [1; 32],
            seq: 0,
            head: Head([0; 32]),
            epoch: 0,
            counter: n as u64,
            space_id: SpaceId(sp.id),
            device_id: DeviceId(a.dev.id),
        }
        .to_cbor();
        wa.raw(fsync_proto::realtime::message_bytes("LIVE", 2, &frame))
            .await;
        if n == 32 {
            // Shorter than the required nonce and authentication tag.
            assert_eq!(reject_code(&wa.recv().await), "invalid_request");
            continue;
        }
        let Frame::Live(got) = wb.recv().await.frame else {
            panic!("missing presence")
        };
        assert_eq!(got.to_cbor(), frame);
    }
    wa.quiet(Duration::from_millis(100)).await;
    let url = format!("/v1/spaces/{}/log?after=0&wait=10", sp.hex());
    let request = reader.signed_at(&bs, Method::GET, &url, vec![], None, reader.ts());
    let poll = tokio::spawn(async move { request.send().await.unwrap().bytes().await.unwrap() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut relay = reader.srv.server().state().hub.space_bus(sp.id);
    let first = sp.batch(&a, vec![big_tree_op(1, sp.cur_epoch(), 128 * 1024)]);
    writer
        .scbor(&s, &format!("/v1/spaces/{}/log", sp.hex()), first.clone())
        .await
        .ok();
    sp.committed(&first);
    assert!(matches!(
        &*relay.recv().await.unwrap(),
        fsync_server::hub::SpaceEvent::LogAdvanced { seq: 1 }
    ));
    let body = tokio::time::timeout(Duration::from_secs(3), poll)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fsync_proto::log::split_log_record(&body).unwrap().2, first);
    for w in [&mut wa, &mut wb] {
        let Frame::Batches(batch) = w.recv().await.frame else {
            panic!("expected a committed batch")
        };
        assert_eq!(batch.records[0].batch.to_cbor(), first);
    }

    // Revocation and an append in the very same transaction. The removed
    // device gets the keyring change but no subsequent ciphertext.
    let rm = sp.remove_member(MemberId(b.id), &a);
    let epoch = sp.epoch(&a, true);
    let next = sp.batch(&a, vec![tree_op(2, sp.cur_epoch())]);
    writer
        .scbor(
            &s,
            "/v1/keyring",
            keyring_append(vec![rm, epoch], vec![next], vec![], None),
        )
        .await
        .ok();
    let Frame::Keyring(k) = wb.recv().await.frame else {
        panic!("missing removal")
    };
    assert!(matches!(
        &*relay.recv().await.unwrap(),
        fsync_server::hub::SpaceEvent::KeyringRange { .. }
    ));
    assert_eq!(k.entries.len(), 2);
    wb.quiet(Duration::from_millis(300)).await;
    let result = writer
        .sreq(&bs, Method::DELETE, "/v1/sessions/current", vec![], None)
        .await;
    assert_eq!(result.status, 204);
    assert_eq!(wb.closed_with().await, Some(4401));

    let mut again = Ws::login(&reader, &s).await;
    reader.advance_secs(3601);
    assert_eq!(again.closed_with().await, Some(4401));
    wa.send(10, Frame::Ping).await;
    loop {
        if wa.recv().await.frame.type_str() == "PONG" {
            break;
        }
    }
}

#[tokio::test]
async fn shutdown_closes_sockets_promptly_even_before_sign_in() {
    let h = H::start().await;
    let (_a, s) = person(&h, "restart@example.org").await;
    let mut ready = Ws::login(&h, &s).await;
    let mut anonymous = Ws::open(&h).await;
    let start = std::time::Instant::now();
    let (_, first, second) = tokio::join!(
        h.srv.shutdown(),
        ready.closed_with(),
        anonymous.closed_with()
    );
    assert_eq!((first, second), (Some(1001), Some(1001)));
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn failed_backlog_read_after_ack_forces_reconnect() {
    use fsync_server::store::{Table, tables};

    let h = H::start().await;
    let (a, s) = person(&h, "backlog@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    commit(&h, &s, &mut sp, &a, 1).await;
    let mut w = Ws::login(&h, &s).await;
    // SUBSCRIBE reads only the head. Make the subsequent backlog read
    // fail in the table decoder, after the ACK has already gone out.
    let key = tables::log::key(&sp.id, sp.seq);
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        tx.put(Table::Log, &key, &[])?;
        Ok::<_, fsync_server::ApiError>(())
    })
    .await
    .unwrap();
    assert!(is_ack(&w.subscribe(9, &sp, 0, sp.len() - 1).await, 9));
    assert_eq!(w.closed_with().await, Some(1001));
}

/// A keyring change causes a burst of independent membership reads. They
/// must queue outside the blocking executor, even with no immediate slots.
#[cfg(feature = "foundationdb")]
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires disposable FoundationDB and S3"]
async fn membership_refresh_queues_without_losing_subscribers() {
    use fsync_server::store::Work;
    let (writer, reader) = H::cluster_pair().await;
    let (a, s) = person(&writer, "owner@example.org").await;
    let (b, _) = person(&writer, "new-member@example.org").await;
    let (mut space, owner) = create_with_owner_socket(&writer, &reader, &a, &s).await;
    let mut sockets = vec![owner];
    for _ in 1..96 {
        sockets.push(Ws::login(&reader, &s).await);
    }
    for socket in &mut sockets {
        let ack = socket.subscribe(1, &space, 0, space.len() - 1).await;
        assert!(is_ack(&ack, 1));
    }
    let db = &reader.srv.server().state().meta;
    let reads = db.slots(Work::Read).unwrap();
    let slots = reads.available_permits();
    assert!(slots > 0 && slots < sockets.len());
    let busy = reads.acquire_many_owned(slots as u32).await.unwrap();
    let add = space.add_member(record(&b, Role::Writer, false), &a, None);
    writer
        .scbor(
            &s,
            "/v1/keyring",
            keyring_append(vec![add.clone()], vec![], vec![], None),
        )
        .await
        .ok();
    tokio::time::sleep(Duration::from_millis(200)).await;
    for lane in [Work::Maintenance, Work::Write, Work::RateLimit] {
        assert!(db.slots(lane).unwrap().try_acquire_owned().is_ok());
    }
    drop(busy);
    for (index, socket) in sockets.iter_mut().enumerate() {
        let frame = socket.recv().await.frame;
        let Frame::Keyring(k) = frame else {
            panic!("socket {index}: expected KEYRING, got {}", frame.type_str())
        };
        assert_eq!(k.space_id, SpaceId(space.id));
        assert_eq!(k.entries.len(), 1);
        assert_eq!(k.entries[0].to_cbor(), add);
    }
    let batch = space.batch(&a, vec![tree_op(1, space.cur_epoch())]);
    writer
        .scbor(
            &s,
            &format!("/v1/spaces/{}/log", space.hex()),
            batch.clone(),
        )
        .await
        .ok();
    for (index, socket) in sockets.iter_mut().enumerate() {
        let frame = socket.recv().await.frame;
        let Frame::Batches(got) = frame else {
            panic!("socket {index}: expected BATCHES, got {}", frame.type_str())
        };
        assert_eq!(got.records[0].batch.to_cbor(), batch);
    }
}
