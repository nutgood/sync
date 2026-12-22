//! encoding E-2.7: decoders never panic; every accepted input re-encodes to itself
//! (injective decoding), checked by exhaustive single-byte mutations and truncations of
//! valid structures.

use crate::codec::{Decode, Encode, from_slice};
use crate::testutil::*;

fn mutate_all<T: Decode + Encode>(valid: &[u8]) -> usize {
    let mut accepted = 0;
    let check = |b: &[u8], accepted: &mut usize| {
        if let Ok(v) = from_slice::<T>(b) {
            *accepted += 1;
            assert_eq!(
                v.to_cbor(),
                b,
                "accepted input does not re-encode identically"
            );
        }
    };
    check(valid, &mut accepted);
    let mut buf = valid.to_vec();
    for i in 0..buf.len() {
        for m in [0x01u8, 0x80, 0xff] {
            buf[i] ^= m;
            check(&buf, &mut accepted);
            buf[i] ^= m;
        }
    }
    for cut in 0..valid.len() {
        assert!(
            from_slice::<T>(&valid[..cut]).is_err(),
            "truncated input accepted"
        );
    }
    let mut longer = valid.to_vec();
    longer.push(0);
    assert!(from_slice::<T>(&longer).is_err(), "trailing byte accepted");
    accepted
}

/// encoding E-2.7 (fuzz target codec_roundtrip) on every top-level protocol structure.
#[test]
fn mutations() {
    use crate::keyring::KeyringEntry;
    use crate::log::Batch;
    use crate::op::OpEnvelope;
    use crate::realtime::Message;

    let o = Account::person(1);
    let chain0 = o.entries[0].clone();
    assert!(mutate_all::<crate::chain::ChainEntry>(&chain0) >= 1);

    let chains = Chains::of(&[&o]);
    let s = Space::create(
        genesis_body(vec![o.record(crate::keyring::Role::Owner, false)], None, 1),
        &o,
        &chains,
    )
    .unwrap();
    assert!(mutate_all::<KeyringEntry>(&s.entries[0]) >= 1);
    let cp = crate::keyring::tests::e19_2_entry_suite1().to_cbor();
    assert!(mutate_all::<KeyringEntry>(&cp) >= 1);

    let env = crate::op::tests::e19_envelope(vec![0xab; 256], [0x88; 32]);
    assert!(mutate_all::<OpEnvelope>(&env.to_cbor()) >= 1);

    let mut b = Batch {
        ops: vec![env],
        sig: crate::codec::Bytes(vec![1, 2, 3]),
        root: Default::default(),
        suite: 1,
        seen_seq: 0,
        space_id: Default::default(),
        device_id: Default::default(),
        seen_head: crate::ids::HEAD_0,
        account_id: Default::default(),
        device_seq: 1,
        keyring_len: 2,
    };
    b.set_root();
    assert!(mutate_all::<Batch>(&b.to_cbor()) >= 1);

    let m = Message::new(3, crate::realtime::Frame::Append(b));
    assert!(mutate_all::<Message>(&m.to_cbor()) >= 1);
    let ka = crate::api::KeyringAppend {
        entries: vec![crate::keyring::tests::e19_2_entry_suite1()],
        ..Default::default()
    };
    assert!(mutate_all::<crate::api::KeyringAppend>(&ka.to_cbor()) >= 1);
}

/// Valid encodings of every top-level structure: the seed corpus of [`fuzz_codec_roundtrip`].
fn corpus() -> Vec<Vec<u8>> {
    use crate::codec::Bytes;
    use crate::ids::{AccountId, DeviceId, Head, InviteId, KeyId, NodeTag, SpaceId};
    use crate::live::{Live, LiveOp, LiveOps, LivePlain, pad_live};
    use crate::log::{Batch, LogRecord};
    use crate::op::{OpKind, pad_payload};
    use crate::realtime::{Frame, Message};

    let o = Account::person(1);
    let chains = Chains::of(&[&o]);
    let s = Space::create(
        genesis_body(vec![o.record(crate::keyring::Role::Owner, false)], None, 1),
        &o,
        &chains,
    )
    .unwrap();
    let env = crate::op::tests::e19_envelope(vec![0xab; 256], [0x88; 32]);
    let mut b = Batch {
        ops: vec![env.clone()],
        sig: Bytes(vec![1, 2, 3]),
        root: Default::default(),
        suite: 1,
        seen_seq: 0,
        space_id: Default::default(),
        device_id: Default::default(),
        seen_head: crate::ids::HEAD_0,
        account_id: Default::default(),
        device_seq: 1,
        keyring_len: 2,
    };
    b.set_root();
    let (h, body) = crate::op::tests::e19_payload();
    let live_ops = LivePlain::Ops(LiveOps {
        ops: vec![LiveOp {
            kind: OpKind::Tombstone,
            payload: Bytes(crate::op::payload_bytes(&h, &body)),
            node_tag: NodeTag([3; 32]),
        }],
        until_device_seq: 4,
    });
    let mut out = vec![
        o.entries[0].to_vec(),
        s.entries[0].to_vec(),
        crate::keyring::tests::e19_2_entry_suite1().to_cbor(),
        env.to_cbor(),
        b.to_cbor(),
        LogRecord {
            seq: 1,
            head: Head([1; 32]),
            batch: b.clone(),
        }
        .to_cbor(),
        Message::new(3, Frame::Append(b)).to_cbor(),
        crate::api::KeyringAppend {
            entries: vec![crate::keyring::tests::e19_2_entry_suite1()],
            ..Default::default()
        }
        .to_cbor(),
        crate::invite::Acceptance {
            mac: Some([9; 32]),
            sig: Bytes(vec![1]),
            suite: 1,
            space_id: SpaceId([0xa5; 16]),
            device_id: DeviceId([0x77; 16]),
            invite_id: InviteId([0x5e; 16]),
            account_id: AccountId([0x66; 32]),
            account_key_id: KeyId([0x44; 32]),
        }
        .to_cbor(),
        Live {
            ct: Bytes(vec![0x11; 24 + 256]),
            mac: [2; 32],
            seq: 7,
            head: Head([7; 32]),
            epoch: 1,
            counter: 1,
            space_id: SpaceId([1; 16]),
            device_id: DeviceId([2; 16]),
        }
        .to_cbor(),
        pad_live(&live_ops),
        pad_payload(&h, &body),
        crate::error::Problem::new(crate::ErrorCode::InvalidRequest, "bad").to_cbor(),
        b"2026-12-16T21:00:00Z".to_vec(),
        b"https://sync.example.org/invite/5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e".to_vec(),
    ];
    out.extend(o.entries.iter().skip(1).map(|e| e.to_vec()));
    out.extend(s.entries.iter().skip(1).map(|e| e.to_vec()));
    out
}

/// encoding E-2.7 fuzz target `codec_roundtrip` ([`crate::fuzz::codec_roundtrip`]) driven
/// by a deterministic mutation fuzzer: multi-byte flips, CBOR-significant byte values,
/// insertions, deletions, splices between structures and uniformly random inputs up to
/// 4 KiB, each decoded as every top-level type. Decoders must not panic and accepted inputs
/// must re-encode identically. `FUZZ_ITERS` raises the iteration count.
#[test]
fn fuzz_codec_roundtrip() {
    let corpus = corpus();
    for c in &corpus {
        crate::fuzz::codec_roundtrip(c);
    }
    let iters: u64 = std::env::var("FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50_000);
    let mut s: u64 = 0x2545_f491_4f6c_dd1d;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    const MAGIC: [u8; 16] = [
        0x00, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1f, 0x40, 0x5f, 0x60, 0x7f, 0x9f, 0xbf, 0xf6, 0xf7,
        0xff,
    ];
    for _ in 0..iters {
        let mut buf = if rnd() % 16 == 0 {
            let n = (rnd() % 4096) as usize;
            (0..n).map(|_| rnd() as u8).collect()
        } else {
            corpus[(rnd() % corpus.len() as u64) as usize].clone()
        };
        let edits = 1 + rnd() % 8;
        for _ in 0..edits {
            let len = buf.len().max(1);
            let at = (rnd() % len as u64) as usize;
            match rnd() % 6 {
                0 if !buf.is_empty() => buf[at] ^= 1 << (rnd() % 8),
                1 if !buf.is_empty() => buf[at] = MAGIC[(rnd() % 16) as usize],
                2 => {
                    let at = at.min(buf.len());
                    buf.insert(at, rnd() as u8);
                }
                3 if !buf.is_empty() => {
                    let n = (1 + rnd() % 16) as usize;
                    let end = (at + n).min(buf.len());
                    buf.drain(at..end);
                }
                4 => {
                    let other = &corpus[(rnd() % corpus.len() as u64) as usize];
                    if !other.is_empty() {
                        let from = (rnd() % other.len() as u64) as usize;
                        let n = (1 + rnd() % 64) as usize;
                        let piece = &other[from..(from + n).min(other.len())];
                        let at = at.min(buf.len());
                        buf.splice(at..at, piece.iter().copied());
                    }
                }
                _ => buf.truncate(at),
            }
        }
        crate::fuzz::codec_roundtrip(&buf);
    }
}
