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
