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
