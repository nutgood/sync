//! Upload admission over the real API: bodies are bounded before they reach the
//! scratch disk, and capacity returns once their files are gone.
mod common;
mod storage_util;

use bytes::Bytes;
use common::{Acct, H, Sess};
use fsync_server::blob::BoxFut;
use fsync_server::config::UploadConfig;
use fsync_server::testing::{TestOptions, TestServer};
use fsync_server::{BlobError, BlobKey, BlobStore, Config};
use reqwest::Method;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use storage_util::*;
use tokio::sync::Semaphore;

const MIB: usize = 1 << 20;

fn options(uploads: UploadConfig) -> TestOptions {
    TestOptions {
        config: Some(Config {
            uploads,
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn user(h: &H, email: &str) -> (Acct, Sess, [u8; 16]) {
    let a = h.create_person(email).await;
    let s = h.session(&a).await;
    let space = seed_space(h, &a, NS).await;
    (a, s, space)
}

fn usage(h: &H) -> (u64, usize) {
    h.srv.server().state().uploads.usage()
}

fn scratch(h: &H) -> usize {
    let dir = h.srv.server().state().cfg.tmp_dir();
    std::fs::read_dir(dir).unwrap().count()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Starts an upload of `size` bytes that stops after its first kilobyte.
async fn stalled(h: &H, s: &Sess, space: &[u8; 16], size: usize) -> SlowPut {
    let before = usage(h).1;
    let rid = reserve(h, s, space, size as u64).await;
    let target = format!("/v1/spaces/{}/chunks?reservation={rid}", sp(space));
    let body = if size <= 4 * MIB {
        upload_body(&[&chunk(9, size).0])
    } else {
        vec![0; size]
    };
    let put = SlowPut::start(h, s, &target, body, 1_000).await;
    until("the upload is admitted", || usage(h).1 == before + 1).await;
    put
}

#[tokio::test]
async fn account_limit_is_retryable_and_leaves_no_reservation() {
    let h = H::start_with(options(UploadConfig {
        max_per_account: 1,
        ..Default::default()
    }))
    .await;
    let (_, s, space) = user(&h, "owner@example.org").await;
    let (_, s2, space2) = user(&h, "other@example.org").await;
    let slow = stalled(&h, &s, &space, 2_000).await;

    let (c, id) = chunk(1, 3 * MIB);
    let rid = reserve(&h, &s, &space, c.len() as u64).await;
    let r = put_raw(&h, &s, &space, &rid, upload_body(&[&c])).await;
    r.expect(429, "rate_limited");
    assert_eq!(r.header("retry-after").as_deref(), Some("1"));
    assert_eq!(scratch(&h), 1, "a declined body is never spooled");
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 2_000);

    // An unsigned body cannot release somebody's reservation.
    let rid = reserve(&h, &s, &space, 100).await;
    let target = format!("/v1/spaces/{}/chunks?reservation={rid}", sp(&space));
    let mut forged = h
        .signed_at(
            &s,
            Method::PUT,
            &target,
            vec![1; 100],
            Some("application/cbor-seq"),
            h.ts(),
        )
        .build()
        .unwrap();
    *forged.body_mut() = Some(vec![2; 100].into());
    assert_eq!(h.http.execute(forged).await.unwrap().status(), 401);
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 2_100);

    // Others are unaffected. A short burst waits for a slot.
    upload(&h, &s2, &space2, &[&chunk(2, 500).0]).await;
    let (v, (status, text)) = tokio::join!(async { upload(&h, &s, &space, &[&c]).await }, async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        slow.rest().await
    });
    assert_eq!(status, 200, "{text}");
    assert_eq!(v["staged"], json!([hex::encode(id)]));
    assert_eq!((usage(&h), scratch(&h)), ((0, 0), 0));
}

#[tokio::test]
async fn declared_and_streamed_bodies_share_the_disk_budget() {
    let h = H::start_with(options(UploadConfig {
        spool_size: "64MiB".into(),
        ..Default::default()
    }))
    .await;
    let (_, s, space) = user(&h, "owner@example.org").await;
    let (_, s2, space2) = user(&h, "other@example.org").await;
    let slow = stalled(&h, &s, &space, 30 * MIB).await;
    assert_eq!(usage(&h), (30 * MIB as u64, 1));

    // Without a Content-Length the whole reservation may arrive.
    let chunked = async |bytes: u64| {
        let (c, _) = chunk(3, 1_000);
        let rid = reserve(&h, &s2, &space2, bytes).await;
        let target = format!("/v1/spaces/{}/chunks?reservation={rid}", sp(&space2));
        let mut req = h
            .signed_at(
                &s2,
                Method::PUT,
                &target,
                upload_body(&[&c]),
                Some("application/cbor-seq"),
                h.ts(),
            )
            .build()
            .unwrap();
        let body = futures_util::stream::iter([Ok::<_, std::io::Error>(upload_body(&[&c]))]);
        *req.body_mut() = Some(reqwest::Body::wrap_stream(body));
        h.http.execute(req).await.unwrap()
    };
    let r = chunked(40 * MIB as u64).await;
    assert_eq!(r.status(), 503);
    assert_eq!(r.headers()["retry-after"], "1");
    assert_eq!(chunked(65 * MIB as u64).await.status(), 413);
    assert_eq!(chunked(34 * MIB as u64).await.status(), 200);
    assert_eq!(usage(&h), (30 * MIB as u64, 1));

    // Disconnecting returns the space.
    drop(slow);
    until("the spool is removed", || usage(&h) == (0, 0)).await;
    assert_eq!(scratch(&h), 0);
    assert_eq!(chunked(40 * MIB as u64).await.status(), 200);
}

#[tokio::test]
async fn a_stalled_body_times_out() {
    let h = H::start_with(options(UploadConfig {
        idle_timeout_secs: 1,
        ..Default::default()
    }))
    .await;
    let (_, s, space) = user(&h, "owner@example.org").await;
    let slow = stalled(&h, &s, &space, 3 * MIB).await;
    assert_eq!(scratch(&h), 1);
    let (status, text) = slow.response().await;
    assert_eq!(status, 503, "{text}");
    assert!(text.to_lowercase().contains("retry-after: 1"), "{text}");
    assert_eq!((usage(&h), scratch(&h)), ((0, 0), 0));
}

/// Saturating one pod's scratch space must not block another pod. The
/// rejected request holds its queue spot at most five more seconds and
/// an incomplete body is never allowed to release a storage reservation.
#[tokio::test]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn admission_is_local_across_replicas() {
    let mut opts = H::cluster_options();
    opts.config.as_mut().unwrap().uploads.max_concurrent = 1;
    let h = H::start_with(opts.clone()).await;
    let other = H::start_with(opts).await;
    let (_, s, space) = user(&h, "owner@example.org").await;
    let hold = stalled(&h, &s, &space, 2_000).await;
    let rid = reserve(&h, &s, &space, 3_000).await;
    let target = format!("/v1/spaces/{}/chunks?reservation={rid}", sp(&space));
    let blocked = SlowPut::start(&h, &s, &target, upload_body(&[&chunk(5, 3_000).0]), 500).await;
    let activity = || h.srv.server().state().activity().uploads.unwrap();
    until("the second body queues", || activity().waiting == 1).await;
    let (c, id) = chunk(2, MIB);
    let result = upload(&other, &s, &space, &[&c]).await;
    assert_eq!(result["staged"], json!([hex::encode(id)]));
    assert_eq!(usage(&other), (0, 0));
    assert_eq!(usage(&h), (2_000, 1));
    until("the second body is declined", || activity().draining == 1).await;
    assert_eq!(activity().declined, 1);
    let (status, _) = tokio::time::timeout(Duration::from_secs(8), blocked.response())
        .await
        .unwrap();
    assert_eq!(status, 503);
    assert_eq!(activity().draining, 0);
    assert_eq!(me_usage(&other, &s).await["account"]["reserved"], 5_000);
    assert_eq!(hold.rest().await.0, 200);
    assert_eq!(me_usage(&other, &s).await["account"]["reserved"], 3_000);
    let res = put_raw(&other, &s, &space, &rid, upload_body(&[&chunk(5, 3_000).0])).await;
    res.ok();
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 0);
    assert_eq!((usage(&h), scratch(&h)), ((0, 0), 0));
}

/// The reference client's window for several spaces and devices at once.
#[tokio::test]
async fn default_limits_admit_parallel_clients() {
    let h = H::start().await;
    let (_, s, space) = user(&h, "owner@example.org").await;
    let chunks: Vec<_> = (0..32).map(|i| chunk(i, MIB)).collect();
    let all = chunks
        .iter()
        .map(async |(c, _)| upload(&h, &s, &space, &[c]).await);
    for v in futures_util::future::join_all(all).await {
        assert!(v["failed"].is_null(), "{v}");
    }
    assert_eq!((usage(&h), scratch(&h)), ((0, 0), 0));
}

struct Gated {
    store: Arc<dyn BlobStore>,
    gate: Arc<Semaphore>,
}

impl BlobStore for Gated {
    fn shared(&self) -> bool {
        self.store.shared()
    }
    fn get_range(&self, k: BlobKey, at: u64, len: u64) -> BoxFut<'_, Result<Bytes, BlobError>> {
        self.store.get_range(k, at, len)
    }
    fn delete(&self, k: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        self.store.delete(k)
    }
    fn len(&self, k: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        self.store.len(k)
    }
    fn put(&self, k: BlobKey, bytes: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            let _open = self.gate.acquire().await.unwrap();
            self.store.put(k, bytes).await
        })
    }
}

/// Staging continues after a disconnect, so its file still counts.
#[tokio::test]
async fn a_disconnect_while_storing_keeps_the_capacity() {
    let gate = Arc::new(Semaphore::new(0));
    let srv = TestServer::with_blob_layer(Default::default(), |store| {
        Arc::new(Gated {
            store,
            gate: gate.clone(),
        })
    })
    .await
    .unwrap();
    let h = H {
        srv,
        http: reqwest::Client::new(),
    };
    let (_, s, space) = user(&h, "owner@example.org").await;
    let (c, id) = chunk(1, MIB);
    let put = tokio::time::timeout(Duration::from_millis(500), async {
        upload(&h, &s, &space, &[&c]).await
    });
    assert!(put.await.is_err(), "the store is blocked");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!((usage(&h), scratch(&h)), ((MIB as u64, 1), 1));
    gate.add_permits(1);
    until("the upload is stored", || usage(&h) == (0, 0)).await;
    assert_eq!(scratch(&h), 0);
    let state = h.srv.server().state();
    assert_eq!(
        state.blobs.len(BlobKey(id)).await.unwrap(),
        Some(MIB as u64)
    );
}
