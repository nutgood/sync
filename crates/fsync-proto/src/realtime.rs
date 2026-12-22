//! Realtime frames (encoding.md E-13; API "Realtime channel"). Each WebSocket binary message
//! is one canonical CBOR item `[type, id, body]`. Unsigned bodies ignore unknown keys
//! (E-2.5) but must still be canonically ordered.

use crate::api::KeyringAppend;
use crate::codec::{
    Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, Null, Result, ensure,
};
use crate::error::Problem;
use crate::ids::{EntryHash, Head, SpaceId};
use crate::json::Time;
use crate::keyring::KeyringEntry;
use crate::live::Live;
use crate::log::{Batch, LogRecord};

/// `HELLO` (C → S).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    /// 32 random bytes.
    pub client_nonce: [u8; 32],
    /// The session token.
    pub session_token: String,
}

/// `CHALLENGE` (S → C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Challenge {
    /// 32 random bytes.
    pub server_nonce: [u8; 32],
}

/// `PROVE` (C → S): `mac = MAC(K_sess, CONNECT_MAC, client_nonce || server_nonce)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prove {
    /// The connect MAC (crypto.md C-17.4).
    pub mac: [u8; 32],
}

/// `WELCOME` (S → C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Welcome {
    /// When the session token expires (`tstr`, E-15.3 format).
    pub expires: Time,
}

/// One `SUBSCRIBE` position `[space_id, seq, keyring_n]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubscribeSpace {
    /// Space.
    pub space_id: SpaceId,
    /// Last verified log position (0 = none).
    pub seq: u64,
    /// Index of the newest verified keyring entry.
    pub keyring_n: u32,
}

/// `SUBSCRIBE` (C → S).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscribe {
    /// At least one space.
    pub spaces: Vec<SubscribeSpace>,
}

/// `UNSUBSCRIBE` (C → S).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsubscribe {
    /// At least one space.
    pub spaces: Vec<SpaceId>,
}

/// One space of an `ACK` to `KEYRING_APPEND`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AckSpace {
    /// Space.
    pub space_id: SpaceId,
    /// Index of the newest entry.
    pub keyring_n: u32,
    /// Its hash.
    pub keyring_hash: EntryHash,
}

/// One batch of an `ACK` to `KEYRING_APPEND`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AckBatch {
    /// Position.
    pub seq: u64,
    /// Head.
    pub head: Head,
    /// Space.
    pub space_id: SpaceId,
}

/// `ACK`: to `APPEND` with `seq`/`head`; to `KEYRING_APPEND` with `spaces`/`batches`
/// (E-17 issue 7).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Ack {
    /// Position of an appended batch.
    pub seq: Option<u64>,
    /// Its head.
    pub head: Option<Head>,
    /// Spaces that received entries.
    pub spaces: Vec<AckSpace>,
    /// Batches committed with the entries.
    pub batches: Vec<AckBatch>,
}

/// `BATCHES` (S → C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batches {
    /// At least one record.
    pub records: Vec<LogRecord>,
    /// Space.
    pub space_id: SpaceId,
}

/// `KEYRING` (S → C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyringPush {
    /// At least one entry.
    pub entries: Vec<KeyringEntry>,
    /// Space.
    pub space_id: SpaceId,
}

/// `NOTIFY` (S → C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notify {
    /// IDs as Hex; `enrollment_id` as given.
    pub r#ref: String,
    /// Notification kind.
    pub kind: String,
}

/// A frame body selected by its message type (E-13.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// `HELLO`.
    Hello(Hello),
    /// `CHALLENGE`.
    Challenge(Challenge),
    /// `PROVE`.
    Prove(Prove),
    /// `WELCOME`.
    Welcome(Welcome),
    /// `SUBSCRIBE`.
    Subscribe(Subscribe),
    /// `UNSUBSCRIBE`.
    Unsubscribe(Unsubscribe),
    /// `APPEND`.
    Append(Batch),
    /// `KEYRING_APPEND`.
    KeyringAppend(KeyringAppend),
    /// `ACK`.
    Ack(Ack),
    /// `REJECT`.
    Reject(Problem),
    /// `BATCHES`.
    Batches(Batches),
    /// `KEYRING`.
    Keyring(KeyringPush),
    /// `LIVE`.
    Live(Live),
    /// `NOTIFY`.
    Notify(Notify),
    /// `PING`.
    Ping,
    /// `PONG`.
    Pong,
}

impl Frame {
    /// The `MsgType` string.
    pub fn type_str(&self) -> &'static str {
        match self {
            Frame::Hello(_) => "HELLO",
            Frame::Challenge(_) => "CHALLENGE",
            Frame::Prove(_) => "PROVE",
            Frame::Welcome(_) => "WELCOME",
            Frame::Subscribe(_) => "SUBSCRIBE",
            Frame::Unsubscribe(_) => "UNSUBSCRIBE",
            Frame::Append(_) => "APPEND",
            Frame::KeyringAppend(_) => "KEYRING_APPEND",
            Frame::Ack(_) => "ACK",
            Frame::Reject(_) => "REJECT",
            Frame::Batches(_) => "BATCHES",
            Frame::Keyring(_) => "KEYRING",
            Frame::Live(_) => "LIVE",
            Frame::Notify(_) => "NOTIFY",
            Frame::Ping => "PING",
            Frame::Pong => "PONG",
        }
    }

    fn encode_body(&self, e: &mut Encoder) {
        match self {
            Frame::Hello(b) => {
                e.map(2);
                e.text("client_nonce");
                e.bytes(&b.client_nonce);
                e.text("session_token");
                e.text(&b.session_token);
            }
            Frame::Challenge(b) => {
                e.map(1);
                e.text("server_nonce");
                e.bytes(&b.server_nonce);
            }
            Frame::Prove(b) => {
                e.map(1);
                e.text("mac");
                e.bytes(&b.mac);
            }
            Frame::Welcome(b) => {
                e.map(1);
                e.text("expires");
                // Encoding is infallible; a server-issued expiry is always <= MAX_TIME. An
                // out-of-range value is written as MAX_TIME (an earlier instant, the safe
                // direction for an expiry) rather than as an unparseable string.
                let t = Time(b.expires.0.min(crate::json::MAX_TIME));
                e.text(&t.to_rfc3339().unwrap_or_default());
            }
            Frame::Subscribe(b) => {
                e.map(1);
                e.text("spaces");
                e.array(b.spaces.len());
                for s in &b.spaces {
                    e.array(3);
                    s.space_id.encode(e);
                    e.u64(s.seq);
                    e.u64(u64::from(s.keyring_n));
                }
            }
            Frame::Unsubscribe(b) => {
                e.map(1);
                e.text("spaces");
                b.spaces.encode(e);
            }
            Frame::Append(b) => b.encode(e),
            Frame::KeyringAppend(b) => b.encode(e),
            Frame::Ack(b) => b.encode(e),
            Frame::Reject(b) => b.encode(e),
            Frame::Batches(b) => {
                e.map(2);
                e.text("records");
                b.records.encode(e);
                e.text("space_id");
                b.space_id.encode(e);
            }
            Frame::Keyring(b) => {
                e.map(2);
                e.text("entries");
                b.entries.encode(e);
                e.text("space_id");
                b.space_id.encode(e);
            }
            Frame::Live(b) => b.encode(e),
            Frame::Notify(b) => {
                e.map(2);
                e.text("ref");
                e.text(&b.r#ref);
                e.text("kind");
                e.text(&b.kind);
            }
            Frame::Ping | Frame::Pong => e.null(),
        }
    }

    fn decode_body(ty: &str, d: &mut Decoder<'_>) -> Result<Frame> {
        Ok(match ty {
            "HELLO" => {
                let mut m = MapDecoder::lenient(d)?;
                let client_nonce = m.req("client_nonce")?;
                let session_token = m.req("session_token")?;
                m.finish()?;
                Frame::Hello(Hello {
                    client_nonce,
                    session_token,
                })
            }
            "CHALLENGE" => {
                let mut m = MapDecoder::lenient(d)?;
                let server_nonce = m.req("server_nonce")?;
                m.finish()?;
                Frame::Challenge(Challenge { server_nonce })
            }
            "PROVE" => {
                let mut m = MapDecoder::lenient(d)?;
                let mac = m.req("mac")?;
                m.finish()?;
                Frame::Prove(Prove { mac })
            }
            "WELCOME" => {
                let mut m = MapDecoder::lenient(d)?;
                let s: String = m.req("expires")?;
                m.finish()?;
                let expires =
                    Time::parse(&s).ok_or(DecodeError::Invalid("invalid Welcome time"))?;
                Frame::Welcome(Welcome { expires })
            }
            "SUBSCRIBE" => {
                let mut m = MapDecoder::lenient(d)?;
                let spaces = m.req_with("spaces", |d| {
                    let n = d.array()?;
                    let mut v = Vec::with_capacity(n.min(256));
                    for _ in 0..n {
                        d.array_of(3)?;
                        v.push(SubscribeSpace {
                            space_id: d.decode()?,
                            seq: d.u64()?,
                            keyring_n: d.u32()?,
                        });
                    }
                    Ok(v)
                })?;
                m.finish()?;
                ensure(!spaces.is_empty(), "SUBSCRIBE needs at least one space")?;
                Frame::Subscribe(Subscribe { spaces })
            }
            "UNSUBSCRIBE" => {
                let mut m = MapDecoder::lenient(d)?;
                let spaces: Vec<SpaceId> = m.req("spaces")?;
                m.finish()?;
                ensure(!spaces.is_empty(), "UNSUBSCRIBE needs at least one space")?;
                Frame::Unsubscribe(Unsubscribe { spaces })
            }
            "APPEND" => Frame::Append(d.decode()?),
            "KEYRING_APPEND" => Frame::KeyringAppend(d.decode()?),
            "ACK" => Frame::Ack(d.decode()?),
            "REJECT" => Frame::Reject(d.decode()?),
            "BATCHES" => {
                let mut m = MapDecoder::lenient(d)?;
                let records: Vec<LogRecord> = m.req("records")?;
                let space_id = m.req("space_id")?;
                m.finish()?;
                ensure(!records.is_empty(), "BATCHES needs at least one record")?;
                Frame::Batches(Batches { records, space_id })
            }
            "KEYRING" => {
                let mut m = MapDecoder::lenient(d)?;
                let entries: Vec<KeyringEntry> = m.req("entries")?;
                let space_id = m.req("space_id")?;
                m.finish()?;
                ensure(!entries.is_empty(), "KEYRING needs at least one entry")?;
                Frame::Keyring(KeyringPush { entries, space_id })
            }
            "LIVE" => Frame::Live(d.decode()?),
            "NOTIFY" => {
                let mut m = MapDecoder::lenient(d)?;
                let r#ref = m.req("ref")?;
                let kind = m.req("kind")?;
                m.finish()?;
                Frame::Notify(Notify { r#ref, kind })
            }
            "PING" => {
                d.decode::<Null>()?;
                Frame::Ping
            }
            "PONG" => {
                d.decode::<Null>()?;
                Frame::Pong
            }
            _ => return Err(DecodeError::Invalid("unknown message type")),
        })
    }
}

impl Encode for Ack {
    fn encode(&self, e: &mut Encoder) {
        let n = usize::from(self.seq.is_some())
            + usize::from(self.head.is_some())
            + usize::from(!self.spaces.is_empty())
            + usize::from(!self.batches.is_empty());
        e.map(n);
        if let Some(s) = self.seq {
            e.text("seq");
            e.u64(s);
        }
        if let Some(h) = &self.head {
            e.text("head");
            h.encode(e);
        }
        if !self.spaces.is_empty() {
            e.text("spaces");
            e.array(self.spaces.len());
            for s in &self.spaces {
                e.map(3);
                e.text("space_id");
                s.space_id.encode(e);
                e.text("keyring_n");
                e.u64(u64::from(s.keyring_n));
                e.text("keyring_hash");
                s.keyring_hash.encode(e);
            }
        }
        if !self.batches.is_empty() {
            e.text("batches");
            e.array(self.batches.len());
            for b in &self.batches {
                e.map(3);
                e.text("seq");
                e.u64(b.seq);
                e.text("head");
                b.head.encode(e);
                e.text("space_id");
                b.space_id.encode(e);
            }
        }
    }
}

impl Decode for AckSpace {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::lenient(d)?;
        let space_id = m.req("space_id")?;
        let keyring_n = m.req("keyring_n")?;
        let keyring_hash = m.req("keyring_hash")?;
        m.finish()?;
        Ok(AckSpace {
            space_id,
            keyring_n,
            keyring_hash,
        })
    }
}

impl Decode for AckBatch {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::lenient(d)?;
        let seq = m.req("seq")?;
        let head = m.req("head")?;
        let space_id = m.req("space_id")?;
        m.finish()?;
        Ok(AckBatch {
            seq,
            head,
            space_id,
        })
    }
}

impl Decode for Ack {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::lenient(d)?;
        let seq = m.opt("seq")?;
        let head = m.opt("head")?;
        let spaces = m.opt("spaces")?.unwrap_or_default();
        let batches = m.opt("batches")?.unwrap_or_default();
        m.finish()?;
        Ok(Ack {
            seq,
            head,
            spaces,
            batches,
        })
    }
}

/// One realtime message `[type, id, body]` (E-13.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Requests `>= 1`; replies echo; pushes and `LIVE` use 0.
    pub id: u64,
    /// The body.
    pub frame: Frame,
}

impl Message {
    /// A message.
    pub fn new(id: u64, frame: Frame) -> Self {
        Message { id, frame }
    }
}

impl Encode for Message {
    fn encode(&self, e: &mut Encoder) {
        e.array(3);
        e.text(self.frame.type_str());
        e.u64(self.id);
        self.frame.encode_body(e);
    }
}

impl Decode for Message {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.array_of(3)?;
        let ty = d.text()?;
        let id = d.u64()?;
        let frame = Frame::decode_body(ty, d)?;
        Ok(Message { id, frame })
    }
}

/// Splits a message into `(type, id, body bytes)` without decoding the body, so a server can
/// keep e.g. an `APPEND` batch byte for byte.
pub fn split_message(bytes: &[u8]) -> Result<(&str, u64, &[u8])> {
    let mut d = Decoder::new(bytes);
    d.array_of(3)?;
    let ty = d.text()?;
    let id = d.u64()?;
    let body = d.raw()?;
    d.finish()?;
    Ok((ty, id, body))
}

/// Builds a message from an already-canonical body.
pub fn message_bytes(ty: &str, id: u64, body: &[u8]) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(3);
    e.text(ty);
    e.u64(id);
    e.raw(body);
    e.into_vec()
}

/// A `BATCHES` body from stored records `(seq, head, canonical batch bytes)`.
pub fn batches_body(space_id: &SpaceId, records: &[(u64, Head, &[u8])]) -> Vec<u8> {
    let mut e = Encoder::new();
    e.map(2);
    e.text("records");
    e.array(records.len());
    for (seq, head, b) in records {
        e.array(3);
        e.u64(*seq);
        head.encode(&mut e);
        e.raw(b);
    }
    e.text("space_id");
    space_id.encode(&mut e);
    e.into_vec()
}

/// A `KEYRING` body from stored canonical entry bytes.
pub fn keyring_body(space_id: &SpaceId, entries: &[&[u8]]) -> Vec<u8> {
    let mut e = Encoder::new();
    e.map(2);
    e.text("entries");
    e.array(entries.len());
    for b in entries {
        e.raw(b);
    }
    e.text("space_id");
    space_id.encode(&mut e);
    e.into_vec()
}

#[cfg(test)]
mod tests;
