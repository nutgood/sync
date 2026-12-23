//! Stopping the standby after the disk write, immediately before publishing
//! the blob, leaves a COMMIT waiting for replication on the primary.
use crate::{common::H, storage_util::*};
use bytes::Bytes;
use fsync_server::{
    BlobError, BlobKey, BlobStore, Config, DatabaseConfig,
    blob::BoxFut,
    testing::{TestOptions, TestServer},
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "use scripts/test-postgres-failover.py --files with disposable storage"]
async fn pending_commit_keeps_file() {
    let dir = PathBuf::from(
        std::env::var_os("FSYNC_TEST_FAILOVER_DIR").expect("use the standby test script"),
    );
    let opts = TestOptions {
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
    };
    let srv = TestServer::with_blob_layer(opts, |inner| {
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
    w(&h, move |tx| {
        use fsync_server::store::tables::{Empty, blob_delete};
        blob_delete::T.put(tx, &blob_delete::key(&id), &Empty {})?;
        Ok(())
    })
    .await;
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
    let pending_gc = fsync_server::workers::storage::run_blob_deletes(state).await;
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
    let have = h
        .sjson(
            &s,
            reqwest::Method::POST,
            &format!("/v1/spaces/{}/chunks/have", sp(&space)),
            &json!({"chunk_ids":[hex::encode(id)]}),
        )
        .await
        .ok();
    assert_eq!(have["have"], json!([hex::encode(id)]));
    assert_eq!(
        retained,
        Some(data.len() as u64),
        "an uncertain commit must not remove the file"
    );
    assert_eq!(after_gc, retained);
    assert_eq!(
        fsync_server::workers::storage::run_blob_deletes(state)
            .await
            .unwrap(),
        0
    );
    let (m, mi) = chunk(62, 400);
    upload(&h, &s, &space, &[&m]).await;
    register(&h, &s, &space, &mi, &[id]).await;
    make_live(&h, owner.id, space, mi).await;
    let reply = read_raw(
        &h,
        &s,
        &space,
        &json!({"manifest_id":hex::encode(mi),"chunks":[{"chunk_id":hex::encode(id)}]}),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(decode_reads(&reply.body), vec![(id, data)]);
    let result = json!({"request_ms":request_ms,"status":request.status,"retained_bytes":retained,"verified_bytes":50000,"rejected_writes":32,"retry_window_ms":retry_ms});
    std::fs::write(dir.join("result.json"), result.to_string()).unwrap();
}
