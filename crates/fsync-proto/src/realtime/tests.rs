use super::*;
use crate::codec::{Bytes, from_slice, keys_canonical};
use crate::error::ErrorCode;
use crate::ids::{DeviceId, Hash32};
use crate::json::{hex_decode, hex_encode};

fn rt(m: &Message) {
    let b = m.to_cbor();
    assert_eq!(&from_slice::<Message>(&b).unwrap(), m, "{}", hex_encode(&b));
}

/// encoding E-19.8: SUBSCRIBE and PING frames.
#[test]
fn e19_8_frames() {
    let m = Message::new(
        7,
        Frame::Subscribe(Subscribe {
            spaces: vec![SubscribeSpace {
                space_id: SpaceId([0xa5; 16]),
                seq: 1842,
                keyring_n: 42,
            }],
        }),
    );
    assert_eq!(
        hex_encode(&m.to_cbor()),
        "836953554253435249424507a166737061636573818350a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5190732182a"
    );
    rt(&m);
    let p = Message::new(0, Frame::Ping);
    assert_eq!(hex_encode(&p.to_cbor()), "836450494e4700f6");
    rt(&p);
    rt(&Message::new(0, Frame::Pong));
}

/// encoding E-13: every frame type round-trips.
#[test]
fn all_frames() {
    assert!(keys_canonical(&["client_nonce", "session_token"]));
    assert!(keys_canonical(&["seq", "head", "spaces", "batches"]));
    assert!(keys_canonical(&["space_id", "keyring_n", "keyring_hash"]));
    assert!(keys_canonical(&["seq", "head", "space_id"]));
    assert!(keys_canonical(&["records", "space_id"]));
    assert!(keys_canonical(&["entries", "space_id"]));
    assert!(keys_canonical(&["ref", "kind"]));
    let frames = vec![
        Frame::Hello(Hello {
            client_nonce: [1; 32],
            session_token: "tok".into(),
        }),
        Frame::Challenge(Challenge {
            server_nonce: [2; 32],
        }),
        Frame::Prove(Prove { mac: [3; 32] }),
        Frame::Welcome(Welcome {
            expires: Time(1_797_454_800),
        }),
        Frame::Unsubscribe(Unsubscribe {
            spaces: vec![SpaceId([1; 16])],
        }),
        Frame::Ack(Ack {
            seq: Some(5),
            head: Some(Head([5; 32])),
            ..Ack::default()
        }),
        Frame::Ack(Ack {
            spaces: vec![AckSpace {
                space_id: SpaceId([1; 16]),
                keyring_n: 4,
                keyring_hash: EntryHash([4; 32]),
            }],
            batches: vec![AckBatch {
                seq: 9,
                head: Head([9; 32]),
                space_id: SpaceId([1; 16]),
            }],
            ..Ack::default()
        }),
        Frame::Reject(Problem::new(ErrorCode::StaleKeyring, "stale")),
        Frame::Notify(Notify {
            r#ref: "e_51ab".into(),
            kind: "enrollment_requested".into(),
        }),
        Frame::Live(Live {
            ct: Bytes(vec![1; 40 + 256]),
            mac: [1; 32],
            seq: 1,
            head: Head([1; 32]),
            epoch: 0,
            counter: 1,
            space_id: SpaceId([1; 16]),
            device_id: DeviceId([2; 16]),
        }),
        Frame::KeyringAppend(crate::api::KeyringAppend {
            entries: vec![crate::keyring::tests::e19_2_entry_suite1()],
            ..Default::default()
        }),
    ];
    for (i, f) in frames.into_iter().enumerate() {
        rt(&Message::new(i as u64, f));
    }
    // Welcome.expires is a tstr in E-15.3 format
    let w = Message::new(
        1,
        Frame::Welcome(Welcome {
            expires: Time(1_797_454_800),
        }),
    )
    .to_cbor();
    assert!(w.windows(20).any(|x| x == b"2026-12-16T21:00:00Z"));
}

/// encoding E-2.5: unsigned bodies ignore unknown keys (still canonical); E-13.3 `Prove`
/// with an extra `channel_binding` key is accepted; empty lists may be absent.
#[test]
fn lenient_bodies() {
    let mut e = Encoder::new();
    e.array(3);
    e.text("PROVE");
    e.u64(3);
    e.map(2);
    e.text("mac");
    e.bytes(&[3; 32]);
    e.text("channel_binding");
    e.bytes(&[1]);
    let m: Message = from_slice(&e.into_vec()).unwrap();
    assert_eq!(m.frame, Frame::Prove(Prove { mac: [3; 32] }));
    // out of order is still rejected
    let mut e = Encoder::new();
    e.array(3);
    e.text("PROVE");
    e.u64(3);
    e.map(2);
    e.text("zzz");
    e.u64(1);
    e.text("mac");
    e.bytes(&[3; 32]);
    assert!(from_slice::<Message>(&e.into_vec()).is_err());
    // an empty ACK and an ACK with empty lists decode the same
    let mut e = Encoder::new();
    e.map(2);
    e.text("spaces");
    e.array(0);
    e.text("batches");
    e.array(0);
    assert_eq!(from_slice::<Ack>(&e.into_vec()).unwrap(), Ack::default());
    assert_eq!(from_slice::<Ack>(&[0xa0]).unwrap(), Ack::default());
    assert_eq!(Ack::default().to_cbor(), vec![0xa0]);
}

/// encoding E-13.1 / E-13.2: framing errors.
#[test]
fn framing_errors() {
    // unknown type
    let mut e = Encoder::new();
    e.array(3);
    e.text("HELO");
    e.u64(1);
    e.null();
    assert!(from_slice::<Message>(&e.into_vec()).is_err());
    // PING body must be null
    let mut e = Encoder::new();
    e.array(3);
    e.text("PING");
    e.u64(0);
    e.map(0);
    assert!(from_slice::<Message>(&e.into_vec()).is_err());
    // two elements
    assert!(from_slice::<Message>(&hex_decode("826450494e4700").unwrap()).is_err());
    // SUBSCRIBE needs at least one space
    let mut e = Encoder::new();
    e.array(3);
    e.text("SUBSCRIBE");
    e.u64(1);
    e.map(1);
    e.text("spaces");
    e.array(0);
    assert!(from_slice::<Message>(&e.into_vec()).is_err());
    // keyring_n is u32
    let mut e = Encoder::new();
    e.array(3);
    e.text("SUBSCRIBE");
    e.u64(1);
    e.map(1);
    e.text("spaces");
    e.array(1);
    e.array(3);
    e.bytes(&[1; 16]);
    e.u64(1);
    e.u64(1 << 33);
    assert!(from_slice::<Message>(&e.into_vec()).is_err());
}

/// server.md P-1: raw splitting and building from stored bytes.
#[test]
fn raw_helpers() {
    let m = Message::new(
        0,
        Frame::Ack(Ack {
            seq: Some(1),
            head: Some(Head([1; 32])),
            ..Ack::default()
        }),
    );
    let b = m.to_cbor();
    let (ty, id, body) = split_message(&b).unwrap();
    assert_eq!((ty, id), ("ACK", 0));
    assert_eq!(message_bytes(ty, id, body), b);
    let e = crate::keyring::tests::e19_2_entry_suite1();
    let eb = e.to_cbor();
    let kb = keyring_body(&SpaceId([0xa5; 16]), &[&eb]);
    let msg = message_bytes("KEYRING", 0, &kb);
    let m: Message = from_slice(&msg).unwrap();
    assert_eq!(
        m.frame,
        Frame::Keyring(KeyringPush {
            entries: vec![e],
            space_id: SpaceId([0xa5; 16])
        })
    );
    let _ = Hash32::default();
}
