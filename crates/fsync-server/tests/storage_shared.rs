//! Authenticated uploads through the generation-based object lifecycle.
mod common;
mod storage_util;
mod support;

use bytes::Bytes;
use common::H;
use fsync_server::store::tables;
use fsync_server::{BlobError, BlobKey, BlobStore, blob::BoxFut, testing::TestServer};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use storage_util::*;
use tokio::sync::Notify;
use tokio::time::timeout;

#[derive(Default)]
struct Control {
    written: Mutex<Vec<(usize, BlobKey)>>,
    started: Notify,
    resume: Notify,
}

struct Delayed {
    store: Arc<dyn BlobStore>,
    control: Arc<Control>,
}

impl BlobStore for Delayed {
    fn shared(&self) -> bool {
        true
    }
    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>> {
        self.store.get_range(key, offset, len)
    }
    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        self.store.delete(key)
    }
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        self.store.len(key)
    }
    fn put(&self, key: BlobKey, bytes: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            let len = bytes.len();
            self.store.put(key, bytes).await?;
            self.control.written.lock().unwrap().push((len, key));
            match len {
                100 => {
                    self.control.started.notify_one();
                    self.control.resume.notified().await;
                }
                // Emulate an ambiguous failure after the object was written.
                200 => return Err(BlobError::Unavailable("finishing PUT")),
                201 => {
                    // Earlier in request order but fails after another
                    // slot has already finished the last object.
                    self.control.resume.notified().await;
                    return Err(BlobError::Unavailable("late PUT failure"));
                }
                300 => self.control.resume.notify_one(),
                _ => {}
            }
            Ok(())
        })
    }
}

async fn server() -> (H, Arc<Control>) {
    let control = Arc::new(Control::default());
    let srv = TestServer::with_blob_layer(Default::default(), |store| {
        Arc::new(Delayed {
            store,
            control: control.clone(),
        })
    })
    .await
    .unwrap();
    (
        H {
            srv,
            http: reqwest::Client::new(),
        },
        control,
    )
}

#[tokio::test]
async fn failed_object_keeps_only_the_ordered_prefix_and_reaps_late_writes() {
    let (h, control) = server().await;
    let owner = h.create_person("owner@example.org").await;
    let s = h.session(&owner).await;
    let space = seed_space(&h, &owner, NS).await;
    let (a, first) = chunk(1, 100);
    let (b, second) = chunk(2, 200);
    let (c, _) = chunk(3, 300);
    // The first PUT cannot complete until the third PUT finishes.
    let v = timeout(
        Duration::from_secs(5),
        upload(&h, &s, &space, &[&a, &a, &b, &c, &a]),
    )
    .await
    .unwrap();
    assert_eq!(v["staged"], json!([hex::encode(first), hex::encode(first)]));
    assert_eq!(v["failed"]["chunk_id"], hex::encode(second));
    assert_eq!(used(&h, &s).await, 100);
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 0);
    assert_eq!(h.srv.blob_count().await, 1);
    let writes = control.written.lock().unwrap().clone();
    assert_eq!(writes.len(), 3);
    h.advance_secs(86401);
    h.srv.run_maintenance_once().await;
    for (len, key) in writes {
        let size = h.srv.server().state().blobs.len(key).await.unwrap();
        assert_eq!(size, (len == 100).then_some(100));
    }
}

#[tokio::test]
async fn a_slow_first_failure_limits_publication_across_put_windows() {
    let (h, control) = server().await;
    let owner = h.create_person("owner@example.org").await;
    let s = h.session(&owner).await;
    let space = seed_space(&h, &owner, NS).await;
    let mut chunks: Vec<_> = (0..20).map(|i| chunk(i, 400)).collect();
    chunks[3] = chunk(3, 201);
    chunks[9] = chunk(9, 200);
    chunks[19] = chunk(19, 300);
    let bytes: Vec<_> = chunks.iter().map(|(data, _)| data.as_slice()).collect();
    let v = timeout(Duration::from_secs(5), upload(&h, &s, &space, &bytes))
        .await
        .expect("a slow PUT must not block the next window");
    let prefix: Vec<_> = chunks[..3].iter().map(|(_, id)| hex::encode(id)).collect();
    assert_eq!(v["staged"], json!(prefix));
    assert_eq!(v["failed"]["chunk_id"], hex::encode(chunks[3].1));
    assert_eq!(used(&h, &s).await, 1200);
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 0);
    assert_eq!(control.written.lock().unwrap().len(), 20);
    h.advance_secs(86401);
    h.srv.run_maintenance_once().await;
    assert_eq!(h.srv.blob_count().await, 3);
}

#[tokio::test]
async fn session_revocation_during_put_prevents_publication() {
    let (h, control) = server().await;
    let owner = h.create_person("owner@example.org").await;
    let session = h.session(&owner).await;
    let observer = h.session(&owner).await;
    let space = seed_space(&h, &owner, NS).await;
    let reservation = reserve(&h, &session, &space, 900).await;
    let body = upload_body(&[&chunk(1, 100).0, &chunk(2, 400).0]);
    let run = async {
        tokio::join!(put_raw(&h, &session, &space, &reservation, body), async {
            control.started.notified().await;
            assert_eq!(
                h.sdelete(&session, "/v1/sessions/current").await.status,
                204
            );
            control.resume.notify_one();
        })
    };
    let (reply, _) = timeout(Duration::from_secs(5), run).await.unwrap();
    reply.expect(401, "unauthorized");
    assert_eq!(h.srv.blob_count().await, 0);
    assert_eq!(used(&h, &observer).await, 0);
    assert_eq!(me_usage(&h, &observer).await["account"]["reserved"], 0);
}

/// A real upload reads quota before reserving it, then updates usage when
/// staging the chunk. Exercise both phases against the same writer's limits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database and S3"]
async fn replicas_reserve_while_staging_for_one_writer() {
    let (a, b) = H::cluster_pair().await;
    let owner = a.create_person("owner@example.org").await;
    let s = a.session(&owner).await;
    let space = seed_space(&a, &owner, NS).await;
    let mut parts = Vec::new();
    for i in 0..32 {
        // Half can publish immediately while the others request capacity.
        let reserved = if i % 2 == 0 {
            Some(reserve(&a, &s, &space, 1024).await)
        } else {
            None
        };
        parts.push((chunk(i, 1024), reserved));
    }
    futures_util::future::join_all(parts.iter().map(async |((bytes, id), reserved)| {
        let result = match reserved {
            Some(rid) => put_raw(&a, &s, &space, rid, upload_body(&[bytes]))
                .await
                .ok(),
            None => upload(&a, &s, &space, &[bytes]).await,
        };
        assert_eq!(result["staged"], json!([hex::encode(id)]));
    }))
    .await;
    let usage = me_usage(&b, &s).await;
    assert_eq!(usage["account"]["used"], 32 * 1024);
    assert_eq!(usage["account"]["reserved"], 0);
    assert_eq!(ns_used(&b, &owner.id, NS).await, 32 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL or FoundationDB database and S3"]
async fn replicas_race_duplicate_groups_and_preserve_one_mapping() {
    let (a, b) = H::cluster_pair().await;
    let owner = a.create_person("owner@example.org").await;
    let s = a.session(&owner).await;
    let space = seed_space(&a, &owner, NS).await;
    let data = (1..=13)
        .map(|i| chunk(i, 1024 + usize::from(i)))
        .collect::<Vec<_>>();
    let mut parts = data.iter().map(|(v, _)| v.as_slice()).collect::<Vec<_>>();
    parts.push(parts[0]);
    let (x, y) = tokio::join!(
        upload(&a, &s, &space, &parts),
        upload(&b, &s, &space, &parts)
    );
    assert_eq!(x["staged"].as_array().unwrap().len(), parts.len());
    assert_eq!(x, y);
    assert_eq!(
        used(&a, &s).await,
        data.iter().map(|(v, _)| v.len() as u64).sum::<u64>()
    );
    assert_eq!(me_usage(&b, &s).await["account"]["reserved"], 0);
    let blobs = b.srv.server().state().blobs.clone();
    for (v, id) in data {
        let row = r(&a, move |tx| {
            Ok(tables::blob::T.get(tx, &tables::blob::key(&id))?.unwrap())
        })
        .await;
        assert_eq!(row.owners, 1);
        assert_eq!(
            blobs
                .get_range(BlobKey(row.object.unwrap()), 0, row.size)
                .await
                .unwrap(),
            v
        );
    }
}

#[tokio::test]
async fn compact_upload_does_not_hold_the_space_across_io_and_rechecks_session_and_head() {
    use fsync_proto::api::{CommitFile, CommitRequest};
    use fsync_proto::ids::edges_hash;
    use fsync_proto::{Bytes as Body, Encode};
    use support::{Sp, space_create, tree_op, version_op};

    for revoke in [false, true] {
        let (h, control) = server().await;
        let owner = h.create_person("owner@example.org").await;
        let s = h.session(&owner).await;
        let other = h.session(&owner).await;
        let (mut sp, g) = Sp::genesis(&owner, &[]);
        let epoch = sp.epoch(&owner, false);
        h.scbor(&s, "/v1/spaces", space_create(&g, &epoch))
            .await
            .ok();
        let path = format!("/v1/spaces/{}/commit", sp.hex());
        let start = used(&h, &other).await;
        let make = |size| {
            let (data, mid) = chunk(13, size);
            let op = version_op(9, mid, edges_hash(&[]).0, vec![], sp.cur_epoch());
            let batch = sp.batch_with(&owner, 1, sp.len(), (sp.seq, sp.head), vec![op]);
            CommitRequest {
                batch: Body(batch),
                files: vec![CommitFile {
                    manifest: Body(data),
                    parts: vec![],
                }],
            }
            .to_cbor()
        };
        // A reported failure can leave a remote object behind. It must
        // have a cleanup intent and no live metadata or permanent charge.
        let failure = h.scbor(&s, &path, make(200)).await;
        assert_eq!(failure.status, 503);
        assert_eq!(h.srv.blob_count().await, 0);
        assert_eq!(used(&h, &other).await, start);
        assert_eq!(me_usage(&h, &other).await["account"]["reserved"], 0);
        let extra = sp.batch_with(
            &owner,
            1,
            sp.len(),
            (sp.seq, sp.head),
            vec![tree_op(8, sp.cur_epoch())],
        );
        let run = async {
            tokio::join!(h.scbor(&s, &path, make(100)), async {
                control.started.notified().await;
                if revoke {
                    assert_eq!(h.sdelete(&s, "/v1/sessions/current").await.status, 204);
                } else {
                    let append = format!("/v1/spaces/{}/log", sp.hex());
                    h.scbor(&other, &append, extra.clone()).await.ok();
                }
                control.resume.notify_one();
            })
        };
        let (reply, _) = timeout(Duration::from_secs(5), run).await.unwrap();
        if revoke {
            reply.expect(401, "unauthorized");
            // A fresh generation can now publish successfully.
            h.scbor(&other, &path, make(99)).await.ok();
            assert_eq!(h.srv.blob_count().await, 1);
        } else {
            // The same device consumed this slot while the store was busy.
            reply.expect(409, "bad_device_seq");
            assert_eq!(used(&h, &other).await, start + extra.len() as u64);
            assert_eq!(h.srv.blob_count().await, 0);
        }
        assert_eq!(me_usage(&h, &other).await["account"]["reserved"], 0);
    }
}
