//! Accounts, chains, enrollments, master blob and reset (API Accounts; server.md S-9.10,
//! S-10.3).

mod common;

use common::*;
use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::sig::SigKeyPair;
use fsync_proto::chain::{ChainEntry, Signer};
use fsync_proto::codec::Encode;
use fsync_proto::ids::{self, DeviceId};
use fsync_proto::json::b64_encode;
use fsync_server::run_read;
use fsync_server::store::tables;
use reqwest::Method;
use serde_json::json;

/// spec 14.2 Binding / server.md S-10.3.1: one identity ↔ one account; idempotent
/// re-send; a second account for a bound identity is `invalid_request` with the bound
/// `account_id` (SI-47).
#[tokio::test]
async fn create_person_binding_and_idempotency() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    // Same entry again with the same identity: idempotent.
    let r = h
        .post_json(
            "/v1/accounts",
            &json!({"id_token": h.srv.issue_id_token("a@x.org"),
                    "entry": b64_encode(&a.entry0), "master_blob": b64_encode(b"m")}),
        )
        .await;
    assert_eq!(r.ok()["account_id"], a.hex());
    // Another account for the same identity.
    let dev = Dev::new();
    let e0 = entry0(
        &dev,
        &KemKeyPair::generate().unwrap(),
        Some(&SigKeyPair::generate().unwrap()),
        None,
    );
    let r = h
        .post_json(
            "/v1/accounts",
            &json!({"id_token": h.srv.issue_id_token("A@X.org".to_lowercase().as_str()),
                    "entry": b64_encode(&e0), "master_blob": b64_encode(b"m")}),
        )
        .await;
    r.expect(400, "invalid_request");
    assert_eq!(r.json()["account_id"], a.hex());
    // The same entry 0 under another identity: the account exists.
    let r = h
        .post_json(
            "/v1/accounts",
            &json!({"id_token": h.srv.issue_id_token("b@x.org"),
                    "entry": b64_encode(&a.entry0), "master_blob": b64_encode(b"m")}),
        )
        .await;
    r.expect(400, "invalid_request");
}

/// server.md S-10.3.1: malformed / non-create / tampered entries, machine owner on a
/// person, master blob size 1..=16,384, missing or bad ID token.
#[tokio::test]
async fn create_person_rejections() {
    let h = H::start().await;
    let post = |entry: Vec<u8>, blob: Vec<u8>, tok: String| {
        let h = &h;
        async move {
            h.post_json(
                "/v1/accounts",
                &json!({"id_token": tok, "entry": b64_encode(&entry), "master_blob": b64_encode(&blob)}),
            )
            .await
        }
    };
    let tok = || h.srv.issue_id_token("p@x.org");
    let dev = Dev::new();
    let primary = KemKeyPair::generate().unwrap();
    let master = SigKeyPair::generate().unwrap();
    let e0 = entry0(&dev, &primary, Some(&master), None);
    post(e0.clone(), vec![], tok())
        .await
        .expect(400, "invalid_request");
    post(e0.clone(), vec![0; 16_385], tok())
        .await
        .expect(400, "invalid_request");
    post(e0[..e0.len() - 1].to_vec(), b"m".to_vec(), tok())
        .await
        .expect(400, "invalid_request");
    let mut trailing = e0.clone();
    trailing.push(0);
    post(trailing, b"m".to_vec(), tok())
        .await
        .expect(400, "invalid_request");
    // Tampered signature.
    let mut e: ChainEntry = fsync_proto::from_slice(&e0).unwrap();
    e.sig.0[10] ^= 1;
    post(e.to_cbor(), b"m".to_vec(), tok())
        .await
        .expect(400, "invalid_request");
    // Signed by another key.
    let mut e: ChainEntry = fsync_proto::from_slice(&e0).unwrap();
    e.sign(&SigKeyPair::generate().unwrap()).unwrap();
    post(e.to_cbor(), b"m".to_vec(), tok())
        .await
        .expect(400, "invalid_request");
    // A machine genesis is not a person account.
    let me0 = entry0(&dev, &primary, None, Some([5; 32]));
    post(me0, b"m".to_vec(), tok())
        .await
        .expect(400, "invalid_request");
    // Missing/garbage token.
    post(e0.clone(), b"m".to_vec(), "x.y.z".into())
        .await
        .expect(401, "unauthorized");
    let r = h
        .post_json(
            "/v1/accounts",
            &json!({"entry": b64_encode(&e0), "master_blob": b64_encode(b"m")}),
        )
        .await;
    r.expect(400, "invalid_request");
    // Finally the good one works.
    post(e0, b"m".to_vec(), tok()).await.ok();
}

/// server.md S-10.3.3: chain reads (Session any account; ID token own account; Public
/// unauthorized), `after`, `not_found`.
#[tokio::test]
async fn chain_get_rules() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let b = h.create_person("b@x.org").await;
    let sa = h.session(&a).await;
    let add = a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    let add_bytes = add.clone();
    h.append(&sa, &mut a, add).await.ok();
    let path = format!("/v1/accounts/{}/chain", a.hex());
    let r = h.sget(&sa, &path).await;
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/cbor-seq")
    );
    assert_eq!(r.body, [a.entry0.clone(), add_bytes.clone()].concat());
    let r = h.sget(&sa, &format!("{path}?after=0")).await;
    assert_eq!(r.body, add_bytes);
    let r = h.sget(&sa, &format!("{path}?after=1")).await;
    assert!(r.body.is_empty() && r.status == 200);
    h.sget(&sa, &format!("{path}?after=x"))
        .await
        .expect(400, "invalid_request");
    // Any session may read any chain.
    let r = h
        .sget(&sa, &format!("/v1/accounts/{}/chain", b.hex()))
        .await;
    assert_eq!(r.body, b.entry0);
    h.sget(&sa, &format!("/v1/accounts/{}/chain", "ab".repeat(32)))
        .await
        .expect(404, "not_found");
    h.sget(&sa, "/v1/accounts/XYZ/chain")
        .await
        .expect(400, "invalid_request");
    // ID token: own account only (SI-47).
    let tok = h.srv.issue_id_token("a@x.org");
    let r = h
        .send(h.http.get(h.url(&path)).header("fsync-id-token", &tok))
        .await;
    assert_eq!(r.status, 200);
    let r = h
        .send(
            h.http
                .get(h.url(&format!("/v1/accounts/{}/chain", b.hex())))
                .header("fsync-id-token", &tok),
        )
        .await;
    r.expect(401, "unauthorized");
    h.get(&path).await.expect(401, "unauthorized");
}

/// server.md S-9.10.1: append with a session: position check (`chain_conflict`),
/// byte-identical re-send is idempotent, signer authority (`unauthorized`), another
/// account's chain (`unauthorized`), content type and canonical decoding.
#[tokio::test]
async fn chain_append_rules() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let b = h.create_person("b@x.org").await;
    let sa = h.session(&a).await;
    let sb = h.session(&b).await;
    let path = format!("/v1/accounts/{}/chain", a.hex());
    let e1 = a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    let r = h.append(&sa, &mut a, e1.clone()).await;
    let v = r.ok();
    assert_eq!(v["n"], 1);
    assert_eq!(v["hash"], hex::encode(ids::chain_entry_hash(&e1).0));
    // Idempotent re-send.
    let v2 = h.scbor(&sa, &path, e1.clone()).await.ok();
    assert_eq!(v2, v);
    // Stale prev / n: a different entry at n = 1.
    let mut stale = a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    let mut e: ChainEntry = fsync_proto::from_slice(&stale).unwrap();
    e.n = 1;
    e.prev = fsync_proto::ids::Hash32(ids::chain_entry_hash(&a.entry0).0);
    e.sign(&a.dev.sig).unwrap();
    stale = e.to_cbor();
    h.scbor(&sa, &path, stale)
        .await
        .expect(409, "chain_conflict");
    // Future n.
    let mut e: ChainEntry = fsync_proto::from_slice(&a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    ))
    .unwrap();
    e.n = 5;
    e.sign(&a.dev.sig).unwrap();
    h.scbor(&sa, &path, e.to_cbor())
        .await
        .expect(409, "chain_conflict");
    // Signer not in the chain.
    let stranger = Dev::new();
    let bad = a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(stranger.id)),
        &stranger.sig,
    );
    h.scbor(&sa, &path, bad).await.expect(401, "unauthorized");
    // Tampered signature.
    let mut e: ChainEntry = fsync_proto::from_slice(&a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    ))
    .unwrap();
    e.sig.0[5] ^= 0x40;
    h.scbor(&sa, &path, e.to_cbor())
        .await
        .expect(401, "unauthorized");
    // Another account's session.
    let ok = a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.scbor(&sb, &path, ok.clone())
        .await
        .expect(401, "unauthorized");
    // Wrong content type; non-canonical (trailing byte); empty.
    h.sreq(
        &sa,
        Method::POST,
        &path,
        ok.clone(),
        Some("application/json"),
    )
    .await
    .expect(400, "invalid_request");
    let mut trailing = ok.clone();
    trailing.push(0xf6);
    h.scbor(&sa, &path, trailing)
        .await
        .expect(400, "invalid_request");
    h.scbor(&sa, &path, vec![])
        .await
        .expect(400, "invalid_request");
    // Unknown account (S-10.3.4 `not_found`).
    h.scbor(
        &sa,
        &format!("/v1/accounts/{}/chain", "11".repeat(32)),
        ok.clone(),
    )
    .await
    .expect(404, "not_found");
    // Finally it appends.
    h.append(&sa, &mut a, ok).await.ok();
    assert_eq!(a.len, 3);
}

/// server.md S-9.10.1 step 2 / SI-39: with an ID token only a self-enrollment, its
/// immediately following add-key, and a master-signed recovery enrollment are accepted.
#[tokio::test]
async fn chain_append_with_id_token() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let tok = h.srv.issue_id_token("a@x.org");
    // Not allowed with an ID token: add-key by the existing device.
    let e = a.entry(
        add_key_body(&a.dev.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.chain_append_idtoken(&a.id, &tok, e)
        .await
        .expect(401, "unauthorized");
    // Self-enrollment.
    let d2 = Dev::new();
    let e = a.entry(enroll_body(&d2), Signer::Device(DeviceId(d2.id)), &d2.sig);
    // Another identity's token is refused.
    h.chain_append_idtoken(&a.id, &h.srv.issue_id_token("z@x.org"), e.clone())
        .await
        .expect(401, "unauthorized");
    h.chain_append_idtoken(&a.id, &tok, e.clone()).await.ok();
    a.accepted(&e);
    // Its add-key, signed by the new device, right after.
    let k = a.entry(
        add_key_body(&d2.id),
        Signer::Device(DeviceId(d2.id)),
        &d2.sig,
    );
    h.chain_append_idtoken(&a.id, &tok, k.clone()).await.ok();
    a.accepted(&k);
    // A second add-key is no longer "right after the self-enrollment".
    let k2 = a.entry(
        add_key_body(&d2.id),
        Signer::Device(DeviceId(d2.id)),
        &d2.sig,
    );
    h.chain_append_idtoken(&a.id, &tok, k2)
        .await
        .expect(401, "unauthorized");
    // Recovery: enroll-device signed by the master key (spec 4.6).
    let d3 = Dev::new();
    let master = a.master.as_ref().unwrap();
    let rec = a.entry(enroll_body(&d3), Signer::Master, master);
    h.chain_append_idtoken(&a.id, &tok, rec.clone()).await.ok();
    a.accepted(&rec);
    // The recovered device signed in with the ID token: it may open a session without
    // a new token (device_signin recorded).
    h.session_for(&a.id, &d3, None).await;
    // A self-enrollment with grants is not case (a).
    let d4 = Dev::new();
    let mut body = enroll_body(&d4);
    if let fsync_proto::chain::ChainBody::EnrollDevice(b) = &mut body {
        b.grants.push(fsync_proto::chain::KeyGrant {
            key_id: a.primary_key_id(),
            generation: 0,
            wrapped_private: fake_kem_wrap(),
        });
    }
    let e = a.entry(body, Signer::Device(DeviceId(d4.id)), &d4.sig);
    h.chain_append_idtoken(&a.id, &tok, e)
        .await
        .expect(401, "unauthorized");
}

/// server.md S-10.3.5-S-10.3.8: enrollment create/list/poll/decline; approval by the
/// matching enroll-device; 15-minute expiry (SI-23); primary-key holder for decline.
#[tokio::test]
async fn enrollments_lifecycle() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let sa = h.session(&a).await;
    let d2 = Dev::new();
    let req = |d: &Dev, ns: &str| {
        json!({
            "id_token": h.srv.issue_id_token("a@x.org"),
            "device_id": hex::encode(d.id),
            "dkem_public": b64_encode(d.kem.public_key().as_bytes()),
            "dsig_public": b64_encode(d.sig.public_key().as_bytes()),
            "client_id": "fsync-test", "namespace": ns, "requested_key": "own",
            "device_label": "Phone",
        })
    };
    let v = h
        .post_json("/v1/enrollments", &req(&d2, "org.x.app"))
        .await
        .ok();
    let eid = v["enrollment_id"].as_str().unwrap().to_string();
    assert!(eid.starts_with("e_"));
    let code = v["code"].as_str().unwrap();
    assert!(code.len() == 9 && code.as_bytes()[4] == b'-');
    assert_eq!(v["account_id"], a.hex());
    // Rejections.
    let mut bad = req(&d2, "Not.Valid");
    h.post_json("/v1/enrollments", &bad)
        .await
        .expect(400, "invalid_request");
    bad = req(&d2, "org.x.app");
    bad["device_id"] = json!(hex::encode([1u8; 16]));
    h.post_json("/v1/enrollments", &bad)
        .await
        .expect(400, "invalid_request");
    bad = req(&d2, "org.x.app");
    bad["dkem_public"] = json!(b64_encode(b"short"));
    h.post_json("/v1/enrollments", &bad)
        .await
        .expect(400, "invalid_request");
    h.post_json("/v1/enrollments", &req(&a.dev, "org.x.app"))
        .await
        .expect(400, "invalid_request");
    bad = req(&d2, "org.x.app");
    bad["requested_key"] = json!("everything");
    h.post_json("/v1/enrollments", &bad)
        .await
        .expect(400, "invalid_request");
    bad = req(&d2, "org.x.app");
    bad["id_token"] = json!(h.srv.issue_id_token("nobody@x.org"));
    h.post_json("/v1/enrollments", &bad)
        .await
        .expect(404, "not_found");
    // List (Session) and poll (ID token header).
    let list = h.sget(&sa, "/v1/enrollments").await.ok();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["status"], "pending");
    assert_eq!(list["items"][0]["device_label"], "Phone");
    assert_eq!(list["items"][0]["account_id"], a.hex());
    let poll = |id: &str, email: &str| {
        let h = &h;
        let url = h.url(&format!("/v1/enrollments/{id}"));
        let tok = h.srv.issue_id_token(email);
        async move { h.send(h.http.get(url).header("fsync-id-token", tok)).await }
    };
    assert_eq!(poll(&eid, "a@x.org").await.ok()["status"], "pending");
    poll(&eid, "b@x.org").await.expect(404, "not_found");
    h.send(h.http.get(h.url(&format!("/v1/enrollments/{eid}"))))
        .await
        .expect(401, "unauthorized");
    // Approval = the enroll-device entry for that device.
    let e = a.entry(
        enroll_body(&d2),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&sa, &mut a, e).await.ok();
    assert_eq!(poll(&eid, "a@x.org").await.ok()["status"], "approved");
    h.sdelete(&sa, &format!("/v1/enrollments/{eid}"))
        .await
        .expect(404, "not_found");
    // Decline another, idempotently; non-primary device may not decline.
    let d3 = Dev::new();
    let v = h
        .post_json("/v1/enrollments", &req(&d3, "org.x.app"))
        .await
        .ok();
    let eid3 = v["enrollment_id"].as_str().unwrap().to_string();
    let s2 = h
        .session_for(&a.id, &d2, Some(h.srv.issue_id_token("a@x.org")))
        .await;
    h.sdelete(&s2, &format!("/v1/enrollments/{eid3}"))
        .await
        .expect(401, "unauthorized");
    assert_eq!(
        h.sdelete(&sa, &format!("/v1/enrollments/{eid3}"))
            .await
            .status,
        204
    );
    assert_eq!(
        h.sdelete(&sa, &format!("/v1/enrollments/{eid3}"))
            .await
            .status,
        204
    );
    assert_eq!(poll(&eid3, "a@x.org").await.ok()["status"], "declined");
    h.sdelete(&sa, "/v1/enrollments/e_unknown")
        .await
        .expect(404, "not_found");
    // Expiry after 15 minutes: vanish from poll and list.
    let d4 = Dev::new();
    let v = h
        .post_json("/v1/enrollments", &req(&d4, "org.x.app"))
        .await
        .ok();
    let eid4 = v["enrollment_id"].as_str().unwrap().to_string();
    h.advance_secs(15 * 60);
    poll(&eid4, "a@x.org").await.expect(404, "not_found");
    let sa2 = h.session_for(&a.id, &a.dev, None).await;
    let list = h.sget(&sa2, "/v1/enrollments").await.ok();
    assert!(list["items"].as_array().unwrap().is_empty());
    // Housekeeping deletes it a day later.
    h.advance_secs(86_400);
    h.srv.run_maintenance_once().await;
    let n = run_read(h.srv.server().state().meta.clone(), move |tx| {
        Ok::<_, fsync_server::ApiError>(
            tables::enrollment::T.exists(tx, &tables::enrollment::key(&eid4))?,
        )
    })
    .await
    .unwrap();
    assert!(!n);
}

/// server.md S-7.6 / S-10.3.6: enrollment pages by `enrollment_id` with `limit`/`next`.
#[tokio::test]
async fn enrollment_pagination() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let sa = h.session(&a).await;
    for _ in 0..5 {
        let d = Dev::new();
        h.post_json(
            "/v1/enrollments",
            &json!({
                "id_token": h.srv.issue_id_token("a@x.org"), "device_id": hex::encode(d.id),
                "dkem_public": b64_encode(d.kem.public_key().as_bytes()),
                "dsig_public": b64_encode(d.sig.public_key().as_bytes()),
                "client_id": "fsync-test", "namespace": "org.x.app", "requested_key": "primary",
            }),
        )
        .await
        .ok();
    }
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let q = match &after {
            Some(a) => format!("/v1/enrollments?limit=2&after={a}"),
            None => "/v1/enrollments?limit=2".into(),
        };
        let p = h.sget(&sa, &q).await.ok();
        for it in p["items"].as_array().unwrap() {
            seen.push(it["enrollment_id"].as_str().unwrap().to_string());
        }
        match p.get("next").and_then(|n| n.as_str()) {
            Some(n) => after = Some(n.to_string()),
            None => break,
        }
    }
    assert_eq!(seen.len(), 5);
    let mut sorted = seen.clone();
    sorted.sort();
    assert_eq!(seen, sorted);
    h.sget(&sa, "/v1/enrollments?limit=0")
        .await
        .expect(400, "invalid_request");
    h.sget(&sa, "/v1/enrollments?limit=1001")
        .await
        .expect(400, "invalid_request");
}

/// spec 4.6 / server.md S-10.3.9-S-10.3.10: recovery returns the blob (with account_id)
/// and notifies by email; replacing it needs the primary key; size limits.
#[tokio::test]
async fn master_blob_recovery_and_replace() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let sa = h.session(&a).await;
    let v = h
        .post_json(
            "/v1/recovery/master-blob",
            &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
        )
        .await
        .ok();
    assert_eq!(v["blob"], b64_encode(b"wrapped primary key"));
    assert_eq!(v["account_id"], a.hex());
    let mails = h.srv.mailer.take();
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0].to, "a@x.org");
    h.post_json(
        "/v1/recovery/master-blob",
        &json!({"id_token": h.srv.issue_id_token("n@x.org")}),
    )
    .await
    .expect(404, "not_found");
    // Replace (primary-key holder).
    assert_eq!(
        h.sjson(
            &sa,
            Method::PUT,
            "/v1/me/master-blob",
            &json!({"blob": b64_encode(b"v2")})
        )
        .await
        .status,
        204
    );
    let v = h
        .post_json(
            "/v1/recovery/master-blob",
            &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
        )
        .await
        .ok();
    assert_eq!(v["blob"], b64_encode(b"v2"));
    h.sjson(&sa, Method::PUT, "/v1/me/master-blob", &json!({"blob": ""}))
        .await
        .expect(400, "invalid_request");
    h.sjson(
        &sa,
        Method::PUT,
        "/v1/me/master-blob",
        &json!({"blob": b64_encode(&[0; 16_385])}),
    )
    .await
    .expect(400, "invalid_request");
    // A device without the primary key: unauthorized (SI-36).
    let d2 = Dev::new();
    let e = a.entry(
        enroll_body(&d2),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&sa, &mut a, e).await.ok();
    let s2 = h
        .session_for(&a.id, &d2, Some(h.srv.issue_id_token("a@x.org")))
        .await;
    h.sjson(
        &s2,
        Method::PUT,
        "/v1/me/master-blob",
        &json!({"blob": b64_encode(b"v3")}),
    )
    .await
    .expect(401, "unauthorized");
}

/// server.md S-7.12: recovery is limited to 10/hour per account.
#[tokio::test]
async fn master_blob_rate_limited() {
    let h = H::start_with(fsync_server::testing::TestOptions {
        rate_limits: true,
        ..Default::default()
    })
    .await;
    let _a = h.create_person("a@x.org").await;
    for _ in 0..10 {
        h.post_json(
            "/v1/recovery/master-blob",
            &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
        )
        .await
        .ok();
        h.advance_secs(1);
    }
    let r = h
        .post_json(
            "/v1/recovery/master-blob",
            &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
        )
        .await;
    r.expect(429, "rate_limited");
    assert!(r.header("retry-after").is_some());
}

/// spec 14.2 Reset / server.md S-9.10.2: start (idempotent), shows in /v1/me, mail;
/// cancel by a primary-key holder; after 7 days the identity is unbound, sessions end,
/// and a fresh account can be created that records the reset time.
#[tokio::test]
async fn reset_lifecycle() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let sa = h.session(&a).await;
    let tok = || json!({"id_token": h.srv.issue_id_token("a@x.org")});
    let v = h.post_json("/v1/me/reset", &tok()).await.ok();
    let req_at = fsync_proto::json::Time::parse(v["requested_at"].as_str().unwrap())
        .unwrap()
        .0;
    let eff_at = fsync_proto::json::Time::parse(v["effective_at"].as_str().unwrap())
        .unwrap()
        .0;
    assert_eq!(eff_at - req_at, 7 * 86_400);
    let mails = h.srv.mailer.take();
    assert_eq!(mails.len(), 1);
    assert!(mails[0].text.contains(v["effective_at"].as_str().unwrap()));
    h.advance_secs(10);
    let v2 = h.post_json("/v1/me/reset", &tok()).await.ok();
    assert_eq!(v2, v, "idempotent while pending");
    let me = h.sget(&sa, "/v1/me").await.ok();
    assert_eq!(me["reset"]["effective_at"], v["effective_at"]);
    // Cancel.
    assert_eq!(h.sdelete(&sa, "/v1/me/reset").await.status, 204);
    assert_eq!(
        h.sget(&sa, "/v1/me").await.ok()["reset"],
        serde_json::Value::Null
    );
    assert_eq!(h.srv.mailer.take().len(), 1);
    assert_eq!(
        h.sdelete(&sa, "/v1/me/reset").await.status,
        204,
        "none pending"
    );
    // Start again and let it take effect.
    h.post_json("/v1/me/reset", &tok()).await.ok();
    h.advance_secs(7 * 86_400 - 30);
    h.srv.run_maintenance_once().await;
    let sa2 = h
        .session_for(&a.id, &a.dev, Some(h.srv.issue_id_token("a@x.org")))
        .await;
    h.sget(&sa2, "/v1/me").await.ok();
    h.advance_secs(31);
    h.srv.run_maintenance_once().await;
    h.sget(&sa2, "/v1/me").await.expect(401, "unauthorized");
    h.session_create(
        &a.id,
        &a.dev.id,
        Some(h.srv.issue_id_token("a@x.org")),
        rand32(),
    )
    .await
    .expect(401, "unauthorized");
    h.post_json("/v1/me/reset", &tok())
        .await
        .expect(404, "not_found");
    // The chain names the reset, but only to the identity that owned the account.
    let kind = |email: &str| {
        let url = h.url(&format!("/v1/accounts/{}/chain", a.hex()));
        let r = h
            .http
            .get(url)
            .header("fsync-id-token", h.srv.issue_id_token(email));
        let h = &h;
        async move {
            let r = h.send(r).await;
            r.expect(401, "unauthorized");
            r.problem_type()
        }
    };
    const RESET: &str = "urn:fsync:error:unauthorized:account_reset";
    assert_eq!(kind("a@x.org").await, RESET);
    h.create_person("b@x.org").await;
    assert_eq!(kind("b@x.org").await, "urn:fsync:error:unauthorized");
    // Fresh account for the same identity; it records the reset time.
    let b = h.create_person("a@x.org").await;
    assert_ne!(b.id, a.id);
    assert_eq!(kind("a@x.org").await, RESET);
    let bid = b.id;
    let row = run_read(h.srv.server().state().meta.clone(), move |tx| {
        Ok::<_, fsync_server::ApiError>(tables::account::T.get(tx, &tables::account::key(&bid))?)
    })
    .await
    .unwrap()
    .unwrap();
    assert!(row.prior_reset_ms.is_some());
}

/// server.md S-10.3.12: a device without the primary key cannot cancel a reset.
#[tokio::test]
async fn reset_cancel_needs_primary_holder() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let sa = h.session(&a).await;
    let d2 = Dev::new();
    let e = a.entry(
        enroll_body(&d2),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&sa, &mut a, e).await.ok();
    let s2 = h
        .session_for(&a.id, &d2, Some(h.srv.issue_id_token("a@x.org")))
        .await;
    h.post_json(
        "/v1/me/reset",
        &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
    )
    .await
    .ok();
    h.sdelete(&s2, "/v1/me/reset")
        .await
        .expect(401, "unauthorized");
    assert!(h.sget(&sa, "/v1/me").await.ok()["reset"].is_object());
}

/// SI-9: machine account creation needs a session of a primary-key holder of the owner
/// and a registration in the owner's chain.
#[tokio::test]
async fn machine_account_creation_rules() {
    let h = H::start().await;
    let mut owner = h.create_person("o@x.org").await;
    let os = h.session(&owner).await;
    let dev = Dev::new();
    let e0 = entry0(&dev, &KemKeyPair::generate().unwrap(), None, Some(owner.id));
    // Not registered yet.
    h.sjson(
        &os,
        Method::POST,
        "/v1/accounts",
        &json!({"kind": "machine", "entry": b64_encode(&e0)}),
    )
    .await
    .expect(400, "invalid_request");
    // Without a session.
    h.post_json(
        "/v1/accounts",
        &json!({"kind": "machine", "entry": b64_encode(&e0)}),
    )
    .await
    .expect(401, "unauthorized");
    // Wrong kind value.
    h.sjson(
        &os,
        Method::POST,
        "/v1/accounts",
        &json!({"kind": "robot", "entry": b64_encode(&e0)}),
    )
    .await
    .expect(400, "invalid_request");
    let m = h.create_machine(&mut owner, &os).await;
    // Idempotent re-send.
    let r = h
        .sjson(
            &os,
            Method::POST,
            "/v1/accounts",
            &json!({"kind": "machine", "entry": b64_encode(&m.entry0)}),
        )
        .await;
    assert_eq!(r.ok()["account_id"], m.hex());
    // Another person's session cannot create a machine named for the owner.
    let other = h.create_person("p@x.org").await;
    let ps = h.session(&other).await;
    h.sjson(
        &ps,
        Method::POST,
        "/v1/accounts",
        &json!({"kind": "machine", "entry": b64_encode(&m.entry0)}),
    )
    .await
    .expect(400, "invalid_request");
}

/// API Realtime notifications / server.md S-11.5: `enrollment_requested` (ref = the
/// enrollment id), `master_blob_fetched` and `reset_started` (ref = account hex) go to
/// the account's bus; removing a device kills its realtime connections (S-11.2).
#[tokio::test]
async fn account_notifications_and_kills() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let hub = h.srv.server().state().hub.clone();
    let mut bus = hub.account_bus(a.id);
    let d2 = Dev::new();
    let v = h
        .post_json(
            "/v1/enrollments",
            &json!({
                "id_token": h.srv.issue_id_token("a@x.org"), "device_id": hex::encode(d2.id),
                "dkem_public": b64_encode(d2.kem.public_key().as_bytes()),
                "dsig_public": b64_encode(d2.sig.public_key().as_bytes()),
                "client_id": "fsync-test", "namespace": "org.x.app", "requested_key": "own",
            }),
        )
        .await
        .ok();
    let n = bus.recv().await.unwrap();
    assert_eq!(n.kind.as_str(), "enrollment_requested");
    assert_eq!(n.r#ref, v["enrollment_id"].as_str().unwrap());
    h.post_json(
        "/v1/recovery/master-blob",
        &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
    )
    .await
    .ok();
    let n = bus.recv().await.unwrap();
    assert_eq!(
        (n.kind.as_str(), n.r#ref.as_str()),
        ("master_blob_fetched", a.hex().as_str())
    );
    h.post_json(
        "/v1/me/reset",
        &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
    )
    .await
    .ok();
    let n = bus.recv().await.unwrap();
    assert_eq!(
        (n.kind.as_str(), n.r#ref.as_str()),
        ("reset_started", a.hex().as_str())
    );
    // Cancelling sends it again, so that every device reads `/v1/me`. A cancellation that
    // changes nothing is silent: the next notification is the new request's.
    let sa = h.session(&a).await;
    for _ in 0..2 {
        assert_eq!(h.sdelete(&sa, "/v1/me/reset").await.status, 204);
    }
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), bus.recv())
        .await
        .expect("notified of the cancellation")
        .unwrap();
    assert_eq!(
        (n.kind.as_str(), n.r#ref.as_str()),
        ("reset_started", a.hex().as_str())
    );
    assert!(bus.try_recv().is_err());

    // Connection kill on device removal.
    let e = a.entry(
        enroll_body(&d2),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&sa, &mut a, e).await.ok();
    let mut conn2 = hub.register_conn(a.id, d2.id, [1; 32]);
    let conn1 = hub.register_conn(a.id, a.dev.id, [2; 32]);
    let rm = a.entry(
        remove_device_body(d2.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&sa, &mut a, rm).await.ok();
    tokio::time::timeout(std::time::Duration::from_secs(2), conn2.killed())
        .await
        .unwrap();
    assert!(!conn1.is_killed());
    // Session deletion kills connections opened under it.
    let token_hash = fsync_server::ids::token_hash(&sa.token);
    let mut conn3 = hub.register_conn(a.id, a.dev.id, token_hash);
    assert_eq!(h.sdelete(&sa, "/v1/sessions/current").await.status, 204);
    tokio::time::timeout(std::time::Duration::from_secs(2), conn3.killed())
        .await
        .unwrap();
    assert!(!conn1.is_killed());
}

/// server.md S-7.12: `POST /v1/me/reset` 5/day per account; `POST /v1/enrollments`
/// 10/hour per identity.
#[tokio::test]
async fn reset_and_enrollment_rate_limits() {
    let h = H::start_with(fsync_server::testing::TestOptions {
        rate_limits: true,
        ..Default::default()
    })
    .await;
    let _a = h.create_person("a@x.org").await;
    for _ in 0..5 {
        h.post_json(
            "/v1/me/reset",
            &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
        )
        .await
        .ok();
        h.advance_secs(1);
    }
    h.post_json(
        "/v1/me/reset",
        &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
    )
    .await
    .expect(429, "rate_limited");
    let req = || {
        let d = Dev::new();
        json!({
            "id_token": h.srv.issue_id_token("a@x.org"), "device_id": hex::encode(d.id),
            "dkem_public": b64_encode(d.kem.public_key().as_bytes()),
            "dsig_public": b64_encode(d.sig.public_key().as_bytes()),
            "client_id": "fsync-test", "namespace": "org.x.app", "requested_key": "own",
        })
    };
    for _ in 0..10 {
        h.post_json("/v1/enrollments", &req()).await.ok();
        h.advance_secs(1);
    }
    h.post_json("/v1/enrollments", &req())
        .await
        .expect(429, "rate_limited");
}

/// A public account ID does not grant authority over that account's sessions.
#[tokio::test]
async fn machine_registration_and_owner_devices_are_separate() {
    let h = H::start().await;
    let mut owner = h.create_person("owner@x.org").await;
    let os = h.session(&owner).await;
    let m = h.create_machine(&mut owner, &os).await;
    let ms = h.session_for(&m.id, &m.dev, None).await;
    let mut other = h.create_person("other@x.org").await;
    let other_session = h.session(&other).await;
    for id in [owner.id, m.id] {
        let entry = other.entry(
            register_machine_body(id),
            Signer::Device(DeviceId(other.dev.id)),
            &other.dev.sig,
        );
        h.append(&other_session, &mut other, entry)
            .await
            .expect(400, "invalid_request");
    }

    // A scoped machine cannot also be enrolled as a device on the owner.
    let enroll = owner.entry(
        enroll_body(&m.dev),
        Signer::Device(DeviceId(owner.dev.id)),
        &owner.dev.sig,
    );
    h.append(&os, &mut owner, enroll)
        .await
        .expect(400, "invalid_request");

    // A pre-existing owner device cannot be reused to create a service either.
    let entry = entry0(
        &owner.dev,
        &KemKeyPair::generate().unwrap(),
        None,
        Some(owner.id),
    );
    let reg = owner.entry(
        register_machine_body(ids::account_id_of_bytes(&entry).0),
        Signer::Device(DeviceId(owner.dev.id)),
        &owner.dev.sig,
    );
    h.append(&os, &mut owner, reg).await.ok();
    h.sjson(
        &os,
        Method::POST,
        "/v1/accounts",
        &json!({"kind": "machine", "entry": b64_encode(&entry)}),
    )
    .await
    .expect(400, "invalid_request");
    h.sget(&ms, "/v1/me").await.ok();
}

/// The lightweight reader for reports must follow the complete snapshot
/// format, but never needs the public keys in it.
#[tokio::test]
async fn machine_registrations_match_the_verified_chain() {
    use fsync_server::domain::state::machine_registrations;
    let h = H::start().await;
    let mut owner = h.create_person("owner@x.org").await;
    let other = h.create_person("other@x.org").await;
    let s = h.session(&owner).await;
    let active = h.create_machine(&mut owner, &s).await.id;
    let revoked = h.create_machine(&mut owner, &s).await.id;
    let second = Dev::new();
    for body in [revoke_machine_body(revoked), enroll_body(&second)] {
        let entry = owner.entry(body, Signer::Device(DeviceId(owner.dev.id)), &owner.dev.sig);
        h.append(&s, &mut owner, entry).await.ok();
    }
    let state = h.srv.server().state().clone();
    let (id, empty) = (owner.id, other.id);
    run_read::<_, fsync_server::StoreError, _>(state.meta.clone(), move |tx| {
        let raw = tx
            .get(tables::chain_state::TABLE, &tables::chain_state::key(&id))?
            .unwrap();
        let chain = state.chains.load(tx, &id)?.unwrap();
        let expected: Vec<_> = chain
            .machines()
            .map(|(m, info)| (m.0, info.label.clone(), info.revoked_n.is_some()))
            .collect();
        let found: Vec<_> = machine_registrations(&id, &raw)?
            .into_iter()
            .map(|m| (m.account, m.label, m.revoked))
            .collect();
        assert_eq!(found, expected);
        assert!(found.contains(&(active, "bot".into(), false)));
        assert!(found.contains(&(revoked, "bot".into(), true)));
        // A row of another account, or a damaged one, is never accepted.
        assert!(machine_registrations(&empty, &raw).is_err());
        assert!(machine_registrations(&id, &raw[..raw.len() - 1]).is_err());
        let raw = tx
            .get(
                tables::chain_state::TABLE,
                &tables::chain_state::key(&empty),
            )?
            .unwrap();
        assert!(machine_registrations(&empty, &raw)?.is_empty());
        Ok(())
    })
    .await
    .unwrap();
}
