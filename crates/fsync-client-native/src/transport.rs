//! `ReqwestTransport`: HTTP over reqwest + rustls (client.md C-19.1).

use std::time::Duration;

use fsync_client::{HttpRequest, HttpResponse, Method, Transport, TransportError};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::error::NativeError;
use crate::realtime::{self, WsConnection};

/// Connect timeout (C-19.1: 10 s).
pub const CONNECT_TIMEOUT_MS: u64 = 10_000;
/// Default cap on one response body. A larger body is `Broken`: no protocol response comes
/// near it (chunk ciphertexts, log pages and keyring tails are bounded far below), so this
/// only stops a hostile server from exhausting memory.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 512 << 20;

/// Tunables of [`ReqwestTransport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportOptions {
    /// TCP (+TLS) connect timeout, also used for the WebSocket handshake.
    pub connect_timeout_ms: u64,
    /// Cap on one response body.
    pub max_response_bytes: usize,
    /// Cap on one inbound realtime message.
    pub max_realtime_message_bytes: usize,
}

impl Default for TransportOptions {
    fn default() -> Self {
        TransportOptions {
            connect_timeout_ms: CONNECT_TIMEOUT_MS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_realtime_message_bytes: realtime::DEFAULT_MAX_MESSAGE_BYTES,
        }
    }
}

/// HTTP transport over reqwest with rustls (aws-lc-rs provider, platform verifier) and the
/// tokio-tungstenite realtime connection (C-19.1, C-19.2). Cheap to clone (one connection
/// pool). Needs a tokio runtime with I/O and time drivers.
#[derive(Clone, Debug)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    opts: TransportOptions,
}

impl ReqwestTransport {
    /// A transport with the default options: connect timeout 10 s, no redirects followed.
    pub fn new() -> Result<Self, NativeError> {
        Self::with_options(TransportOptions::default())
    }

    /// A transport with explicit options.
    pub fn with_options(opts: TransportOptions) -> Result<Self, NativeError> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(opts.connect_timeout_ms))
            // C-2.2: redirects are never followed; `307` reaches the core.
            .redirect(reqwest::redirect::Policy::none())
            .tls_backend_rustls()
            .build()
            .map_err(|e| NativeError::Http(e.to_string()))?;
        Ok(ReqwestTransport { client, opts })
    }

    /// The options in use.
    pub fn options(&self) -> &TransportOptions {
        &self.opts
    }
}

fn method(m: Method) -> reqwest::Method {
    match m {
        Method::Get => reqwest::Method::GET,
        Method::Post => reqwest::Method::POST,
        Method::Put => reqwest::Method::PUT,
        Method::Delete => reqwest::Method::DELETE,
    }
}

/// C-19.1 error mapping: connect error → `Unavailable`; timeout → `Timeout`; anything else
/// → `Broken` (outcome unknown).
fn map_err(e: &reqwest::Error) -> TransportError {
    if e.is_connect() {
        TransportError::Unavailable(error_chain(e))
    } else if e.is_timeout() {
        TransportError::Timeout
    } else if e.is_builder() {
        // Nothing was sent (bad URL, bad header).
        TransportError::Unavailable(error_chain(e))
    } else {
        TransportError::Broken(error_chain(e))
    }
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cur = c.source();
    }
    s
}

fn header_map(headers: &[(String, String)]) -> Result<HeaderMap, TransportError> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|_| TransportError::Unavailable(format!("invalid header name {k:?}")))?;
        let value = HeaderValue::from_str(v)
            .map_err(|_| TransportError::Unavailable(format!("invalid value for header {k}")))?;
        map.append(name, value);
    }
    Ok(map)
}

impl Transport for ReqwestTransport {
    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let headers = header_map(&req.headers)?;
        let mut rb = self
            .client
            .request(method(req.method), &req.url)
            .headers(headers)
            .timeout(Duration::from_millis(req.timeout_ms.max(1)));
        if !req.body.is_empty() || matches!(req.method, Method::Post | Method::Put) {
            rb = rb.body(req.body);
        }
        let mut resp = rb.send().await.map_err(|e| map_err(&e))?;
        let status = resp.status().as_u16();
        // Header names from `http` are already lowercase (C-2.2).
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let max = self.opts.max_response_bytes;
        if resp.content_length().is_some_and(|n| n > max as u64) {
            return Err(TransportError::Broken(format!(
                "response body exceeds {max} bytes"
            )));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| map_err(&e))? {
            if body.len() + chunk.len() > max {
                return Err(TransportError::Broken(format!(
                    "response body exceeds {max} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    type Realtime = WsConnection;

    async fn connect_realtime(&self, url: &str) -> Result<WsConnection, TransportError> {
        WsConnection::connect(
            url,
            Duration::from_millis(self.opts.connect_timeout_ms),
            self.opts.max_realtime_message_bytes,
        )
        .await
    }
}
