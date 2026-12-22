//! Fuzz entry points (encoding.md E-2.7 fuzz target `codec_roundtrip`).
//!
//! [`codec_roundtrip`] feeds one arbitrary input to every top-level decoder and parser of
//! the crate. It panics only when a decoder accepts an input that does not re-encode to
//! the same bytes (E-2.7 injectivity); any other panic comes from a decoder and is a bug.
//! A cargo-fuzz target is a one-line wrapper:
//! `fuzz_target!(|d: &[u8]| fsync_proto::fuzz::codec_roundtrip(d));`. The crate's own
//! tests drive it with a seeded mutation fuzzer (see `adversarial.rs`).

use crate::codec::{Decode, Encode, from_slice};

fn strict<T: Decode + Encode>(data: &[u8], what: &str) {
    if let Ok(v) = from_slice::<T>(data) {
        assert_eq!(
            v.to_cbor(),
            data,
            "{what}: accepted input does not re-encode identically"
        );
    }
}

/// Decodes `data` as every top-level protocol structure, runs every raw splitter, payload
/// and padding parser and every text parser. Panics on a non-injective decode.
pub fn codec_roundtrip(data: &[u8]) {
    use crate::{api, chain, error, invite, json, keyring, live, log, op, pin, plain, realtime};

    strict::<chain::ChainEntry>(data, "ChainEntry");
    strict::<keyring::KeyringEntry>(data, "KeyringEntry");
    strict::<log::Batch>(data, "Batch");
    strict::<log::LogRecord>(data, "LogRecord");
    strict::<op::OpEnvelope>(data, "OpEnvelope");
    strict::<realtime::Message>(data, "Message");
    strict::<api::KeyringAppend>(data, "KeyringAppend");
    strict::<api::SpaceCreate>(data, "SpaceCreate");
    strict::<api::ChunkUpload>(data, "ChunkUpload");
    strict::<api::ChunkRead>(data, "ChunkRead");
    strict::<api::GrantSigned>(data, "GrantSigned");
    strict::<invite::Acceptance>(data, "Acceptance");
    strict::<live::Live>(data, "Live");
    strict::<live::LivePlain>(data, "LivePlain");
    strict::<pin::Pin>(data, "Pin");
    strict::<pin::LogPin>(data, "LogPin");
    strict::<op::PayloadHeader>(data, "PayloadHeader");
    // REJECT bodies are decoded leniently (unknown members tolerated): no-panic only.
    let _ = from_slice::<error::Problem>(data);

    if let Ok(env) = from_slice::<op::OpEnvelope>(data) {
        let _ = plain::server_view(&env);
    }
    for kind in op::OpKind::ALL {
        let _ = op::unpad_payload(data, kind);
    }
    let _ = live::unpad_live(data);
    let _ = log::split_log_record(data);
    let _ = realtime::split_message(data);
    let _ = crate::codec::split_seq(data);
    let _ = api::KeyringAppend::decode_raw(data);
    let _ = api::SpaceCreate::split_raw(data);

    if let Ok(s) = core::str::from_utf8(data) {
        let _ = json::Time::parse(s);
        let _ = json::Date::parse(s);
        let _ = json::hex_decode(s);
        let _ = json::b64_decode(s);
        let _ = api::parse_quota(s);
        let _ = invite::parse_invite_url(s);
    }
}
