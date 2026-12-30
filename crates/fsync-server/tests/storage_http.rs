//! Storage calls over HTTP (API page Storage; server.md S-10.6, S-9.4, S-9.5; spec 10,
//! 11, 14.5) and the usage calls (S-10.4.2, S-10.4.3).

mod common;
mod storage_util;

use common::{H, Sess};
use fsync_proto::storage::segment_byte_range;
use fsync_server::config::{Config, PlanConfig};
use fsync_server::store::tables;
use fsync_server::testing::TestOptions;
use reqwest::Method;
use serde_json::json;
use storage_util::*;

async fn owner_setup(h: &H) -> (common::Acct, Sess, [u8; 16]) {
    let a = h.create_person("owner@example.com").await;
    let s = h.session(&a).await;
    let space = seed_space(h, &a, NS).await;
    (a, s, space)
}

// ---------------------------------------------------------------------------------------
// Reservations (S-10.6.1, S-9.5.2)
// ---------------------------------------------------------------------------------------

/// spec 11.2 steps 1-2: a reservation holds the bytes for 24 hours; `reserved` shows in
/// `GET /v1/me/usage`; bytes outside 1..=1 GiB are `invalid_request`.
#[tokio::test]
async fn reservation_basics_spec_11_2() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let v = reserve_raw(&h, &s, &space, 5000).await.ok();
    assert_eq!(v["bytes"], 5000);
    assert!(v["reservation_id"].as_str().unwrap().starts_with("r_"));
    let exp = fsync_server::ids::parse_time(v["expires_at"].as_str().unwrap()).unwrap();
    let want = h.now_ms() + 86_400_000;
    assert!((exp - want).abs() < 5_000, "24 h expiry");
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 5000);
    reserve_raw(&h, &s, &space, 0)
        .await
        .expect(400, "invalid_request");
    reserve_raw(&h, &s, &space, (1 << 30) + 1)
        .await
        .expect(400, "invalid_request");
}

/// spec 11.2 step 3: a writer's outstanding reservations in a space MUST NOT exceed 1 GiB
/// (or the remaining writer limit when lower). A request that would fit an empty cap is
/// refused with a retryable code, and succeeds once abandoned reservations expired.
#[tokio::test]
async fn reservation_writer_cap_spec_11_2_step_3() {
    let h = H::start().await;
    let (owner, s, space) = owner_setup(&h).await;
    reserve(&h, &s, &space, 700 << 20).await;
    let full = reserve_raw(&h, &s, &space, 400 << 20).await;
    full.expect(429, "rate_limited");
    assert_eq!(full.header("retry-after").as_deref(), Some("60"));
    reserve(&h, &s, &space, 324 << 20).await;
    reserve_raw(&h, &s, &space, 1)
        .await
        .expect(429, "rate_limited");
    // Never possible, so waiting does not help.
    reserve_raw(&h, &s, &space, (1 << 30) + 1)
        .await
        .expect(400, "invalid_request");
    // A writer with a 10 MiB limit: the remaining limit caps reservations.
    let wr = h.create_person("writer@example.com").await;
    let ws = h.session(&wr).await;
    add_member(&h, space, &wr, "writer", Some(10 << 20)).await;
    reserve(&h, &ws, &space, 6 << 20).await;
    // 6 + 5 > 10: the writer limit check (step 3 of S-9.5.2) comes first.
    reserve_raw(&h, &ws, &space, 5 << 20)
        .await
        .expect(403, "quota_exceeded");
    h.advance_secs(86_400);
    h.srv.run_maintenance_once().await;
    let s = h.session(&owner).await;
    reserve(&h, &s, &space, 1 << 30).await;
}

/// spec 11.2 step 2 / S-9.5.2 step 1: `used + reserved + N <= quota` of the owner.
#[tokio::test]
async fn reservation_owner_quota_spec_11_2() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    h.srv.set_account_quota(a.id, 10_000).await;
    reserve(&h, &s, &space, 6_000).await;
    reserve_raw(&h, &s, &space, 4_001)
        .await
        .expect(403, "quota_exceeded");
    reserve(&h, &s, &space, 4_000).await;
    // A collaborator's reservation counts against the owner (spec 11.3).
    let wr = h.create_person("w@example.com").await;
    let ws = h.session(&wr).await;
    add_member(&h, space, &wr, "writer", None).await;
    reserve_raw(&h, &ws, &space, 1)
        .await
        .expect(403, "quota_exceeded");
}

/// Roles: readers cannot reserve (`not_writer`); non-members get `not_member`; an
/// unknown space is `not_found`.
#[tokio::test]
async fn reservation_roles() {
    let h = H::start().await;
    let (_, _, space) = owner_setup(&h).await;
    let rd = h.create_person("reader@example.com").await;
    let rs = h.session(&rd).await;
    reserve_raw(&h, &rs, &space, 10)
        .await
        .expect(403, "not_member");
    add_member(&h, space, &rd, "reader", None).await;
    reserve_raw(&h, &rs, &space, 10)
        .await
        .expect(403, "not_writer");
    reserve_raw(&h, &rs, &[9; 16], 10)
        .await
        .expect(404, "not_found");
    let r = h
        .post_json(
            &format!("/v1/spaces/{}/reservations", sp(&space)),
            &json!({"bytes": 1}),
        )
        .await;
    r.expect(401, "unauthorized");
}

/// spec 14.5: a namespace with `metering: none` (valid grant, quota) does not count
/// against the account quota, but its manifest `quota` caps it; with `metering: account`
/// the manifest quota adds a per-namespace cap.
#[tokio::test]
async fn reservation_namespace_metering_spec_14_5() {
    let h = H::start().await;
    let (a, s, _) = owner_setup(&h).await;
    h.srv.set_account_quota(a.id, 1_000).await;
    let ns = "org.example.music";
    h.srv
        .set_namespace_policy(
            ns,
            &json!({
                "namespace": ns, "name": "Music", "metering": "none", "quota": "2KiB",
                "grant": {"expires": "2999-12-31", "sig": "auto"}
            })
            .to_string(),
        )
        .await;
    let space = seed_space(&h, &a, ns).await;
    // Above the 1,000-byte account quota but within the 2 KiB namespace cap.
    let rid = reserve(&h, &s, &space, 1_500).await;
    reserve_raw(&h, &s, &space, 600)
        .await
        .expect(403, "quota_exceeded");
    let (ct, _) = chunk(1, 1_500);
    put_raw(&h, &s, &space, &rid, upload_body(&[&ct]))
        .await
        .ok();
    let u = me_usage(&h, &s).await;
    assert_eq!(u["account"]["used"], 0, "unmetered bytes do not count");
    let row = u["namespaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["namespace"] == ns)
        .unwrap()
        .clone();
    assert_eq!(row["used"], 1_500);
    assert_eq!(row["quota"], 2_048);
    assert_eq!(row["metering"], "none");
    // Without a grant the namespace is metered (spec 14.5 MUST).
    let ns2 = "org.example.nogrant";
    h.srv
        .set_namespace_policy(
            ns2,
            &json!({"namespace": ns2, "name": "X", "metering": "none", "quota": "1MiB"})
                .to_string(),
        )
        .await;
    let sp2 = seed_space(&h, &a, ns2).await;
    reserve_raw(&h, &s, &sp2, 1_001)
        .await
        .expect(403, "quota_exceeded");
}

/// S-9.5.1: a plan's `namespace_quota` overrides the manifest and caps reservations.
#[tokio::test]
async fn reservation_plan_namespace_quota() {
    let mut cfg = Config::default();
    cfg.plans.plan = vec![PlanConfig {
        name: "standard".into(),
        quota: "1GiB".into(),
        retention: None,
        namespace_quota: [(NS.to_string(), "1KiB".to_string())].into_iter().collect(),
    }];
    let h = H::start_with(TestOptions {
        config: Some(cfg),
        ..Default::default()
    })
    .await;
    let (_, s, space) = owner_setup(&h).await;
    reserve(&h, &s, &space, 1_000).await;
    reserve_raw(&h, &s, &space, 25)
        .await
        .expect(403, "quota_exceeded");
}

// ---------------------------------------------------------------------------------------
// Uploads (S-10.6.3)
// ---------------------------------------------------------------------------------------

/// spec 10.1 / 11.2 step 5: uploaded chunks are staged; usage grows by new chunks only;
/// re-sending a staged chunk is harmless.
#[tokio::test]
async fn upload_and_usage_spec_11_2_step_5() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let (c1, i1) = chunk(1, 70_000);
    let (c2, i2) = chunk(2, 300);
    let v = upload(&h, &s, &space, &[&c1, &c2]).await;
    assert_eq!(v["staged"], json!([hex::encode(i1), hex::encode(i2)]));
    assert!(v.get("failed").is_none());
    assert_eq!(used(&h, &s).await, 70_300);
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 0);
    assert_eq!(h.srv.blob_count().await, 2);
    // Re-send: staged again, no new usage.
    let v = upload(&h, &s, &space, &[&c2]).await;
    assert_eq!(v["staged"], json!([hex::encode(i2)]));
    assert_eq!(used(&h, &s).await, 70_300);
    // The writer's bytes (S-10.4.3).
    let su = h
        .sget(&s, &format!("/v1/spaces/{}/usage", sp(&space)))
        .await
        .ok();
    assert_eq!(
        su["writers"],
        json!([{"account_id": a.hex(), "bytes": 70_300, "limit": null}])
    );
    // The bytes are stored as uploaded.
    let st = h.srv.server().state().clone();
    let got = st
        .blobs
        .get_range(fsync_server::BlobKey(i1), 0, 70_000)
        .await
        .unwrap();
    assert_eq!(&got[..], &c1[..]);
}

/// Successful writes past a failed write must not be published or leak files.
/// A duplicate can straddle the failure and must leave the staged copy intact.
#[tokio::test]
async fn batched_upload_retains_only_the_successful_prefix() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let (first, a) = chunk(1, 100);
    let (bad, b) = chunk(2, 200);
    let (last, c) = chunk(3, 300);
    // A preexisting file with a mismatched length causes a storage error.
    let blobs = &h.srv.server().state().blobs;
    let key = fsync_server::BlobKey;
    blobs
        .put(key(b), bytes::Bytes::from_static(b"old"))
        .await
        .unwrap();
    let reply = upload(&h, &s, &space, &[&first, &bad, &first, &last]).await;
    assert_eq!(reply["staged"], json!([hex::encode(a)]));
    assert_eq!(reply["failed"]["chunk_id"], hex::encode(b));
    assert_eq!(used(&h, &s).await, 100);
    assert_eq!(me_usage(&h, &s).await["account"]["reserved"], 0);
    assert_eq!(blobs.len(key(a)).await.unwrap(), Some(100));
    assert_eq!(blobs.len(key(b)).await.unwrap(), Some(3));
    assert_eq!(blobs.len(key(c)).await.unwrap(), None);

    // Both failed entries remain discoverable even after a failed put
    // or an immediate cleanup. The staged prefix is no longer queued.
    let pending = |id| {
        r(&h, move |tx| {
            Ok(tables::blob_delete::T.exists(tx, &tables::blob_delete::key(&id))?)
        })
    };
    assert!(!pending(a).await);
    assert!(pending(b).await);
    assert!(pending(c).await);
    blobs.delete(key(b)).await.unwrap();
    let retry = upload(&h, &s, &space, &[&first, &bad, &first, &last]).await;
    assert!(retry.get("failed").is_none());
    assert_eq!(used(&h, &s).await, 600);
    assert_eq!(h.srv.blob_count().await, 3);
    assert!(!pending(b).await);
    assert!(!pending(c).await);
    assert_eq!(
        fsync_server::workers::storage::run_blob_deletes(h.srv.server().state())
            .await
            .unwrap(),
        0
    );
    assert_eq!(blobs.len(key(c)).await.unwrap(), Some(300));
}

/// spec 5.2 / 10.1: the server recomputes every chunk id; a mismatch is `bad_chunk_id`
/// (as the status when nothing was staged, as `failed` after a staged prefix).
#[tokio::test]
async fn upload_bad_chunk_id_spec_10_1() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let (good, gi) = chunk(1, 100);
    let mut bad = upload_body(&[&chunk(2, 100).0]);
    let n = bad.len();
    bad[n - 1] ^= 0xFF; // tamper with the ciphertext
    let rid = reserve(&h, &s, &space, 1000).await;
    put_raw(&h, &s, &space, &rid, bad.clone())
        .await
        .expect(422, "bad_chunk_id");
    assert_eq!(h.srv.blob_count().await, 0);
    let rid = reserve(&h, &s, &space, 1000).await;
    let mut body = upload_body(&[&good]);
    body.extend(&bad);
    body.extend(upload_body(&[&chunk(3, 10).0]));
    let v = put_raw(&h, &s, &space, &rid, body).await.ok();
    assert_eq!(v["staged"], json!([hex::encode(gi)]));
    assert_eq!(v["failed"]["code"], "bad_chunk_id");
    assert_eq!(v["failed"]["chunk_id"], hex::encode(chunk(2, 100).1));
    assert_eq!(h.srv.blob_count().await, 1);
}

/// spec 11.2 step 4: "The edge MUST reject any upload whose length exceeds its
/// reservation" (`reservation_exceeded`); a chunk over `max_chunk_bytes` is
/// `invalid_request`.
#[tokio::test]
async fn upload_limits_spec_11_2_step_4() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let (c, _) = chunk(1, 600);
    let rid = reserve(&h, &s, &space, 599).await;
    put_raw(&h, &s, &space, &rid, upload_body(&[&c]))
        .await
        .expect(413, "reservation_exceeded");
    // A finished upload releases the unused rest (API Storage): a second PUT on the
    // same reservation is over it (300 consumed of 500, then shrunk to 300).
    let rid = reserve(&h, &s, &space, 500).await;
    let (a1, _) = chunk(2, 300);
    let (a2, _) = chunk(3, 300);
    put_raw(&h, &s, &space, &rid, upload_body(&[&a1]))
        .await
        .ok();
    put_raw(&h, &s, &space, &rid, upload_body(&[&a2]))
        .await
        .expect(413, "reservation_exceeded");
    let (big, _) = chunk(4, 4_326_435);
    let rid = reserve(&h, &s, &space, 5 << 20).await;
    put_raw(&h, &s, &space, &rid, upload_body(&[&big]))
        .await
        .expect(400, "invalid_request");
}

/// S-10.6.3 steps 1 and 4 (SI-15): the reservation must belong to the space and caller;
/// a body that does not match the request MAC stages nothing (`unauthorized`); the
/// content type must be `application/cbor-seq`.
#[tokio::test]
async fn upload_auth_and_framing() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let (c, _) = chunk(1, 100);
    let rid = reserve(&h, &s, &space, 1000).await;
    let target = format!("/v1/spaces/{}/chunks?reservation={rid}", sp(&space));
    // MAC over one body, another body sent.
    let mac_body = upload_body(&[&chunk(9, 100).0]);
    let mac = s.key.request_mac(
        "PUT",
        &target,
        &fsync_crypto::session::body_hash(&mac_body),
        h.ts(),
    );
    let r = h
        .send(
            h.http
                .put(h.url(&target))
                .header("authorization", format!("FSync {}", s.token))
                .header("fsync-timestamp", h.ts().to_string())
                .header("fsync-mac", fsync_proto::json::b64_encode(&mac))
                .header("content-type", "application/cbor-seq")
                .body(upload_body(&[&c])),
        )
        .await;
    r.expect(401, "unauthorized");
    assert_eq!(h.srv.blob_count().await, 0);
    // Wrong content type, missing or foreign reservation.
    h.sreq(
        &s,
        Method::PUT,
        &target,
        upload_body(&[&c]),
        Some("application/cbor"),
    )
    .await
    .expect(400, "invalid_request");
    h.sreq(
        &s,
        Method::PUT,
        &format!("/v1/spaces/{}/chunks", sp(&space)),
        upload_body(&[&c]),
        Some("application/cbor-seq"),
    )
    .await
    .expect(400, "invalid_request");
    let other = h.create_person("o@example.com").await;
    let os = h.session(&other).await;
    let ospace = seed_space(&h, &other, NS).await;
    let orid = reserve(&h, &os, &ospace, 1000).await;
    put_raw(&h, &s, &space, &orid, upload_body(&[&c]))
        .await
        .expect(400, "invalid_request");
    put_raw(&h, &s, &space, "r_doesnotexist", upload_body(&[&c]))
        .await
        .expect(400, "invalid_request");
    // Truncated item.
    let mut body = upload_body(&[&c]);
    body.truncate(body.len() - 3);
    put_raw(&h, &s, &space, &rid, body)
        .await
        .expect(400, "invalid_request");
    // Nothing reached the blob store and the spool directory is clean.
    assert_eq!(h.srv.blob_count().await, 0);
    let tmp = h.srv.data_dir.path().join("tmp");
    assert_eq!(std::fs::read_dir(tmp).unwrap().count(), 0);
}

/// spec 11.2 step 2: a reservation expires after 24 hours and cannot be used then.
#[tokio::test]
async fn upload_with_expired_reservation_spec_11_2() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let rid = reserve(&h, &s, &space, 1000).await;
    h.advance_secs(86_400);
    let s = h.session(&a).await;
    put_raw(&h, &s, &space, &rid, upload_body(&[&chunk(1, 10).0]))
        .await
        .expect(400, "invalid_request");
}

// ---------------------------------------------------------------------------------------
// Have (S-10.6.2)
// ---------------------------------------------------------------------------------------

/// spec 10.1 / 11.3: the answer covers only chunks reachable from the asking space, in
/// request order, deduplicated.
#[tokio::test]
async fn have_is_scoped_to_the_space_spec_10_1() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let other = seed_space(&h, &a, NS).await;
    let (c1, i1) = chunk(1, 100);
    let (c2, i2) = chunk(2, 100);
    upload(&h, &s, &space, &[&c1, &c2]).await;
    let ask = |sp_: [u8; 16], ids: Vec<[u8; 32]>| {
        let h = &h;
        let s = &s;
        async move {
            h.sjson(
                s,
                Method::POST,
                &format!("/v1/spaces/{}/chunks/have", sp(&sp_)),
                &json!({"chunk_ids": ids.iter().map(hex::encode).collect::<Vec<_>>()}),
            )
            .await
        }
    };
    let v = ask(space, vec![i2, [7; 32], i1, i2]).await.ok();
    assert_eq!(v["have"], json!([hex::encode(i2), hex::encode(i1)]));
    let v = ask(other, vec![i1, i2]).await.ok();
    assert_eq!(v["have"], json!([]), "not reachable from the other space");
    let many: Vec<[u8; 32]> = (0..5001u32)
        .map(|i| {
            let mut x = [0u8; 32];
            x[..4].copy_from_slice(&i.to_be_bytes());
            x
        })
        .collect();
    ask(space, many).await.expect(400, "invalid_request");
    let r = h
        .sjson(
            &s,
            Method::POST,
            &format!("/v1/spaces/{}/chunks/have", sp(&space)),
            &json!({"chunk_ids": ["ABCD"]}),
        )
        .await;
    r.expect(400, "invalid_request");
}

// ---------------------------------------------------------------------------------------
// Edges (S-10.6.4) and reads (S-10.6.5)
// ---------------------------------------------------------------------------------------

/// spec 10.4 steps 1-2 over HTTP: `missing_chunk`, out-of-order slices, `edges_hash`.
#[tokio::test]
async fn edges_over_http_spec_10_4() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let (c1, i1) = chunk(1, 100);
    let (m, mi) = chunk(2, 200);
    upload(&h, &s, &space, &[&c1, &m]).await;
    edges_raw(
        &h,
        &s,
        &space,
        &mi,
        0,
        &[i1, [3; 32]],
        true,
        Some(edges_hash(&[i1, [3; 32]])),
    )
    .await
    .expect(422, "missing_chunk");
    edges_raw(&h, &s, &space, &mi, 1, &[i1], true, None)
        .await
        .expect(400, "invalid_request");
    edges_raw(&h, &s, &space, &mi, 0, &[i1], true, Some(edges_hash(&[mi])))
        .await
        .expect(400, "invalid_request");
    // After the rollback ran, registration succeeds.
    h.srv.run_maintenance_once().await;
    register(&h, &s, &space, &mi, &[i1]).await;
    // Slice limits.
    let ids: Vec<[u8; 32]> = vec![i1; 5001];
    edges_raw(&h, &s, &space, &mi, 0, &ids, false, Some(edges_hash(&ids)))
        .await
        .expect(400, "invalid_request");
    // A reader cannot register edges.
    let rd = h.create_person("r@example.com").await;
    let rs = h.session(&rd).await;
    add_member(&h, space, &rd, "reader", None).await;
    edges_raw(
        &h,
        &rs,
        &space,
        &mi,
        0,
        &[i1],
        true,
        Some(edges_hash(&[i1])),
    )
    .await
    .expect(403, "not_writer");
}

/// spec 10.3 step 2 (S-9.4.7): reads need a retained reference to the manifest in the
/// space and an edge to each chunk; segment ranges select 64 KiB segments (SI-26).
#[tokio::test]
async fn read_authorization_and_ranges_spec_10_3() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let (c1, i1) = chunk(1, 200_770);
    let (c2, i2) = chunk(2, 50);
    let (m, mi) = chunk(3, 400);
    let (stray, si) = chunk(4, 10);
    upload(&h, &s, &space, &[&c1, &c2, &m, &stray]).await;
    register(&h, &s, &space, &mi, &[i1, i2]).await;
    let counts = || {
        h.srv
            .server()
            .state()
            .stages
            .activity()
            .map(|s| s.operations)
    };
    let before = counts();
    let req = json!({"manifest_id": hex::encode(mi), "chunks": [{"chunk_id": hex::encode(i2)}]});
    read_raw(&h, &s, &space, &req)
        .await
        .expect(404, "not_found");
    let denied = counts();
    assert_eq!(
        denied,
        [before[0] + 1, before[1] + 1, before[2] + 1, before[3]]
    );
    make_live(&h, a.id, space, mi).await;
    let r = read_raw(&h, &s, &space, &req).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/cbor-seq")
    );
    assert_eq!(decode_reads(&r.body), vec![(i2, c2.clone())]);
    let success = counts();
    assert_eq!(success[2], denied[2] + 1);
    assert_eq!(success[3], denied[3] + 1);
    // The manifest's own chunk, whole and in request order, plus segment ranges.
    let req = json!({"manifest_id": hex::encode(mi), "chunks": [
        {"chunk_id": hex::encode(mi)},
        {"chunk_id": hex::encode(i1), "first_segment": 1, "last_segment": 2},
        {"chunk_id": hex::encode(i1), "first_segment": 3},
        {"chunk_id": hex::encode(i1), "last_segment": 0},
    ]});
    let r = read_raw(&h, &s, &space, &req).await;
    assert_eq!(r.header("content-length"), Some(r.body.len().to_string()));
    let got = decode_reads(&r.ok_bytes());
    let rg = |f, l| {
        let r = segment_byte_range(200_770, f, l).unwrap();
        c1[r.start as usize..r.end as usize].to_vec()
    };
    assert_eq!(
        got,
        vec![
            (mi, m.clone()),
            (i1, rg(Some(1), Some(2))),
            (i1, rg(Some(3), None)),
            (i1, rg(None, Some(0))),
        ]
    );
    assert_eq!(got[1].1.len(), 196_658 - 65_554);
    // Out-of-range segments; no edge to the chunk; limits.
    let bad = json!({"manifest_id": hex::encode(mi), "chunks": [{"chunk_id": hex::encode(i1), "first_segment": 4}]});
    read_raw(&h, &s, &space, &bad)
        .await
        .expect(400, "invalid_request");
    let noedge = json!({"manifest_id": hex::encode(mi), "chunks": [{"chunk_id": hex::encode(si)}]});
    read_raw(&h, &s, &space, &noedge)
        .await
        .expect(404, "not_found");
    let empty = json!({"manifest_id": hex::encode(mi), "chunks": []});
    read_raw(&h, &s, &space, &empty)
        .await
        .expect(400, "invalid_request");
    let via: Vec<String> = (0..65).map(|_| hex::encode(mi)).collect();
    let toolong = json!({"manifest_id": hex::encode(mi), "via": via, "chunks": [{"chunk_id": hex::encode(i2)}]});
    read_raw(&h, &s, &space, &toolong)
        .await
        .expect(400, "invalid_request");
    // spec 7.9 / S-9.4.7 step 1: non-members cannot read.
    let x = h.create_person("x@example.com").await;
    let xs = h.session(&x).await;
    read_raw(&h, &xs, &space, &req)
        .await
        .expect(403, "not_member");
    // spec 11.4 "reads MUST continue to work" when over quota.
    h.srv.set_account_quota(a.id, 1).await;
    read_raw(&h, &s, &space, &req).await.ok_bytes();
}

/// S-9.4.7 (prolly-tree.md PT-4.3): a page read names its parent page as `manifest_id`;
/// the server finds the reference by searching upward, or through `via`.
#[tokio::test]
async fn read_nested_manifests() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let (leaf, li) = chunk(1, 30);
    let (page, pi) = chunk(2, 40);
    let (root, ri) = chunk(3, 50);
    upload(&h, &s, &space, &[&leaf, &page, &root]).await;
    register(&h, &s, &space, &pi, &[li]).await;
    register(&h, &s, &space, &ri, &[pi]).await;
    make_live(&h, a.id, space, ri).await;
    let req = json!({"manifest_id": hex::encode(pi), "chunks": [{"chunk_id": hex::encode(li)}]});
    assert_eq!(
        decode_reads(&read_raw(&h, &s, &space, &req).await.ok_bytes()),
        vec![(li, leaf.clone())]
    );
    // Even a one-item group cannot trigger an upward graph search.
    let group = json!({"reads":[{"manifest_id":hex::encode(pi),"chunk_id":hex::encode(li)}]});
    let url = format!("/v1/spaces/{}/chunks/read-batch", hex::encode(space));
    h.sjson(&s, Method::POST, &url, &group)
        .await
        .expect(404, "not_found");
    let req = json!({"manifest_id": hex::encode(pi), "via": [hex::encode(ri)],
        "chunks": [{"chunk_id": hex::encode(li)}, {"chunk_id": hex::encode(pi)}]});
    assert_eq!(
        decode_reads(&read_raw(&h, &s, &space, &req).await.ok_bytes()).len(),
        2
    );
    // Another space of the same owner holds no reference.
    let other = seed_space(&h, &a, NS).await;
    read_raw(&h, &s, &other, &req)
        .await
        .expect(404, "not_found");
}

/// S-10.4.2: a device without the primary key sees only namespaces of its spaces; the
/// owner sees one row per namespace with usage or a space.
#[tokio::test]
async fn me_usage_rows() {
    let h = H::start().await;
    let (_, s, space) = owner_setup(&h).await;
    let (c, _) = chunk(1, 1234);
    upload(&h, &s, &space, &[&c]).await;
    let u = me_usage(&h, &s).await;
    assert_eq!(u["account"]["used"], 1234);
    assert_eq!(u["account"]["plan"], "standard");
    assert_eq!(u["account"]["quota"], 100u64 << 30);
    assert_eq!(
        u["namespaces"],
        json!([{"namespace": NS, "used": 1234, "quota": null, "metering": "account"}])
    );
    // Space usage needs admin.
    let wr = h.create_person("w@example.com").await;
    let ws = h.session(&wr).await;
    add_member(&h, space, &wr, "writer", Some(5000)).await;
    h.sget(&ws, &format!("/v1/spaces/{}/usage", sp(&space)))
        .await
        .expect(403, "not_admin");
    let (c2, _) = chunk(2, 10);
    upload(&h, &ws, &space, &[&c2]).await;
    let su = h
        .sget(&s, &format!("/v1/spaces/{}/usage", sp(&space)))
        .await
        .ok();
    let rows = su["writers"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let wrow = rows.iter().find(|r| r["account_id"] == wr.hex()).unwrap();
    assert_eq!(
        (wrow["bytes"].as_u64(), wrow["limit"].as_u64()),
        (Some(10), Some(5000))
    );
    // The collaborator's bytes count against the owner (spec 11.3).
    assert_eq!(used(&h, &s).await, 1244);
}

trait OkBytes {
    fn ok_bytes(&self) -> Vec<u8>;
}

impl OkBytes for common::R {
    #[track_caller]
    fn ok_bytes(&self) -> Vec<u8> {
        assert_eq!(
            self.status,
            200,
            "body: {}",
            String::from_utf8_lossy(&self.body)
        );
        self.body.clone()
    }
}

/// S-7.4 / S-9.4.7: a share link reads chunks of its own space (Read only); it cannot
/// call writer calls, and another space is `not_found`.
#[tokio::test]
async fn link_reads_spec_10_3() {
    let h = H::start().await;
    let (a, s, space) = owner_setup(&h).await;
    let (c, ci) = chunk(1, 80);
    let (m, mi) = chunk(2, 40);
    upload(&h, &s, &space, &[&c, &m]).await;
    register(&h, &s, &space, &mi, &[ci]).await;
    make_live(&h, a.id, space, mi).await;
    let bearer = [0x5Au8; 32];
    let th = fsync_crypto::link::bearer_hash(&bearer);
    let link_id = [0x1Du8; 32];
    w(&h, move |tx| {
        tables::link_token::T.put(
            tx,
            &tables::link_token::key(&th),
            &tables::LinkTokenRow {
                space_id: space,
                link_id,
            },
        )?;
        tables::member::T.put(
            tx,
            &tables::member::key(&space, &link_id),
            &tables::MemberRow {
                kind: "link".into(),
                role: "reader".into(),
                checkpointer: false,
                key_id: None,
                inherited: false,
                expiry_ms: None,
                writer_limit: None,
                added_n: 3,
            },
        )?;
        Ok(())
    })
    .await;
    let auth = format!("FSync-Link {}", fsync_proto::json::b64_encode(&bearer));
    let body = json!({"manifest_id": hex::encode(mi), "chunks": [{"chunk_id": hex::encode(ci)}]});
    let r = h
        .send(
            h.http
                .post(h.url(&format!("/v1/spaces/{}/chunks/read", sp(&space))))
                .header("authorization", &auth)
                .json(&body),
        )
        .await;
    assert_eq!(decode_reads(&r.ok_bytes()), vec![(ci, c.clone())]);
    let other = seed_space(&h, &a, NS).await;
    h.send(
        h.http
            .post(h.url(&format!("/v1/spaces/{}/chunks/read", sp(&other))))
            .header("authorization", &auth)
            .json(&body),
    )
    .await
    .expect(404, "not_found");
    h.send(
        h.http
            .post(h.url(&format!("/v1/spaces/{}/reservations", sp(&space))))
            .header("authorization", &auth)
            .json(&json!({"bytes": 1})),
    )
    .await
    .expect(401, "unauthorized");
}

#[tokio::test]
async fn grouped_reads_authorize_every_pair_before_opening_any_objects() {
    use fsync_proto::api::READ_BATCH;
    let h = H::start().await;
    let (owner, s, space) = owner_setup(&h).await;
    let (a, ma) = chunk(7, 100);
    let (b, mb) = chunk(8, 600);
    let (data, id) = chunk(9, 512 * 1024);
    upload(&h, &s, &space, &[&a, &b, &data]).await;
    register(&h, &s, &space, &ma, &[id]).await;
    register(&h, &s, &space, &mb, &[]).await;
    make_live(&h, owner.id, space, ma).await;
    let url = format!("/v1/spaces/{}/chunks/read-batch", sp(&space));
    let pair =
        |m: [u8; 32], c: [u8; 32]| json!({"manifest_id":hex::encode(m),"chunk_id":hex::encode(c)});
    let request = json!({"reads":[pair(ma,id),pair(mb,mb),pair(ma,ma),pair(ma,id)]});
    let counts = || {
        h.srv
            .server()
            .state()
            .stages
            .activity()
            .map(|s| s.operations)
    };
    let initial = counts();
    h.sjson(&s, Method::POST, &url, &request)
        .await
        .expect(404, "not_found");
    make_live(&h, owner.id, space, mb).await;
    // The data chunk belongs to ma only. A second readable manifest
    // cannot borrow authorization from any other item in the request.
    h.sjson(
        &s,
        Method::POST,
        &url,
        &json!({"reads":[pair(ma,id),pair(mb,id)]}),
    )
    .await
    .expect(404, "not_found");
    let unknown = h.create_person("viewer@example.com").await;
    let viewer = h.session(&unknown).await;
    h.sjson(&viewer, Method::POST, &url, &request)
        .await
        .expect(403, "not_member");
    for reads in [vec![], vec![pair(ma, ma); usize::from(READ_BATCH) + 1]] {
        h.sjson(&s, Method::POST, &url, &json!({"reads":reads}))
            .await
            .expect(400, "invalid_request");
    }
    let mut segment = pair(ma, id);
    segment["first_segment"] = json!(0);
    h.sjson(&s, Method::POST, &url, &json!({"reads":[segment]}))
        .await
        .expect(400, "invalid_request");
    // Repeated chunks contribute their full size to the response bound.
    h.sjson(
        &s,
        Method::POST,
        &url,
        &json!({"reads":vec![pair(ma,id);17]}),
    )
    .await
    .expect(413, "batch_too_large");
    let denied = counts();
    assert_eq!(denied[3], initial[3]);
    let result = h.sjson(&s, Method::POST, &url, &request).await;
    assert_eq!(
        result.header("content-type").as_deref(),
        Some("application/cbor-seq")
    );
    assert_eq!(
        result.header("content-length"),
        Some(result.body.len().to_string())
    );
    assert_eq!(
        decode_reads(&result.ok_bytes()),
        [(id, data.clone()), (mb, b), (ma, a), (id, data)]
    );
    assert_eq!(counts()[2], denied[2] + 1);
    assert_eq!(counts()[3], denied[3] + 4);
}
