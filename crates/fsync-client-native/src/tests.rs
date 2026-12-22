//! Transport, realtime, handle and dev-issuer tests against local axum / raw TCP servers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message as WsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use base64::Engine as _;
use fsync_client::{
    AccountStatus, HttpRequest, Method, RealtimeConnection, SyncConfig, Transport, TransportError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::dev_oidc::{self, DevIssuerTokens};
use crate::{NativeError, NativeHandle, ReqwestTransport, TransportOptions, WsConnection};

async fn serve(app: Router) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    addr
}

fn req(method: Method, url: String) -> HttpRequest {
    HttpRequest {
        method,
        url,
        headers: Vec::new(),
        body: Vec::new(),
        timeout_ms: 10_000,
    }
}

// ------------------------------------------------------------------ HTTP (C-19.1)

async fn echo(method: axum::http::Method, headers: HeaderMap, body: Bytes) -> Response {
    let mut hs: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    hs.sort();
    let doc = serde_json::json!({
        "method": method.as_str(),
        "headers": hs,
        "body": hex::encode(&body),
    });
    (
        StatusCode::OK,
        [("X-Mixed-Case", "1")],
        axum::response::AppendHeaders([("x-multi", "a"), ("x-multi", "b")]),
        serde_json::to_vec(&doc).unwrap(),
    )
        .into_response()
}

fn http_app() -> Router {
    Router::new()
        .route("/echo", any(echo))
        .route(
            "/redirect/{code}",
            any(|AxPath(code): AxPath<u16>| async move {
                (
                    StatusCode::from_u16(code).unwrap(),
                    [(header::LOCATION, "/echo")],
                    "moved",
                )
            }),
        )
        .route(
            "/status/{code}",
            get(|AxPath(code): AxPath<u16>| async move {
                (
                    StatusCode::from_u16(code).unwrap(),
                    [(header::CONTENT_TYPE, "application/problem+json")],
                    format!("{{\"code\":{code}}}"),
                )
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "late"
            }),
        )
        .route("/big", get(|| async { vec![7u8; 3 << 20] }))
        .route(
            "/stream-big",
            get(|| async {
                // No content-length: chunked, so the cap is enforced while streaming.
                let chunks =
                    (0..64).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![1u8; 64 << 10])));
                axum::body::Body::from_stream(futures_util::stream::iter(chunks))
            }),
        )
}

/// client.md C-19.1: method, ordered request headers and body reach the server; any
/// status is a response; response header names are lowercased.
#[tokio::test]
async fn http_roundtrip() {
    let addr = serve(http_app()).await;
    let t = ReqwestTransport::new().unwrap();
    for m in [Method::Get, Method::Post, Method::Put, Method::Delete] {
        let mut r = req(m, format!("http://{addr}/echo"));
        r.headers = vec![
            ("authorization".into(), "FSync tok".into()),
            ("x-fsync-mac".into(), "abc".into()),
            ("content-type".into(), "application/cbor".into()),
        ];
        if matches!(m, Method::Post | Method::Put) {
            r.body = vec![0, 1, 2, 0xff];
        }
        let resp = t.http(r).await.unwrap();
        assert_eq!(resp.status, 200);
        let v: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["method"], m.as_str());
        let hs: HashMap<String, String> =
            serde_json::from_value::<Vec<(String, String)>>(v["headers"].clone())
                .unwrap()
                .into_iter()
                .collect();
        assert_eq!(hs["authorization"], "FSync tok");
        assert_eq!(hs["x-fsync-mac"], "abc");
        if matches!(m, Method::Post | Method::Put) {
            assert_eq!(v["body"], "000102ff");
            assert_eq!(hs["content-length"], "4");
        } else {
            assert_eq!(v["body"], "");
        }
        assert!(
            resp.headers
                .iter()
                .all(|(k, _)| *k == k.to_ascii_lowercase())
        );
        assert_eq!(resp.header("x-mixed-case"), Some("1"));
        let multi: Vec<&str> = resp
            .headers
            .iter()
            .filter(|(k, _)| k == "x-multi")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(multi, vec!["a", "b"]);
    }
}

/// client.md C-2.2 / C-19.1: redirects are never followed; `307` (and every other 3xx)
/// reaches the core with its `location`, for GET and for state-changing methods.
#[tokio::test]
async fn http_redirects_are_surfaced() {
    let addr = serve(http_app()).await;
    let t = ReqwestTransport::new().unwrap();
    for code in [301u16, 302, 303, 307, 308] {
        for m in [Method::Get, Method::Post] {
            let resp = t
                .http(req(m, format!("http://{addr}/redirect/{code}")))
                .await
                .unwrap();
            assert_eq!(resp.status, code, "{m:?} {code}");
            assert_eq!(resp.header("location"), Some("/echo"));
            assert_eq!(resp.body, b"moved");
        }
    }
}

/// client.md C-2.2: error statuses are responses, not transport errors.
#[tokio::test]
async fn http_error_status_is_ok() {
    let addr = serve(http_app()).await;
    let t = ReqwestTransport::new().unwrap();
    for code in [400u16, 401, 404, 409, 429, 500, 503] {
        let resp = t
            .http(req(Method::Get, format!("http://{addr}/status/{code}")))
            .await
            .unwrap();
        assert_eq!(resp.status, code);
        assert_eq!(
            resp.header("content-type"),
            Some("application/problem+json")
        );
    }
}

/// client.md C-19.1: the per-request timeout comes from `timeout_ms` and maps to `Timeout`.
#[tokio::test]
async fn http_timeout() {
    let addr = serve(http_app()).await;
    let t = ReqwestTransport::new().unwrap();
    let mut r = req(Method::Get, format!("http://{addr}/slow"));
    r.timeout_ms = 200;
    let t0 = std::time::Instant::now();
    assert_eq!(t.http(r).await, Err(TransportError::Timeout));
    assert!(t0.elapsed() < Duration::from_secs(3));
}

/// client.md C-19.1: a connect failure is `Unavailable` (nothing was delivered).
#[tokio::test]
async fn http_connect_refused_is_unavailable() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let t = ReqwestTransport::new().unwrap();
    let r = t.http(req(Method::Post, format!("http://{addr}/x"))).await;
    assert!(matches!(r, Err(TransportError::Unavailable(_))), "{r:?}");
}

/// client.md C-19.1 adversarial: a connection reset mid-response is `Broken` (outcome
/// unknown).
#[tokio::test]
async fn http_reset_mid_body_is_broken() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\npartial")
                .await;
            drop(s);
        }
    });
    let t = ReqwestTransport::new().unwrap();
    let r = t.http(req(Method::Post, format!("http://{addr}/x"))).await;
    assert!(matches!(r, Err(TransportError::Broken(_))), "{r:?}");
}

/// client.md C-19.1 adversarial: garbage instead of an HTTP response is `Broken`.
#[tokio::test]
async fn http_garbage_response_is_broken() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"\x00\x01garbage\r\n\r\n").await;
        }
    });
    let t = ReqwestTransport::new().unwrap();
    let r = t.http(req(Method::Get, format!("http://{addr}/x"))).await;
    assert!(matches!(r, Err(TransportError::Broken(_))), "{r:?}");
}

/// Response bodies beyond the configured cap are refused (`Broken`), with or without a
/// content-length.
#[tokio::test]
async fn http_response_cap() {
    let addr = serve(http_app()).await;
    let t = ReqwestTransport::with_options(TransportOptions {
        max_response_bytes: 1 << 20,
        ..TransportOptions::default()
    })
    .unwrap();
    for path in ["big", "stream-big"] {
        let r = t
            .http(req(Method::Get, format!("http://{addr}/{path}")))
            .await;
        assert!(matches!(r, Err(TransportError::Broken(_))), "{path}: {r:?}");
    }
    let t = ReqwestTransport::new().unwrap();
    let r = t
        .http(req(Method::Get, format!("http://{addr}/stream-big")))
        .await
        .unwrap();
    assert_eq!(r.body.len(), 4 << 20);
}

/// client.md C-19.1: requests that cannot be built (bad URL, bad header) fail without
/// sending anything.
#[tokio::test]
async fn http_invalid_request() {
    let t = ReqwestTransport::new().unwrap();
    let r = t.http(req(Method::Get, "not a url".into())).await;
    assert!(matches!(r, Err(TransportError::Unavailable(_))), "{r:?}");
    let mut r = req(Method::Get, "http://127.0.0.1:1/".into());
    r.headers.push(("bad header".into(), "v".into()));
    assert!(matches!(
        t.http(r).await,
        Err(TransportError::Unavailable(_))
    ));
    let mut r = req(Method::Get, "http://127.0.0.1:1/".into());
    r.headers.push(("x".into(), "line\nbreak".into()));
    assert!(matches!(
        t.http(r).await,
        Err(TransportError::Unavailable(_))
    ));
}

/// client.md C-19.1: the https path builds a rustls client (aws-lc-rs provider; no
/// provider conflict with tokio-tungstenite) and a TLS failure maps to a transport error.
#[tokio::test]
async fn https_handshake_failure() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 400 Not TLS\r\n\r\n").await;
        }
    });
    let t = ReqwestTransport::new().unwrap();
    let r = t.http(req(Method::Get, format!("https://{addr}/"))).await;
    assert!(
        matches!(
            r,
            Err(TransportError::Unavailable(_) | TransportError::Broken(_))
        ),
        "{r:?}"
    );
    let r = t.connect_realtime(&format!("wss://{addr}/")).await;
    assert!(
        matches!(
            r,
            Err(TransportError::Unavailable(_) | TransportError::Broken(_))
        ),
        "{r:?}"
    );
}

// ------------------------------------------------------------------ realtime (C-19.2)

async fn ws_handler(ws: WebSocketUpgrade) -> Response {
    ws.protocols([crate::SUBPROTOCOL])
        .max_message_size(64 << 20)
        .max_frame_size(64 << 20)
        .on_upgrade(ws_session)
}

async fn ws_session(mut sock: WebSocket) {
    let proto = sock
        .protocol()
        .and_then(|p| p.to_str().ok())
        .unwrap_or("")
        .to_string();
    while let Some(Ok(m)) = sock.recv().await {
        let WsMsg::Binary(b) = m else { continue };
        let reply: Vec<WsMsg> = match &b[..] {
            b"proto" => vec![WsMsg::Binary(Bytes::from(proto.clone()))],
            b"text" => vec![
                WsMsg::Text("hello".into()),
                WsMsg::Binary(Bytes::from_static(b"after-text")),
            ],
            b"ping" => {
                for m in [
                    WsMsg::Ping(Bytes::from_static(b"p")),
                    WsMsg::Pong(Bytes::from_static(b"q")),
                ] {
                    if sock.send(m).await.is_err() {
                        return;
                    }
                }
                // The client must answer the Ping with a Pong carrying the same payload
                // (tungstenite queues it; `recv` must keep flushing it).
                let answered = tokio::time::timeout(Duration::from_secs(5), async {
                    while let Some(Ok(m)) = sock.recv().await {
                        if let WsMsg::Pong(p) = m {
                            return &p[..] == b"p";
                        }
                    }
                    false
                })
                .await
                .unwrap_or(false);
                vec![WsMsg::Binary(Bytes::from_static(if answered {
                    b"after-ping"
                } else {
                    b"no-pong"
                }))]
            }
            b"big" => vec![WsMsg::Binary(Bytes::from(vec![9u8; 20 << 20]))],
            b"close" => {
                let _ = sock.send(WsMsg::Close(None)).await;
                return;
            }
            b"drop" => return,
            b"silent" => vec![],
            _ => vec![WsMsg::Binary(b.clone())],
        };
        for r in reply {
            if sock.send(r).await.is_err() {
                return;
            }
        }
    }
}

fn ws_app() -> Router {
    Router::new().route("/v1/realtime", get(ws_handler)).route(
        "/noproto",
        get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(ws_session) }),
    )
}

async fn ws(addr: SocketAddr) -> WsConnection {
    ReqwestTransport::new()
        .unwrap()
        .connect_realtime(&format!("ws://{addr}/v1/realtime"))
        .await
        .unwrap()
}

/// client.md C-19.2: the connection offers `fsync.v1` and binary messages round-trip.
#[tokio::test]
async fn ws_roundtrip_and_subprotocol() {
    let addr = serve(ws_app()).await;
    let c = ws(addr).await;
    c.send(b"proto".to_vec()).await.unwrap();
    assert_eq!(
        c.recv().await.unwrap(),
        Some(crate::SUBPROTOCOL.as_bytes().to_vec())
    );
    for msg in [vec![], vec![0u8, 1, 2, 3], vec![0xa5; 100_000]] {
        c.send(msg.clone()).await.unwrap();
        assert_eq!(c.recv().await.unwrap(), Some(msg));
    }
    c.close().await;
}

/// client.md C-19.2: the response MUST select the subprotocol, else `Broken`.
#[tokio::test]
async fn ws_requires_subprotocol() {
    let addr = serve(ws_app()).await;
    let t = ReqwestTransport::new().unwrap();
    let r = t.connect_realtime(&format!("ws://{addr}/noproto")).await;
    assert!(matches!(r, Err(TransportError::Broken(_))), "{r:?}");
}

/// client.md C-19.2 adversarial: a server that selects another subprotocol is refused.
#[tokio::test]
async fn ws_wrong_subprotocol_is_broken() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = vec![0u8; 8192];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]).to_string();
            let key = text
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap_or_default();
            let accept =
                tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {accept}\r\nsec-websocket-protocol: other.v1\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes()).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
    let t = ReqwestTransport::new().unwrap();
    let r = t.connect_realtime(&format!("ws://{addr}/")).await;
    assert!(matches!(r, Err(TransportError::Broken(_))), "{r:?}");
}

/// client.md C-19.2: connect failures and non-101 answers are transport errors.
#[tokio::test]
async fn ws_connect_failures() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = l.local_addr().unwrap();
    drop(l);
    let t = ReqwestTransport::new().unwrap();
    let r = t
        .connect_realtime(&format!("ws://{dead}/v1/realtime"))
        .await;
    assert!(matches!(r, Err(TransportError::Unavailable(_))), "{r:?}");
    let addr = serve(ws_app()).await;
    let r = t
        .connect_realtime(&format!("ws://{addr}/nothing-here"))
        .await;
    assert!(matches!(r, Err(TransportError::Unavailable(_))), "{r:?}");
    let r = t.connect_realtime("not a url").await;
    assert!(r.is_err());
}

/// client.md C-19.2: a silent server never completing the handshake hits the connect
/// timeout.
#[tokio::test]
async fn ws_handshake_timeout() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            held.push(s);
        }
    });
    let t = ReqwestTransport::with_options(TransportOptions {
        connect_timeout_ms: 300,
        ..TransportOptions::default()
    })
    .unwrap();
    let r = t.connect_realtime(&format!("ws://{addr}/")).await;
    assert_eq!(r.err(), Some(TransportError::Timeout));
}

/// client.md C-19.2: text messages are `Broken`; WebSocket pings/pongs are skipped, and a
/// server Ping is answered with a matching Pong while `recv` waits (the server only sends
/// `after-ping` once that Pong arrived).
#[tokio::test]
async fn ws_text_and_control_frames() {
    let addr = serve(ws_app()).await;
    let c = ws(addr).await;
    c.send(b"ping".to_vec()).await.unwrap();
    assert_eq!(c.recv().await.unwrap(), Some(b"after-ping".to_vec()));
    c.send(b"text".to_vec()).await.unwrap();
    assert!(matches!(c.recv().await, Err(TransportError::Broken(_))));
}

/// client.md C-2.3 / C-19.2: `Ok(None)` when the peer closes (Close frame or EOF).
#[tokio::test]
async fn ws_peer_close() {
    let addr = serve(ws_app()).await;
    let c = ws(addr).await;
    c.send(b"close".to_vec()).await.unwrap();
    assert_eq!(c.recv().await.unwrap(), None);
    assert_eq!(c.recv().await.unwrap(), None);
    assert!(c.send(b"x".to_vec()).await.is_err());

    let c = ws(addr).await;
    c.send(b"drop".to_vec()).await.unwrap();
    let r = c.recv().await;
    assert!(
        matches!(r, Ok(None) | Err(TransportError::Broken(_))),
        "{r:?}"
    );
}

/// client.md C-2.3: `close()` is idempotent, resolves a pending `recv()` with `Ok(None)`,
/// and later sends fail.
#[tokio::test]
async fn ws_close_wakes_pending_recv() {
    let addr = serve(ws_app()).await;
    let c = Arc::new(ws(addr).await);
    let c2 = c.clone();
    let pending = tokio::spawn(async move { c2.recv().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.close().await;
    let r = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .expect("recv still pending after close")
        .unwrap();
    assert_eq!(r, Ok(None));
    c.close().await;
    assert!(c.send(b"x".to_vec()).await.is_err());
    assert_eq!(c.recv().await, Ok(None));
}

/// client.md C-2.3: `send` and `recv` run concurrently on one connection.
#[tokio::test]
async fn ws_concurrent_send_recv() {
    let addr = serve(ws_app()).await;
    let c = Arc::new(ws(addr).await);
    let r = c.clone();
    let reader = tokio::spawn(async move {
        let mut got = Vec::new();
        for _ in 0..50 {
            got.push(r.recv().await.unwrap().unwrap());
        }
        got
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    for i in 0u32..50 {
        c.send(i.to_be_bytes().to_vec()).await.unwrap();
    }
    let got = reader.await.unwrap();
    let want: Vec<Vec<u8>> = (0u32..50).map(|i| i.to_be_bytes().to_vec()).collect();
    assert_eq!(got, want);
}

/// server.md S-11.1: pushes may exceed tungstenite's default 16 MiB frame limit; the
/// connection accepts them up to the configured cap and refuses larger ones.
#[tokio::test]
async fn ws_large_messages_and_cap() {
    let addr = serve(ws_app()).await;
    let c = ws(addr).await;
    c.send(b"big".to_vec()).await.unwrap();
    assert_eq!(c.recv().await.unwrap().map(|b| b.len()), Some(20 << 20));

    let t = ReqwestTransport::with_options(TransportOptions {
        max_realtime_message_bytes: 1 << 20,
        ..TransportOptions::default()
    })
    .unwrap();
    let c = t
        .connect_realtime(&format!("ws://{addr}/v1/realtime"))
        .await
        .unwrap();
    c.send(b"big".to_vec()).await.unwrap();
    assert!(matches!(c.recv().await, Err(TransportError::Broken(_))));
}

// ------------------------------------------------------------------ NativeHandle (C-19.5)

fn discovery(origin: &str) -> serde_json::Value {
    serde_json::json!({
        "versions": ["1"],
        "api": format!("{origin}/v1"),
        "realtime": format!("{origin}/v1/realtime"),
        "profile": "single-node",
        "issuers": [format!("{origin}/oidc")],
        "suites": [{"id": 1, "name": "suite-1"}],
        "regions": ["default"],
        "limits": {
            "max_batch_bytes": 1048576,
            "max_chunk_bytes": 4194304,
            "max_manifest_bytes": 1048576,
            "edge_slice": 5000,
            "min_pack_bytes": 0
        },
        "metering_keys": []
    })
}

async fn discovery_server(hits: Arc<AtomicUsize>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", l.local_addr().unwrap());
    let doc = serde_json::to_vec(&discovery(&origin)).unwrap();
    let app = Router::new().route(
        "/.well-known/fsync.json",
        get(move || {
            hits.fetch_add(1, Ordering::SeqCst);
            let doc = doc.clone();
            async move { ([(header::CONTENT_TYPE, "application/json")], doc) }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    origin
}

fn config(origin: &str) -> SyncConfig {
    let mut c = SyncConfig::new(origin, "org.example.native", "fsync-test", "native test");
    c.allow_http = true;
    c
}

struct NoTokens;
impl crate::IdTokenSourceSend for NoTokens {
    fn id_token(
        &self,
        _fresh: bool,
    ) -> futures_util::future::LocalBoxFuture<'_, Result<String, fsync_client::HostError>> {
        Box::pin(async { Err(fsync_client::HostError::Cancelled) })
    }
}

/// client.md C-19.5: `start` opens Sync on its own thread (fetching discovery over the
/// reqwest transport into the FileStore); `call` runs closures there; `shutdown` stops it
/// and later calls fail with `Shutdown`. A reopen finds the cached discovery (no fetch).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_handle_lifecycle() {
    let hits = Arc::new(AtomicUsize::new(0));
    let origin = discovery_server(hits.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let h = NativeHandle::start(
        config(&origin),
        dir.path().to_path_buf(),
        Box::new(NoTokens),
    )
    .unwrap();
    assert!(h.is_running());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let st = h
        .call(|sync| {
            Box::pin(async move { matches!(sync.account_status(), AccountStatus::NoAccount) })
        })
        .await
        .unwrap();
    assert!(st);
    // Jobs run concurrently on the client thread.
    let h2 = h.clone();
    let (a, b) = tokio::join!(
        h.call(|_| Box::pin(async { std::thread::current().name().map(str::to_owned) })),
        h2.call(|_| Box::pin(async { 2u8 }))
    );
    assert_eq!(a.unwrap().as_deref(), Some("fsync-client"));
    assert_eq!(b.unwrap(), 2);
    // A second handle on the same directory cannot open the locked store.
    let r = NativeHandle::start(
        config(&origin),
        dir.path().to_path_buf(),
        Box::new(NoTokens),
    );
    assert!(
        matches!(r, Err(NativeError::Store(fsync_client::StoreError::Locked))),
        "{r:?}"
    );
    drop(h2);
    let h3 = h.clone();
    h.shutdown();
    assert!(!h3.is_running());
    let r = h3.call(|_| Box::pin(async { 1u8 })).await;
    assert!(matches!(r, Err(NativeError::Shutdown)));
    assert!(
        matches!(h3.run_result(), Some(Ok(()))),
        "{:?}",
        h3.run_result()
    );
    drop(h3);
    // Reopen: discovery comes from the store.
    let h = NativeHandle::start(
        config(&origin),
        dir.path().to_path_buf(),
        Box::new(NoTokens),
    )
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    h.shutdown();
}

/// client.md C-19.5: an open failure (instance unreachable, nothing cached) is returned by
/// `start`; dropping every handle stops the thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_handle_open_failure_and_drop() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let dir = tempfile::tempdir().unwrap();
    let r = NativeHandle::start(config(&dead), dir.path().to_path_buf(), Box::new(NoTokens));
    assert!(
        matches!(r, Err(NativeError::Client(fsync_client::Error::Offline))),
        "{r:?}"
    );
    // The failed start released the store lock.
    drop(crate::FileStore::open(dir.path()).unwrap());

    let hits = Arc::new(AtomicUsize::new(0));
    let origin = discovery_server(hits).await;
    let h = NativeHandle::start(
        config(&origin),
        dir.path().to_path_buf(),
        Box::new(NoTokens),
    )
    .unwrap();
    drop(h);
    // The thread exits and releases the lock.
    let t0 = std::time::Instant::now();
    loop {
        match crate::FileStore::open(dir.path()) {
            Ok(_) => break,
            Err(fsync_client::StoreError::Locked) if t0.elapsed() < Duration::from_secs(15) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// client.md C-2.9: `open_native` drives Sync on a current-thread runtime in a LocalSet.
#[tokio::test(flavor = "current_thread")]
async fn open_native_in_local_set() {
    let hits = Arc::new(AtomicUsize::new(0));
    let origin = discovery_server(hits.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let sync = crate::open_native(config(&origin), dir.path())
                .await
                .unwrap();
            let run = tokio::task::spawn_local(sync.run());
            assert!(matches!(sync.account_status(), AccountStatus::NoAccount));
            sync.shutdown();
            tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

// ------------------------------------------------------------------ dev issuer (C-19.6)

#[derive(Default)]
struct Issuer {
    codes: HashMap<String, (String, String, String)>, // code -> (challenge, email, client_id)
    authorize_calls: usize,
    token_calls: usize,
    bad_state: bool,
}

fn parse_form(body: &[u8]) -> HashMap<String, String> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((dev_oidc::form_decode(k)?, dev_oidc::form_decode(v)?))
        })
        .collect()
}

fn fake_jwt(email: &str, exp: u64) -> String {
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.sig",
        b.encode(br#"{"alg":"ES256","typ":"JWT"}"#),
        b.encode(serde_json::to_vec(&serde_json::json!({"email": email, "exp": exp})).unwrap())
    )
}

async fn issuer_server(state: Arc<Mutex<Issuer>>) -> String {
    let app = Router::new()
        .route(
            "/oidc/authorize",
            post(|State(st): State<Arc<Mutex<Issuer>>>, body: Bytes| async move {
                let f = parse_form(&body);
                let mut s = st.lock().unwrap();
                s.authorize_calls += 1;
                for k in ["response_type", "client_id", "redirect_uri", "scope", "state", "code_challenge", "code_challenge_method", "email"] {
                    if !f.contains_key(k) {
                        return (StatusCode::BAD_REQUEST, format!("missing {k}")).into_response();
                    }
                }
                if f["code_challenge_method"] != "S256" || f["response_type"] != "code" || !f["scope"].contains("openid") {
                    return (StatusCode::BAD_REQUEST, "bad params").into_response();
                }
                let code = format!("code{}", s.authorize_calls);
                s.codes.insert(code.clone(), (f["code_challenge"].clone(), f["email"].clone(), f["client_id"].clone()));
                let state = if s.bad_state { "forged".to_string() } else { f["state"].clone() };
                let loc = format!(
                    "{}?code={}&state={}",
                    f["redirect_uri"],
                    code,
                    dev_oidc::form_encode(&[("s", &state)]).trim_start_matches("s=")
                );
                (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
            }),
        )
        .route(
            "/oidc/token",
            post(|State(st): State<Arc<Mutex<Issuer>>>, body: Bytes| async move {
                let f = parse_form(&body);
                let mut s = st.lock().unwrap();
                s.token_calls += 1;
                let Some((challenge, email, client)) = f.get("code").and_then(|c| s.codes.remove(c)) else {
                    return (StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#).into_response();
                };
                let verifier = f.get("code_verifier").cloned().unwrap_or_default();
                if dev_oidc::pkce_challenge(&verifier) != challenge
                    || f.get("client_id") != Some(&client)
                    || f.get("grant_type").map(String::as_str) != Some("authorization_code")
                {
                    return (StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#).into_response();
                }
                let exp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    + 3600;
                let body = serde_json::json!({"id_token": fake_jwt(&email, exp), "token_type": "Bearer"});
                ([(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
            }),
        )
        .with_state(state);
    format!("http://{}/oidc", serve(app).await)
}

/// spec 14.2 / server.md S-13.1 / client.md C-2.6: authorization code + PKCE (S256) against
/// the dev issuer; `fresh = true` MUST run a new sign-in (C-2.6);
/// tokens are cached until near expiry and refetched when `fresh`.
#[tokio::test]
async fn dev_issuer_pkce_flow() {
    let st = Arc::new(Mutex::new(Issuer::default()));
    let issuer = issuer_server(st.clone()).await;
    let src = DevIssuerTokens::new(&issuer, "Alice+x@example.org", "fsync-cli").unwrap();
    let t1 = src.token(false).await.unwrap();
    assert!(dev_oidc::jwt_exp(&t1).is_some());
    let claims = t1.split('.').nth(1).unwrap();
    let claims: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(claims["email"], "Alice+x@example.org");
    let t2 = src.token(false).await.unwrap();
    assert_eq!(t1, t2);
    assert_eq!(st.lock().unwrap().token_calls, 1);
    let _ = fsync_client::IdTokenSource::id_token(&src, true)
        .await
        .unwrap();
    assert_eq!(st.lock().unwrap().token_calls, 2);
}

/// Adversarial: a redirect carrying another `state`, or a refused code exchange, fails the
/// sign-in.
#[tokio::test]
async fn dev_issuer_rejects_bad_state_and_grant() {
    let st = Arc::new(Mutex::new(Issuer {
        bad_state: true,
        ..Issuer::default()
    }));
    let issuer = issuer_server(st.clone()).await;
    let src = DevIssuerTokens::new(&issuer, "a@example.org", "c").unwrap();
    let r = src.token(false).await;
    assert!(matches!(r, Err(NativeError::SignIn(_))), "{r:?}");
    assert_eq!(st.lock().unwrap().token_calls, 0);

    let src = DevIssuerTokens::new(&format!("{issuer}/../nope"), "a@example.org", "c").unwrap();
    assert!(src.token(false).await.is_err());
}

/// RFC 7636 appendix B: the S256 challenge of the example verifier.
#[test]
fn pkce_rfc7636_vector() {
    assert_eq!(
        dev_oidc::pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

/// Form encoding round-trips; query parsing finds parameters; malformed escapes fail.
#[test]
fn form_and_query_helpers() {
    let e = dev_oidc::form_encode(&[("a b", "c&d=é+/"), ("x", "")]);
    assert_eq!(e, "a+b=c%26d%3D%C3%A9%2B%2F&x=");
    assert_eq!(
        dev_oidc::form_decode("c%26d%3D%C3%A9%2B%2F").unwrap(),
        "c&d=é+/"
    );
    assert_eq!(dev_oidc::form_decode("%zz"), None);
    assert_eq!(dev_oidc::form_decode("%4"), None);
    assert_eq!(dev_oidc::form_decode("%ff"), None); // not UTF-8
    let u = "http://h/cb?code=abc%2Bd&state=s1#frag";
    assert_eq!(dev_oidc::query_param(u, "code").as_deref(), Some("abc+d"));
    assert_eq!(dev_oidc::query_param(u, "state").as_deref(), Some("s1"));
    assert_eq!(dev_oidc::query_param(u, "nope"), None);
    assert_eq!(dev_oidc::query_param("http://h/cb", "code"), None);
    assert_eq!(dev_oidc::jwt_exp(&fake_jwt("e", 42)), Some(42));
    assert_eq!(dev_oidc::jwt_exp("garbage"), None);
    assert_eq!(dev_oidc::jwt_exp("a.!!!.c"), None);
}
