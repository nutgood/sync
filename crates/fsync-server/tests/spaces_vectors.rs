//! Wire vectors of the spaces/log/realtime component: `testvectors/server-spaces.json`.
//!
//! Pins the bytes the server produces for `GET .../log` records (S-10.5.6, encoding.md
//! E-10.5), the realtime push and reply frames (S-11.3: `KEYRING`, `BATCHES`, `ACK` for
//! `SUBSCRIBE`/`APPEND`/`KEYRING_APPEND` (SI-19), `REJECT` with `space_id`), the head chain
//! (spec 6.4 step 4, encoding.md E-10.4), the invite link (S-9.9) and `retry_after`
//! rounding (S-9.2 step 5). Checked on every run; a missing file is a failure. Regenerate
//! deliberately with `FSYNC_REGEN_VECTORS=1`. The ACK and REJECT layouts are also
//! checked against bytes derived by hand from the S-11.3 CDDL.

use std::path::PathBuf;

use fsync_proto::ErrorCode;
use fsync_proto::api::{BatchPosition, KeyringAppendResponse, KeyringPosition};
use fsync_proto::codec::Encode;
use fsync_proto::ids::{EntryHash, HEAD_0, Head, SpaceId};
use fsync_proto::log::log_head;
use fsync_proto::realtime::{Ack, Frame, Message, batches_body, keyring_body, message_bytes};
use fsync_server::domain::commit::retry_secs;
use fsync_server::domain::invites::invite_link;
use fsync_server::domain::spaces::encode_records;
use fsync_server::error::ApiError;
use fsync_server::http::realtime::keyring_ack;
use serde_json::{Value, json};

fn vectors() -> Value {
    // Two opaque canonical CBOR items stand in for batches (the server never re-encodes).
    let b1 = vec![0xa1, 0x61, 0x61, 0x01];
    let b2 = vec![0xa1, 0x61, 0x62, 0x02];
    let h1 = log_head(&HEAD_0, &b1);
    let h2 = log_head(&h1, &b2);
    let space = SpaceId([0x5a; 16]);
    let log = encode_records(&[(1, h1.0, b1.clone().into()), (2, h2.0, b2.clone().into())]);
    let keyring = message_bytes("KEYRING", 0, &keyring_body(&space, &[&b1, &b2]));
    let batches = message_bytes(
        "BATCHES",
        0,
        &batches_body(&space, &[(1, h1, &b1), (2, h2, &b2)]),
    );
    let ack_sub = Message::new(9, Frame::Ack(Ack::default())).to_cbor();
    let ack_append = Message::new(
        4,
        Frame::Ack(Ack {
            seq: Some(2),
            head: Some(h2),
            ..Ack::default()
        }),
    )
    .to_cbor();
    let ka = keyring_ack(&KeyringAppendResponse {
        spaces: vec![KeyringPosition {
            space_id: space,
            keyring_n: 3,
            keyring_hash: EntryHash([0x33; 32]),
        }],
        batches: vec![BatchPosition {
            space_id: space,
            seq: 2,
            head: h2,
        }],
    });
    let ack_keyring = Message::new(6, Frame::Ack(ka)).to_cbor();
    let reject = Message::new(
        0,
        Frame::Reject(
            ApiError::new(ErrorCode::SeqTruncated)
                .oldest_seq(4)
                .space_id(space.0)
                .into_problem(),
        ),
    )
    .to_cbor();
    json!({
        "description": "fsync-server spaces/log/realtime vectors (server.md S-9.2, S-9.9, S-10.5.6, S-11.3)",
        "batches_hex": [hex::encode(&b1), hex::encode(&b2)],
        "heads": [hex::encode(h1.0), hex::encode(h2.0)],
        "log_cbor_seq_hex": hex::encode(&log),
        "keyring_push_hex": hex::encode(&keyring),
        "batches_push_hex": hex::encode(&batches),
        "ack_subscribe_hex": hex::encode(&ack_sub),
        "ack_append_hex": hex::encode(&ack_append),
        "ack_keyring_append_hex": hex::encode(&ack_keyring),
        "reject_seq_truncated_hex": hex::encode(&reject),
        "invite_link": invite_link("https://sync.example.org", &[0xab; 16]),
        "retry_after": [
            {"expires_ms": 5000, "now_ms": 0, "secs": retry_secs(5000, 0)},
            {"expires_ms": 5000, "now_ms": 999, "secs": retry_secs(5000, 999)},
            {"expires_ms": 5000, "now_ms": 4999, "secs": retry_secs(5000, 4999)},
        ],
    })
}

/// server.md S-10.5.6 / S-11.3 / encoding.md E-10.4, E-10.5, E-13: the component's wire
/// bytes are pinned by `testvectors/server-spaces.json`.
#[test]
fn server_spaces_vectors() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testvectors/server-spaces.json");
    let got = vectors();
    let regen = std::env::var_os("FSYNC_REGEN_VECTORS").is_some();
    if regen {
        let mut text = serde_json::to_string_pretty(&got).unwrap();
        text.push('\n');
        std::fs::write(&path, text).unwrap();
    }
    assert!(
        path.exists(),
        "{} is missing; regenerate deliberately with FSYNC_REGEN_VECTORS=1",
        path.display()
    );
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(on_disk, got, "wire values changed; see {}", path.display());

    // Independent spot checks.
    let log = hex::decode(got["log_cbor_seq_hex"].as_str().unwrap()).unwrap();
    // `[1, h'..32..', {a:1}]` then `[2, ...]`: the batch is embedded as a data item.
    assert_eq!(&log[..4], &[0x83, 0x01, 0x58, 0x20]);
    assert_eq!(&log[36..40], &[0xa1, 0x61, 0x61, 0x01]);
    assert_eq!(log[40], 0x83);
    // An empty ACK is `["ACK", 9, {}]`.
    assert_eq!(
        got["ack_subscribe_hex"],
        hex::encode([0x83, 0x63, b'A', b'C', b'K', 0x09, 0xa0])
    );
    // The head chain: head_1 = H(ctx || HEAD_0 || batch_id(b1)) (encoding.md E-10.4).
    let b1 = [0xa1, 0x61, 0x61, 0x01];
    let id = fsync_proto::ids::batch_id(&b1);
    assert_eq!(
        got["heads"][0],
        hex::encode(fsync_crypto::ids::log_head(&[0; 32], &id.0))
    );
    assert_eq!(
        got["invite_link"],
        format!("https://sync.example.org/invite/{}", "ab".repeat(16))
    );
    assert_eq!(got["retry_after"][1]["secs"], 5);
    assert_eq!(got["retry_after"][2]["secs"], 1);
    let _ = Head([0; 32]);
}

/// Hand-built CBOR (RFC 8949 heads; FS-CBOR map keys sorted length-first, then bytewise).
fn txt(out: &mut Vec<u8>, s: &str) {
    assert!(s.len() < 24);
    out.push(0x60 | s.len() as u8);
    out.extend_from_slice(s.as_bytes());
}

fn bstr(out: &mut Vec<u8>, b: &[u8]) {
    if b.len() < 24 {
        out.push(0x40 | b.len() as u8);
    } else {
        out.extend_from_slice(&[0x58, b.len() as u8]);
    }
    out.extend_from_slice(b);
}

/// server.md S-11.3 (SI-19): the `KEYRING_APPEND` ACK is `["ACK", id, {spaces: [{space_id,
/// keyring_n, keyring_hash}], batches: [{space_id, seq, head}]}]`, and an id-0 `REJECT` is
/// the Problem members plus `space_id` and `oldest_seq` (S-7.9, S-11.4). Derived by hand,
/// independent of the encoder under test.
#[test]
fn ack_and_reject_layout_by_hand() {
    let got = vectors();
    let space = [0x5a; 16];
    let h2 = hex::decode(got["heads"][1].as_str().unwrap()).unwrap();

    let mut ack = vec![0x83];
    txt(&mut ack, "ACK");
    ack.push(0x06);
    ack.push(0xa2);
    txt(&mut ack, "spaces"); // 6 bytes: sorts before "batches" (7)
    ack.push(0x81);
    ack.push(0xa3);
    txt(&mut ack, "space_id");
    bstr(&mut ack, &space);
    txt(&mut ack, "keyring_n");
    ack.push(0x03);
    txt(&mut ack, "keyring_hash");
    bstr(&mut ack, &[0x33; 32]);
    txt(&mut ack, "batches");
    ack.push(0x81);
    ack.push(0xa3);
    txt(&mut ack, "seq");
    ack.push(0x02);
    txt(&mut ack, "head");
    bstr(&mut ack, &h2);
    txt(&mut ack, "space_id");
    bstr(&mut ack, &space);
    assert_eq!(got["ack_keyring_append_hex"], hex::encode(&ack));

    let mut rej = vec![0x83];
    txt(&mut rej, "REJECT");
    rej.push(0x00);
    rej.push(0xa6);
    txt(&mut rej, "code");
    txt(&mut rej, "seq_truncated");
    txt(&mut rej, "type");
    let ty = "urn:fsync:error:seq_truncated";
    rej.extend_from_slice(&[0x78, ty.len() as u8]);
    rej.extend_from_slice(ty.as_bytes());
    txt(&mut rej, "title");
    txt(&mut rej, "Log position truncated");
    txt(&mut rej, "status");
    rej.extend_from_slice(&[0x19, 0x01, 0x9a]); // 410
    txt(&mut rej, "space_id");
    bstr(&mut rej, &space);
    txt(&mut rej, "oldest_seq");
    rej.push(0x04);
    assert_eq!(got["reject_seq_truncated_hex"], hex::encode(&rej));

    // `BATCHES {records, space_id}` with each record `[seq, head, batch-as-data-item]`.
    let h1 = hex::decode(got["heads"][0].as_str().unwrap()).unwrap();
    let mut bat = vec![0x83];
    txt(&mut bat, "BATCHES");
    bat.push(0x00);
    bat.push(0xa2);
    txt(&mut bat, "records");
    bat.push(0x82);
    bat.extend_from_slice(&[0x83, 0x01]);
    bstr(&mut bat, &h1);
    bat.extend_from_slice(&[0xa1, 0x61, 0x61, 0x01]);
    bat.extend_from_slice(&[0x83, 0x02]);
    bstr(&mut bat, &h2);
    bat.extend_from_slice(&[0xa1, 0x61, 0x62, 0x02]);
    txt(&mut bat, "space_id");
    bstr(&mut bat, &space);
    assert_eq!(got["batches_push_hex"], hex::encode(&bat));
}
