//! Realtime channel (client.md C-7.4, C-15.2; API Realtime): frame codec
//! (`Message = [type, id, body]`), handshake and request IDs.

use core::cell::{Cell, RefCell};
use std::rc::Rc;

use fsync_crypto::rng;
use fsync_proto::codec::{Decoder, Encode, MapDecoder, from_slice};
use fsync_proto::ids::{Head, SpaceId};
use fsync_proto::log::split_log_record;
use fsync_proto::realtime::{Batches, Frame, Hello, Message, Prove, split_message};

use crate::error::Error;
use crate::host::DynRealtime;
use crate::session::Session;

/// WebSocket subprotocol (API Realtime).
pub const SUBPROTOCOL: &str = "fsync.v1";

/// Discovery `realtime` URL with the scheme rewritten `https → wss`, `http → ws` (C-7.4).
pub fn realtime_url(realtime: &str) -> String {
    if let Some(r) = realtime.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = realtime.strip_prefix("http://") {
        format!("ws://{r}")
    } else {
        realtime.to_string()
    }
}

/// A realtime connection with the client's request-ID counter (C-7.4: IDs start at 1 per
/// connection and increase by one per client message that expects a reply).
pub(crate) struct RtConn {
    pub(crate) conn: Rc<dyn DynRealtime>,
    next_id: Cell<u64>,
    /// The records of the last `BATCHES` frame, with each batch's bytes exactly as served
    /// (see [`RtConn::recv`]).
    raw_batches: RefCell<Option<RawRecords>>,
}

/// `(seq, head, batch bytes)` of a `BATCHES` push.
pub(crate) type RawRecords = Vec<(u64, Head, Vec<u8>)>;

/// Decodes a `BATCHES` body (`{records: [* LogRecord], space_id}`, E-13.2) keeping each
/// batch's bytes undecoded: the batches are signed data that C-9.2 verifies from their
/// exact bytes, so a forged batch is a tamper finding (C-20.4 T-01b), not a framing error.
fn parse_batches(body: &[u8]) -> Result<(SpaceId, RawRecords), fsync_proto::codec::DecodeError> {
    let mut d = Decoder::new(body);
    let mut m = MapDecoder::strict(&mut d)?;
    let records = m.req_with("records", |d| {
        let n = d.array()?;
        let mut v = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            let (seq, head, b) = split_log_record(d.raw()?)?;
            v.push((seq, head, b.to_vec()));
        }
        Ok(v)
    })?;
    let space_id: SpaceId = m.req("space_id")?;
    m.finish()?;
    d.finish()?;
    Ok((space_id, records))
}

impl RtConn {
    pub(crate) fn new(conn: Rc<dyn DynRealtime>) -> Self {
        RtConn {
            conn,
            next_id: Cell::new(1),
            raw_batches: RefCell::new(None),
        }
    }

    /// The records of the `BATCHES` message `recv` returned last.
    pub(crate) fn take_raw_batches(&self) -> RawRecords {
        self.raw_batches.borrow_mut().take().unwrap_or_default()
    }

    /// The next request ID.
    pub(crate) fn next_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    /// Sends one message.
    pub(crate) async fn send(&self, m: &Message) -> Result<(), Error> {
        self.conn
            .send(m.to_cbor())
            .await
            .map_err(|_| Error::Offline)
    }

    /// Next decoded message; `Ok(None)` when closed. A frame that does not decode is
    /// `Error::Protocol` (the caller reconnects, C-15.2 step 3; never tamper). A `BATCHES`
    /// frame is returned with no decoded records; its records, with the batch bytes as
    /// served, are taken with [`RtConn::take_raw_batches`] and verified by C-9.2 (whose
    /// failures are tamper findings, C-20.4 T-01b).
    pub(crate) async fn recv(&self) -> Result<Option<Message>, Error> {
        match self.conn.recv().await {
            Ok(None) => Ok(None),
            Ok(Some(b)) => {
                let protocol = |e: fsync_proto::codec::DecodeError| {
                    Error::Protocol(format!("realtime frame: {e}"))
                };
                let (ty, id, body) = split_message(&b).map_err(protocol)?;
                if ty == "BATCHES" {
                    let (space_id, records) = parse_batches(body).map_err(protocol)?;
                    if records.is_empty() {
                        return Err(Error::Protocol("BATCHES without records".into()));
                    }
                    *self.raw_batches.borrow_mut() = Some(records);
                    return Ok(Some(Message::new(
                        id,
                        Frame::Batches(Batches {
                            records: Vec::new(),
                            space_id,
                        }),
                    )));
                }
                from_slice::<Message>(&b).map(Some).map_err(protocol)
            }
            Err(_) => Err(Error::Offline),
        }
    }

    pub(crate) async fn close(&self) {
        self.conn.close().await;
    }

    /// Sends HELLO (C-7.4); returns `(client_nonce, hello_id)`.
    pub(crate) async fn send_hello(&self, session: &Session) -> Result<([u8; 32], u64), Error> {
        let client_nonce = rng::random32()?;
        let hello_id = self.next_id();
        self.send(&Message::new(
            hello_id,
            Frame::Hello(Hello {
                client_nonce,
                session_token: session.token().to_string(),
            }),
        ))
        .await?;
        Ok((client_nonce, hello_id))
    }

    /// Sends PROVE for a CHALLENGE (C-7.4); returns its request ID.
    pub(crate) async fn send_prove(
        &self,
        session: &Session,
        client_nonce: &[u8; 32],
        server_nonce: &[u8; 32],
    ) -> Result<u64, Error> {
        let mac = session.key().connect_mac(client_nonce, server_nonce);
        let prove_id = self.next_id();
        self.send(&Message::new(prove_id, Frame::Prove(Prove { mac })))
            .await?;
        Ok(prove_id)
    }

    /// HELLO / CHALLENGE / PROVE / WELCOME (C-7.4) on a fresh connection (nothing else is
    /// receiving). Returns `WELCOME.expires` in ms of server time. A re-HELLO on an open
    /// connection is driven by the run loop's receive path instead (C-15.2).
    pub(crate) async fn handshake(&self, session: &Session) -> Result<u64, Error> {
        let (client_nonce, hello_id) = self.send_hello(session).await?;
        let server_nonce = loop {
            match self.recv().await? {
                None => return Err(Error::Offline),
                Some(Message {
                    id,
                    frame: Frame::Challenge(c),
                }) if id == hello_id => break c.server_nonce,
                Some(Message {
                    frame: Frame::Reject(p),
                    ..
                }) => return Err(Error::server(p)),
                // Nothing is subscribed before the first WELCOME; stray frames are ignored.
                Some(Message {
                    frame: Frame::Batches(_) | Frame::Keyring(_) | Frame::Notify(_) | Frame::Live(_),
                    ..
                })
                | Some(Message {
                    frame: Frame::Ping | Frame::Pong | Frame::Ack(_),
                    ..
                }) => continue,
                Some(m) => {
                    return Err(Error::Protocol(format!(
                        "unexpected {} during handshake",
                        m.frame.type_str()
                    )));
                }
            }
        };
        let prove_id = self
            .send_prove(session, &client_nonce, &server_nonce)
            .await?;
        loop {
            match self.recv().await? {
                None => return Err(Error::Offline),
                Some(Message {
                    id,
                    frame: Frame::Welcome(w),
                }) if id == prove_id => return Ok(w.expires.0.saturating_mul(1000)),
                Some(Message {
                    frame: Frame::Reject(p),
                    ..
                }) => return Err(Error::server(p)),
                Some(Message {
                    frame:
                        Frame::Batches(_)
                        | Frame::Keyring(_)
                        | Frame::Notify(_)
                        | Frame::Live(_)
                        | Frame::Ping
                        | Frame::Pong
                        | Frame::Ack(_),
                    ..
                }) => continue,
                Some(m) => {
                    return Err(Error::Protocol(format!(
                        "unexpected {} during handshake",
                        m.frame.type_str()
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::testing::ScriptedRealtime;
    use fsync_crypto::secret::SessionKey;
    use fsync_proto::json::Time;
    use fsync_proto::realtime::{Challenge, Welcome};
    use fsync_proto::{ErrorCode, Problem};
    use pollster::block_on;

    #[test]
    fn url_scheme_rewrite() {
        assert_eq!(realtime_url("https://a/v1/rt"), "wss://a/v1/rt");
        assert_eq!(realtime_url("http://a:1/rt"), "ws://a:1/rt");
        assert_eq!(realtime_url("wss://a"), "wss://a");
    }

    fn session() -> Session {
        crate::session::tests_support::session("tok", [7; 32])
    }

    /// client.md C-7.4: HELLO(1) → CHALLENGE(1) → PROVE(2, mac over the nonces) →
    /// WELCOME(2).
    #[test]
    fn handshake_happy_path() {
        block_on(async {
            let rt = Rc::new(ScriptedRealtime::default());
            rt.push_incoming(
                Message::new(
                    1,
                    Frame::Challenge(Challenge {
                        server_nonce: [9; 32],
                    }),
                )
                .to_cbor(),
            );
            rt.push_incoming(
                Message::new(
                    2,
                    Frame::Welcome(Welcome {
                        expires: Time(1000),
                    }),
                )
                .to_cbor(),
            );
            let c = RtConn::new(rt.clone());
            let s = session();
            let exp = c.handshake(&s).await.unwrap();
            assert_eq!(exp, 1_000_000);
            let sent = rt.sent();
            assert_eq!(sent.len(), 2);
            let hello: Message = from_slice(&sent[0]).unwrap();
            assert_eq!(hello.id, 1);
            let Frame::Hello(h) = hello.frame else {
                panic!("expected HELLO")
            };
            assert_eq!(h.session_token, "tok");
            let prove: Message = from_slice(&sent[1]).unwrap();
            assert_eq!(prove.id, 2);
            let Frame::Prove(p) = prove.frame else {
                panic!("expected PROVE")
            };
            let k = SessionKey::from_bytes([7; 32]);
            assert_eq!(p.mac, k.connect_mac(&h.client_nonce, &[9; 32]));
            assert_eq!(c.next_id(), 3);
        });
    }

    #[test]
    fn handshake_reject_and_garbage() {
        block_on(async {
            let rt = Rc::new(ScriptedRealtime::default());
            rt.push_incoming(
                Message::new(
                    1,
                    Frame::Reject(Problem::new(ErrorCode::Unauthorized, "no")),
                )
                .to_cbor(),
            );
            let c = RtConn::new(rt.clone());
            let e = c.handshake(&session()).await.unwrap_err();
            assert_eq!(e.code(), Some(&ErrorCode::Unauthorized));

            let rt = Rc::new(ScriptedRealtime::default());
            rt.push_incoming(vec![0x83, 0x01]);
            let c = RtConn::new(rt.clone());
            assert!(matches!(
                c.handshake(&session()).await,
                Err(Error::Protocol(_))
            ));

            // Peer closes.
            let rt = Rc::new(ScriptedRealtime::default());
            let c = RtConn::new(rt.clone());
            assert!(matches!(c.handshake(&session()).await, Err(Error::Offline)));
        });
    }

    /// A CHALLENGE with the wrong request ID is not accepted as the reply.
    #[test]
    fn handshake_wrong_id() {
        block_on(async {
            let rt = Rc::new(ScriptedRealtime::default());
            rt.push_incoming(
                Message::new(
                    5,
                    Frame::Challenge(Challenge {
                        server_nonce: [9; 32],
                    }),
                )
                .to_cbor(),
            );
            let c = RtConn::new(rt.clone());
            assert!(c.handshake(&session()).await.is_err());
        });
    }

    /// INT-4 regression (architecture.md "test vectors are checked on every run"; API
    /// Realtime; server.md S-11.3): the server's own realtime vectors
    /// (`testvectors/server-spaces.json`, produced by `proto::realtime::batches_body` and the
    /// server's frame encoders) decode through the client's receive path: `BATCHES` keeps
    /// each batch's bytes as served, `KEYRING`'s envelope, every `ACK` shape and the
    /// `seq_truncated` `REJECT`; the HTTP log body through `parse_log`.
    #[test]
    fn server_realtime_vectors_decode() {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../../../testvectors/server-spaces.json"))
                .unwrap();
        let hx = |k: &str| hex::decode(v[k].as_str().unwrap()).unwrap();
        let heads: Vec<Head> = v["heads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| Head::from_bytes(&hex::decode(h.as_str().unwrap()).unwrap()).unwrap())
            .collect();
        let batches: Vec<Vec<u8>> = v["batches_hex"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| hex::decode(b.as_str().unwrap()).unwrap())
            .collect();
        let space = SpaceId([0x5a; 16]);
        block_on(async {
            let rt = Rc::new(ScriptedRealtime::default());
            for k in [
                "batches_push_hex",
                "ack_append_hex",
                "ack_keyring_append_hex",
                "ack_subscribe_hex",
                "reject_seq_truncated_hex",
            ] {
                rt.push_incoming(hx(k));
            }
            let c = RtConn::new(rt.clone());
            // BATCHES: records with the batch bytes exactly as served.
            let m = c.recv().await.unwrap().unwrap();
            let Frame::Batches(b) = m.frame else {
                panic!("expected BATCHES")
            };
            assert_eq!(b.space_id, space);
            let recs = c.take_raw_batches();
            assert_eq!(
                recs,
                vec![
                    (1, heads[0], batches[0].clone()),
                    (2, heads[1], batches[1].clone())
                ]
            );
            // ACK to APPEND.
            let m = c.recv().await.unwrap().unwrap();
            assert_eq!(m.id, 4);
            let Frame::Ack(a) = m.frame else {
                panic!("expected ACK")
            };
            assert_eq!((a.seq, a.head), (Some(2), Some(heads[1])));
            // ACK to KEYRING_APPEND.
            let m = c.recv().await.unwrap().unwrap();
            let Frame::Ack(a) = m.frame else {
                panic!("expected ACK")
            };
            assert_eq!(m.id, 6);
            assert_eq!(a.spaces.len(), 1);
            assert_eq!((a.spaces[0].space_id, a.spaces[0].keyring_n), (space, 3));
            assert_eq!(a.batches.len(), 1);
            assert_eq!(
                (a.batches[0].seq, a.batches[0].head, a.batches[0].space_id),
                (2, heads[1], space)
            );
            // ACK to SUBSCRIBE.
            let m = c.recv().await.unwrap().unwrap();
            assert_eq!(m.id, 9);
            assert!(matches!(m.frame, Frame::Ack(a) if a == Default::default()));
            // REJECT seq_truncated.
            let m = c.recv().await.unwrap().unwrap();
            let Frame::Reject(p) = m.frame else {
                panic!("expected REJECT")
            };
            assert_eq!(p.code, ErrorCode::SeqTruncated);
            assert_eq!(p.space_id, Some(space));
            assert_eq!(p.oldest_seq, Some(4));
        });
        // KEYRING: the envelope the client's `Message` decoder reads (`entries`, then
        // `space_id`); the vector's entries are placeholders, so they stay raw here.
        let raw = hx("keyring_push_hex");
        let (ty, id, body) = split_message(&raw).unwrap();
        assert_eq!((ty, id), ("KEYRING", 0));
        let mut d = Decoder::new(body);
        let mut m = MapDecoder::strict(&mut d).unwrap();
        let n = m
            .req_with("entries", |d| {
                let n = d.array()?;
                for _ in 0..n {
                    d.raw()?;
                }
                Ok(n)
            })
            .unwrap();
        let sid: SpaceId = m.req("space_id").unwrap();
        m.finish().unwrap();
        assert_eq!((n, sid), (2, space));
        // The HTTP log body (cbor-seq of LogRecord).
        let recs = crate::sync_loop::parse_log(&space, &hx("log_cbor_seq_hex")).unwrap();
        assert_eq!(
            recs,
            vec![
                (1, heads[0], batches[0].clone()),
                (2, heads[1], batches[1].clone())
            ]
        );
    }
}
