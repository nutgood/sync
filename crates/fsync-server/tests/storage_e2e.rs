//! Storage end to end through the real commit path (review finding 7): upload, edges,
//! a signed `version` batch (`POST /v1/spaces/{id}/log`, S-9.2 step 12), read, then
//! retention removes the superseded version and GC collects its chunks (spec 8.5, 10.3,
//! 10.4); and the cross-space rule of spec 10.4 ("a writer who is a member of both
//! spaces") on the commit path.

mod common;
mod storage_util;
mod support;

use common::{Acct, H, Sess};
use fsync_proto::keyring::Role;
use fsync_server::BlobKey;
use fsync_server::store::tables;
use serde_json::json;
use storage_util as su;
use support::*;

async fn person(h: &H, email: &str) -> (Acct, Sess) {
    let a = h.create_person(email).await;
    let s = h.session(&a).await;
    (a, s)
}

async fn create(h: &H, a: &Acct, s: &Sess, others: &[(&Acct, Role)]) -> Sp {
    let (mut sp, g) = Sp::genesis(a, others);
    let e0 = sp.epoch(a, false);
    h.scbor(s, "/v1/spaces", space_create(&g, &e0)).await.ok();
    sp
}

async fn append(h: &H, s: &Sess, sp: &mut Sp, b: Vec<u8>) -> common::R {
    let r = h
        .scbor(s, &format!("/v1/spaces/{}/log", sp.hex()), b.clone())
        .await;
    if r.status == 200 {
        sp.committed(&b);
    }
    r
}

/// Uploads a data chunk and a manifest chunk into `space` and registers the manifest's
/// one-edge list over HTTP. Returns (manifest id, edges_hash, data chunk id).
async fn object(h: &H, s: &Sess, space: [u8; 16], tag: u8) -> ([u8; 32], [u8; 32], [u8; 32]) {
    let (c, ci) = su::chunk(tag, 300 + tag as usize);
    let (m, mi) = su::chunk(tag.wrapping_add(100), 60 + tag as usize);
    su::upload(h, s, &space, &[&c, &m]).await;
    su::register(h, s, &space, &mi, &[ci]).await;
    let eh = fsync_proto::ids::edges_hash(&[fsync_proto::ids::ChunkId(ci)]).0;
    (mi, eh, ci)
}

async fn read_chunk(h: &H, s: &Sess, space: [u8; 16], m: [u8; 32], c: [u8; 32]) -> common::R {
    su::read_raw(
        h,
        s,
        &space,
        &json!({"manifest_id": hex::encode(m), "chunks": [{"chunk_id": hex::encode(c)}]}),
    )
    .await
}

async fn blob_len(h: &H, c: [u8; 32]) -> Option<u64> {
    h.srv.server().state().blobs.len(BlobKey(c)).await.unwrap()
}

/// spec 10.4 steps 1-3, 10.3, 8.5: the whole lifecycle through signed batches.
#[tokio::test]
async fn upload_commit_read_retention_gc() {
    let h = H::start().await;
    // Start at 01:00 UTC so that the three versions share one UTC day.
    let now_s = (h.now_ms() / 1000) as u64;
    h.advance_secs(86_400 - now_s % 86_400 + 3_600);
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let e = sp.cur_epoch();
    let (m1, eh1, c1) = object(&h, &s, sp.id, 1).await;
    // Not readable before a committed op references it.
    read_chunk(&h, &s, sp.id, m1, c1)
        .await
        .expect(404, "not_found");
    let v1 = version_op(5, m1, eh1, vec![], e);
    let vid1 = version_id_of(&v1);
    let b = sp.batch(&a, vec![v1]);
    append(&h, &s, &mut sp, b).await.ok();
    let r = read_chunk(&h, &s, sp.id, m1, c1).await;
    assert_eq!(r.status, 200);
    assert_eq!(su::decode_reads(&r.body)[0].1, su::chunk(1, 301).0);

    let (m2, eh2, _) = object(&h, &s, sp.id, 2).await;
    let v2 = version_op(5, m2, eh2, vec![vid1], e);
    let vid2 = version_id_of(&v2);
    let b = sp.batch(&a, vec![v2]);
    append(&h, &s, &mut sp, b).await.ok();
    let (m3, eh3, c3) = object(&h, &s, sp.id, 3).await;
    let b = sp.batch(&a, vec![version_op(5, m3, eh3, vec![vid2], e)]);
    append(&h, &s, &mut sp, b).await.ok();
    let used_before = su::used(&h, &s).await;

    // Day 31: v1 and v2 share a UTC day in the daily phase; v1 goes, its manifest is
    // dropped and its chunks stop counting at once (spec 8.5).
    su::advance_days(&h, 31).await;
    let s = h.session(&a).await; // sessions do not outlive a month
    read_chunk(&h, &s, sp.id, m1, c1)
        .await
        .expect(404, "not_found");
    let freed = (301 + 61) as u64;
    assert_eq!(su::used(&h, &s).await, used_before - freed);
    assert_eq!(blob_len(&h, c1).await, Some(301), "within the 30-day grace");
    // Day 62: GC deleted the files; the head is untouched.
    su::advance_days(&h, 31).await;
    let s = h.session(&a).await;
    assert_eq!(blob_len(&h, c1).await, None);
    assert_eq!(blob_len(&h, m1).await, None);
    assert_eq!(read_chunk(&h, &s, sp.id, m3, c3).await.status, 200);
    let (o, space) = (a.id, sp.id);
    let gone = su::r(&h, move |tx| {
        Ok(
            !tables::mstate::T.exists(tx, &tables::mstate::key(&o, &m1))?
                && tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, &m1))?
                    == 0,
        )
    })
    .await;
    assert!(gone);
}

/// spec 10.4 "A manifest already live in a space of the same owner MAY be referenced by a
/// writer who is a member of both spaces": on the commit path a writer of S2 who is not a
/// member of S1 gets `missing_chunk`, also after resending an edge slice through S2; the
/// owner (member of both) may reference it.
#[tokio::test]
async fn cross_space_reference_needs_membership_of_both() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (x, xs) = person(&h, "xavier@example.org").await;
    let mut s1 = create(&h, &a, &s, &[]).await;
    let mut s2 = create(&h, &a, &s, &[(&x, Role::Writer)]).await;
    let (m, eh, ci) = object(&h, &s, s1.id, 1).await;
    let b = s1.batch(&a, vec![version_op(5, m, eh, vec![], s1.cur_epoch())]);
    append(&h, &s, &mut s1, b).await.ok();

    let e2 = s2.cur_epoch();
    let xb = s2.batch(&x, vec![version_op(6, m, eh, vec![], e2)]);
    append(&h, &xs, &mut s2, xb)
        .await
        .expect(422, "missing_chunk");
    su::edges_raw(&h, &xs, &s2.id, &m, 0, &[], true, Some(hex::encode(eh)))
        .await
        .expect(422, "missing_chunk");
    let xb = s2.batch_with(
        &x,
        1,
        s2.len(),
        (s2.seq, s2.head),
        vec![version_op(6, m, eh, vec![], e2)],
    );
    append(&h, &xs, &mut s2, xb)
        .await
        .expect(422, "missing_chunk");
    // The owner is a member of both: no upload, no edges needed.
    let ab = s2.batch(&a, vec![version_op(6, m, eh, vec![], e2)]);
    append(&h, &s, &mut s2, ab).await.ok();
    assert_eq!(read_chunk(&h, &s, s2.id, m, ci).await.status, 200);
}

fn small_file(batch: Vec<u8>, manifest: Vec<u8>, parts: Vec<Vec<u8>>) -> Vec<u8> {
    use fsync_proto::api::{CommitFile, CommitRequest};
    use fsync_proto::{Bytes, Encode};
    CommitRequest {
        batch: Bytes(batch),
        files: vec![CommitFile {
            manifest: Bytes(manifest),
            parts: parts.into_iter().map(Bytes).collect(),
        }],
    }
    .to_cbor()
}

#[tokio::test]
async fn compact_commit_checks_files_and_charges_once_across_retries() {
    use fsync_proto::api::CommitResponse;
    use fsync_proto::ids::{ChunkId, edges_hash};

    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let path = format!("/v1/spaces/{}/commit", sp.hex());
    let (part1, id1) = su::chunk(1, 123);
    let (part2, id2) = su::chunk(2, 132);
    let (m, mid) = su::chunk(3, 69);
    let eh = edges_hash(&[ChunkId(id1), ChunkId(id2)]).0;
    let batch = sp.batch(&a, vec![version_op(7, mid, eh, vec![], sp.cur_epoch())]);
    let valid = small_file(batch.clone(), m.clone(), vec![part1.clone(), part2.clone()]);
    let before = su::used(&h, &s).await;

    // The session MAC covers all files, and the device signature binds
    // both their contents and edge ordering. Neither check can be omitted.
    let invalid = small_file(batch.clone(), m.clone(), vec![part2, part1.clone()]);
    let rb = h.signed_at(
        &s,
        reqwest::Method::POST,
        &path,
        valid.clone(),
        Some("application/cbor"),
        h.ts(),
    );
    h.send(rb.body(invalid.clone()))
        .await
        .expect(401, "unauthorized");
    h.scbor(&s, &path, invalid)
        .await
        .expect(400, "invalid_request");
    h.srv.set_account_quota(a.id, before + 123).await;
    h.scbor(&s, &path, valid.clone())
        .await
        .expect(403, "quota_exceeded");
    assert_eq!(h.srv.blob_count().await, 0);
    assert_eq!(blob_len(&h, mid).await, None);
    assert_eq!(su::used(&h, &s).await, before);

    h.srv.set_account_quota(a.id, 1 << 30).await;
    let result = h.scbor(&s, &path, valid.clone()).await;
    assert_eq!(
        result.header("cache-control").as_deref(),
        Some("private, no-store")
    );
    let ack: CommitResponse = serde_json::from_value(result.ok()).unwrap();
    sp.committed(&batch);
    assert_eq!(ack.seq, sp.seq);
    assert_eq!(ack.head.0, sp.head);
    assert_eq!(ack.record.as_ref().unwrap().0, batch);
    assert_eq!(
        ack.account.used,
        before + 123 + 132 + 69 + batch.len() as u64
    );
    assert_eq!(ack.account.reserved, 0);
    let again: CommitResponse =
        serde_json::from_value(h.scbor(&s, &path, valid.clone()).await.ok()).unwrap();
    assert_eq!(again, ack);
    assert_eq!(su::used(&h, &s).await, ack.account.used);
    let read = read_chunk(&h, &s, sp.id, mid, id1).await;
    assert_eq!(su::decode_reads(&read.body)[0].1, part1);
    // A new manifest reusing a part should fit when the owner has room
    // only for the new list and log entry. Re-sending a complete small
    // file must not require extra room for the already stored part.
    let (list, list_id) = su::chunk(11, 62);
    let hash = edges_hash(&[ChunkId(id1)]).0;
    let copy = sp.batch(
        &a,
        vec![version_op(10, list_id, hash, vec![], sp.cur_epoch())],
    );
    let exact = ack.account.used + 62 + copy.len() as u64;
    h.srv.set_account_quota(a.id, exact).await;
    let reply = h
        .scbor(&s, &path, small_file(copy.clone(), list, vec![part1]))
        .await
        .ok();
    assert_eq!(reply["account"]["reserved"], 0);
    assert_eq!(reply["account"]["used"], exact);
    sp.committed(&copy);
    h.srv.set_account_quota(a.id, 1 << 30).await;
    // The original reply can be lost and a later append can win the
    // head before retry. Replaying must not emit or append another record.
    let next = sp.batch(&a, vec![tree_op(8, sp.cur_epoch())]);
    append(&h, &s, &mut sp, next).await.ok();
    let replay: CommitResponse =
        serde_json::from_value(h.scbor(&s, &path, valid).await.ok()).unwrap();
    assert_eq!(
        (replay.seq, replay.head, replay.record),
        (ack.seq, ack.head, ack.record)
    );
    assert_eq!(replay.account.used, su::used(&h, &s).await);
}

#[tokio::test]
async fn compact_commit_checks_access_and_advancing_head_before_put() {
    let h = H::start().await;
    let (a, sa) = person(&h, "owner@example.org").await;
    let (b, sb) = person(&h, "writer@example.org").await;
    let (c, sc) = person(&h, "reader@example.org").await;
    let mut sp = create(&h, &a, &sa, &[(&b, Role::Writer), (&c, Role::Reader)]).await;
    let path = format!("/v1/spaces/{}/commit", sp.hex());
    let (m, mid) = su::chunk(1, 177);
    let v = version_op(
        1,
        mid,
        fsync_proto::ids::edges_hash(&[]).0,
        vec![],
        sp.cur_epoch(),
    );
    let denied = small_file(sp.batch(&c, vec![v.clone()]), m.clone(), vec![]);
    h.scbor(&sc, &path, denied).await.expect(403, "not_writer");
    let bytes = sp.batch(&b, vec![v.clone()]);
    let old = small_file(bytes, m.clone(), vec![]);
    h.scbor(&sa, &path, old.clone())
        .await
        .expect(401, "unauthorized");
    let update = sp.batch(&a, vec![tree_op(4, sp.cur_epoch())]);
    append(&h, &sa, &mut sp, update).await.ok();
    h.scbor(&sb, &path, old).await.expect(409, "head_conflict");
    assert_eq!(blob_len(&h, mid).await, None);
    // No rejected request used the writer's device sequence or its quota.
    let retry = sp.batch_with(&b, 1, sp.len(), (sp.seq, sp.head), vec![v]);
    let receipt = h.scbor(&sb, &path, small_file(retry, m, vec![])).await.ok();
    assert_eq!(receipt["account"], su::me_usage(&h, &sb).await["account"]);
    assert_ne!(receipt["account"], su::me_usage(&h, &sa).await["account"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires disposable PostgreSQL and S3"]
async fn compact_cluster_charges_success_rejection_and_replay_once_each() {
    use fsync_proto::api::CommitRequest;
    use fsync_proto::codec::Encode;

    // Use a separate provisioning listener to leave the account's entire
    // burst for these calls. Both tested listeners share the same bucket.
    let mut options = H::cluster_options();
    let setup = H::start_with(options.clone()).await;
    let (a, s) = person(&setup, "debits@example.org").await;
    let mut sp = create(&setup, &a, &s, &[]).await;
    let path = format!("/v1/spaces/{}/commit", sp.hex());
    options.rate_limits = true;
    let limits = &mut options.config.as_mut().unwrap().rate_limit;
    limits.per_account_rps = 1;
    limits.per_account_burst = 4;
    let left = H::start_with(options.clone()).await;
    let right = H::start_with(options).await;
    // Starting the listener returns before PostgreSQL admission checks out
    // a connection to verify the primary. Both replicas must have served a
    // request before we measure the commit path. Discovery uses no account.
    for api in [&left, &right] {
        api.get("/.well-known/fsync.json").await.ok();
    }
    let (m, mid) = su::chunk(1, 127);
    let v = version_op(
        1,
        mid,
        fsync_proto::ids::edges_hash(&[]).0,
        vec![],
        sp.cur_epoch(),
    );
    let batch = sp.batch(&a, vec![v]);
    let invalid = small_file(batch.clone(), vec![1, 2, 3], vec![]);
    let valid = small_file(batch.clone(), m, vec![]);
    sp.committed(&batch);
    let change = sp.batch(&a, vec![tree_op(2, sp.cur_epoch())]);
    let metadata = CommitRequest {
        batch: fsync_proto::Bytes(change),
        files: vec![],
    }
    .to_cbor();

    left.scbor(&s, &path, invalid)
        .await
        .expect(400, "invalid_request");
    // The shared request debit must join the PostgreSQL write transaction.
    let counts = |h: &H| {
        let db = h.srv.server().state().meta.postgres()?;
        let activity = db.activity();
        Some((activity.checkouts, activity.commits))
    };
    let check = |h: &H, before: Option<(u64, u64)>, expected: u64| {
        if let Some((checkouts, commits)) = before {
            assert_eq!(counts(h), Some((checkouts + expected, commits + expected)));
        }
    };
    let before = counts(&right);
    let ack = right.scbor(&s, &path, valid.clone()).await.ok();
    assert_eq!(ack["account"]["reserved"], 0);
    check(&right, before, 2);
    let before = counts(&left);
    let second = left.scbor(&s, &path, metadata).await.ok();
    check(&left, before, 1);
    let before = counts(&right);
    let replay = right.scbor(&s, &path, valid.clone()).await.ok();
    check(&right, before, 1);
    assert_eq!(replay["seq"], ack["seq"]);
    assert_eq!(replay["account"], second["account"]);
    // A rollback that lost its debit would allow another request. A
    // charge in both file transactions would have denied the replay.
    left.scbor(&s, &path, valid)
        .await
        .expect(429, "rate_limited");
}
