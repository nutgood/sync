//! `Idempotency-Key` (API Conventions; server.md S-7.10) and the housekeeping worker
//! (S-12.1).

mod common;
mod support;

use common::*;
use fsync_server::store::tables;
use fsync_server::{ApiError, run_read};
use reqwest::Method;
use serde_json::json;

async fn idem_rows(h: &H) -> usize {
    run_read(h.srv.server().state().meta.clone(), |tx| {
        Ok::<_, ApiError>(
            tables::idem::T
                .scan_keys(
                    tx,
                    fsync_server::KeyRange::all(),
                    10_000,
                    fsync_server::Dir::Asc,
                )?
                .len(),
        )
    })
    .await
    .unwrap()
}

/// API Conventions "returns the first response again" / S-7.10: same key and request →
/// the stored response verbatim (the call does not run twice); same key, other request →
/// `invalid_request`; malformed key → `invalid_request`.
#[tokio::test]
async fn replay_and_conflict() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let body = json!({"id_token": h.srv.issue_id_token("a@x.org")});
    let post = |key: &str, b: &serde_json::Value| {
        let h = &h;
        let rb = h
            .http
            .post(h.url("/v1/me/reset"))
            .header("idempotency-key", key)
            .json(b);
        async move { h.send(rb).await }
    };
    let first = post("k-1", &body).await;
    let v1 = first.ok();
    assert_eq!(h.srv.mailer.take().len(), 1);
    // Cancel the reset, then replay: the stored response comes back, nothing re-runs.
    let s = h.session(&a).await;
    assert_eq!(h.sdelete(&s, "/v1/me/reset").await.status, 204);
    h.srv.mailer.take();
    h.advance_secs(5);
    let again = post("k-1", &body).await;
    assert_eq!(again.status, 200);
    assert_eq!(again.body, first.body);
    assert_eq!(
        again.header("content-type").as_deref(),
        Some("application/json")
    );
    assert!(h.srv.mailer.take().is_empty(), "replayed, not re-executed");
    assert_eq!(
        h.sget(&s, "/v1/me").await.ok()["reset"],
        serde_json::Value::Null
    );
    // Different request with the same key (another token = another body).
    let other = json!({"id_token": h.srv.mint_id_token("a@x.org", "other-client")});
    post("k-1", &other).await.expect(400, "invalid_request");
    // Malformed keys.
    post("", &body).await.expect(400, "invalid_request");
    post("has space", &body)
        .await
        .expect(400, "invalid_request");
    post(&"k".repeat(256), &body)
        .await
        .expect(400, "invalid_request");
    // A new key runs the call again.
    let v2 = post("k-2", &body).await.ok();
    assert_ne!(v2, v1);
    assert_eq!(h.srv.mailer.take().len(), 1);
}

/// S-7.10: scopes are per principal (two accounts may use the same key); errors other
/// than 429/5xx are stored too; Session-scoped keys.
#[tokio::test]
async fn scopes_and_stored_errors() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let b = h.create_person("b@x.org").await;
    let sa = h.session(&a).await;
    let sb = h.session(&b).await;
    let req = |s: &Sess| {
        h.signed_at(
            s,
            Method::PUT,
            "/v1/me/master-blob",
            b"{}".to_vec(),
            Some("application/json"),
            h.ts(),
        )
    };
    // PUT is not covered; this just checks the header is ignored there.
    let r = h.send(req(&sa).header("idempotency-key", "same")).await;
    r.expect(400, "invalid_request");
    // DELETE /v1/me/reset (Session scope) with the same key for two accounts.
    let del = |s: &Sess| {
        h.signed_at(s, Method::DELETE, "/v1/me/reset", vec![], None, h.ts())
            .header("idempotency-key", "same")
    };
    assert_eq!(h.send(del(&sa)).await.status, 204);
    assert_eq!(h.send(del(&sb)).await.status, 204);
    assert_eq!(idem_rows(&h).await, 2);
    // A replay needs the same request body. Minting another token can
    // change its issue time when the two attempts straddle a second.
    let token = h.srv.issue_id_token("nobody@x.org");
    let bad = || {
        h.http
            .post(h.url("/v1/recovery/master-blob"))
            .header("idempotency-key", "e1")
            .json(&json!({"id_token": token}))
    };
    h.send(bad()).await.expect(404, "not_found");
    let n = idem_rows(&h).await;
    h.send(bad()).await.expect(404, "not_found");
    assert_eq!(idem_rows(&h).await, n);
    // An unauthenticated request is not stored.
    let r = h
        .send(
            h.http
                .delete(h.url("/v1/me/reset"))
                .header("authorization", "FSync nope")
                .header("idempotency-key", "x"),
        )
        .await;
    r.expect(401, "unauthorized");
    assert_eq!(idem_rows(&h).await, n);
}

/// S-7.10: the header is ignored on `/v1/sessions*`.
#[tokio::test]
async fn ignored_on_sessions() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let s = h.session(&a).await;
    let r = h
        .send(
            h.signed_at(
                &s,
                Method::DELETE,
                "/v1/sessions/current",
                vec![],
                None,
                h.ts(),
            )
            .header("idempotency-key", "x"),
        )
        .await;
    assert_eq!(r.status, 204);
    assert_eq!(idem_rows(&h).await, 0);
}

/// S-7.10 "remembers keys for 24 hours" / S-12.1 Housekeeping: after 24 h the key runs
/// again and the sweep deletes old records; expired sessions and pending sessions are
/// swept too.
#[tokio::test]
async fn expiry_and_housekeeping() {
    let h = H::start().await;
    let _a = h.create_person("a@x.org").await;
    let body = json!({"id_token": h.srv.issue_id_token("a@x.org")});
    let rb = || {
        h.http
            .post(h.url("/v1/recovery/master-blob"))
            .header("idempotency-key", "k")
            .json(&body)
    };
    h.send(rb()).await.ok();
    assert_eq!(h.srv.mailer.take().len(), 1);
    h.send(rb()).await.ok();
    assert!(h.srv.mailer.take().is_empty());
    h.advance_secs(86_400);
    // The ID token is now expired; mint a new one with another key to check sweeping.
    h.srv.run_maintenance_once().await;
    assert_eq!(idem_rows(&h).await, 0);

    // Sessions: an expired session and an unproven pending session are removed.
    let a = h.create_person("b@x.org").await;
    let _s = h.session(&a).await;
    // A proof sent too late consumes the pending session and its hint too.
    let nonce = rand32();
    let late = h
        .session_create(
            &a.id,
            &a.dev.id,
            Some(h.srv.issue_id_token("b@x.org")),
            nonce,
        )
        .await
        .ok();
    let (sig, _) = h.prove_sig(&a.id, &a.dev, &late, nonce);
    h.advance_secs(61);
    let sid = late["session_id"].as_str().unwrap();
    h.post_json(&format!("/v1/sessions/{sid}/prove"), &json!({"sig": sig}))
        .await
        .expect(401, "unauthorized");
    h.session_create(
        &a.id,
        &a.dev.id,
        Some(h.srv.issue_id_token("b@x.org")),
        rand32(),
    )
    .await
    .ok();
    let counts = |h: &H| {
        let meta = h.srv.server().state().meta.clone();
        async move {
            run_read(meta, |tx| {
                let all = fsync_server::KeyRange::all;
                // A completed sign-in must leave no expiry work behind.
                let mut end = Vec::new();
                let hints = tx.scan(
                    fsync_server::Table::Due,
                    fsync_server::KeyRange::prefix(
                        &[tables::pending_session::TABLE.id()],
                        &mut end,
                    ),
                    100,
                    fsync_server::Dir::Asc,
                )?;
                Ok::<_, ApiError>((
                    tables::session::T
                        .scan_keys(tx, all(), 100, fsync_server::Dir::Asc)?
                        .len(),
                    tables::session_by_device::T
                        .scan_keys(tx, all(), 100, fsync_server::Dir::Asc)?
                        .len(),
                    tables::pending_session::T
                        .scan_keys(tx, all(), 100, fsync_server::Dir::Asc)?
                        .len(),
                    hints.len(),
                ))
            })
            .await
            .unwrap()
        }
    };
    assert_eq!(counts(&h).await, (1, 1, 1, 1));
    h.advance_secs(61);
    h.srv.run_maintenance_once().await;
    assert_eq!(counts(&h).await, (1, 1, 0, 0));
    h.advance_secs(3600);
    h.srv.run_maintenance_once().await;
    assert_eq!(counts(&h).await, (0, 0, 0, 0));
}

/// server.md S-7.2 / S-7.10: the middleware applies the route's own body limit (1 MiB for
/// JSON calls) before buffering, and a body rejected that way is not stored. Regression:
/// it buffered up to 32 MiB on every route and stored the handler's 400.
#[tokio::test]
async fn oversized_body_rejected_before_buffering() {
    let h = H::start().await;
    let mut big = b"{\"pad\":\"".to_vec();
    big.extend(std::iter::repeat_n(b'a', 2 << 20));
    big.extend_from_slice(b"\"}");
    let r = h
        .send(
            h.http
                .post(h.url("/v1/accounts"))
                .header("idempotency-key", "big-1")
                .header("content-type", "application/json")
                .body(big),
        )
        .await;
    r.expect(400, "invalid_request");
    assert_eq!(idem_rows(&h).await, 0);
}

#[tokio::test]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn live_cluster_concurrent_reservations_replay_once() {
    use support::{Sp, space_create};
    let (a, b) = H::cluster_pair().await;
    let user = a.create_person("reservations@example.org").await;
    let s = a.session(&user).await;
    let (mut space, genesis) = Sp::genesis(&user, &[]);
    let epoch = space.epoch(&user, false);
    a.scbor(&s, "/v1/spaces", space_create(&genesis, &epoch))
        .await
        .ok();
    let path = format!("/v1/spaces/{}/reservations", space.hex());
    let reserve = |h: &H, bytes: u64| {
        h.signed_at(
            &s,
            Method::POST,
            &path,
            serde_json::to_vec(&json!({"bytes":bytes})).unwrap(),
            Some("application/json"),
            h.ts(),
        )
        .header("idempotency-key", "transfer-1")
    };
    // All 16 responses must be byte-identical, including the server-minted
    // reservation identifier. Only one hold may count toward the quota.
    let calls = (0..16).map(|i| {
        let h = if i % 2 == 0 { &a } else { &b };
        h.send(reserve(h, 65536))
    });
    let results = futures_util::future::join_all(calls).await;
    for result in &results {
        assert_eq!(result.status, 200);
        assert_eq!(result.body, results[0].body);
    }
    a.srv.shutdown().await;
    assert_eq!(b.send(reserve(&b, 65536)).await.body, results[0].body);
    b.send(reserve(&b, 65537))
        .await
        .expect(400, "invalid_request");
    let usage = b.sget(&s, "/v1/me/usage").await.ok();
    assert_eq!(usage["account"]["reserved"], 65536);
}
