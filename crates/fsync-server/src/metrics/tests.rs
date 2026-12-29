use super::*;
use crate::{Config, readiness::Check, testing::TestServer};
use axum::body::{Body, HttpBody, to_bytes};
use axum::routing::post;
use http_body_util::BodyExt;
use hyper::Request;
use tower::ServiceExt;

const TOKEN: &str = "only-for-testing-metrics-on-loopback";
const ADDRESS: &str = "127.0.0.1:9175";

#[test]
fn metrics_require_an_explicit_pair() {
    for (addr, path) in [
        (Some(ADDRESS), None),
        (None, Some("secret")),
        (Some(ADDRESS), Some("")),
        (Some("127.0.0.1:0"), Some("secret")),
        (Some("invalid"), Some("secret")),
    ] {
        let mut cfg = Config::default();
        let result = cfg.apply_env(|k| match k {
            "FSYNC_METRICS_LISTEN" => addr.map(String::from),
            "FSYNC_METRICS_TOKEN_FILE" => path.map(String::from),
            _ => None,
        });
        assert!(result.and_then(|_| cfg.validate()).is_err());
    }
    let mut cfg = Config::from_toml_str("[metrics]\ntoken_file='key'").unwrap();
    cfg.apply_env(|k| (k == "FSYNC_METRICS_LISTEN").then(|| ADDRESS.into()))
        .unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.metrics.listen.unwrap().port(), 9175);
    assert_eq!(cfg.metrics.token_file.unwrap(), Path::new("key"));
}

#[tokio::test]
async fn private_listener_rejects_bad_token_files_and_conflicting_addresses() {
    assert!(
        Listener::bind(&MetricsConfig::default())
            .await
            .unwrap()
            .is_none()
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("metrics");
    let mut cfg = MetricsConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        token_file: Some(file.clone()),
    };
    assert!(Listener::bind(&cfg).await.is_err());
    for bad in [
        "".into(),
        "x".repeat(31),
        "x".repeat(513),
        format!("{TOKEN}\nother"),
        format!("{TOKEN} "),
        format!("{TOKEN}\n\n"),
    ] {
        std::fs::write(&file, bad).unwrap();
        assert!(Listener::bind(&cfg).await.is_err());
    }
    std::fs::write(&file, format!("{TOKEN}\r\n")).unwrap();
    let bound = Listener::bind(&cfg).await.unwrap().unwrap();
    assert_eq!(bound.token, blake3::hash(TOKEN.as_bytes()));
    cfg.listen = Some(bound.socket.local_addr().unwrap());
    assert!(Listener::bind(&cfg).await.is_err());
}

#[tokio::test]
async fn separate_listener_serves_aggregate_data_only_to_the_collector() {
    let host = TestServer::start(Default::default()).await;
    let state = host.server().state().clone();
    let listener = Listener {
        socket: TcpListener::bind("127.0.0.1:0").await.unwrap(),
        token: blake3::hash(TOKEN.as_bytes()),
        traffic: Default::default(),
    };
    let url = format!("http://{}/metrics", listener.socket.local_addr().unwrap());
    let task = tokio::spawn(listener.run(state.clone()));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let public = client
        .get(format!("{}/metrics", host.origin()))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(public.status(), StatusCode::NOT_FOUND);
    for req in [
        client.get(&url),
        client.get(&url).bearer_auth("wrong"),
        client
            .get(&url)
            .bearer_auth(TOKEN)
            .header("Authorization", "Bearer other"),
    ] {
        let reply = req.send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(reply.headers()[header::WWW_AUTHENTICATE], "Bearer");
        assert_eq!(reply.text().await.unwrap(), "");
    }
    for req in [
        client.post(&url),
        client.get(format!("{url}?extra")),
        client.get(format!("{url}/other")),
    ] {
        assert_eq!(
            req.bearer_auth(TOKEN).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    state.stages.object.measure(std::future::ready(())).await;
    let sample = client.get(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(sample.status(), StatusCode::OK);
    assert_eq!(sample.headers()[header::CACHE_CONTROL], "no-store");
    assert!(
        sample.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .contains("version=0.0.4")
    );
    let report = sample.text().await.unwrap();
    assert!(report.contains("fsync_admitted 1\n"));
    assert!(report.contains("fsync_uploads_active 0\n"));
    assert!(report.contains("fsync_api_stage_operations_total{step=\"object_read\"} 1\n"));
    assert!(report.contains("fsync_api_stage_seconds_total{step=\"session_lookup\"} 0\n"));
    assert!(!report.contains("fsync_postgres_"));
    assert!(!report.contains(TOKEN) && !report.contains(host.origin()));
    // Nothing has probed this server, so it makes no claim either way.
    assert!(!report.contains("fsync_read"));
    let report = || exposition::render(&state, &Traffic::default());
    state.readiness.record(Ok(()));
    assert!(report().contains("fsync_ready 1\n"));
    assert!(report().contains("fsync_readiness_age_seconds "));
    assert!(!report().contains("fsync_readiness_failing{check=\"metadata\"} 1\n"));
    state.readiness.record(Err(Check::ObjectStore));
    assert!(report().contains("fsync_admitted 1\n") && report().contains("fsync_ready 0\n"));
    assert!(report().contains("fsync_readiness_failing{check=\"object_store\"} 1\n"));
    assert!(report().contains("fsync_readiness_failing{check=\"volume\"} 0\n"));
    state.readiness.record(Ok(()));
    state.coordination.stop();
    assert!(report().contains("fsync_ready 0\n"));
    let report = client
        .get(&url)
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(report.contains("fsync_admitted 0\n"));
    task.abort();
    let _ = task.await;
    host.shutdown().await;
}

#[tokio::test]
async fn declared_length_finishes_without_an_extra_poll_but_short_reads_do_not() {
    let stats = Arc::new(Traffic::default());
    let app = Router::new()
        .route(
            "/stream",
            post(|| async {
                (
                    [(header::CONTENT_LENGTH, "4")],
                    Body::from_stream(futures_util::stream::iter([Ok::<_, io::Error>("data")])),
                )
            }),
        )
        .route(
            "/short",
            post(|| async { ([(header::CONTENT_LENGTH, "9")], Body::from("data")) }),
        )
        .layer(axum::middleware::from_fn_with_state(
            stats.clone(),
            traffic::observe,
        ));
    for route in ["/stream", "/short"] {
        let request = Request::post(route).body(Body::empty()).unwrap();
        let mut body = app.clone().oneshot(request).await.unwrap().into_body();
        assert_eq!(
            body.frame().await.unwrap().unwrap().data_ref().unwrap(),
            "data"
        );
        // The transport stops polling after the declared body length.
        drop(body);
    }
    let mut sample = String::new();
    exposition::requests(&mut sample, &stats);
    assert!(sample.contains("fsync_http_request_duration_seconds_count{operation=\"other\"} 1\n"));
    assert!(sample.contains("fsync_http_interrupted_total{operation=\"other\"} 1\n"));
}

#[tokio::test]
async fn interrupted_before_headers_and_body_errors_do_not_complete_requests() {
    let stats = Arc::new(Traffic::default());
    let app = Router::new()
        .route("/pending", post(std::future::pending::<StatusCode>))
        .route(
            "/broken",
            post(|| async {
                Body::from_stream(futures_util::stream::iter([
                    Ok::<_, io::Error>("some bytes"),
                    Err(io::Error::other("incomplete")),
                ]))
            }),
        )
        .route("/readyz", post(|| async { StatusCode::OK }))
        .layer(axum::middleware::from_fn_with_state(
            stats.clone(),
            traffic::observe,
        ));
    let request = |path| Request::post(path).body(Body::empty()).unwrap();
    let mut pending = Box::pin(app.clone().oneshot(request("/pending")));
    assert!(futures_util::poll!(&mut pending).is_pending());
    drop(pending);
    let mut broken = app
        .clone()
        .oneshot(request("/broken"))
        .await
        .unwrap()
        .into_body();
    assert!(broken.frame().await.unwrap().is_ok());
    assert!(broken.frame().await.unwrap().is_err());
    assert!(broken.frame().await.is_none());
    let _ = app.oneshot(request("/readyz")).await.unwrap();
    let mut report = String::new();
    exposition::requests(&mut report, &stats);
    for line in [
        "fsync_http_interrupted_total{operation=\"other\"} 2",
        "fsync_http_in_flight{operation=\"other\"} 0",
        "fsync_http_responses_total{operation=\"other\",class=\"2xx\"} 1",
        "fsync_http_request_duration_seconds_count{operation=\"other\"} 0",
    ] {
        assert!(report.lines().any(|s| s == line), "{line}");
    }
}

#[tokio::test]
async fn native_transfers_are_distinct_from_encrypted_traffic_and_hide_all_path_fields() {
    use axum::routing::put;
    let stats = Arc::new(Traffic::default());
    let upload = || put(|_: axum::body::Bytes| async { StatusCode::NO_CONTENT });
    let app = Router::new()
        .route("/v1/filesystem/{id}/uploads/{upload}/{offset}", upload())
        .route(
            "/v1/filesystem/{id}/uploads/{upload}/{start}/{attempt}/{offset}",
            upload(),
        )
        .route("/v1/filesystem/{id}/read", post(|| async { "native file" }))
        .layer(axum::middleware::from_fn_with_state(
            stats.clone(),
            traffic::observe,
        ));
    for suffix in ["0", "0/private-attempt/4"] {
        let request = Request::put(format!(
            "/v1/filesystem/private-library/uploads/private-upload/{suffix}"
        ))
        .body(Body::from("test"))
        .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
    }
    let request = Request::post("/v1/filesystem/private-library/read")
        .body(Body::empty())
        .unwrap();
    let output = app.oneshot(request).await.unwrap();
    assert_eq!(
        to_bytes(output.into_body(), 32).await.unwrap(),
        "native file"
    );
    let mut report = String::new();
    exposition::requests(&mut report, &stats);
    assert!(
        report.contains("fsync_http_received_bytes_total{operation=\"filesystem_upload\"} 8\n")
    );
    assert!(report.contains("fsync_http_sent_bytes_total{operation=\"filesystem_download\"} 11\n"));
    assert!(report.contains("fsync_http_received_bytes_total{operation=\"upload\"} 0\n"));
    assert!(report.contains("fsync_http_sent_bytes_total{operation=\"download\"} 0\n"));
    assert!(!report.contains("private"));
}

#[tokio::test]
async fn streaming_counts_until_the_last_frame_and_reports_interruptions() {
    let stats = Arc::new(Traffic::default());
    let app = Router::new()
        .route(
            "/v1/spaces/{space_id}/chunks/read",
            post(|body: Body| async move {
                assert_eq!(body.size_hint().exact(), Some(3));
                assert_eq!(to_bytes(body, 4).await.unwrap(), "abc");
                Body::from_stream(futures_util::stream::iter([
                    Ok::<_, io::Error>("first"),
                    Ok("last"),
                ]))
            }),
        )
        .route(
            "/v1/spaces/{space_id}/log",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .layer(axum::middleware::from_fn_with_state(
            stats.clone(),
            traffic::observe,
        ));
    let request = || {
        Request::post("/v1/spaces/private-id/chunks/read?private-query")
            .body(Body::from("abc"))
            .unwrap()
    };
    let mut first = app.clone().oneshot(request()).await.unwrap().into_body();
    assert_eq!(
        first
            .frame()
            .await
            .unwrap()
            .unwrap()
            .data_ref()
            .unwrap()
            .len(),
        5
    );
    let sample = || {
        let mut out = String::new();
        exposition::requests(&mut out, &stats);
        out
    };
    assert!(sample().contains("fsync_http_in_flight{operation=\"download\"} 1\n"));
    drop(first);
    let second = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(to_bytes(second.into_body(), 10).await.unwrap(), "firstlast");
    let log = Request::post("/v1/spaces/private-id/log")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(log).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let report = sample();
    for line in [
        "fsync_http_received_bytes_total{operation=\"download\"} 6",
        "fsync_http_sent_bytes_total{operation=\"download\"} 14",
        "fsync_http_in_flight{operation=\"download\"} 0",
        "fsync_http_interrupted_total{operation=\"download\"} 1",
        "fsync_http_responses_total{operation=\"download\",class=\"2xx\"} 2",
        "fsync_http_request_duration_seconds_count{operation=\"download\"} 1",
        "fsync_http_request_duration_seconds_bucket{operation=\"download\",le=\"+Inf\"} 1",
        "fsync_http_request_duration_seconds_count{operation=\"commit\"} 1",
    ] {
        assert!(report.lines().any(|s| s == line), "{line}");
    }
    assert!(!report.contains("private"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pool_health_is_exported_without_names() {
    let dir = tempfile::tempdir().unwrap();
    let pool = dir.path().canonicalize().unwrap().join("pool");
    std::fs::create_dir(&pool).unwrap();
    let file = dir.path().join("storage.toml");
    std::fs::write(
        &file,
        format!("[pools.nas]\ndriver='filesystem'\nmount='local'\nroot={pool:?}\n"),
    )
    .unwrap();
    let mut options = crate::testing::TestOptions::default();
    options
        .config
        .get_or_insert_with(Config::default)
        .storage_file = Some(file);
    let host = TestServer::start(options).await;
    let state = host.server().state();
    let report = || exposition::render(state, &Default::default());
    assert!(report().contains("fsync_storage_pools{state=\"unavailable\"} 0\n"));
    std::fs::remove_dir_all(&pool).unwrap();
    for _ in 0..2 {
        assert!(state.pools.check().await.is_err());
    }
    let report = report();
    assert!(report.contains("fsync_storage_pools{state=\"available\"} 0\n"));
    assert!(report.contains("fsync_storage_pools{state=\"unavailable\"} 1\n"));
    assert!(!report.contains("nas"));
}
