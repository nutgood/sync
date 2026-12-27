//! Small helpers shared by the scenarios.
#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;

use fsync_client::{HttpRequest, Node, PutOptions, PutSource, Space};
use fsync_e2e::{Matcher, TamperHandle};

/// Deterministic pseudo-random bytes (BLAKE3 XOF of `seed`).
pub fn data(seed: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    blake3::Hasher::new()
        .update(seed.as_bytes())
        .finalize_xof()
        .fill(&mut out);
    out
}

/// `put` of in-memory bytes, panicking on error.
pub async fn put(space: &Space, path: &str, bytes: &[u8]) -> Node {
    match space
        .put(
            path,
            PutSource::Bytes(bytes.to_vec()),
            PutOptions::default(),
        )
        .await
    {
        Ok(n) => n,
        Err(e) => panic!("put {path}: {e:?}"),
    }
}

/// Reads a whole file by path, `None` when absent.
pub async fn read(space: &Space, path: &str) -> Option<Vec<u8>> {
    let n = space.node(path).await.ok()??;
    n.read_all().await.ok()
}

/// Extract the signed bytes charged to the log, excluding any inline files.
pub fn batch_body(req: &HttpRequest) -> std::borrow::Cow<'_, [u8]> {
    if req.url.ends_with("/commit") {
        let commit: fsync_proto::api::CommitRequest =
            fsync_proto::codec::from_slice(&req.body).expect("compact request");
        commit.batch.0.into()
    } else {
        req.body.as_slice().into()
    }
}

/// Captures the bodies of every request matching `m` (forwarded unchanged).
pub fn capture(net: &TamperHandle, m: Matcher) -> Rc<RefCell<Vec<HttpRequest>>> {
    let cap: Rc<RefCell<Vec<HttpRequest>>> = Rc::default();
    let c2 = cap.clone();
    net.on_request(m, move |req| {
        c2.borrow_mut().push(HttpRequest {
            method: req.method,
            url: req.url.clone(),
            headers: req.headers.clone(),
            body: req.body.clone(),
            timeout_ms: req.timeout_ms,
        });
        None
    });
    cap
}

/// Inspect actual wire bytes. The first marker is an uncompressed data field
/// expected on the wire for a plaintext space. In E2EE, no marker may appear,
/// including labels that an app might store as a hash or compressed data.
pub fn assert_profile<'a>(
    space: &Space,
    requests: impl Iterator<Item = &'a HttpRequest>,
    markers: &[&[u8]],
) {
    let mut saw_value = false;
    let clear = space.confidentiality().unwrap() == fsync_client::Confidentiality::Plaintext;
    for request in requests {
        for (index, marker) in markers.iter().enumerate() {
            if request
                .body
                .windows(marker.len())
                .any(|window| window == *marker)
            {
                assert!(clear, "exposed E2EE value {index} in {}", request.url);
                saw_value |= index == 0;
            }
        }
    }
    assert_eq!(saw_value, clear, "readability of application data");
}
