//! File-backed recovery drills. All the database and filesystem operations
//! target disposable installations created by the companion test script.
use crate::{
    common::{H, Sess},
    storage_util::*,
};
use bytes::Bytes;
use fsync_server::{
    BlobError, BlobKey, BlobStore, Config, DatabaseConfig, StoreError,
    blob::BoxFut,
    store::tables::{blob, blob_delete},
    testing::{TestOptions, TestServer},
    workers::storage::{expire_staged_chunks, run_blob_deletes},
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

struct WaitForStandby {
    inner: Arc<dyn BlobStore>,
    dir: PathBuf,
}

async fn signal(dir: &Path, request: &str, response: &str) {
    std::fs::write(dir.join(request), b"").unwrap();
    wait_signal(dir, response).await;
}

async fn wait_signal(dir: &Path, response: &str) {
    timeout(Duration::from_secs(45), async {
        while !dir.join(response).exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("standby controller did not respond");
}

impl BlobStore for WaitForStandby {
    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>> {
        self.inner.get_range(key, offset, len)
    }
    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        self.inner.delete(key)
    }
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        self.inner.len(key)
    }
    fn put(&self, key: BlobKey, bytes: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            self.inner.put(key, bytes).await?;
            if !self.dir.join("paused").exists() {
                signal(&self.dir, "writing", "paused").await;
            }
            Ok(())
        })
    }
}

fn controller() -> PathBuf {
    PathBuf::from(std::env::var_os("FSYNC_TEST_FAILOVER_DIR").expect("use the standby test script"))
}

fn options() -> TestOptions {
    TestOptions {
        config: Some(Config {
            database: DatabaseConfig {
                url_file: Some(
                    std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                        .unwrap()
                        .into(),
                ),
                partitions: std::env::var("FSYNC_TEST_DATABASE_PARTITIONS")
                    .ok()
                    .map(|v| v.parse().unwrap()),
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn queue_delete(h: &H, id: [u8; 32]) {
    w(h, move |tx| {
        blob_delete::T.put(tx, &blob_delete::key(&id), &Default::default())?;
        Ok(())
    })
    .await;
}

async fn verify_file(
    h: &H,
    s: &Sess,
    owner: [u8; 32],
    space: [u8; 16],
    id: [u8; 32],
    data: Vec<u8>,
) {
    let have = h
        .sjson(
            s,
            reqwest::Method::POST,
            &format!("/v1/spaces/{}/chunks/have", sp(&space)),
            &json!({"chunk_ids":[hex::encode(id)]}),
        )
        .await
        .ok();
    assert_eq!(have["have"], json!([hex::encode(id)]));
    assert_eq!(run_blob_deletes(h.srv.server().state()).await.unwrap(), 0);
    let (m, mi) = chunk(62, 400);
    upload(h, s, &space, &[&m]).await;
    register(h, s, &space, &mi, &[id]).await;
    make_live(h, owner, space, mi).await;
    let reply = read_raw(
        h,
        s,
        &space,
        &json!({"manifest_id":hex::encode(mi),"chunks":[{"chunk_id":hex::encode(id)}]}),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(decode_reads(&reply.body), vec![(id, data)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "use scripts/test-postgres-failover.py --files with disposable storage"]
async fn pending_commit_keeps_file() {
    let dir = controller();
    let srv = TestServer::with_blob_layer(options(), |inner| {
        Arc::new(WaitForStandby {
            inner,
            dir: dir.clone(),
        })
    })
    .await
    .unwrap();
    let h = H {
        srv,
        http: reqwest::Client::new(),
    };
    let owner = h.create_person("files@example.org").await;
    let s = h.session(&owner).await;
    let space = seed_space(&h, &owner, NS).await;
    let (data, id) = chunk(61, 50_000);
    // A previous owner released the same chunk, but the delete worker
    // has not yet run. Its queued deletion must not race republication.
    queue_delete(&h, id).await;
    let rid = reserve(&h, &s, &space, data.len() as u64).await;
    let started = Instant::now();
    let request = put_raw(&h, &s, &space, &rid, upload_body(&[&data])).await;
    let request_ms = started.elapsed().as_millis();
    let retained = h.srv.server().state().blobs.len(BlobKey(id)).await.unwrap();
    eprintln!(
        "upload returned HTTP {} after {request_ms} ms, bytes while pending: {retained:?}",
        request.status
    );
    let state = h.srv.server().state();
    let pending_gc = run_blob_deletes(state).await;
    let after_gc = state.blobs.len(BlobKey(id)).await.unwrap();
    // Keep trying independent writes beyond one probe interval. None
    // should create another client stuck waiting for replication.
    let retry_started = Instant::now();
    for _ in 0..2 {
        let replies = timeout(
            Duration::from_secs(5),
            futures_util::future::join_all((0..16).map(|_| reserve_raw(&h, &s, &space, 100))),
        )
        .await
        .expect("new writers queued behind stalled replication");
        for reply in replies {
            assert_eq!(reply.status, 503);
        }
        sleep(Duration::from_millis(1100)).await;
    }
    let retry_ms = retry_started.elapsed().as_millis();
    signal(&dir, "timed-out", "resumed").await;
    assert!(pending_gc.is_err(), "a pending publish must defer deletion");
    assert_eq!(request.status, 503);
    timeout(Duration::from_secs(15), async {
        while h.srv.blob_count().await != 1 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("replication did not complete");
    let meta = state.meta.clone();
    tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        while meta.postgres().unwrap().check_replication().is_err() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "writes failed to resume"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    })
    .await
    .unwrap();
    assert_eq!(
        retained,
        Some(data.len() as u64),
        "an uncertain commit must not remove the file"
    );
    assert_eq!(after_gc, retained);
    verify_file(&h, &s, owner.id, space, id, data).await;
    let result = json!({"request_ms":request_ms,"status":request.status,"retained_bytes":retained,"verified_bytes":50000,"rejected_writes":32,"retry_window_ms":retry_ms});
    std::fs::write(dir.join("result.json"), result.to_string()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "use scripts/test-postgres-failover.py --files-restart with disposable storage"]
async fn restart_before_promotion_keeps_file() {
    let dir = controller();
    let h = H::start_with(options()).await;
    crate::wait_for_api(&h).await;
    let owner = h.create_person("restart@example.org").await;
    let session = h.session(&owner).await;
    let space = seed_space(&h, &owner, NS).await;
    let (data, id) = chunk(66, 50_000);
    upload(&h, &session, &space, &[&data]).await;

    // The upload was replicated. Expiry is committed only on the first
    // primary. After crash recovery it will look safe to unlink locally.
    let state = h.srv.server().state();
    h.advance_secs(8 * 86_400);
    signal(&dir, "writing", "paused").await;
    assert!(expire_staged_chunks(state).await.is_err());
    signal(&dir, "interrupted", "restarted").await;
    crate::wait_for_api(&h).await;
    assert!(
        r(&h, move |tx| {
            Ok(!blob::T.exists(tx, &blob::key(&id))?
                && blob_delete::T.exists(tx, &blob_delete::key(&id))?)
        })
        .await,
        "primary did not recover the unreplicated deletion"
    );

    // The controller observes a new synchronous commit wait. Check the
    // actual file while it is blocked, before permitting promotion.
    let cleanup = tokio::spawn({
        let state = state.clone();
        async move { run_blob_deletes(&state).await }
    });
    signal(&dir, "deleting", "waiting").await;
    let retained = state.blobs.len(BlobKey(id)).await.unwrap();
    assert_eq!(
        retained,
        Some(data.len() as u64),
        "unlinked before replication"
    );
    signal(&dir, "retained", "promoted").await;
    assert!(cleanup.await.unwrap().is_err());
    crate::wait_for_api(&h).await;
    let session = h.session(&owner).await;
    verify_file(&h, &session, owner.id, space, id, data).await;
    let result = json!({"retained_bytes":retained, "verified_bytes":50000});
    std::fs::write(dir.join("result.json"), result.to_string()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "use scripts/test-postgres-failover.py --files-switch with disposable storage"]
async fn old_checkout_cannot_rejoin_after_switch() {
    let dir = controller();
    let h = H::start_with(options()).await;
    crate::wait_for_api(&h).await;
    let owner = h.create_person("switch@example.org").await;
    let s = h.session(&owner).await;
    let space = seed_space(&h, &owner, NS).await;
    let (data, id) = chunk(67, 50_000);
    queue_delete(&h, id).await;
    let state = h.srv.server().state();

    // Keep a real read-only transaction checked out on the old database.
    // Its socket stays usable while the endpoint moves to an isolated copy.
    let (release, held) = std::sync::mpsc::channel();
    let path = dir.join("writing");
    let read = tokio::spawn(fsync_server::run_read(state.meta.clone(), move |tx| {
        assert!(blob_delete::T.exists(tx, &blob_delete::key(&id))?);
        std::fs::write(&path, b"").unwrap();
        held.recv_timeout(Duration::from_secs(60))
            .expect("reader not released");
        Ok::<_, StoreError>(())
    }));
    wait_signal(&dir, "switched").await;
    // Force pool turnover without sending a write. A socket which cannot
    // see the old admission must invalidate all work in that generation.
    let _ = fsync_server::run_read(state.meta.clone(), |tx| {
        blob_delete::T.exists(tx, &blob_delete::key(&[0; 32]))
    })
    .await;
    signal(&dir, "probed", "admitted").await;
    crate::wait_for_api(&h).await;
    upload(&h, &s, &space, &[&data]).await;
    release.send(()).unwrap();
    assert!(
        read.await.unwrap().is_err(),
        "old transaction survived the switch"
    );
    verify_file(&h, &s, owner.id, space, id, data).await;
    let result = json!({"old_checkout_rejected":true, "verified_bytes":50000});
    std::fs::write(dir.join("result.json"), result.to_string()).unwrap();
}
