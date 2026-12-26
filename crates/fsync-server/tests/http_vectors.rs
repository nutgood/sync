//! Wire-format vectors of the HTTP core: `testvectors/server-http.json`.
//!
//! Pins the problem documents of every error code (server.md S-7.9), the `Date` format
//! (S-7.3.1), the idempotency request hash (S-7.10), the dev issuer's `sub`/`kid`
//! derivations and PKCE S256 (S-13.1), the request MAC input as the server verifies it
//! (S-7.3 through crypto.md C-17.3) and the namespace → manifest URL mapping (S-9.12.1).
//! Generated when absent; checked on every run. Regenerate deliberately with
//! `FSYNC_REGEN_VECTORS=1`.

use std::path::PathBuf;

use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::body_hash;
use fsync_server::error::{ALL_CODES, ApiError};
use fsync_server::http::imf_fixdate;
use fsync_server::idempotency::req_hash;
use fsync_server::nsmanifest::manifest_url;
use fsync_server::oidc_dev::{kid_for, pkce_challenge, subject_for};
use serde_json::{Value, json};

fn vectors() -> Value {
    let problems: Vec<Value> = ALL_CODES
        .iter()
        .map(|c| serde_json::to_value(ApiError::new(c.clone()).problem()).unwrap())
        .collect();
    let dates: Vec<Value> = [
        0i64,
        784_111_777_000,
        951_782_400_999,
        1_765_929_600_000,
        253_402_300_799_000,
    ]
    .iter()
    .map(|ms| json!({"ms": ms, "date": imf_fixdate(*ms)}))
    .collect();
    let idem: Vec<Value> = [
        ("POST", "/v1/accounts", &b"{}"[..]),
        ("DELETE", "/v1/me/reset", &b""[..]),
        ("POST", "/v1/keyring?x=1", &[0x82, 0x01, 0x02][..]),
    ]
    .iter()
    .map(|(m, t, b)| {
        json!({"method": m, "target": t, "body_hex": hex::encode(b),
               "req_hash": hex::encode(req_hash(m, t, b))})
    })
    .collect();
    let subjects: Vec<Value> = ["alice@example.org", "Alice@Example.ORG", "bob@example.org"]
        .iter()
        .map(|e| json!({"email": e, "sub": subject_for(e)}))
        .collect();
    let mut point = vec![0x04u8];
    point.extend((1..=64).map(|i| i as u8));
    let key = SessionKey::from_bytes([0x42; 32]);
    let body = br#"{"blob":"AAEC"}"#;
    let mac = key.request_mac("PUT", "/v1/me/master-blob", &body_hash(body), 1_765_929_600);
    json!({
        "description": "fsync-server HTTP core vectors (server.md S-7.3, S-7.3.1, S-7.9, S-7.10, S-9.12.1, S-13.1)",
        "problems": problems,
        "imf_fixdate": dates,
        "idempotency_req_hash": idem,
        "dev_issuer_sub": subjects,
        "dev_issuer_kid": {"sec1_hex": hex::encode(&point), "kid": kid_for(&point)},
        "pkce_s256": {"verifier": "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                      "challenge": pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")},
        "request_mac": {
            "session_key_hex": hex::encode([0x42; 32]), "method": "PUT",
            "target": "/v1/me/master-blob", "body": String::from_utf8_lossy(body),
            "timestamp": 1_765_929_600u64,
            "header": fsync_proto::json::b64_encode(&mac),
        },
        "manifest_url": [
            {"namespace": "org.example.music", "url": manifest_url("org.example.music")},
            {"namespace": "com.example.app-1", "url": manifest_url("com.example.app-1")},
        ],
    })
}

/// server.md S-7.9 / S-7.3.1 / S-7.10 / S-13.1: the HTTP core's wire values are pinned
/// by `testvectors/server-http.json`.
#[test]
fn server_http_vectors() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testvectors/server-http.json");
    let got = vectors();
    let regen = std::env::var_os("FSYNC_REGEN_VECTORS").is_some();
    if regen || !path.exists() {
        let mut text = serde_json::to_string_pretty(&got).unwrap();
        text.push('\n');
        std::fs::write(&path, text).unwrap();
    }
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        on_disk,
        got,
        "HTTP wire values changed; see {}",
        path.display()
    );

    // Independent spot checks against the design text.
    assert_eq!(
        got["problems"][0]["type"],
        "urn:fsync:error:invalid_request"
    );
    for (code, status) in [
        ("policy_changed", 409),
        ("revision_conflict", 409),
        ("gone", 410),
        ("cursor_expired", 410),
        ("unavailable", 503),
    ] {
        let problem = got["problems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["code"] == code)
            .unwrap();
        assert_eq!(problem["status"], status, "{code}");
    }
    assert_eq!(
        got["imf_fixdate"][1]["date"],
        "Sun, 06 Nov 1994 08:49:37 GMT"
    );
    assert_eq!(
        got["pkce_s256"]["challenge"],
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    assert_eq!(
        got["dev_issuer_sub"][0]["sub"],
        got["dev_issuer_sub"][1]["sub"]
    );
    assert_eq!(
        got["manifest_url"][0]["url"],
        "https://music.example.org/.well-known/fsync-app.json"
    );
    // The idempotency hash is BLAKE3(method || 0 || target || 0 || body).
    let mut pre = b"POST\0/v1/accounts\0".to_vec();
    pre.extend_from_slice(b"{}");
    assert_eq!(
        got["idempotency_req_hash"][0]["req_hash"],
        hex::encode(blake3::hash(&pre).as_bytes())
    );
}
