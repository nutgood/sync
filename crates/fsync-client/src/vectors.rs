//! Client test vectors (client.md C-21.1): `testvectors/client.json`, regenerated when
//! `FSYNC_REGEN_VECTORS=1`, otherwise compared on every run.

use fsync_crypto::{ctx, hash};
use fsync_proto::ids::DeviceId;
use serde_json::{Value, json};

use crate::account::pairing_fingerprint;

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn pattern(len: usize, start: u8) -> Vec<u8> {
    (0..len).map(|i| start.wrapping_add(i as u8)).collect()
}

/// `check` of a `kv.log` record (C-19.3): first 16 bytes of `H(LOCAL_RECORD; payload)`.
pub(crate) fn local_record_check(payload: &[u8]) -> [u8; 16] {
    let h = hash::hash(ctx::LOCAL_RECORD, &[payload]);
    let mut out = [0u8; 16];
    out.copy_from_slice(&h[..16]);
    out
}

/// The vector file content.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn generate() -> Value {
    let mut pairing = Vec::new();
    for (start, klen, slen) in [
        (
            0u8,
            fsync_crypto::kem::PUBLIC_KEY_LEN,
            fsync_crypto::sig::PUBLIC_KEY_LEN,
        ),
        (0x40, 32, 64),
        (0x80, 0, 1),
    ] {
        let mut id = [0u8; 16];
        id.copy_from_slice(&pattern(16, start));
        let device_id = DeviceId(id);
        let dkem = pattern(klen, start.wrapping_add(16));
        let dsig = pattern(slen, start.wrapping_add(32));
        let (fp, display) = pairing_fingerprint(&device_id, &dkem, &dsig);
        pairing.push(json!({
            "device_id": hex::encode(id),
            "dkem_public": hex::encode(&dkem),
            "dsig_public": hex::encode(&dsig),
            "fp": hex::encode(fp),
            "display": display,
        }));
    }
    let mut local = Vec::new();
    for len in [0usize, 1, 37, 300] {
        let p = pattern(len, 0);
        local.push(json!({
            "payload": hex::encode(&p),
            "check": hex::encode(local_record_check(&p)),
        }));
    }
    json!({ "pairing_code": pairing, "local_record": local })
}

/// Checks a parsed vector file against this implementation.
pub(crate) fn check(v: &Value) -> Result<(), String> {
    let pairing = v["pairing_code"].as_array().ok_or("pairing_code")?;
    for p in pairing {
        let id: [u8; 16] = hex::decode(p["device_id"].as_str().ok_or("device_id")?)
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(|_| "device_id length")?;
        let dkem =
            hex::decode(p["dkem_public"].as_str().ok_or("dkem")?).map_err(|e| e.to_string())?;
        let dsig =
            hex::decode(p["dsig_public"].as_str().ok_or("dsig")?).map_err(|e| e.to_string())?;
        let (fp, display) = pairing_fingerprint(&DeviceId(id), &dkem, &dsig);
        if hex::encode(fp) != p["fp"].as_str().ok_or("fp")? {
            return Err("pairing fp mismatch".into());
        }
        if display != p["display"].as_str().ok_or("display")? {
            return Err("pairing display mismatch".into());
        }
    }
    let local = v["local_record"].as_array().ok_or("local_record")?;
    for l in local {
        let p = hex::decode(l["payload"].as_str().ok_or("payload")?).map_err(|e| e.to_string())?;
        if hex::encode(local_record_check(&p)) != l["check"].as_str().ok_or("check")? {
            return Err("local record check mismatch".into());
        }
    }
    if pairing.is_empty() || local.is_empty() {
        return Err("empty vector file".into());
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn path() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testvectors/client.json")
    }

    /// client.md C-21.1, C-6.5, C-19.3: `testvectors/client.json` is reproduced exactly.
    #[test]
    fn client_vectors_generate() {
        let v = generate();
        let text = serde_json::to_string_pretty(&v).unwrap() + "\n";
        if std::env::var("FSYNC_REGEN_VECTORS").as_deref() == Ok("1") {
            std::fs::write(path(), &text).unwrap();
        }
        let on_disk = std::fs::read_to_string(path()).expect("testvectors/client.json");
        let parsed: Value = serde_json::from_str(&on_disk).unwrap();
        assert_eq!(
            parsed, v,
            "testvectors/client.json differs; regenerate deliberately"
        );
        check(&parsed).unwrap();
    }

    /// A tampered vector is detected.
    #[test]
    fn tampered_vector_rejected() {
        let mut v = generate();
        v["pairing_code"][0]["display"] = json!("0000-0000");
        assert!(check(&v).is_err());
        let mut v = generate();
        v["local_record"][1]["check"] = json!("00".repeat(16));
        assert!(check(&v).is_err());
    }
}
