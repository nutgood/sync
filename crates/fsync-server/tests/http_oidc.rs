//! The bundled dev OIDC issuer and ID-token verification for configured issuers
//! (spec 14.2; server.md S-13).

mod common;

use common::*;
use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::sig::SigKeyPair;
use fsync_proto::json::b64_encode;
use fsync_server::config::OidcIssuer;
use fsync_server::oidc_dev::pkce_challenge;
use fsync_server::testing::TestOptions;
use fsync_server::{Config, Server, ServerDeps};
use serde_json::json;

/// server.md S-13.1: discovery and JWKS of the dev issuer.
#[tokio::test]
async fn dev_issuer_discovery_and_jwks() {
    let h = H::start().await;
    let i = format!("{}/oidc", h.srv.url);
    let d = h.get("/oidc/.well-known/openid-configuration").await.ok();
    assert_eq!(d["issuer"], i);
    assert_eq!(d["authorization_endpoint"], format!("{i}/authorize"));
    assert_eq!(d["token_endpoint"], format!("{i}/token"));
    assert_eq!(d["jwks_uri"], format!("{i}/jwks"));
    assert_eq!(d["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(d["id_token_signing_alg_values_supported"], json!(["ES256"]));
    let j = h.get("/oidc/jwks").await.ok();
    let k = &j["keys"][0];
    assert_eq!(
        (
            k["kty"].as_str(),
            k["crv"].as_str(),
            k["alg"].as_str(),
            k["use"].as_str()
        ),
        (Some("EC"), Some("P-256"), Some("ES256"), Some("sig"))
    );
    assert_eq!(k["kid"].as_str().unwrap().len(), 16);
    assert_eq!(
        fsync_proto::json::b64_decode(k["x"].as_str().unwrap())
            .unwrap()
            .len(),
        32
    );
}

fn enc<K: AsRef<str>, V: AsRef<str>>(pairs: &[(K, V)]) -> String {
    use fsync_server::oidc_dev::percent_encode;
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                percent_encode(k.as_ref()),
                percent_encode(v.as_ref())
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn form_req<K: AsRef<str>, V: AsRef<str>>(
    rb: reqwest::RequestBuilder,
    pairs: &[(K, V)],
) -> reqwest::RequestBuilder {
    rb.header("content-type", "application/x-www-form-urlencoded")
        .body(enc(pairs))
}

fn parse_query(loc: &str) -> std::collections::HashMap<String, String> {
    let q = loc.split_once('?').map(|x| x.1).unwrap_or("");
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| {
            let mut out = Vec::new();
            let b = v.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' {
                    out.push(
                        u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16)
                            .unwrap(),
                    );
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            (k.to_string(), String::from_utf8(out).unwrap())
        })
        .collect()
}

/// spec 14.2 "authorization code flow and PKCE" / server.md S-13.1: authorize form,
/// redirect with code and state, token exchange with S256 verification, single-use and
/// 60-second codes; the ID token is accepted by the instance.
#[tokio::test]
async fn authorization_code_flow_with_pkce() {
    let h = H::start().await;
    let verifier = "v".repeat(20) + &"w".repeat(30);
    let challenge = pkce_challenge(&verifier);
    let params = [
        ("response_type", "code"),
        ("client_id", "app"),
        ("redirect_uri", "http://127.0.0.1:9/cb?x=1"),
        ("scope", "openid email"),
        ("state", "st&1"),
        ("nonce", "n1"),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    let r = h
        .send(
            h.http
                .get(format!("{}?{}", h.url("/oidc/authorize"), enc(&params))),
        )
        .await;
    assert_eq!(r.status, 200);
    let html = String::from_utf8(r.body.clone()).unwrap();
    assert!(html.contains("name=\"email\"") && html.contains("st&amp;1"));
    // Invalid requests: 400 text.
    let mut bad = params.to_vec();
    bad[7] = ("code_challenge_method", "plain");
    assert_eq!(
        h.send(
            h.http
                .get(format!("{}?{}", h.url("/oidc/authorize"), enc(&bad)))
        )
        .await
        .status,
        400
    );
    let mut bad = params.to_vec();
    bad[3] = ("scope", "email");
    assert_eq!(
        h.send(
            h.http
                .get(format!("{}?{}", h.url("/oidc/authorize"), enc(&bad)))
        )
        .await
        .status,
        400
    );

    let mut form = params.to_vec();
    form.push(("email", "Dev@Example.org"));
    let r = h
        .send(form_req(h.http.post(h.url("/oidc/authorize")), &form))
        .await;
    assert_eq!(r.status, 302);
    let loc = r.header("location").unwrap();
    assert!(loc.starts_with("http://127.0.0.1:9/cb?x=1&code="));
    let q = parse_query(&loc);
    assert_eq!(q["state"], "st&1");
    let code = q["code"].clone();
    let tok = |code: &str, verifier: &str, redirect: &str| {
        let h = &h;
        let form = vec![
            ("grant_type".to_string(), "authorization_code".to_string()),
            ("code".to_string(), code.to_string()),
            ("redirect_uri".to_string(), redirect.to_string()),
            ("client_id".to_string(), "app".to_string()),
            ("code_verifier".to_string(), verifier.to_string()),
        ];
        async move {
            h.send(form_req(h.http.post(h.url("/oidc/token")), &form))
                .await
        }
    };
    // Wrong verifier burns the code.
    let r = tok(&code, &"x".repeat(50), "http://127.0.0.1:9/cb?x=1").await;
    assert_eq!(
        (r.status, r.json()["error"].as_str()),
        (400, Some("invalid_grant"))
    );
    let r = tok(&code, &verifier, "http://127.0.0.1:9/cb?x=1").await;
    assert_eq!(r.json()["error"], "invalid_grant", "single use");

    // A fresh code: success.
    let r = h
        .send(form_req(h.http.post(h.url("/oidc/authorize")), &form))
        .await;
    let code = parse_query(&r.header("location").unwrap())["code"].clone();
    let r = tok(&code, &verifier, "http://127.0.0.1:9/other").await;
    assert_eq!(
        r.json()["error"],
        "invalid_grant",
        "redirect_uri must match"
    );
    let r = h
        .send(form_req(h.http.post(h.url("/oidc/authorize")), &form))
        .await;
    let code = parse_query(&r.header("location").unwrap())["code"].clone();
    let v = tok(&code, &verifier, "http://127.0.0.1:9/cb?x=1")
        .await
        .ok();
    assert_eq!(v["token_type"], "Bearer");
    assert_eq!(v["expires_in"], 3600);
    let id_token = v["id_token"].as_str().unwrap().to_string();
    // The token creates an account (verified email, nonce carried).
    let payload: serde_json::Value = serde_json::from_slice(
        &fsync_proto::json::b64_decode(id_token.split('.').nth(1).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(payload["nonce"], "n1");
    assert_eq!(payload["aud"], "app");
    assert_eq!(payload["email_verified"], true);
    let dev = Dev::new();
    let e0 = entry0(
        &dev,
        &KemKeyPair::generate().unwrap(),
        Some(&SigKeyPair::generate().unwrap()),
        None,
    );
    h.post_json(
        "/v1/accounts",
        &json!({"id_token": id_token, "entry": b64_encode(&e0), "master_blob": b64_encode(b"m")}),
    )
    .await
    .ok();
    // Codes expire after 60 s.
    let r = h
        .send(form_req(h.http.post(h.url("/oidc/authorize")), &form))
        .await;
    let code = parse_query(&r.header("location").unwrap())["code"].clone();
    h.advance_secs(61);
    let r = tok(&code, &verifier, "http://127.0.0.1:9/cb?x=1").await;
    assert_eq!(r.json()["error"], "invalid_grant");
    // Unsupported grant type.
    let r = h
        .send(form_req(
            h.http.post(h.url("/oidc/token")),
            &[("grant_type", "password")],
        ))
        .await;
    assert_eq!(r.json()["error"], "unsupported_grant_type");
}

/// server.md S-13.1: `POST /oidc/test/token` (enabled by `TestServer`); tokens are
/// Clock-based, so advancing the clock expires them (S-13.3).
#[tokio::test]
async fn test_token_endpoint_and_expiry() {
    let h = H::start().await;
    let v = h
        .post_json(
            "/oidc/test/token",
            &json!({"email": "t@x.org", "ttl_secs": 120}),
        )
        .await
        .ok();
    let tok = v["id_token"].as_str().unwrap().to_string();
    let dev = Dev::new();
    let mk = || {
        entry0(
            &dev,
            &KemKeyPair::generate().unwrap(),
            Some(&SigKeyPair::generate().unwrap()),
            None,
        )
    };
    h.advance_secs(120 + 61);
    h.post_json(
        "/v1/accounts",
        &json!({"id_token": tok, "entry": b64_encode(&mk()), "master_blob": b64_encode(b"m")}),
    )
    .await
    .expect(401, "unauthorized");
    // An unverified email still identifies, but is not recorded as the account email.
    let v = h
        .post_json(
            "/oidc/test/token",
            &json!({"email": "u@x.org", "email_verified": false}),
        )
        .await
        .ok();
    let dev2 = Dev::new();
    let e0 = entry0(
        &dev2,
        &KemKeyPair::generate().unwrap(),
        Some(&SigKeyPair::generate().unwrap()),
        None,
    );
    let r = h
        .post_json(
            "/v1/accounts",
            &json!({"id_token": v["id_token"], "entry": b64_encode(&e0), "master_blob": b64_encode(b"m")}),
        )
        .await;
    let id: [u8; 32] = hex::decode(r.ok()["account_id"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let s = h
        .session_for(&id, &dev2, Some(v["id_token"].as_str().unwrap().into()))
        .await;
    assert_eq!(h.sget(&s, "/v1/me").await.ok()["email"], "");
}

/// server.md S-13.1: the test endpoint exists only with `oidc.dev_test_endpoints`, and
/// `/oidc` only with the dev issuer enabled.
#[tokio::test]
async fn test_endpoint_disabled_by_default() {
    use tower::ServiceExt;
    let d = tempfile::tempdir().unwrap();
    let mut cfg = Config {
        data_dir: d.path().to_path_buf(),
        ..Config::default()
    };
    cfg.workers.enabled = false;
    let deps = ServerDeps::from_config(&cfg).await.unwrap();
    let app = Server::new(cfg.clone(), deps).await.unwrap().router();
    let req = axum::http::Request::post("/oidc/test/token")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(r#"{"email":"a@b.c"}"#))
        .unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 404);
    let req = axum::http::Request::get("/oidc/jwks")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), 200);

    cfg.oidc.dev_issuer = false;
    let d2 = tempfile::tempdir().unwrap();
    cfg.data_dir = d2.path().to_path_buf();
    let deps = ServerDeps::from_config(&cfg).await.unwrap();
    let app = Server::new(cfg, deps).await.unwrap().router();
    let req = axum::http::Request::get("/oidc/jwks")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 404);
    let req = axum::http::Request::get("/.well-known/fsync.json")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["issuers"], json!([]));
}

/// server.md S-13.2 / S-13.3: a configured external issuer (keys from its discovery
/// `jwks_uri`), with `aud` checked against `audiences`; unknown issuers are refused.
#[tokio::test]
async fn configured_issuer_verification() {
    let idp = H::start().await; // acts as the external issuer
    let issuer = format!("{}/oidc", idp.srv.url);
    let mut cfg = Config::default();
    cfg.oidc.issuers = vec![OidcIssuer {
        issuer: issuer.clone(),
        audiences: Some(vec!["app-a".into()]),
    }];
    let h = H::start_with(TestOptions {
        config: Some(cfg),
        ..TestOptions::default()
    })
    .await;
    let disc = h.get("/.well-known/fsync.json").await.ok();
    assert_eq!(disc["issuers"][0], issuer);
    let mk = || {
        let dev = Dev::new();
        entry0(
            &dev,
            &KemKeyPair::generate().unwrap(),
            Some(&SigKeyPair::generate().unwrap()),
            None,
        )
    };
    let create = |tok: String| {
        let h = &h;
        let e0 = mk();
        async move {
            h.post_json(
                "/v1/accounts",
                &json!({"id_token": tok, "entry": b64_encode(&e0), "master_blob": b64_encode(b"m")}),
            )
            .await
        }
    };
    create(idp.srv.mint_id_token("ext@x.org", "app-b"))
        .await
        .expect(401, "unauthorized");
    create(idp.srv.mint_id_token("ext@x.org", "app-a"))
        .await
        .ok();
    // A third, unconfigured issuer.
    let other = H::start().await;
    create(other.srv.mint_id_token("ext2@x.org", "app-a"))
        .await
        .expect(401, "unauthorized");
}

/// server.md S-13.3 / S-7.10: while an issuer does not answer, every call that takes an ID
/// token is `unavailable` with `Retry-After`. Nothing runs or is stored for its key, so the
/// same request succeeds later. An invalid token is still `unauthorized`.
#[tokio::test]
async fn an_issuer_outage_is_not_an_unauthorized_token() {
    use axum::{Json, Router, http::StatusCode, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    };

    // An issuer that can stop answering, signing with the keys of `idp`.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}/oidc", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key.der");
    let idp = fsync_server::oidc_dev::DevIssuer::load_or_create(
        &key,
        issuer.clone(),
        Arc::new(fsync_server::SystemClock),
    )
    .unwrap();
    let up = Arc::new(AtomicBool::new(false));
    let (disc, jwks, answers) = (
        json!({"issuer": issuer, "jwks_uri": format!("{issuer}/jwks")}),
        idp.jwks_json(),
        up.clone(),
    );
    let app = Router::new()
        .route(
            "/oidc/.well-known/openid-configuration",
            get(move || async move {
                if answers.load(SeqCst) {
                    Ok(Json(disc))
                } else {
                    Err(StatusCode::SERVICE_UNAVAILABLE)
                }
            }),
        )
        .route("/oidc/jwks", get(move || async move { Json(jwks) }));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let mut cfg = Config::default();
    cfg.oidc.issuers = vec![OidcIssuer {
        issuer,
        audiences: None,
    }];
    let h = H::start_with(TestOptions {
        config: Some(cfg),
        ..TestOptions::default()
    })
    .await;
    let a = h.create_person("a@x.org").await;

    let dev = Dev::new();
    let e0 = entry0(
        &dev,
        &KemKeyPair::generate().unwrap(),
        Some(&SigKeyPair::generate().unwrap()),
        None,
    );
    let calls = |token: &str| {
        let keys = |k: &[u8]| b64_encode(k);
        [
            (
                "/v1/accounts",
                json!({"id_token": token, "entry": b64_encode(&e0), "master_blob": b64_encode(b"m")}),
            ),
            (
                "/v1/sessions",
                json!({"id_token": token, "account_id": a.hex(), "device_id": hex::encode(a.dev.id),
                       "client_nonce": b64_encode(&[7; 32])}),
            ),
            (
                "/v1/enrollments",
                json!({"id_token": token, "device_id": hex::encode(dev.id),
                       "dkem_public": keys(dev.kem.public_key().as_bytes()),
                       "dsig_public": keys(dev.sig.public_key().as_bytes()),
                       "client_id": "app", "namespace": "org.example.app",
                       "requested_key": "own"}),
            ),
            ("/v1/recovery/master-blob", json!({"id_token": token})),
            ("/v1/me/reset", json!({"id_token": token})),
        ]
    };
    let valid = idp.mint("b@x.org", "app", true, 3600, None).unwrap();
    let chain = format!("/v1/accounts/{}/chain", a.hex());
    for (token, status, code) in [
        (valid.as_str(), 503, "unavailable"),
        ("not-a-token", 401, "unauthorized"),
    ] {
        for key in [None, Some("k")] {
            for (path, body) in calls(token) {
                let mut rb = h.http.post(h.url(path)).json(&body);
                if let Some(key) = key {
                    rb = rb.header("idempotency-key", key);
                }
                let r = h.send(rb).await;
                r.expect(status, code);
                assert_eq!(r.header("retry-after").is_some(), status == 503, "{path}");
                // The cause can name internal addresses. It is only logged.
                assert!(!String::from_utf8_lossy(&r.body).contains("127.0.0.1"));
            }
        }
        let rb = h.http.get(h.url(&chain)).header("fsync-id-token", token);
        h.send(rb).await.expect(status, code);
    }

    // The issuer answers again. The first attempt left nothing behind for its key.
    up.store(true, SeqCst);
    let (path, body) = calls(&valid)[0].clone();
    let retry = || {
        h.http
            .post(h.url(path))
            .header("idempotency-key", "k")
            .json(&body)
    };
    let started = std::time::Instant::now();
    let first = loop {
        let r = h.send(retry()).await;
        if r.status != 503 {
            break r;
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    };
    first.ok();
    assert_eq!(h.send(retry()).await.body, first.body);
}
