//! Regression tests of the storage review (server.md implementation note
//! server-storage-2): orphan blobs, reservation release on completion, metered
//! reservations, cross-space reachability of edges and manifests, edge cycles.

mod common;
mod storage_util;

use common::{H, Sess};
use fsync_server::BlobKey;
use fsync_server::store::tables;
use reqwest::Method;
use serde_json::json;
use storage_util::*;

async fn owner_setup(h: &H) -> (common::Acct, Sess, [u8; 16]) {
    let a = h.create_person("owner@example.com").await;
    let s = h.session(&a).await;
    let space = seed_space(h, &a, NS).await;
    (a, s, space)
}

async fn blob_len(h: &H, c: [u8; 32]) -> Option<u64> {
    h.srv.server().state().blobs.len(BlobKey(c)).await.unwrap()
}

/// Simulate losing the outcome of an install after the rename. Even
/// without returning a successful put, the file must remain discoverable
/// by the worker.
#[tokio::test]
async fn incomplete_installs_are_recovered_without_a_volume_scan() {
    use bytes::Bytes;
    use fsync_server::{
        BlobError, BlobStore, blob::BoxFut, testing::TestServer, workers::storage::run_blob_deletes,
    };
    use std::sync::Arc;
    use tables::blob_delete;
    use tokio::sync::Notify;
    use tokio::time::{Duration, timeout};

    #[derive(Default)]
    struct Gate {
        started: Notify,
        proceed: Notify,
    }
    struct Interrupted {
        inner: Arc<dyn BlobStore>,
        gate: Arc<Gate>,
    }
    impl BlobStore for Interrupted {
        fn put(&self, k: BlobKey, b: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
            Box::pin(async move {
                self.gate.started.notify_one();
                self.gate.proceed.notified().await;
                self.inner.put(k, b).await?;
                Err(BlobError::Unavailable("after install"))
            })
        }
        fn delete(&self, k: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
            self.inner.delete(k)
        }
        fn len(&self, k: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
            self.inner.len(k)
        }
        fn get_range(&self, k: BlobKey, o: u64, n: u64) -> BoxFut<'_, Result<Bytes, BlobError>> {
            self.inner.get_range(k, o, n)
        }
    }
    let gate = Arc::new(Gate::default());
    let srv = TestServer::with_blob_layer(Default::default(), |inner| {
        Arc::new(Interrupted {
            inner,
            gate: gate.clone(),
        })
    })
    .await
    .unwrap();
    let h = H {
        srv,
        http: reqwest::Client::new(),
    };
    let (_, s, space) = owner_setup(&h).await;
    let (data, id) = chunk(5, 100);
    let pending = || {
        r(&h, move |tx| {
            Ok(blob_delete::T.exists(tx, &blob_delete::key(&id))?)
        })
    };
    let rid = reserve(&h, &s, &space, 100).await;
    let put = put_raw(&h, &s, &space, &rid, upload_body(&[&data]));
    let (reply, ()) = tokio::join!(put, async {
        timeout(Duration::from_secs(5), gate.started.notified())
            .await
            .unwrap();
        assert!(
            pending().await,
            "install started before its cleanup record committed"
        );
        assert_eq!(blob_len(&h, id).await, None);
        gate.proceed.notify_one();
    });
    assert_eq!(reply.status, 503);
    assert_eq!(used(&h, &s).await, 0);
    assert_eq!(blob_len(&h, id).await, Some(100));
    assert!(pending().await);
    assert_eq!(run_blob_deletes(h.srv.server().state()).await.unwrap(), 1);
    assert!(!pending().await);
    assert_eq!(blob_len(&h, id).await, None);
}

/// Review finding 1 (S-10.6.3 step 5, S-12.2): when the staging transaction fails after
/// the blob was written (here: a concurrent PUT used the reservation up), the file is
/// deleted again; no file outlives its metadata, nothing is charged.
#[tokio::test]
async fn failed_staging_leaves_no_orphan_blob() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let rid = reserve(&h, &s, &space, 1_000).await;
    let target = format!("/v1/spaces/{}/chunks?reservation={rid}", sp(&space));
    let (ca, ia) = chunk(1, 1_000);
    let (cb, ib) = chunk(2, 1_000);
    let slow = SlowPut::start(&h, &s, &target, upload_body(&[&ca]), 500).await;
    // Let A's handler load the reservation (budget 1,000) before B consumes it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let v = put_raw(&h, &s, &space, &rid, upload_body(&[&cb]))
        .await
        .ok();
    assert_eq!(v["staged"], json!([hex::encode(ib)]));
    let (status, text) = slow.rest().await;
    assert_eq!(status, 413, "{text}");
    assert!(text.contains("reservation_exceeded"), "{text}");
    assert_eq!(blob_len(&h, ia).await, None, "no orphan file");
    assert_eq!(blob_len(&h, ib).await, Some(1_000));
    assert_eq!(h.srv.blob_count().await, 1);
    assert_eq!(ns_used(&h, &a.id, NS).await, 1_000);
}

/// Interrupted bodies keep their reservations, which must not block the writer for good.
/// The reservation still accepts the same upload again. Clients rely on this.
#[tokio::test]
async fn interrupted_uploads_leave_a_usable_reservation() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let (c, id) = chunk(1, 1_000);
    let mut held = Vec::new();
    for bytes in [1_000, (1 << 30) - 1_000] {
        let rid = reserve(&h, &s, &space, bytes).await;
        let target = format!("/v1/spaces/{}/chunks?reservation={rid}", sp(&space));
        drop(SlowPut::start(&h, &s, &target, upload_body(&[&c]), 500).await);
        held.push(rid);
    }
    reserve_raw(&h, &s, &space, 1_000)
        .await
        .expect(429, "rate_limited");
    let v = put_raw(&h, &s, &space, &held[0], upload_body(&[&c]))
        .await
        .ok();
    assert_eq!(v["staged"], json!([hex::encode(id)]));
    // The finished upload made room again.
    reserve(&h, &s, &space, 1_000).await;
}

/// Review finding 5 (API Storage "Bytes not used are released when the upload completes
/// or the reservation expires"; spec 11.2 step 3): a completed upload frees the rest of
/// its reservation at once; a resend on it is `reservation_exceeded` (client.md C-17.4
/// re-reserves).
#[tokio::test]
async fn completed_upload_releases_the_rest_of_its_reservation() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let rid = reserve(&h, &s, &space, 1 << 30).await;
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 1u64 << 30);
    let (c, _) = chunk(1, 100);
    put_raw(&h, &s, &space, &rid, upload_body(&[&c])).await.ok();
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 0);
    assert_eq!(
        counter(
            &h,
            tables::writer_reserved::T,
            tables::writer_reserved::key(&space, &a.id)
        )
        .await,
        0
    );
    assert_eq!(
        counter(
            &h,
            tables::ns_reserved::T,
            tables::ns_reserved::key(&a.id, NS)
        )
        .await,
        0
    );
    // The writer cap (1 GiB outstanding) no longer blocks a new reservation.
    reserve(&h, &s, &space, 1_000).await;
    // A resend of the same request is over the (shrunk) reservation.
    put_raw(&h, &s, &space, &rid, upload_body(&[&c]))
        .await
        .expect(413, "reservation_exceeded");
    // A failed upload (bad chunk id, nothing staged) releases its reservation too.
    let rid2 = reserve(&h, &s, &space, 5_000).await;
    let mut bad = upload_body(&[&chunk(3, 100).0]);
    let n = bad.len();
    bad[n - 1] ^= 0xFF;
    put_raw(&h, &s, &space, &rid2, bad)
        .await
        .expect(422, "bad_chunk_id");
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 1_000);
}

/// Review finding 6 (spec 14.5 "metering: none — usage ... does not count against the
/// account's quota"): reservations in an unmetered namespace leave the account quota's
/// headroom alone and are not reported as account reservations.
#[tokio::test]
async fn unmetered_reservations_do_not_use_account_headroom() {
    let h = H::start().await;
    let (a, s, metered) = owner_setup(&h).await;
    h.srv.set_account_quota(a.id, 10_000).await;
    let ns = "org.example.music";
    h.srv
        .set_namespace_policy(
            ns,
            &json!({
                "namespace": ns, "name": "Music", "metering": "none", "quota": "2GiB",
                "grant": {"expires": "2999-12-31", "sig": "auto"}
            })
            .to_string(),
        )
        .await;
    let free = seed_space(&h, &a, ns).await;
    reserve(&h, &s, &free, 1 << 30).await;
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 0);
    reserve(&h, &s, &metered, 10_000).await;
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 10_000);
    reserve_raw(&h, &s, &metered, 1)
        .await
        .expect(403, "quota_exceeded");
}

/// Two spaces of one owner: `s1` (owner only) and `s2` (owner + writer `x`).
async fn two_spaces(h: &H) -> (common::Acct, Sess, [u8; 16], [u8; 16], common::Acct, Sess) {
    let (a, s, s1) = owner_setup(h).await;
    let s2 = seed_space(h, &a, NS).await;
    let x = h.create_person("x@example.com").await;
    let xs = h.session(&x).await;
    add_member(h, s2, &x, "writer", None).await;
    (a, s, s1, s2, x, xs)
}

async fn manifest_ref_ok(
    h: &H,
    owner: [u8; 32],
    space: [u8; 16],
    m: [u8; 32],
    who: [u8; 32],
) -> bool {
    let now = h.now_ms();
    r(h, move |tx| {
        Ok(fsync_server::domain::manifests::check_manifest_ref(
            tx, &owner, &space, &m, None, &who, now,
        )
        .is_ok())
    })
    .await
}

/// Review finding 2 (spec 10.4 "member of both spaces", S-9.4.2 step 2): resending a
/// slice of a manifest registered and live in another space does not make it
/// referenceable from the asking space.
#[tokio::test]
async fn foreign_manifest_resend_adds_no_reachability() {
    let h = H::start().await;
    let (a, s, s1, s2, x, xs) = two_spaces(&h).await;
    let (c, ci) = chunk(1, 100);
    let (m, mi) = chunk(2, 80);
    upload(&h, &s, &s1, &[&c, &m]).await;
    register(&h, &s, &s1, &mi, &[ci]).await;
    make_live(&h, a.id, s1, mi).await;
    assert!(!manifest_ref_ok(&h, a.id, s2, mi, x.id).await);
    for (off, ids) in [(0u64, vec![]), (0, vec![ci])] {
        let fin = true;
        edges_raw(&h, &xs, &s2, &mi, off, &ids, fin, Some(edges_hash(&[ci])))
            .await
            .expect(422, "missing_chunk");
    }
    assert!(!manifest_ref_ok(&h, a.id, s2, mi, x.id).await);
    // The owner, a member of both spaces, may reference it and learns its state.
    assert!(manifest_ref_ok(&h, a.id, s2, mi, a.id).await);
    let v = edges_raw(&h, &s, &s2, &mi, 0, &[ci], true, Some(edges_hash(&[ci])))
        .await
        .ok();
    assert_eq!(v["state"], "ready");
    // That answer recorded nothing either.
    assert!(!manifest_ref_ok(&h, a.id, s2, mi, x.id).await);
}

/// Review finding 3 (spec 10.1 "chunks reachable from that space", 11.3): an edge may
/// only name a chunk reachable from the asking space; a chunk of another space of the
/// same owner is `missing_chunk`, and stays invisible to `have`.
#[tokio::test]
async fn edges_to_chunks_of_another_space_are_rejected() {
    let h = H::start().await;
    let (a, s, s1, s2, _x, xs) = two_spaces(&h).await;
    let (secret, si) = chunk(1, 100);
    upload(&h, &s, &s1, &[&secret]).await;
    let (m, mi) = chunk(2, 80);
    upload(&h, &xs, &s2, &[&m]).await;
    edges_raw(&h, &xs, &s2, &mi, 0, &[si], true, Some(edges_hash(&[si])))
        .await
        .expect(422, "missing_chunk");
    let v = h
        .sjson(
            &xs,
            Method::POST,
            &format!("/v1/spaces/{}/chunks/have", sp(&s2)),
            &json!({"chunk_ids": [hex::encode(si)]}),
        )
        .await
        .ok();
    assert_eq!(v["have"], json!([]));
    // The manifest's own chunk must be reachable too: X cannot finalize S1's manifest
    // chunk as a manifest of S2.
    let (m1, m1i) = chunk(3, 90);
    upload(&h, &s, &s1, &[&m1]).await;
    edges_raw(&h, &xs, &s2, &m1i, 0, &[], true, Some(edges_hash(&[])))
        .await
        .expect(422, "missing_chunk");
    // A read through S2 finds nothing.
    make_live(&h, a.id, s2, mi).await;
    read_raw(
        &h,
        &xs,
        &s2,
        &json!({"manifest_id": hex::encode(mi), "chunks": [{"chunk_id": hex::encode(si)}]}),
    )
    .await
    .expect(404, "not_found");
}

/// Note server-storage-2: a chunk not staged in the space but readable through a
/// manifest the space retains (pages registered through a parent space and referenced by
/// a checkpoint of the child, prolly-tree.md PT-8.7) may be named by a new edge.
#[tokio::test]
async fn edges_to_chunks_reachable_through_retained_manifests() {
    let h = H::start().await;
    let (a, s, p) = owner_setup(&h).await;
    let child = seed_space(&h, &a, NS).await;
    let (leaf, li) = chunk(1, 100);
    let (page, pi) = chunk(2, 90);
    let (root, ri) = chunk(3, 80);
    upload(&h, &s, &p, &[&leaf, &page, &root]).await;
    register(&h, &s, &p, &pi, &[li]).await;
    register(&h, &s, &p, &ri, &[pi]).await;
    make_live(&h, a.id, child, ri).await;
    // A new root in the child reuses the old page.
    let (root2, r2i) = chunk(4, 85);
    upload(&h, &s, &child, &[&root2]).await;
    register(&h, &s, &child, &r2i, &[pi]).await;
    make_live(&h, a.id, child, r2i).await;
    let body = read_raw(
        &h,
        &s,
        &child,
        &json!({"manifest_id": hex::encode(r2i), "chunks": [{"chunk_id": hex::encode(pi)}]}),
    )
    .await;
    assert_eq!(body.status, 200);
    assert_eq!(decode_reads(&body.body)[0].1, page);
}

/// Note server-storage-2: the edge graph stays acyclic; a manifest cannot name one of its
/// ancestors as an edge (such a cycle would never be collected).
#[tokio::test]
async fn edge_cycles_are_rejected() {
    let h = H::start().await;
    let (_a, s, space) = owner_setup(&h).await;
    let (ma, ai) = chunk(1, 100);
    let (mb, bi) = chunk(2, 100);
    let (mc, ci) = chunk(3, 100);
    upload(&h, &s, &space, &[&ma, &mb, &mc]).await;
    // B → A, C → B; then A → C would close A → C → B → A.
    register(&h, &s, &space, &bi, &[ai]).await;
    register(&h, &s, &space, &ci, &[bi]).await;
    edges_raw(&h, &s, &space, &ai, 0, &[ci], true, Some(edges_hash(&[ci])))
        .await
        .expect(400, "invalid_request");
    edges_raw(&h, &s, &space, &ai, 0, &[bi], true, Some(edges_hash(&[bi])))
        .await
        .expect(400, "invalid_request");
}

/// A retained parent may supply several new links. A sibling that is
/// not reachable must still reject the entire request, including all
/// indexes. A re-sent slice never increments its final counts twice.
#[tokio::test]
async fn reused_links_preserve_isolation_order_and_multiplicity() {
    let h = H::start().await;
    let (owner, session, source) = owner_setup(&h).await;
    let destination = seed_space(&h, &owner, NS).await;
    let (a, ai) = chunk(1, 100);
    let (b, bi) = chunk(2, 101);
    let (secret, si) = chunk(3, 102);
    let (parent, pi) = chunk(4, 200);
    let (new, ni) = chunk(5, 300);
    upload(&h, &session, &source, &[&a, &b, &secret, &parent]).await;
    register(&h, &session, &source, &pi, &[ai, bi]).await;
    make_live(&h, owner.id, destination, pi).await;
    upload(&h, &session, &destination, &[&new]).await;
    let bad = [ai, si, bi];
    edges_raw(
        &h,
        &session,
        &destination,
        &ni,
        0,
        &bad,
        true,
        Some(edges_hash(&bad)),
    )
    .await
    .expect(422, "missing_chunk");
    let linked = async |id: [u8; 32]| {
        r(&h, move |tx| {
            let a =
                tables::space_chunk::T.exists(tx, &tables::space_chunk::key(&destination, &id))?;
            let b =
                tables::chunk_space::T.exists(tx, &tables::chunk_space::key(&id, &destination))?;
            assert_eq!(a, b);
            Ok(a)
        })
        .await
    };
    assert!(!linked(ai).await && !linked(si).await);
    let valid = [bi, ai, bi];
    for _ in 0..2 {
        register(&h, &session, &destination, &ni, &valid).await;
        assert!(linked(ai).await && linked(bi).await);
        assert!(!linked(si).await);
        assert_eq!(
            counter(
                &h,
                tables::medge_rev::T,
                tables::medge_rev::key(&owner.id, &bi, &ni)
            )
            .await,
            2
        );
        assert_eq!(
            counter(
                &h,
                tables::chunk_ref::T,
                tables::chunk_ref::key(&owner.id, &bi)
            )
            .await,
            3
        );
    }
}
