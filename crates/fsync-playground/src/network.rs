//! The only transport available to a device. URL paths and signed headers
//! are passed to the real router, never to fetch or an external socket.
use axum::{Router, body::Body, http::Request};
use fsync_client::{
    Clock, HostError, HttpRequest, HttpResponse, IdTokenSource, RealtimeConnection, Transport,
    TransportError,
};
use fsync_server::{
    AppState, Clock as _, IdTokenVerifier, OffsetClock, VerifiedIdentity, auth::IdTokenError,
    blob::BoxFut,
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{cell::Cell, rc::Rc, sync::Arc};
use tokio::sync::{Mutex, watch};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use tower::ServiceExt;
use wasm_bindgen::prelude::*;

use crate::trace::{REQUEST, Trace};

pub const ORIGIN: &str = "https://sync.playground.invalid";
pub const ISSUER: &str = "https://identity.playground.invalid";
pub const CLIENT: &str = "playground";
pub const NAMESPACE: &str = "org.example.playground";

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = setTimeout)]
    fn timer(callback: &js_sys::Function, ms: u32);
}

pub async fn sleep(ms: u32) {
    let mut executor = |ok: js_sys::Function, _: js_sys::Function| timer(&ok, ms);
    let _ = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::new(&mut executor)).await;
}

#[derive(Clone)]
pub struct Time(pub Arc<OffsetClock>);
impl Clock for Time {
    fn now_unix_ms(&self) -> u64 {
        self.0.now_ms().max(0) as u64
    }
    async fn sleep_ms(&self, ms: u64) {
        sleep(ms.min(60_000) as u32).await;
    }
}

/// A disposable ID provider: fresh, random opaque credentials, confined to
/// this instance. Account signatures, session proofs and MACs are unchanged.
#[derive(Default)]
pub struct Issuer(std::sync::Mutex<std::collections::HashMap<String, String>>);

impl Issuer {
    pub fn user(&self, name: &str) -> Result<Ticket, Box<dyn std::error::Error>> {
        let ticket = hex::encode(fsync_server::ids::random_bytes::<32>()?);
        self.0.lock().unwrap().insert(ticket.clone(), name.into());
        Ok(Ticket(ticket))
    }
}

pub struct Ticket(String);
impl IdTokenSource for Ticket {
    async fn id_token(&self, _: bool) -> Result<String, HostError> {
        Ok(self.0.clone())
    }
}

impl IdTokenVerifier for Issuer {
    fn verify<'a>(
        &'a self,
        token: &'a str,
        now: i64,
    ) -> BoxFut<'a, Result<VerifiedIdentity, IdTokenError>> {
        Box::pin(async move {
            let subject = self
                .0
                .lock()
                .unwrap()
                .get(token)
                .cloned()
                .ok_or(IdTokenError::UnknownKey)?;
            Ok(VerifiedIdentity {
                issuer: ISSUER.into(),
                email: Some(format!("{subject}@example.org")),
                subject,
                unverified_email: None,
                issued_ms: now,
                exp_ms: now + 3_600_000,
                audiences: vec![CLIENT.into()],
                azp: None,
            })
        })
    }
}

pub struct Link {
    pub device: String,
    online: Cell<bool>,
    pub latency: Cell<u32>,
    pub drop_reply: Cell<bool>,
    pub drop_log: Cell<bool>,
    pub gate: std::cell::RefCell<
        Option<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>>,
    >,
    stop: watch::Sender<u32>,
}

impl Link {
    pub fn new(device: &str) -> Rc<Self> {
        Rc::new(Self {
            device: device.into(),
            online: Cell::new(true),
            latency: Cell::new(0),
            drop_reply: Cell::new(false),
            drop_log: Cell::new(false),
            gate: Default::default(),
            stop: watch::channel(0).0,
        })
    }
    pub fn online(&self) -> bool {
        self.online.get()
    }
    pub fn switch(&self, on: bool) {
        self.online.set(on);
        if !on {
            self.interrupt()
        }
    }
    pub fn interrupt(&self) {
        self.stop.send_modify(|generation| *generation += 1)
    }
}

#[derive(Clone)]
pub struct Wire {
    pub app: AppState,
    pub router: Router,
    pub trace: Trace,
    pub up: Rc<Cell<bool>>,
    pub link: Rc<Link>,
}

fn failure(reason: impl ToString) -> TransportError {
    TransportError::Broken(reason.to_string())
}

/// The SDK can drop a request before it gets a reply, for example when the
/// user turns off live updates. Record how it ended so that each request in
/// the trace has a response.
struct Unanswered<'a> {
    trace: &'a Trace,
    device: &'a str,
    id: u32,
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        self.trace.record(
            "response",
            json!({"device":self.device,"request":self.id,"error":"request canceled"}),
        );
    }
}

impl Wire {
    fn check(&self) -> Result<(), TransportError> {
        if !self.link.online() {
            return Err(TransportError::Unavailable("device offline".into()));
        }
        if !self.up.get() {
            return Err(TransportError::Unavailable("server paused".into()));
        }
        Ok(())
    }
    async fn delay(&self) -> Result<(), TransportError> {
        self.check()?;
        let ms = self.link.latency.get();
        if ms > 0 {
            sleep(ms).await;
        }
        self.check()
    }

    async fn dispatch(&self, req: HttpRequest, path: &str) -> Result<HttpResponse, TransportError> {
        self.delay().await?;
        // The promotion experiment only controls scheduling. Leave all
        // conflicts, retries and lease decisions to the SDK and server.
        if path == "/v1/keyring" && req.method.as_str() == "POST" {
            let gate = self.link.gate.borrow().clone();
            if let Some(tx) = gate {
                let (release, ready) = tokio::sync::oneshot::channel();
                if tx.send(release).is_ok() {
                    let _ = ready.await;
                }
            }
        }
        let mut request = Request::builder().method(req.method.as_str()).uri(path);
        for (k, v) in req.headers {
            request = request.header(k, v);
        }
        let request = request.body(Body::from(req.body)).map_err(failure)?;
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .map_err(failure)?;
        let (head, body) = response.into_parts();
        let headers = head
            .headers
            .iter()
            .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let body = body.collect().await.map_err(failure)?.to_bytes().to_vec();
        Ok(HttpResponse {
            status: head.status.as_u16(),
            headers,
            body,
        })
    }

    fn frame(&self, direction: &str, data: &[u8]) {
        if let Ok((ty, id, _)) = fsync_proto::realtime::split_message(data) {
            self.trace.record("frame",json!({"device":self.link.device,"direction":direction,"frame":ty,"seq":id,"bytes":data.len()}));
        }
    }
}

impl Transport for Wire {
    fn offline_hint(&self) -> bool {
        !self.link.online()
    }

    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let path = req
            .url
            .strip_prefix(ORIGIN)
            .filter(|p| p.starts_with('/'))
            .ok_or(TransportError::Unsupported)?
            .to_owned();
        let endpoint = path.split('?').next().unwrap_or_default();
        let auth = match req.header("authorization") {
            Some(s) if s.starts_with("FSync-Link ") => "Link",
            Some(_) => "Session",
            None if req.header("fsync-id-token").is_some() => "ID token",
            None => "Public",
        };
        let id=self.trace.record("request",json!({"device":self.link.device,"method":req.method.as_str(),
            "path":endpoint, "bytes":req.body.len(),"auth":auth,"signed":req.header("fsync-mac").is_some(),
            "idempotent":req.header("idempotency-key").is_some()}));
        let unanswered = Unanswered {
            trace: &self.trace,
            device: &self.link.device,
            id,
        };
        let submit = req.method.as_str() == "POST"
            && (endpoint.ends_with("/log") || endpoint.ends_with("/commit"));
        let result = self
            .trace
            .measured(id, REQUEST.scope(id, self.dispatch(req, &path)))
            .await;
        let mut e = json!({"device":self.link.device,"request":id});
        let result = match result {
            Ok(res) => {
                e["status"] = json!(res.status);
                e["bytes"] = json!(res.body.len());
                if res.status >= 400
                    && let Ok(problem) = serde_json::from_slice::<Value>(&res.body)
                {
                    e["code"] = problem["code"].clone();
                }
                if (submit && (200..300).contains(&res.status) && self.link.drop_log.replace(false))
                    || self.link.drop_reply.replace(false)
                {
                    e["lost"] = json!(true);
                    Err(failure("reply lost after dispatch"))
                } else {
                    Ok(res)
                }
            }
            Err(err) => {
                e["error"] = json!(err.to_string());
                Err(err)
            }
        };
        std::mem::forget(unanswered);
        self.trace.record("response", e);
        result
    }

    type Realtime = Socket;
    async fn connect_realtime(&self, url: &str) -> Result<Socket, TransportError> {
        if url != "wss://sync.playground.invalid/v1/realtime" {
            return Err(TransportError::Unsupported);
        }
        self.delay().await?;
        let socket = fsync_server::http::realtime::connect(self.app.clone())
            .await
            .map_err(|_| failure("connection refused"))?;
        let (tx, rx) = socket.split();
        Ok(Socket {
            tx: Mutex::new(tx),
            rx: Mutex::new(rx),
            wire: self.clone(),
            stop: self.link.stop.subscribe(),
        })
    }
}

type Endpoint = WebSocketStream<tokio::io::DuplexStream>;

pub struct Socket {
    tx: Mutex<SplitSink<Endpoint, Message>>,
    rx: Mutex<SplitStream<Endpoint>>,
    wire: Wire,
    stop: watch::Receiver<u32>,
}

impl RealtimeConnection for Socket {
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
        self.wire.delay().await?;
        self.wire.frame("up", &frame);
        self.tx
            .lock()
            .await
            .send(Message::Binary(frame.into()))
            .await
            .map_err(failure)
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut stop = self.stop.clone();
        loop {
            let mut rx = self.rx.lock().await;
            let next = tokio::select! {
                biased;
                _=stop.changed()=>return Ok(None),
                item=rx.next()=>item
            };
            match next {
                Some(Ok(Message::Binary(b))) => {
                    self.wire.frame("down", &b);
                    return Ok(Some(b.to_vec()));
                }
                Some(Err(e)) => return Err(failure(e)),
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                _ => {}
            }
        }
    }
    async fn close(&self) {
        let _ = self.tx.lock().await.close().await;
    }
}
