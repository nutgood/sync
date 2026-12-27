//! The same inline file as either a staged upload or a single commit.
//! These are opaque storage fixtures, not a browser or an encryption benchmark.
use crate::{common::H, load::User, storage_util, support::op};
use fsync_crypto::chunk::chunk_id;
use fsync_proto::{
    Bytes,
    api::{CommitFile, CommitRequest, CommitResponse},
    codec::Encode,
    ids::{ManifestId, NodeTag, edges_hash, version_id},
    log::Batch,
    op::{OpPlain, VersionPlain},
};
use serde_json::json;

pub(super) const MANIFEST_BYTES: usize = 512;

impl User {
    async fn compact(&mut self, h: &H, batch: Vec<u8>, files: Vec<CommitFile>) {
        let path = format!("/v1/spaces/{}/commit", self.space.hex());
        let body = CommitRequest {
            batch: Bytes(batch.clone()),
            files,
        }
        .to_cbor();
        let reply = h.scbor(&self.session, &path, body).await.ok_bytes();
        let receipt: CommitResponse = serde_json::from_slice(&reply).unwrap();
        self.space.committed(&batch);
        assert_eq!(receipt.seq, self.space.seq);
        assert_eq!(receipt.head.0, self.space.head);
        assert!(receipt.record.is_some_and(|record| record.0 == batch));
        assert_eq!(receipt.account.reserved, 0);
        self.last = batch;
    }

    pub(super) async fn compact_append(&mut self, h: &H) {
        let op = crate::support::tree_op(1, self.space.cur_epoch());
        let batch = self.space.batch(&self.account, vec![op]);
        self.compact(h, batch, vec![]).await;
    }

    pub(super) async fn inline(&mut self, h: &H, compact: bool) {
        let mut body = vec![0; MANIFEST_BYTES];
        getrandom::fill(&mut body).unwrap();
        body[0] = 1;
        let manifest = chunk_id(&body);
        let tag = NodeTag(crate::common::rand32());
        let epoch = self.space.cur_epoch();
        let version = VersionPlain {
            parents: vec![],
            edges_hash: edges_hash(&[]),
            version_id: version_id(&tag, &manifest, &[]),
            manifest_id: ManifestId(manifest),
        };
        let batch = self.space.batch(
            &self.account,
            vec![
                op(OpPlain::Tree, tag.0, epoch),
                op(OpPlain::Meta, tag.0, epoch),
                op(OpPlain::Version(version), tag.0, epoch),
            ],
        );
        if compact {
            self.compact(
                h,
                batch,
                vec![CommitFile {
                    manifest: Bytes(body),
                    parts: vec![],
                }],
            )
            .await;
        } else {
            storage_util::upload(h, &self.session, &self.space.id, &[&body]).await;
            storage_util::register(h, &self.session, &self.space.id, &manifest, &[]).await;
            let path = format!("/v1/spaces/{}/log", self.space.hex());
            h.scbor(&self.session, &path, batch.clone()).await.ok();
            self.space.committed(&batch);
            self.last = batch;
        }
    }

    // Exercise retrieval on another replica, outside the timed interval.
    pub(super) async fn check_inline(&self, h: &H) {
        let batch: Batch = fsync_proto::from_slice(&self.last).unwrap();
        let OpPlain::Version(v) = &batch.ops.last().unwrap().plain else {
            panic!("missing file version")
        };
        let id = v.manifest_id.0;
        let body = json!({"manifest_id":hex::encode(id), "chunks":[{"chunk_id":hex::encode(id)}]});
        let reply = storage_util::read_raw(h, &self.session, &self.space.id, &body)
            .await
            .ok_bytes();
        let records = storage_util::decode_reads(&reply);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, id);
        assert_eq!(records[0].1.len(), MANIFEST_BYTES);
        assert_eq!(chunk_id(&records[0].1), id);
    }
}
