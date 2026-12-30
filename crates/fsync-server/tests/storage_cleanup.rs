//! Physical cleanup around uploads: every local file ends with an owner or a cleanup
//! record, cleanup cannot hide what was staged, and one worker pass always ends.
mod common;
mod storage_util;
mod support;

use bytes::Bytes;
use common::{Acct, H, Sess};
use fsync_proto::api::{CommitFile, CommitRequest};
use fsync_proto::codec::{Bytes as CBytes, Encode};
use fsync_proto::ids::edges_hash as hash_edges;
use fsync_server::store::{Dir, KeyRange, Table, tables};
use fsync_server::testing::{TestOptions, TestServer};
use fsync_server::workers::{Worker, storage::run_blob_deletes};
use fsync_server::{AppState, BlobError, BlobKey, BlobStore, Config, blob::BoxFut};
use serde_json::json;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use storage_util::*;
use support::{Sp, space_create, version_op};

const OLD_FILE: &[u8] = b"storage/old-file/1/";

fn pool_options() -> (TestOptions, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pool");
    std::fs::create_dir(&path).unwrap();
    let config = dir.path().join("storage.toml");
    std::fs::write(
        &config,
        format!("[pools.archive]\ndriver='filesystem'\nroot={path:?}\nmount='local'\n"),
    )
    .unwrap();
    let options = TestOptions {
        config: Some(Config {
            storage_file: Some(config),
            ..Default::default()
        }),
        ..Default::default()
    };
    (options, dir)
}

async fn with_pool() -> (H, tempfile::TempDir) {
    let (options, dir) = pool_options();
    (H::start_with(options).await, dir)
}

async fn assign_pool(h: &H, space: [u8; 16]) {
    w(h, move |tx| {
        let to = fsync_server::pools::Assignment {
            pool: "archive".into(),
            layout: Default::default(),
        };
        let row = tables::encode_row(Table::Host, &to)?;
        tx.put(
            Table::Host,
            &[b"storage/space/1/".as_slice(), &space].concat(),
            &row,
        )?;
        Ok(())
    })
    .await;
}

async fn local(h: &H, id: [u8; 32]) -> Option<u64> {
    h.srv.server().state().blobs.len(BlobKey(id)).await.unwrap()
}

async fn queued(h: &H, id: [u8; 32]) -> bool {
    r(h, move |tx| {
        Ok(tables::blob_delete::T.exists(tx, &tables::blob_delete::key(&id))?)
    })
    .await
}

async fn blob_row(h: &H, id: [u8; 32]) -> tables::BlobRow {
    r(h, move |tx| {
        Ok(tables::blob::T.get(tx, &tables::blob::key(&id))?.unwrap())
    })
    .await
}

async fn delete_files(h: &H) {
    h.srv.workers.run(Worker::BlobDeletes).await.unwrap();
}

struct Client {
    account: Acct,
    session: Sess,
    space: Sp,
}

impl Client {
    async fn new(h: &H, email: &str) -> Client {
        let account = h.create_person(email).await;
        let session = h.session(&account).await;
        let (mut space, genesis) = Sp::genesis(&account, &[]);
        let epoch = space.epoch(&account, false);
        h.scbor(&session, "/v1/spaces", space_create(&genesis, &epoch))
            .await
            .ok();
        Client {
            account,
            session,
            space,
        }
    }

    /// Publishes a file that consists of one manifest without further parts.
    async fn publish(&mut self, h: &H, compact: bool, data: &[u8], id: [u8; 32]) {
        let edges = hash_edges(&[]).0;
        let op = version_op(1, id, edges, vec![], self.space.cur_epoch());
        let batch = self.space.batch(&self.account, vec![op]);
        let path = format!("/v1/spaces/{}", self.space.hex());
        if compact {
            let body = CommitRequest {
                batch: CBytes(batch.clone()),
                files: vec![CommitFile {
                    manifest: CBytes(data.to_vec()),
                    parts: vec![],
                }],
            };
            h.scbor(&self.session, &format!("{path}/commit"), body.to_cbor())
                .await
                .ok();
        } else {
            upload(h, &self.session, &self.space.id, &[data]).await;
            register(h, &self.session, &self.space.id, &id, &[]).await;
            h.scbor(&self.session, &format!("{path}/log"), batch.clone())
                .await
                .ok();
        }
        self.space.committed(&batch);
    }

    async fn check(&self, h: &H, data: &[u8], id: [u8; 32]) {
        let session = h.session(&self.account).await;
        let body = json!({
            "manifest_id": hex::encode(id),
            "chunks": [{"chunk_id": hex::encode(id)}],
        });
        let reply = read_raw(h, &session, &self.space.id, &body).await;
        assert_eq!(reply.status, 200);
        assert_eq!(decode_reads(&reply.body), [(id, data.to_vec())]);
    }
}

/// A space on the local disk uploads ciphertext that already lives in the pool of another
/// space. Reads keep using the pooled object, so the new local file has no owner.
#[tokio::test]
async fn a_local_copy_of_a_pooled_chunk_is_removed_after_the_recovery_window() {
    for compact in [false, true] {
        let (h, _dir) = with_pool().await;
        let mut pooled = Client::new(&h, "pooled@example.org").await;
        let mut plain = Client::new(&h, "plain@example.org").await;
        assign_pool(&h, pooled.space.id).await;
        let (data, id) = chunk(7, 1000);
        pooled.publish(&h, compact, &data, id).await;
        assert_eq!(local(&h, id).await, None);
        let before = used(&h, &plain.session).await;
        plain.publish(&h, compact, &data, id).await;
        assert!(used(&h, &plain.session).await >= before + 1000);
        let kept = blob_row(&h, id).await;
        assert!(kept.object.is_some());
        assert_eq!(kept.owners, 2);
        assert_eq!(local(&h, id).await, Some(1000));
        // Sending it again must not pile up more work.
        upload(&h, &plain.session, &plain.space.id, &[&data]).await;
        let records = r(&h, |tx| {
            let mut end = Vec::new();
            let range = KeyRange::prefix(OLD_FILE, &mut end);
            Ok(tx.scan(Table::Host, range, 10, Dir::Asc)?.len())
        })
        .await;
        assert!((1..=2).contains(&records), "{records} cleanup records");
        // A recent move may have left this very file for recovery.
        assert!(!queued(&h, id).await);
        h.advance_secs(6 * 86_400);
        delete_files(&h).await;
        assert_eq!(local(&h, id).await, Some(1000));
        h.advance_secs(3 * 86_400);
        delete_files(&h).await;
        assert_eq!(local(&h, id).await, None, "compact: {compact}");
        assert!(!queued(&h, id).await);
        assert_eq!(blob_row(&h, id).await, kept);
        pooled.check(&h, &data, id).await;
        plain.check(&h, &data, id).await;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Every unlink is accompanied by the start of another upload.
    Busy,
    /// Failed uploads cannot clean up after themselves.
    Cleanup,
    /// Reservations of 1001 bytes vanish before their upload is staged.
    Expired,
    /// Another commit wins, and the reservation can no longer be released.
    Refused,
}

struct Faulty {
    inner: Arc<dyn BlobStore>,
    shared: bool,
    fault: Fault,
    state: Arc<OnceLock<AppState>>,
}

impl Faulty {
    async fn edit(
        &self,
        f: impl FnMut(&mut dyn fsync_server::WriteTx) -> Result<(), fsync_server::StoreError>
        + Send
        + 'static,
    ) {
        let db = self.state.get().unwrap().meta.clone();
        fsync_server::run_write(db, f).await.unwrap();
    }
}

async fn break_reservations(store: &Faulty) {
    store
        .edit(|tx| {
            for (k, _) in tx.scan(Table::Reservation, KeyRange::all(), 10, Dir::Asc)? {
                tx.put(Table::Reservation, &k, &[0xff])?;
            }
            Ok(())
        })
        .await;
}

impl BlobStore for Faulty {
    fn shared(&self) -> bool {
        self.shared
    }
    fn put(&self, key: BlobKey, bytes: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            if self.fault == Fault::Cleanup && bytes.len() == 200 {
                if self.shared {
                    // The failed object lost its intent, and its
                    // chunk has a damaged row.
                    let id = chunk(2, 200).1;
                    self.edit(move |tx| {
                        let mut intents =
                            tx.scan(Table::ObjectReap, KeyRange::all(), 10, Dir::Asc)?;
                        intents.retain(|(k, _)| k.ends_with(&key.0));
                        assert_eq!(intents.len(), 1);
                        tx.delete(Table::ObjectReap, &intents[0].0)?;
                        tx.put(Table::Blob, &tables::blob::key(&id), &[0xff])
                    })
                    .await;
                }
                return Err(BlobError::Unavailable("disk"));
            }
            match self.fault {
                Fault::Expired => {
                    self.edit(|tx| {
                        for (k, row) in
                            tables::reservation::T.scan(tx, KeyRange::all(), 10, Dir::Asc)?
                        {
                            if row.bytes == 1001 {
                                tables::reservation::T.delete(tx, &k)?;
                            }
                        }
                        Ok(())
                    })
                    .await;
                }
                Fault::Refused => {
                    break_reservations(self).await;
                    self.edit(|tx| {
                        for (k, mut head) in
                            tables::space_head::T.scan(tx, KeyRange::all(), 10, Dir::Asc)?
                        {
                            head.seq += 1;
                            tables::space_head::T.put(tx, &k, &head)?;
                        }
                        Ok(())
                    })
                    .await;
                }
                Fault::Busy | Fault::Cleanup => {}
            }
            self.inner.put(key, bytes).await
        })
    }
    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            match self.fault {
                Fault::Busy => {
                    self.edit(move |tx| {
                        for first in [0, 0xff] {
                            let mut id = common::rand32();
                            id[0] = first;
                            let k = tables::blob_delete::key(&id);
                            tables::blob_delete::T.put(tx, &k, &Default::default())?;
                        }
                        Ok(())
                    })
                    .await;
                    self.inner.delete(key).await
                }
                Fault::Cleanup => {
                    // Releasing the reservation fails as well.
                    break_reservations(self).await;
                    Err(BlobError::Unavailable("disk"))
                }
                Fault::Expired | Fault::Refused => self.inner.delete(key).await,
            }
        })
    }
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        self.inner.len(key)
    }
    fn get_range(&self, k: BlobKey, o: u64, n: u64) -> BoxFut<'_, Result<Bytes, BlobError>> {
        self.inner.get_range(k, o, n)
    }
}

async fn faulty(shared: bool, fault: Fault) -> H {
    faulty_with(Default::default(), shared, fault).await
}

async fn faulty_with(options: TestOptions, shared: bool, fault: Fault) -> H {
    let state = Arc::new(OnceLock::new());
    let srv = TestServer::with_blob_layer(options, |inner| {
        Arc::new(Faulty {
            inner,
            shared,
            fault,
            state: state.clone(),
        })
    })
    .await
    .unwrap();
    assert!(state.set(srv.server().state().clone()).is_ok());
    H {
        srv,
        http: reqwest::Client::new(),
    }
}

#[tokio::test]
async fn failed_cleanup_does_not_hide_the_staged_prefix() {
    for shared in [false, true] {
        let h = faulty(shared, Fault::Cleanup).await;
        let a = h.create_person("owner@example.org").await;
        let s = h.session(&a).await;
        let space = seed_space(&h, &a, NS).await;
        let (first, x) = chunk(1, 100);
        let (bad, y) = chunk(2, 200);
        let (last, z) = chunk(3, 300);
        let rid = reserve(&h, &s, &space, 600).await;
        let body = upload_body(&[&first, &bad, &last]);
        let reply = put_raw(&h, &s, &space, &rid, body).await.ok();
        assert_eq!(reply["staged"], json!([hex::encode(x)]), "shared: {shared}");
        assert_eq!(reply["failed"]["chunk_id"], hex::encode(y));
        assert_eq!(reply["failed"]["code"], "unavailable");
        assert_eq!(used(&h, &s).await, 100);
        if shared {
            // The object of the last chunk keeps its intent.
            let intents = r(&h, |tx| {
                Ok(tx
                    .scan(Table::ObjectReap, KeyRange::all(), 10, Dir::Asc)?
                    .len())
            })
            .await;
            assert_eq!(intents, 1);
        } else {
            assert!(!queued(&h, x).await);
            assert!(queued(&h, y).await);
            assert!(queued(&h, z).await);
            assert_eq!(local(&h, z).await, Some(300));
        }
    }
}

/// The local file of a chunk that moved to a pool stays for its recovery window, also when
/// an upload of the same chunk fails or the server stops before it could clean up.
#[tokio::test]
async fn a_failed_upload_keeps_the_local_copy_of_a_pooled_chunk() {
    let (options, _dir) = pool_options();
    let h = faulty_with(options, false, Fault::Expired).await;
    let mut pooled = Client::new(&h, "pooled@example.org").await;
    let plain = Client::new(&h, "plain@example.org").await;
    assign_pool(&h, pooled.space.id).await;
    let (data, id) = chunk(7, 1000);
    pooled.publish(&h, false, &data, id).await;
    upload(&h, &plain.session, &plain.space.id, &[&data]).await;
    assert_eq!(local(&h, id).await, Some(1000));
    let row = blob_row(&h, id).await;

    let space = &plain.space.id;
    let rid = reserve(&h, &plain.session, space, 1001).await;
    put_raw(&h, &plain.session, space, &rid, upload_body(&[&data]))
        .await
        .expect(413, "reservation_exceeded");
    assert_eq!(local(&h, id).await, Some(1000));
    assert!(!queued(&h, id).await);
    // Only the journal of an interrupted upload is left.
    w(&h, move |tx| {
        tables::blob_delete::T.put(tx, &tables::blob_delete::key(&id), &Default::default())?;
        Ok(())
    })
    .await;
    delete_files(&h).await;
    assert_eq!(local(&h, id).await, Some(1000));
    assert!(!queued(&h, id).await);
    h.advance_secs(6 * 86_400);
    delete_files(&h).await;
    assert_eq!(local(&h, id).await, Some(1000));
    h.advance_secs(3 * 86_400);
    delete_files(&h).await;
    assert_eq!(local(&h, id).await, None);
    assert!(!queued(&h, id).await);
    assert_eq!(blob_row(&h, id).await, row);
    pooled.check(&h, &data, id).await;
}

/// The reservation of a refused commit expires on its own.
#[tokio::test]
async fn a_failed_release_does_not_hide_why_a_commit_was_refused() {
    let h = faulty(false, Fault::Refused).await;
    let mut c = Client::new(&h, "owner@example.org").await;
    let (data, id) = chunk(1, 100);
    let op = version_op(1, id, hash_edges(&[]).0, vec![], c.space.cur_epoch());
    let body = CommitRequest {
        batch: CBytes(c.space.batch(&c.account, vec![op])),
        files: vec![CommitFile {
            manifest: CBytes(data),
            parts: vec![],
        }],
    };
    let path = format!("/v1/spaces/{}/commit", c.space.hex());
    h.scbor(&c.session, &path, body.to_cbor())
        .await
        .expect(409, "head_conflict");
    assert!(queued(&h, id).await, "the worker owns the file");
}

async fn orphan(h: &H, n: u8) -> [u8; 32] {
    let (data, mut id) = chunk(n, 50);
    // In the middle, between the uploads that `Fault::Busy` starts.
    id[0] = 0x80;
    let state = h.srv.server().state();
    state.blobs.put(BlobKey(id), data.into()).await.unwrap();
    w(h, move |tx| {
        tables::blob_delete::T.put(tx, &tables::blob_delete::key(&id), &Default::default())?;
        Ok(())
    })
    .await;
    id
}

/// Upload journals share this queue. It never becomes empty while uploads keep coming.
#[tokio::test]
async fn a_deletion_pass_ends_while_uploads_keep_queueing_records() {
    let h = faulty(false, Fault::Busy).await;
    for n in 0..2 {
        let id = orphan(&h, n).await;
        let pass = run_blob_deletes(h.srv.server().state());
        let done = tokio::time::timeout(Duration::from_secs(20), pass).await;
        assert!(done.expect("the pass never ended").unwrap() >= 1);
        assert_eq!(local(&h, id).await, None);
        assert!(!queued(&h, id).await);
    }
}

#[tokio::test]
async fn a_broken_pool_queue_does_not_block_local_cleanup() {
    let (h, _dir) = with_pool().await;
    let id = orphan(&h, 1).await;
    w(&h, |tx| {
        tx.put(Table::Host, &[OLD_FILE, &[0; 8], b"short"].concat(), &[1])?;
        Ok(())
    })
    .await;
    // The scheduler must still hear about the damaged record.
    assert!(run_blob_deletes(h.srv.server().state()).await.is_err());
    assert_eq!(local(&h, id).await, None);
    assert!(!queued(&h, id).await);
}
