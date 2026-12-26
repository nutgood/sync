//! The WebSocket of a connection.
//!
//! Buffers start small and stay small: an idle connection keeps no buffer the size of its
//! largest message. What a client sends is counted as it arrives, before the message is
//! complete: little before it authenticated, then against the shared byte budget.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, ready};

#[cfg(not(target_arch = "wasm32"))]
use axum::body::Body;
#[cfg(not(target_arch = "wasm32"))]
use axum::extract::Request;
#[cfg(not(target_arch = "wasm32"))]
use axum::http::{HeaderValue, header};
#[cfg(not(target_arch = "wasm32"))]
use axum::response::Response;
use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{FutureExt, StreamExt};
#[cfg(not(target_arch = "wasm32"))]
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::WebSocketStream;
#[cfg(not(target_arch = "wasm32"))]
use tokio_tungstenite::tungstenite::handshake::server::create_response_with_body;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error, Message as WsMessage};

#[cfg(not(target_arch = "wasm32"))]
use super::SUBPROTOCOL;
use super::budget::{Charge, Share};
use super::{MAX_HANDSHAKE_MESSAGE, MAX_INBOUND};
#[cfg(not(target_arch = "wasm32"))]
use crate::error::{ApiError, ApiResult};

const READ_BUFFER: usize = 8 << 10;
/// Received bytes of one message that are not charged.
const FREE_INBOUND: usize = 64 << 10;
const CHARGE_STEP: usize = 256 << 10;

#[cfg(not(target_arch = "wasm32"))]
type Stream = TokioIo<hyper::upgrade::Upgraded>;
#[cfg(target_arch = "wasm32")]
type Stream = tokio::io::DuplexStream;
type Socket = WebSocketStream<Metered<Stream>>;
pub(super) type Outgoing = SplitSink<Socket, WsMessage>;

/// The response to an upgrade request, and its socket once that was sent.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn upgrade(
    mut request: Request,
) -> ApiResult<(Response, impl Future<Output = Option<Socket>>)> {
    let mut response = create_response_with_body(&request, Body::empty)
        .map_err(|_| ApiError::invalid("a WebSocket upgrade is required"))?;
    let offered = request.headers().get_all(header::SEC_WEBSOCKET_PROTOCOL);
    let offered = offered.iter().filter_map(|v| v.to_str().ok());
    if !offered
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == SUBPROTOCOL)
    {
        return Err(ApiError::invalid("the fsync.v1 subprotocol is required"));
    }
    response.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(SUBPROTOCOL),
    );
    let upgraded = hyper::upgrade::on(&mut request);
    let socket = async move { Some(accept(TokioIo::new(upgraded.await.ok()?)).await) };
    Ok((response, socket))
}

async fn accept(stream: Stream) -> Socket {
    let io = Metered {
        io: stream,
        inflow: Arc::default(),
    };
    // Every frame is written at once, so at most one waits in the write buffer.
    let config = WebSocketConfig::default()
        .read_buffer_size(READ_BUFFER)
        .write_buffer_size(0)
        .max_message_size(Some(MAX_INBOUND))
        .max_frame_size(Some(MAX_INBOUND));
    WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await
}

#[cfg(target_arch = "wasm32")]
pub(super) async fn pair() -> (WebSocketStream<Stream>, Socket) {
    let (a, b) = tokio::io::duplex(128 * 1024);
    (
        WebSocketStream::from_raw_socket(a, Role::Client, None).await,
        accept(b).await,
    )
}

/// Bytes received since the last complete message.
#[derive(Default)]
struct Inflow {
    received: usize,
    /// Set once the client authenticated.
    share: Option<Arc<Share>>,
    charge: Vec<Charge>,
    charged: usize,
}

impl Inflow {
    fn receive(&mut self, bytes: usize) -> Result<(), Refused> {
        self.received += bytes;
        let Some(share) = &self.share else {
            // Two messages and their frame headers.
            return if self.received > 2 * MAX_HANDSHAKE_MESSAGE + READ_BUFFER {
                Err(Refused::TooBig)
            } else {
                Ok(())
            };
        };
        let limit = share.inbound_limit();
        while self.received > FREE_INBOUND + self.charged && self.charged < limit {
            // Fewer, larger charges as the message grows.
            let step = CHARGE_STEP.max(self.charged).min(limit - self.charged);
            let charge = share.try_spare(step);
            self.charge.push(charge.ok_or(Refused::Busy)?);
            self.charged += step;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
enum Refused {
    #[error("too much data before authentication")]
    TooBig,
    #[error("no capacity for a large message")]
    Busy,
}

/// Counts what is read against the limits of [`Inflow`].
pub(super) struct Metered<S> {
    io: S,
    inflow: Arc<Mutex<Inflow>>,
}

fn lock(inflow: &Mutex<Inflow>) -> MutexGuard<'_, Inflow> {
    inflow.lock().unwrap_or_else(|p| p.into_inner())
}

impl<S: AsyncRead + Unpin> AsyncRead for Metered<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.io).poll_read(cx, buf))?;
        let received = lock(&self.inflow).receive(buf.filled().len() - before);
        Poll::Ready(received.map_err(io::Error::other))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Metered<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// A complete message with its charge.
pub(super) struct Received {
    pub bytes: Bytes,
    _charge: Vec<Charge>,
}

/// One inbound WebSocket message.
pub(super) enum Incoming {
    Binary(Received),
    Text,
    TooBig,
    /// There was no room for a large message.
    Busy,
    Closed,
}

/// The receiving side of a connection.
pub(super) struct Inbox {
    stream: SplitStream<Socket>,
    inflow: Arc<Mutex<Inflow>>,
    /// Read ahead of its turn.
    next: Option<Option<Result<WsMessage, Error>>>,
}

pub(super) fn split(socket: Socket) -> (Outgoing, Inbox) {
    let inflow = socket.get_ref().inflow.clone();
    let (sink, stream) = socket.split();
    let next = None;
    (
        sink,
        Inbox {
            stream,
            inflow,
            next,
        },
    )
}

impl Inbox {
    /// Accepts messages of any valid size from now on.
    pub(super) fn authenticated(&self, share: Arc<Share>) {
        let mut inflow = lock(&self.inflow);
        inflow.received = 0;
        inflow.share = Some(share);
    }

    /// The next data message. Cancel-safe.
    pub(super) async fn next(&mut self) -> Incoming {
        loop {
            let next = match self.next.take() {
                Some(next) => next,
                None => self.stream.next().await,
            };
            return match next {
                None => Incoming::Closed,
                Some(Ok(WsMessage::Binary(bytes))) => self.received(bytes),
                Some(Ok(WsMessage::Text(_))) => Incoming::Text,
                Some(Ok(WsMessage::Close(_))) => Incoming::Closed,
                Some(Ok(control)) => {
                    // It may arrive between the fragments of a message.
                    let mut inflow = lock(&self.inflow);
                    inflow.received = inflow.received.saturating_sub(control.len() + 6);
                    continue;
                }
                Some(Err(Error::Capacity(_))) => Incoming::TooBig,
                Some(Err(Error::Io(e))) => {
                    match e.get_ref().and_then(|e| e.downcast_ref::<Refused>()) {
                        Some(Refused::TooBig) => Incoming::TooBig,
                        Some(Refused::Busy) => Incoming::Busy,
                        None => Incoming::Closed,
                    }
                }
                Some(Err(_)) => Incoming::Closed,
            };
        }
    }

    fn received(&mut self, bytes: Bytes) -> Incoming {
        let charge = {
            let mut inflow = lock(&self.inflow);
            // Before authentication everything counts.
            if inflow.share.is_some() {
                inflow.received = 0;
            }
            inflow.charged = 0;
            std::mem::take(&mut inflow.charge)
        };
        if bytes.len() > FREE_INBOUND {
            // The read buffer would keep the memory of this message for the next one. It
            // takes a new one if it is used while the message still exists.
            self.next = self.stream.next().now_or_never();
        }
        Incoming::Binary(Received {
            bytes,
            _charge: charge,
        })
    }
}
