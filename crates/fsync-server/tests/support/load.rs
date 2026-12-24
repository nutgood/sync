//! Signed log and upload fixtures shared by the load and promotion tests.
use crate::{
    common::{Acct, H, R, Sess},
    storage_util as storage,
    support::{Sp, space_create, tree_op, version_id_of, version_op},
};
use fsync_crypto::chunk::chunk_id;
use fsync_proto::ids::{ChunkId, edges_hash};
use serde_json::json;

impl R {
    pub fn ok_bytes(self) -> Vec<u8> {
        assert_eq!(self.status, 200, "unexpected response ({})", self.code());
        self.body
    }
}

pub(super) struct File {
    data: Vec<u8>,
    chunks: Vec<[u8; 32]>,
    manifest: [u8; 32],
    version: [u8; 32],
}

pub struct User {
    pub account: Acct,
    pub session: Sess,
    pub space: Sp,
    pub last: Vec<u8>,
    pub(super) file: Option<File>,
}

impl User {
    pub async fn create(h: &H) -> Self {
        let email = format!("bench-{}@example.org", hex::encode(crate::common::rand32()));
        let account = h.create_person(&email).await;
        let session = h.session(&account).await;
        let (mut space, genesis) = Sp::genesis(&account, &[]);
        let epoch = space.epoch(&account, false);
        h.scbor(&session, "/v1/spaces", space_create(&genesis, &epoch))
            .await
            .ok();
        let mut user = Self {
            account,
            session,
            space,
            last: Vec::new(),
            file: None,
        };
        user.append(h).await;
        user
    }

    async fn commit(&mut self, h: &H, batch: Vec<u8>) {
        let path = format!("/v1/spaces/{}/log", self.space.hex());
        h.scbor(&self.session, &path, batch.clone()).await.ok();
        self.space.committed(&batch);
        self.last = batch;
    }

    pub async fn append(&mut self, h: &H) {
        let op = tree_op(1, self.space.cur_epoch());
        let batch = self.space.batch(&self.account, vec![op]);
        self.commit(h, batch).await;
    }

    pub async fn read(&self, h: &H) {
        let path = format!(
            "/v1/spaces/{}/log?after={}&limit=1",
            self.space.hex(),
            self.space.seq - 1
        );
        let reply = h.sget(&self.session, &path).await.ok_bytes();
        let (_, _, batch) = fsync_proto::log::split_log_record(&reply).unwrap();
        assert!(batch == self.last, "stale or incorrect log response");
    }

    pub async fn upload(&mut self, h: &H, size: usize, count: usize) {
        self.profile_upload(h, size, count).await;
    }

    /// Elapsed microseconds for preparation, reservation, payload,
    /// manifest edges and signed commit. The wire operations are identical
    /// to storage_util::upload but timed separately here.
    pub async fn profile_upload(&mut self, h: &H, size: usize, count: usize) -> [u64; 5] {
        let mut last = std::time::Instant::now();
        let mut step = || {
            let now = std::time::Instant::now();
            let us = (now - last).as_micros() as u64;
            last = now;
            us
        };
        let mut data = vec![0; size * count];
        getrandom::fill(&mut data).unwrap();
        for chunk in data.chunks_exact_mut(size) {
            chunk[0] = 1;
        }
        let mut metadata = [0; 512];
        getrandom::fill(&mut metadata).unwrap();
        metadata[0] = 1;
        let chunks: Vec<_> = data.chunks_exact(size).map(chunk_id).collect();
        let manifest = chunk_id(&metadata);
        let contents: Vec<_> = data
            .chunks_exact(size)
            .chain([metadata.as_slice()])
            .collect();
        let prepare = step();
        let total: usize = contents.iter().map(|c| c.len()).sum();
        let rid = storage::reserve(h, &self.session, &self.space.id, total as u64).await;
        let reservation = step();
        let reply = storage::put_raw(
            h,
            &self.session,
            &self.space.id,
            &rid,
            storage::upload_body(&contents),
        )
        .await
        .ok();
        let payload = step();
        assert_eq!(
            reply["staged"].as_array().unwrap().len(),
            count + 1,
            "partial upload: {reply}"
        );
        storage::register(h, &self.session, &self.space.id, &manifest, &chunks).await;
        let edges = step();
        let hash = edges_hash(&chunks.iter().copied().map(ChunkId).collect::<Vec<_>>()).0;
        let parents = self.file.iter().map(|f| f.version).collect();
        let op = version_op(2, manifest, hash, parents, self.space.cur_epoch());
        let version = version_id_of(&op);
        let batch = self.space.batch(&self.account, vec![op]);
        self.commit(h, batch).await;
        self.file = Some(File {
            data,
            chunks,
            manifest,
            version,
        });
        [prepare, reservation, payload, edges, step()]
    }

    pub async fn download(&self, h: &H) {
        let file = self.file.as_ref().unwrap();
        let body = json!({"manifest_id":hex::encode(file.manifest),
            "chunks":file.chunks.iter().map(|id| json!({"chunk_id":hex::encode(id)})).collect::<Vec<_>>()});
        let reply = storage::read_raw(h, &self.session, &self.space.id, &body)
            .await
            .ok_bytes();
        let values = storage::decode_reads(&reply);
        assert_eq!(values.len(), file.chunks.len());
        for ((id, bytes), (expected, data)) in values.iter().zip(
            file.chunks
                .iter()
                .zip(file.data.chunks_exact(file.data.len() / file.chunks.len())),
        ) {
            assert_eq!(id, expected);
            assert!(bytes.as_slice() == data, "wrong object response");
        }
    }
}
