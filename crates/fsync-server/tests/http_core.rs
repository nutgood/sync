//! HTTP core: discovery, errors, Date, CORS, body limits, rate limits (server.md S-7,
//! S-10.1).

mod common;

use common::*;
use fsync_server::testing::TestOptions;
use serde_json::json;

/// server.md S-10.1 / S-7.11 / API Discovery: the instance document at both paths, with
/// the fixed limits, suites, regions, the dev issuer and the test metering key.
#[tokio::test]
async fn discovery_document() {
    let h = H::start().await;
    let a = h.get("/.well-known/fsync.json").await;
    let v = a.ok();
    assert_eq!(a.header("cache-control").as_deref(), Some("max-age=300"));
    assert_eq!(
        a.header("content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(v["versions"], json!(["1"]));
    assert_eq!(v["api"], h.srv.url);
    assert_eq!(v["realtime"], format!("{}/v1/realtime", h.srv.url));
    assert_eq!(v["profile"], "single-node");
    assert_eq!(v["issuers"], json!([format!("{}/oidc", h.srv.url)]));
    assert_eq!(
        v["suites"],
        json!([{"id": 1, "name": "p384-mlkem768-mldsa65"}])
    );
    assert_eq!(v["regions"], json!(["default"]));
    assert_eq!(
        v["limits"],
        json!({"max_batch_bytes": 1048576, "max_chunk_bytes": 4326434,
               "max_manifest_bytes": 4194304, "edge_slice": 5000, "edge_batch": 24,
               "read_batch": 24, "min_pack_bytes": 0, "commit_bytes": 262144})
    );
    assert_eq!(v["metering_keys"][0]["key_id"], "fsync-test");
    assert_eq!(v["metering_keys"][0]["suite"], 1);
    // SI-2 alias.
    let b = h.get("/.well-known/fsync").await;
    assert_eq!(b.body, a.body);
    // A new reader must still accept discovery from a peer that only
    // supports one manifest or container per request.
    let doc: fsync_proto::api::InstanceDocument = serde_json::from_slice(&a.body).unwrap();
    assert_eq!(doc.limits.edge_batch, Some(24));
    assert_eq!(doc.limits.read_batch, Some(24));
    let mut legacy = v;
    let limits = legacy["limits"].as_object_mut().unwrap();
    limits.remove("edge_batch");
    limits.remove("read_batch");
    let doc: fsync_proto::api::InstanceDocument = serde_json::from_value(legacy).unwrap();
    assert_eq!(doc.limits.edge_batch, None);
    assert_eq!(doc.limits.read_batch, None);
}

/// server.md S-7.9: unknown routes and wrong methods are `not_found` problems.
#[tokio::test]
async fn unknown_routes_and_methods_are_not_found() {
    let h = H::start().await;
    h.get("/nope").await.expect(404, "not_found");
    h.get("/v1/sessions").await.expect(404, "not_found");
    h.send(h.http.put(h.url("/.well-known/fsync.json")))
        .await
        .expect(404, "not_found");
    let r = h.get("/v1/me").await;
    r.expect(401, "unauthorized");
    let v = r.json();
    assert_eq!(v["type"], "urn:fsync:error:unauthorized");
    assert_eq!(v["title"], "Unauthorized");
    assert_eq!(v["status"], 401);
}

/// server.md S-7.3.1: every response (including errors) carries an IMF-fixdate `Date`
/// from the server Clock, so it moves with the test clock offset.
#[tokio::test]
async fn date_header_follows_clock() {
    let h = H::start_with(TestOptions {
        initial_offset_ms: 400 * 86_400_000,
        ..TestOptions::default()
    })
    .await;
    let t0 = h.now_ms();
    let r = h.get("/nope").await;
    let t1 = h.now_ms();
    let d = r.header("date").unwrap();
    use fsync_server::http::imf_fixdate;
    assert!(d == imf_fixdate(t0) || d == imf_fixdate(t1), "{d}");
    // The system date is ~400 days earlier: the header is the offset clock's.
    let sys = fsync_server::http::imf_fixdate(fsync_server::clock::system_ms());
    assert_ne!(d[..16], sys[..16]);
    let before = h
        .get("/.well-known/fsync.json")
        .await
        .header("date")
        .unwrap();
    h.advance_secs(86_400 * 2);
    let after = h
        .get("/.well-known/fsync.json")
        .await
        .header("date")
        .unwrap();
    assert_ne!(before[..16], after[..16]);
}

/// server.md S-7.8: CORS for wasm clients: any origin, the protocol headers allowed,
/// `retry-after` and `date` exposed.
#[tokio::test]
async fn cors_preflight_and_exposed_headers() {
    let h = H::start().await;
    let r = h
        .send(
            h.http
                .request(reqwest::Method::OPTIONS, h.url("/v1/me"))
                .header("origin", "https://app.example")
                .header("access-control-request-method", "POST")
                .header(
                    "access-control-request-headers",
                    "authorization,fsync-mac,fsync-timestamp,idempotency-key",
                ),
        )
        .await;
    assert!(r.status == 200 || r.status == 204, "{}", r.status);
    assert_eq!(
        r.header("access-control-allow-origin").as_deref(),
        Some("*")
    );
    let allowed = r
        .header("access-control-allow-headers")
        .unwrap()
        .to_ascii_lowercase();
    for hd in [
        "authorization",
        "fsync-mac",
        "fsync-timestamp",
        "fsync-id-token",
        "idempotency-key",
    ] {
        assert!(allowed.contains(hd), "{allowed}");
    }
    assert_eq!(r.header("access-control-max-age").as_deref(), Some("600"));
    let r = h
        .send(
            h.http
                .get(h.url("/.well-known/fsync.json"))
                .header("origin", "https://app.example"),
        )
        .await;
    let exposed = r
        .header("access-control-expose-headers")
        .unwrap()
        .to_ascii_lowercase();
    assert!(exposed.contains("date") && exposed.contains("retry-after"));
}

/// server.md S-7.2: wrong or missing content type, malformed JSON and bodies over 1 MiB
/// are `invalid_request`.
#[tokio::test]
async fn json_body_rules() {
    let h = H::start().await;
    let r = h.send(h.http.post(h.url("/v1/sessions")).body("{}")).await;
    r.expect(400, "invalid_request");
    let r = h
        .send(
            h.http
                .post(h.url("/v1/sessions"))
                .header("content-type", "text/plain")
                .body("{}"),
        )
        .await;
    r.expect(400, "invalid_request");
    let r = h
        .send(
            h.http
                .post(h.url("/v1/sessions"))
                .header("content-type", "application/json")
                .body("{not json"),
        )
        .await;
    r.expect(400, "invalid_request");
    let big = vec![b' '; (1 << 20) + 1];
    let r = h
        .send(
            h.http
                .post(h.url("/v1/sessions"))
                .header("content-type", "application/json")
                .body(big),
        )
        .await;
    r.expect(400, "invalid_request");
    // Strict ids in bodies: uppercase hex.
    let r = h
        .post_json(
            "/v1/sessions",
            &json!({"account_id": "AB".repeat(32), "device_id": "00".repeat(16), "client_nonce": b64(&[0; 32])}),
        )
        .await;
    r.expect(400, "invalid_request");
}

fn b64(b: &[u8]) -> String {
    fsync_proto::json::b64_encode(b)
}

/// server.md S-7.12: per-IP bucket (10/s, burst 50): exceeding it is `rate_limited`
/// with `retry_after` and `Retry-After`; tokens refill with the clock.
#[tokio::test]
async fn per_ip_rate_limit() {
    let h = H::start_with(TestOptions {
        rate_limits: true,
        ..TestOptions::default()
    })
    .await;
    for _ in 0..50 {
        h.get("/.well-known/fsync.json").await.ok();
    }
    let r = h.get("/.well-known/fsync.json").await;
    r.expect(429, "rate_limited");
    assert_eq!(r.header("retry-after").as_deref(), Some("1"));
    assert_eq!(r.json()["retry_after"], 1);
    h.advance_secs(1);
    h.get("/.well-known/fsync.json").await.ok();
}

/// server.md S-7.12: a bogus `FSync`/`FSync-Link` credential does not exempt
/// routes that never authenticate (discovery, namespace lookup, `/oidc/*`, unknown routes)
/// from the per-IP bucket. Regression: those requests were never charged.
#[tokio::test]
async fn bogus_credentials_do_not_bypass_ip_limit() {
    let cases = [
        ("/.well-known/fsync.json", "FSync bogus"),
        ("/v1/namespaces/org.example.app", "FSync-Link bogus"),
        ("/oidc/jwks", "FSync bogus"),
        ("/nope", "FSync bogus"),
    ];
    for (path, auth) in cases {
        let h = H::start_with(TestOptions {
            rate_limits: true,
            ..TestOptions::default()
        })
        .await;
        let mut limited = 0;
        for _ in 0..60 {
            let r = h
                .send(h.http.get(h.url(path)).header("authorization", auth))
                .await;
            if r.status == 429 {
                assert_eq!(r.code(), "rate_limited");
                limited += 1;
            }
        }
        // Burst 50 of 60 (a token or two may refill while the loop runs).
        assert!(limited >= 5, "{path} with {auth}: {limited} limited");
    }
}

/// server.md S-7.2: the dev issuer's form and JSON endpoints do not read unbounded bodies.
/// Regression: the global `DefaultBodyLimit::disable()` let them buffer any size.
#[tokio::test]
async fn oidc_endpoints_bound_bodies() {
    let h = H::start().await;
    let big = vec![b'a'; 2 << 20];
    let r = h
        .send(
            h.http
                .post(h.url("/oidc/token"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(big.clone()),
        )
        .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"], "invalid_request");
    let mut j = b"{\"email\":\"a@b.c\",\"pad\":\"".to_vec();
    j.extend_from_slice(&big);
    j.extend_from_slice(b"\"}");
    let r = h
        .send(
            h.http
                .post(h.url("/oidc/test/token"))
                .header("content-type", "application/json")
                .body(j),
        )
        .await;
    assert_eq!(r.status, 400);
    // Small bodies still work.
    let r = h
        .send(
            h.http
                .post(h.url("/oidc/test/token"))
                .json(&json!({"email": "a@b.c"})),
        )
        .await;
    r.ok();
}

/// server.md S-7.8 / S-7.9: a panicking handler yields an `internal` problem that still
/// carries CORS headers. Regression: the panic layer sat outside the CORS layer.
#[tokio::test]
async fn panic_response_has_cors_headers() {
    use tower::ServiceExt;
    let h = H::start().await;
    let state = h.srv.server().state().clone();
    let routes = axum::Router::new().route(
        "/v1/test/panic",
        axum::routing::get(|| async {
            if true {
                panic!("boom");
            }
            ""
        }),
    );
    let app = fsync_server::http::with_middleware(routes, state);
    let resp = app
        .oneshot(
            axum::http::Request::get("/v1/test/panic")
                .header("origin", "https://app.example")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 500);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert!(resp.headers().contains_key("date"));
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["code"], "internal");
}
