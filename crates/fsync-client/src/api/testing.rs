//! Scripted transports for unit tests and the `test-hooks` feature (client.md C-4
//! `api::testing::ScriptedTransport`, C-2.12 `testing::RawRealtime`).

use core::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use fsync_proto::codec::{Encode, from_slice};
use fsync_proto::realtime::Message;

use crate::host::{
    HttpRequest, HttpResponse, Method, RealtimeConnection, Transport, TransportError,
};

/// One expected request and its canned response.
#[derive(Clone, Debug)]
pub struct Expectation {
    /// Expected method.
    pub method: Method,
    /// Substring the URL must contain.
    pub url_contains: String,
    /// The answer.
    pub response: Result<HttpResponse, TransportError>,
}

/// A transport answering from a queue of expectations, recording every request.
#[derive(Clone, Default)]
pub struct ScriptedTransport {
    queue: Rc<RefCell<VecDeque<Expectation>>>,
    log: Rc<RefCell<Vec<HttpRequest>>>,
    realtime: Rc<RefCell<VecDeque<ScriptedRealtime>>>,
}

impl core::fmt::Debug for ScriptedTransport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ScriptedTransport")
            .field("pending", &self.queue.borrow().len())
            .finish()
    }
}

impl ScriptedTransport {
    /// An empty script.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a response.
    pub fn expect(&self, method: Method, url_contains: &str, status: u16, body: Vec<u8>) {
        self.queue.borrow_mut().push_back(Expectation {
            method,
            url_contains: url_contains.to_string(),
            response: Ok(HttpResponse {
                status,
                headers: Vec::new(),
                body,
            }),
        });
    }

    /// Queues a transport failure.
    pub fn expect_error(&self, method: Method, url_contains: &str, e: TransportError) {
        self.queue.borrow_mut().push_back(Expectation {
            method,
            url_contains: url_contains.to_string(),
            response: Err(e),
        });
    }

    /// Queues a realtime connection.
    pub fn push_realtime(&self, rt: ScriptedRealtime) {
        self.realtime.borrow_mut().push_back(rt);
    }

    /// Every request seen so far.
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.log.borrow().clone()
    }

    /// Expectations not consumed yet.
    pub fn pending(&self) -> usize {
        self.queue.borrow().len()
    }
}

impl Transport for ScriptedTransport {
    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        self.log.borrow_mut().push(req.clone());
        let next = self.queue.borrow_mut().pop_front();
        match next {
            None => Err(TransportError::Unavailable(format!(
                "unscripted request {} {}",
                req.method.as_str(),
                req.url
            ))),
            Some(x) => {
                if x.method != req.method || !req.url.contains(&x.url_contains) {
                    return Err(TransportError::Broken(format!(
                        "expected {} *{}*, got {} {}",
                        x.method.as_str(),
                        x.url_contains,
                        req.method.as_str(),
                        req.url
                    )));
                }
                x.response
            }
        }
    }

    type Realtime = ScriptedRealtime;

    async fn connect_realtime(&self, _url: &str) -> Result<ScriptedRealtime, TransportError> {
        self.realtime
            .borrow_mut()
            .pop_front()
            .ok_or(TransportError::Unsupported)
    }
}

/// A realtime connection replaying queued incoming frames and recording sent ones. When
/// the queue is empty, `recv` reports the peer closed.
#[derive(Clone, Default)]
pub struct ScriptedRealtime {
    incoming: Rc<RefCell<VecDeque<Vec<u8>>>>,
    sent: Rc<RefCell<Vec<Vec<u8>>>>,
}

impl core::fmt::Debug for ScriptedRealtime {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ScriptedRealtime").finish_non_exhaustive()
    }
}

impl ScriptedRealtime {
    /// Queues an incoming frame.
    pub fn push_incoming(&self, frame: Vec<u8>) {
        self.incoming.borrow_mut().push_back(frame);
    }

    /// Frames sent by the client.
    pub fn sent(&self) -> Vec<Vec<u8>> {
        self.sent.borrow().clone()
    }
}

impl RealtimeConnection for ScriptedRealtime {
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
        self.sent.borrow_mut().push(frame);
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.incoming.borrow_mut().pop_front())
    }

    async fn close(&self) {
        self.incoming.borrow_mut().clear();
    }
}

/// The raw realtime frame codec over any [`RealtimeConnection`], for E2E tests that send
/// arbitrary messages (C-2.12, C-20.3 E-15).
pub struct RawRealtime<R: RealtimeConnection> {
    conn: R,
}

impl<R: RealtimeConnection> RawRealtime<R> {
    /// Wraps a connection.
    pub fn new(conn: R) -> Self {
        RawRealtime { conn }
    }

    /// Sends one message.
    pub async fn send(&self, m: &Message) -> Result<(), TransportError> {
        self.conn.send(m.to_cbor()).await
    }

    /// Sends raw bytes (malformed-frame tests).
    pub async fn send_raw(&self, b: Vec<u8>) -> Result<(), TransportError> {
        self.conn.send(b).await
    }

    /// Receives and decodes one message (`Ok(None)` when closed).
    pub async fn recv(&self) -> Result<Option<Message>, TransportError> {
        match self.conn.recv().await? {
            None => Ok(None),
            Some(b) => from_slice::<Message>(&b)
                .map(Some)
                .map_err(|e| TransportError::Broken(format!("undecodable frame: {e}"))),
        }
    }

    /// Closes.
    pub async fn close(&self) {
        self.conn.close().await;
    }
}
