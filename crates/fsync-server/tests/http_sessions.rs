//! Sessions and the request MAC (spec 14.2, API Sessions; server.md S-7.3, S-9.11,
//! S-10.2).

mod common;

use common::*;
use fsync_proto::chain::Signer;
use fsync_proto::ids::DeviceId;
use fsync_proto::json::b64_encode;
use reqwest::Method;
use serde_json::json;

/// spec 14.2 / server.md S-9.11: create (KEM to the chain's DKem) + prove (composite DSig
/// over the transcript with the instance `api`) yields a 1-hour session that
/// authenticates requests.
#[tokio::test]
async fn session_establishment_and_use() {
    let h = H::start().await;
    let a = h.create_person("alice@example.org").await;
    let s = h.session(&a).await;
    // Token: B64 of 32 bytes (43 chars); 1 hour lifetime (SI-1).
    assert_eq!(s.token.len(), 43);
    let exp = fsync_proto::json::Time::parse(&s.expires_at).unwrap().0 as i64;
    let now = h.now_ms() / 1000;
    assert!((exp - now - 3600).abs() <= 2, "{exp} {now}");
    let me = h.sget(&s, "/v1/me").await.ok();
    assert_eq!(me["account_id"], a.hex());
    assert_eq!(me["email"], "alice@example.org");
    assert_eq!(me["kind"], "person");
    assert_eq!(me["owner"], serde_json::Value::Null);
    assert_eq!(me["reset"], serde_json::Value::Null);
    assert_eq!(me["plan"], "standard");
}

/// spec 14.2 "valid for 1 hour" (SI-1): an expired session is `unauthorized`.
#[tokio::test]
async fn session_expires_after_one_hour() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let s = h.session(&a).await;
    h.advance_secs(3599);
    h.sget(&s, "/v1/me").await.ok();
    h.advance_secs(2);
    h.sget(&s, "/v1/me").await.expect(401, "unauthorized");
}

/// server.md S-7.3 (API Conventions): MAC covers method, path with query, body hash and
/// timestamp; 60 s skew; wrong token, bad MAC, tampered body, other path/method → 401.
#[tokio::test]
async fn request_mac_checks() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let s = h.session(&a).await;
    let ts = h.ts();
    // Skew: exactly 60 s is fine, 61 s is not (both directions).
    let r = h
        .send(h.signed_at(&s, Method::GET, "/v1/me", vec![], None, ts - 60))
        .await;
    r.ok();
    let r = h
        .send(h.signed_at(&s, Method::GET, "/v1/me", vec![], None, ts - 62))
        .await;
    r.expect(401, "unauthorized");
    let r = h
        .send(h.signed_at(&s, Method::GET, "/v1/me", vec![], None, ts + 62))
        .await;
    r.expect(401, "unauthorized");
    // MAC over another target / method.
    let mac_for_other = h.signed_at(&s, Method::GET, "/v1/me?x=1", vec![], None, ts);
    let req = mac_for_other.build().unwrap();
    let mut req2 = reqwest::Request::new(Method::GET, h.url("/v1/me").parse().unwrap());
    *req2.headers_mut() = req.headers().clone();
    let r = h.http.execute(req2).await.unwrap();
    assert_eq!(r.status(), 401);
    // Tampered body: MAC computed over one body, another sent.
    let good = serde_json::to_vec(&json!({"blob": b64_encode(b"x")})).unwrap();
    let mac_req = h
        .signed_at(
            &s,
            Method::PUT,
            "/v1/me/master-blob",
            good,
            Some("application/json"),
            ts,
        )
        .build()
        .unwrap();
    let mut tampered =
        reqwest::Request::new(Method::PUT, h.url("/v1/me/master-blob").parse().unwrap());
    *tampered.headers_mut() = mac_req.headers().clone();
    *tampered.body_mut() = Some(
        serde_json::to_vec(&json!({"blob": b64_encode(b"y")}))
            .unwrap()
            .into(),
    );
    assert_eq!(h.http.execute(tampered).await.unwrap().status(), 401);
    // Unknown token, wrong key.
    let fake = Sess {
        token: "A".repeat(43),
        key: s.key.clone(),
        expires_at: String::new(),
    };
    h.sget(&fake, "/v1/me").await.expect(401, "unauthorized");
    let wrong_key = Sess {
        token: s.token.clone(),
        key: fsync_crypto::secret::SessionKey::from_bytes([1; 32]),
        expires_at: String::new(),
    };
    h.sget(&wrong_key, "/v1/me")
        .await
        .expect(401, "unauthorized");
    // Missing headers.
    let r = h
        .send(
            h.http
                .get(h.url("/v1/me"))
                .header("authorization", format!("FSync {}", s.token)),
        )
        .await;
    r.expect(401, "unauthorized");
    // Lowercase scheme is not the session scheme.
    let r = h
        .send(
            h.http
                .get(h.url("/v1/me"))
                .header("authorization", format!("fsync {}", s.token))
                .header("fsync-timestamp", ts.to_string())
                .header("fsync-mac", b64_encode(&[0; 32])),
        )
        .await;
    r.expect(401, "unauthorized");
}

/// server.md S-7.3: the body hash is checked before any side effect: a PUT with a bad
/// MAC does not change the master blob.
#[tokio::test]
async fn mac_checked_before_side_effects() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let s = h.session(&a).await;
    let ts = h.ts();
    let signed_body = serde_json::to_vec(&json!({"blob": b64_encode(b"one")})).unwrap();
    let req = h
        .signed_at(
            &s,
            Method::PUT,
            "/v1/me/master-blob",
            signed_body,
            Some("application/json"),
            ts,
        )
        .build()
        .unwrap();
    let mut evil = reqwest::Request::new(Method::PUT, h.url("/v1/me/master-blob").parse().unwrap());
    *evil.headers_mut() = req.headers().clone();
    *evil.body_mut() = Some(
        serde_json::to_vec(&json!({"blob": b64_encode(b"evil")}))
            .unwrap()
            .into(),
    );
    assert_eq!(h.http.execute(evil).await.unwrap().status(), 401);
    let blob = h
        .post_json(
            "/v1/recovery/master-blob",
            &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
        )
        .await
        .ok();
    assert_eq!(blob["blob"], b64_encode(b"wrapped primary key"));
}

/// server.md S-9.11 Prove: within 60 s, single use (deleted also on failure), signature
/// by the device's DSig over the transcript.
#[tokio::test]
async fn prove_rules() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let tok = || Some(h.srv.issue_id_token("a@x.org"));

    // Bad signature: unauthorized, and the pending session is gone afterwards.
    let nonce = rand32();
    let c = h.session_create(&a.id, &a.dev.id, tok(), nonce).await.ok();
    let sid = c["session_id"].as_str().unwrap().to_string();
    assert!(sid.starts_with("s_"));
    let (good_sig, _) = h.prove_sig(&a.id, &a.dev, &c, nonce);
    let other = Dev::new();
    let (bad_sig, _) = h.prove_sig(&a.id, &other, &c, nonce);
    h.post_json(
        &format!("/v1/sessions/{sid}/prove"),
        &json!({"sig": bad_sig}),
    )
    .await
    .expect(401, "unauthorized");
    h.post_json(
        &format!("/v1/sessions/{sid}/prove"),
        &json!({"sig": good_sig}),
    )
    .await
    .expect(401, "unauthorized");

    // Signature over a different client nonce (transcript binding).
    let nonce = rand32();
    let c = h.session_create(&a.id, &a.dev.id, tok(), nonce).await.ok();
    let sid = c["session_id"].as_str().unwrap().to_string();
    let (sig, _) = h.prove_sig(&a.id, &a.dev, &c, rand32());
    h.post_json(&format!("/v1/sessions/{sid}/prove"), &json!({"sig": sig}))
        .await
        .expect(401, "unauthorized");

    // Older than 60 s.
    let nonce = rand32();
    let c = h.session_create(&a.id, &a.dev.id, tok(), nonce).await.ok();
    let sid = c["session_id"].as_str().unwrap().to_string();
    let (sig, _) = h.prove_sig(&a.id, &a.dev, &c, nonce);
    h.advance_secs(61);
    h.post_json(&format!("/v1/sessions/{sid}/prove"), &json!({"sig": sig}))
        .await
        .expect(401, "unauthorized");

    // Success once, then single use.
    let nonce = rand32();
    let c = h.session_create(&a.id, &a.dev.id, tok(), nonce).await.ok();
    let sid = c["session_id"].as_str().unwrap().to_string();
    let (sig, _) = h.prove_sig(&a.id, &a.dev, &c, nonce);
    h.post_json(
        &format!("/v1/sessions/{sid}/prove"),
        &json!({"sig": sig.clone()}),
    )
    .await
    .ok();
    h.post_json(&format!("/v1/sessions/{sid}/prove"), &json!({"sig": sig}))
        .await
        .expect(401, "unauthorized");
    // Unknown session id; malformed signature.
    h.post_json(
        "/v1/sessions/s_nope/prove",
        &json!({"sig": b64_encode(b"x")}),
    )
    .await
    .expect(401, "unauthorized");
}

/// server.md S-10.2.1 errors: no such account → not_found; device not current, bad ID
/// token, identity not bound → unauthorized; client_nonce not 32 bytes → invalid_request.
#[tokio::test]
async fn create_errors() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let _b = h.create_person("b@x.org").await;
    let tok = h.srv.issue_id_token("a@x.org");
    h.session_create(&[9; 32], &a.dev.id, Some(tok.clone()), rand32())
        .await
        .expect(404, "not_found");
    h.session_create(&a.id, &[7; 16], Some(tok.clone()), rand32())
        .await
        .expect(401, "unauthorized");
    // b's identity is not bound to a.
    h.session_create(
        &a.id,
        &a.dev.id,
        Some(h.srv.issue_id_token("b@x.org")),
        rand32(),
    )
    .await
    .expect(401, "unauthorized");
    // Token never bound at all.
    h.session_create(
        &a.id,
        &a.dev.id,
        Some(h.srv.issue_id_token("c@x.org")),
        rand32(),
    )
    .await
    .expect(401, "unauthorized");
    h.session_create(&a.id, &a.dev.id, Some("garbage".into()), rand32())
        .await
        .expect(401, "unauthorized");
    let r = h
        .post_json(
            "/v1/sessions",
            &json!({"account_id": a.hex(), "device_id": hex::encode(a.dev.id),
                    "client_nonce": b64_encode(&[0; 31]), "id_token": tok}),
        )
        .await;
    r.expect(400, "invalid_request");
}

/// spec 14.2 Refresh / SI-13: an ID token is optional when the device presented one in
/// the last 30 days; after that `signin_required`.
#[tokio::test]
async fn signin_required_after_30_days() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    // Account creation counts as a sign-in of the first device.
    h.session_for(&a.id, &a.dev, None).await;
    h.advance_secs(30 * 86_400 - 10);
    h.session_for(&a.id, &a.dev, None).await;
    h.advance_secs(20);
    h.session_create(&a.id, &a.dev.id, None, rand32())
        .await
        .expect(401, "signin_required");
    // A fresh ID token resets the window.
    h.session_for(&a.id, &a.dev, Some(h.srv.issue_id_token("a@x.org")))
        .await;
    h.session_for(&a.id, &a.dev, None).await;
}

/// server.md S-10.2.3: `DELETE /v1/sessions/current` → 204 and the token stops working.
#[tokio::test]
async fn delete_current_session() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let s1 = h.session(&a).await;
    let s2 = h.session(&a).await;
    let r = h.sdelete(&s1, "/v1/sessions/current").await;
    assert_eq!(r.status, 204);
    h.sget(&s1, "/v1/me").await.expect(401, "unauthorized");
    h.sget(&s2, "/v1/me").await.ok();
    // Unauthenticated delete.
    h.send(h.http.delete(h.url("/v1/sessions/current")))
        .await
        .expect(401, "unauthorized");
}

/// spec 14.2 Machine accounts / server.md S-9.11: sessions with the device signature
/// alone; an ID token is `invalid_request`; revocation in the owner's chain ends the
/// machine's sessions and blocks new ones.
#[tokio::test]
async fn machine_sessions() {
    let h = H::start().await;
    let mut owner = h.create_person("owner@x.org").await;
    let os = h.session(&owner).await;
    let m = h.create_machine(&mut owner, &os).await;
    h.session_create(
        &m.id,
        &m.dev.id,
        Some(h.srv.issue_id_token("owner@x.org")),
        rand32(),
    )
    .await
    .expect(400, "invalid_request");
    let ms = h.session_for(&m.id, &m.dev, None).await;
    let me = h.sget(&ms, "/v1/me").await.ok();
    assert_eq!(me["kind"], "machine");
    assert_eq!(me["owner"], owner.hex());
    assert_eq!(me["issuer"], "");
    assert_eq!(me["email"], "");
    // Revoke.
    let rev = owner.entry(
        revoke_machine_body(m.id),
        Signer::Device(DeviceId(owner.dev.id)),
        &owner.dev.sig,
    );
    h.append(&os, &mut owner, rev).await.ok();
    h.sget(&ms, "/v1/me").await.expect(401, "unauthorized");
    h.session_create(&m.id, &m.dev.id, None, rand32())
        .await
        .expect(401, "unauthorized");
}

/// spec 6.4 step 1 / S-9.10.1 remove-device: removing a device ends its sessions; a
/// removed device cannot open new ones.
#[tokio::test]
async fn removed_device_loses_sessions() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let s = h.session(&a).await;
    // Enroll a second device (self-enrollment with the ID token), then remove it.
    let d2 = Dev::new();
    let tok = h.srv.issue_id_token("a@x.org");
    let e = a.entry(enroll_body(&d2), Signer::Device(DeviceId(d2.id)), &d2.sig);
    h.chain_append_idtoken(&a.id, &tok, e.clone()).await.ok();
    a.accepted(&e);
    let s2 = h.session_for(&a.id, &d2, Some(tok.clone())).await;
    h.sget(&s2, "/v1/me").await.ok();
    let rm = a.entry(
        remove_device_body(d2.id),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&s, &mut a, rm).await.ok();
    h.sget(&s2, "/v1/me").await.expect(401, "unauthorized");
    h.sget(&s, "/v1/me").await.ok();
    h.session_create(&a.id, &d2.id, Some(tok), rand32())
        .await
        .expect(401, "unauthorized");
}

#[tokio::test]
async fn device_hold_invalidates_active_pending_and_unexpired_grants() {
    use fsync_server::{auth::session, run_write};
    let h = H::start().await;
    let a = h.create_person("account@example.org").await;
    let s = h.session(&a).await;
    let token = h.srv.issue_id_token("account@example.org");
    let nonce = rand32();
    let pending = h.session_create(&a.id, &a.dev.id, None, nonce).await.ok();
    let sid = pending["session_id"].as_str().unwrap();
    let (sig, _) = h.prove_sig(&a.id, &a.dev, &pending, nonce);
    let meta = h.srv.server().state().meta.clone();
    let (account, device) = (a.id, a.dev.id);
    h.advance_secs(1);
    let now = h.now_ms();
    run_write(meta.clone(), move |tx| {
        session::set_device_blocked(tx, &account, &device, true, now)
    })
    .await
    .unwrap();
    h.sget(&s, "/v1/me").await.expect(401, "unauthorized");
    h.advance_secs(1);
    h.session_create(
        &account,
        &device,
        Some(h.srv.issue_id_token("account@example.org")),
        rand32(),
    )
    .await
    .expect(401, "unauthorized");

    run_write(meta, move |tx| {
        session::set_device_blocked(tx, &account, &device, false, now + 1000)
    })
    .await
    .unwrap();
    h.post_json(&format!("/v1/sessions/{sid}/prove"), &json!({"sig": sig}))
        .await
        .expect(401, "unauthorized");
    h.session_create(&account, &device, None, rand32())
        .await
        .expect(401, "signin_required");
    h.session_create(&account, &device, Some(token), rand32())
        .await
        .expect(401, "unauthorized");
    let fresh = h
        .session_for(
            &account,
            &a.dev,
            Some(h.srv.issue_id_token("account@example.org")),
        )
        .await;
    h.sget(&fresh, "/v1/me").await.ok();
}
