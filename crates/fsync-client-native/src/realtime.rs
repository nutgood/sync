//! `WsConnection`: the realtime WebSocket over tokio-tungstenite (client.md C-19.2).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fsync_client::{RealtimeConnection, TransportError};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// WebSocket subprotocol (API Realtime).
pub const SUBPROTOCOL: &str = "fsync.v1";
/// Default cap on one inbound message. The server accepts messages up to 33,619,968 bytes
/// (server.md S-11.1) and its pushes are bounded likewise; 64 MiB leaves room.
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 64 << 20;
/// How long `close()` waits for a send in progress before giving up on the close frame.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A realtime connection (C-2.3). Sink and stream sit behind separate async mutexes so
/// `send` and `recv` run concurrently (C-19.2).
pub struct WsConnection {
    sink: Mutex<SplitSink<Ws, Message>>,
    stream: Mutex<SplitStream<Ws>>,
    closed_tx: watch::Sender<bool>,
    /// Set once the peer closed or the connection broke.
    peer_closed: AtomicBool,
}

impl core::fmt::Debug for WsConnection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WsConnection")
            .field("closed", &*self.closed_tx.borrow())
            .finish_non_exhaustive()
    }
}

fn connect_error(e: tungstenite::Error) -> TransportError {
    use tungstenite::Error as E;
    match e {
        // Nothing reached a WebSocket endpoint: DNS, refused, TLS, bad URL, an HTTP answer
        // other than 101.
        E::Io(e) => TransportError::Unavailable(e.to_string()),
        E::Tls(e) => TransportError::Unavailable(format!("tls: {e}")),
        E::Url(e) => TransportError::Unavailable(format!("url: {e}")),
        E::Http(resp) => TransportError::Unavailable(format!("http status {}", resp.status())),
        E::HttpFormat(e) => TransportError::Unavailable(format!("http: {e}")),
        // A handshake answer that does not follow the protocol (including a missing or
        // different subprotocol).
        other => TransportError::Broken(other.to_string()),
    }
}

impl WsConnection {
    /// Opens `url` (`ws://` or `wss://`) offering subprotocol `fsync.v1`; the response
    /// MUST select it (else `Broken`, C-19.2). `timeout` bounds TCP, TLS and the upgrade.
    pub async fn connect(
        url: &str,
        timeout: Duration,
        max_message_bytes: usize,
    ) -> Result<WsConnection, TransportError> {
        let mut req = url.into_client_request().map_err(connect_error)?;
        req.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_static(SUBPROTOCOL),
        );
        let config = WebSocketConfig::default()
            .max_message_size(Some(max_message_bytes))
            .max_frame_size(Some(max_message_bytes));
        let (ws, resp) = tokio::time::timeout(
            timeout,
            tokio_tungstenite::connect_async_with_config(req, Some(config), true),
        )
        .await
        .map_err(|_| TransportError::Timeout)?
        .map_err(connect_error)?;
        let selected = resp
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(str::trim);
        if selected != Some(SUBPROTOCOL) {
            let mut ws = ws;
            let _ = ws.close(None).await;
            return Err(TransportError::Broken(format!(
                "server selected subprotocol {selected:?}, not {SUBPROTOCOL}"
            )));
        }
        let (sink, stream) = ws.split();
        let (closed_tx, _) = watch::channel(false);
        Ok(WsConnection {
            sink: Mutex::new(sink),
            stream: Mutex::new(stream),
            closed_tx,
            peer_closed: AtomicBool::new(false),
        })
    }

    fn is_closed(&self) -> bool {
        *self.closed_tx.borrow() || self.peer_closed.load(Ordering::Acquire)
    }
}

impl RealtimeConnection for WsConnection {
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
        if self.is_closed() {
            return Err(TransportError::Broken("connection closed".into()));
        }
        let mut sink = self.sink.lock().await;
        sink.send(Message::Binary(frame.into()))
            .await
            .map_err(|e| TransportError::Broken(e.to_string()))
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut closed_rx = self.closed_tx.subscribe();
        if self.is_closed() {
            return Ok(None);
        }
        let mut stream = self.stream.lock().await;
        loop {
            let next = tokio::select! {
                biased;
                _ = closed_rx.wait_for(|c| *c) => return Ok(None),
                m = stream.next() => m,
            };
            match next {
                None => {
                    self.peer_closed.store(true, Ordering::Release);
                    return Ok(None);
                }
                Some(Ok(Message::Binary(b))) => return Ok(Some(b.to_vec())),
                // C-19.2: text messages are a protocol violation.
                Some(Ok(Message::Text(_))) => {
                    return Err(TransportError::Broken(
                        "text message on the realtime channel".into(),
                    ));
                }
                // tungstenite answers pings itself.
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                Some(Ok(Message::Close(_))) => {
                    self.peer_closed.store(true, Ordering::Release);
                    return Ok(None);
                }
                Some(Err(
                    tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed,
                )) => {
                    self.peer_closed.store(true, Ordering::Release);
                    return Ok(None);
                }
                Some(Err(e)) => {
                    self.peer_closed.store(true, Ordering::Release);
                    return Err(TransportError::Broken(e.to_string()));
                }
            }
        }
    }

    async fn close(&self) {
        // send_replace never fails, even without receivers.
        let was = self.closed_tx.send_replace(true);
        if was {
            return;
        }
        if let Ok(mut sink) = tokio::time::timeout(CLOSE_WAIT, self.sink.lock()).await {
            let _ = tokio::time::timeout(CLOSE_WAIT, sink.close()).await;
        }
    }
}
