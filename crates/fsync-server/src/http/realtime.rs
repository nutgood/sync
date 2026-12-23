//! Realtime channel (API "Realtime channel"; server.md S-11; spec 12.1, 12.2):
//! `GET /v1/realtime`, a WebSocket with subprotocol `fsync.v1`.
//!
//! One task per connection runs a `select!` loop over the socket, the per-space bus
//! events of its subscriptions (forwarded by one small task per subscription), its
//! account's notifications, the kill signal of the hub and a one-second tick (session
//! expiry, keepalive, inactivity). Requests are processed strictly in arrival order
//! (S-11.4). Outbound messages go through a bounded queue to a writer task; `LIVE` frames
//! are dropped when it is full, durable events are recovered from the store (S-11.5,
//! S-11.6).
//!
//! The public handler takes [`crate::auth::PublicIp`] so it is charged to the per-IP
//! bucket (S-7.12); authentication is in-band (S-11.2).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use fsync_proto::ErrorCode;
use fsync_proto::api::KeyringAppendResponse;
use fsync_proto::codec::Encode;
use fsync_proto::ids::Head;
use fsync_proto::log::Batch;
use fsync_proto::realtime::{
    Ack, AckBatch, AckSpace, Challenge, Frame, Message, Notify as NotifyFrame, SubscribeSpace,
    Welcome, batches_body, keyring_body, message_bytes, split_message,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::auth::session::{SessionLookup, lookup_session};
use crate::auth::{Principal, PublicIp, SessionCtx};
use crate::clock::Ms;
use crate::domain::commit::{self, Caller};
use crate::domain::keyring::append_keyring;
use crate::domain::state::{Need, authorize_space, space_keys, wire_time};
use crate::domain::truncation::record_position;
use crate::error::{ApiError, ApiResult};
use crate::hub::{ConnHandle, ConnId, Notify, SpaceEvent, reauth_requested};
use crate::ratelimit::live_rate;
use crate::state::AppState;
use crate::store::tables;
use crate::store::{Dir, KeyRange, run_read, run_write};

/// The WebSocket subprotocol (S-11.1).
pub const SUBPROTOCOL: &str = "fsync.v1";
/// Largest inbound message: the 33,554,432-byte `KeyringAppend` limit plus 64 KiB.
pub const MAX_INBOUND: usize = 33_554_432 + 65_536;
/// HELLO/PROVE must arrive within this (S-11.2).
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Keepalive interval and inactivity limit (API Realtime).
pub const PING_EVERY: Duration = Duration::from_secs(30);
pub const IDLE_CLOSE: Duration = Duration::from_secs(90);
/// SUBSCRIBE limits (S-11.4).
pub const MAX_SUBSCRIBE_PER_MESSAGE: usize = 1000;
pub const MAX_SUBSCRIPTIONS: usize = 10_000;
/// Push chunking (S-11.4).
pub const KEYRING_PER_MESSAGE: usize = 1000;
/// Byte cap of one `KEYRING` push (at least one entry; INT-1, implementation note
/// server-review-1). A single entry is at most 16 MiB (`MAX_ENTRY_BYTES`).
pub const KEYRING_MAX_BYTES: usize = 8 << 20;
/// Largest message accepted before `WELCOME` (HELLO and PROVE are small; DOS-4).
pub const MAX_HANDSHAKE_MESSAGE: usize = 4096;
pub const BATCHES_PER_MESSAGE: usize = 100;
pub const BATCHES_MAX_BYTES: usize = 8 << 20;
/// Largest relayed `LIVE` ciphertext (S-11.4).
pub const MAX_LIVE_CT: usize = 65_536;
/// Outbound queue (S-11.6).
pub const OUT_QUEUE: usize = 256;
/// How long a durable push may wait for queue space before the connection is closed.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// Close codes (S-11.1, S-11.2).
pub mod close {
    pub const GOING_AWAY: u16 = 1001;
    pub const UNSUPPORTED: u16 = 1003;
    pub const TOO_BIG: u16 = 1009;
    pub const HANDSHAKE: u16 = 4400;
    pub const UNAUTHORIZED: u16 = 4401;
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/realtime", get(upgrade))
}

/// `GET /v1/realtime`: requires the `fsync.v1` subprotocol (else 400
/// `invalid_request`).
async fn upgrade(
    State(st): State<AppState>,
    _ip: PublicIp,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(ws) = ws else {
        return ApiError::invalid("a WebSocket upgrade is required").into_response();
    };
    let ws = ws.protocols([SUBPROTOCOL]);
    if ws.selected_protocol().is_none() {
        return ApiError::invalid("the fsync.v1 subprotocol is required").into_response();
    }
    ws.max_message_size(MAX_INBOUND)
        .max_frame_size(MAX_INBOUND)
        .on_upgrade(move |socket| run(st, socket))
}

enum Out {
    Msg(Bytes),
    Close(u16, &'static str),
}

async fn writer(mut sink: SplitSink<WebSocket, WsMessage>, mut rx: mpsc::Receiver<Out>) {
    while let Some(o) = rx.recv().await {
        match o {
            Out::Msg(b) => {
                if sink.send(WsMessage::Binary(b)).await.is_err() {
                    break;
                }
            }
            Out::Close(code, reason) => {
                let _ = sink
                    .send(WsMessage::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                break;
            }
        }
    }
    let _ = sink.close().await;
}

/// One inbound WebSocket message.
enum Incoming {
    Binary(Bytes),
    Text,
    TooBig,
    Closed,
}

async fn next_incoming(stream: &mut SplitStream<WebSocket>) -> Incoming {
    loop {
        match stream.next().await {
            None => return Incoming::Closed,
            Some(Ok(WsMessage::Binary(b))) => return Incoming::Binary(b),
            Some(Ok(WsMessage::Text(_))) => return Incoming::Text,
            Some(Ok(WsMessage::Close(_))) => return Incoming::Closed,
            Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => continue,
            Some(Err(e)) => {
                let s = e.to_string();
                if s.contains("too long") || s.contains("Space limit") || s.contains("capacity") {
                    return Incoming::TooBig;
                }
                return Incoming::Closed;
            }
        }
    }
}

fn encode(id: u64, frame: Frame) -> Bytes {
    Bytes::from(Message::new(id, frame).to_cbor())
}

fn reject(id: u64, e: ApiError) -> Bytes {
    encode(id, Frame::Reject(e.into_problem()))
}

/// The session behind a `HELLO` (S-11.2 step 2).
async fn hello_session(st: &AppState, token: &str) -> ApiResult<SessionLookup> {
    let th = crate::ids::token_hash(token);
    lookup_session(st, th).await
}

/// A pending (re)authentication: HELLO answered with CHALLENGE, waiting for PROVE.
struct Pending {
    lookup: SessionLookup,
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
}

async fn run(st: AppState, socket: WebSocket) {
    let mut restarts = st.coordination.restarts();
    if !st.serving() {
        return;
    }
    let (sink, mut stream) = socket.split();
    let (out_tx, out_rx) = mpsc::channel::<Out>(OUT_QUEUE);
    let w = tokio::spawn(writer(sink, out_rx));
    if let Some((lookup, _)) = handshake(&st, &mut stream, &out_tx).await {
        let mut c = Conn::new(st, lookup, out_tx.clone());
        // Register before re-reading so a concurrent logout either invalidates
        // the read or reaches the registered connection. Cover the gap between
        // HELLO and PROVE as well as a dropped cluster lease.
        if let Some(Flow::Close(code, reason)) = c.validate_session().await {
            c.close(code, reason).await;
        } else {
            tokio::select! {
                biased;
                _ = restarts.changed() => c.close(close::GOING_AWAY, "server restarting").await,
                _ = c.main_loop(&mut stream) => {}
            }
        }
    }
    drop(out_tx);
    let _ = w.await;
}

/// S-11.2: HELLO → CHALLENGE → PROVE → WELCOME within 10 s; anything else closes 4400,
/// authentication failures `REJECT unauthorized` and close 4401.
async fn handshake(
    st: &AppState,
    stream: &mut SplitStream<WebSocket>,
    out: &mpsc::Sender<Out>,
) -> Option<(SessionLookup, ())> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let fail = |code: u16, reason: &'static str| {
        let out = out.clone();
        async move {
            let _ = out.send(Out::Close(code, reason)).await;
        }
    };
    // 1. HELLO
    let m = match tokio::time::timeout_at(deadline, next_incoming(stream))
        .await
        .ok()
    {
        Some(Incoming::Binary(b)) if b.len() > MAX_HANDSHAKE_MESSAGE => {
            fail(close::TOO_BIG, "handshake message too big").await;
            return None;
        }
        Some(Incoming::Binary(b)) => fsync_proto::from_slice::<Message>(&b).ok(),
        Some(Incoming::Text) => {
            fail(close::UNSUPPORTED, "text messages are not supported").await;
            return None;
        }
        _ => None,
    };
    let Some(Message {
        id: hello_id,
        frame: Frame::Hello(h),
    }) = m
    else {
        fail(close::HANDSHAKE, "expected HELLO").await;
        return None;
    };
    // 2.
    let lookup = match hello_session(st, &h.session_token).await {
        Ok(l) => l,
        Err(e) => {
            let _ = out.send(Out::Msg(reject(hello_id, e))).await;
            fail(close::UNAUTHORIZED, "unauthorized").await;
            return None;
        }
    };
    let Ok(server_nonce) = crate::ids::random_bytes::<32>() else {
        fail(close::HANDSHAKE, "internal error").await;
        return None;
    };
    let _ = out
        .send(Out::Msg(encode(
            hello_id,
            Frame::Challenge(Challenge { server_nonce }),
        )))
        .await;
    // 3. PROVE
    let m = match tokio::time::timeout_at(deadline, next_incoming(stream))
        .await
        .ok()
    {
        Some(Incoming::Binary(b)) if b.len() <= MAX_HANDSHAKE_MESSAGE => {
            fsync_proto::from_slice::<Message>(&b).ok()
        }
        _ => None,
    };
    let Some(Message {
        id: prove_id,
        frame: Frame::Prove(p),
    }) = m
    else {
        fail(close::HANDSHAKE, "expected PROVE").await;
        return None;
    };
    if lookup
        .key
        .verify_connect_mac(&h.client_nonce, &server_nonce, &p.mac)
        .is_err()
    {
        let _ = out
            .send(Out::Msg(reject(
                prove_id,
                ApiError::unauthorized().detail("bad connect MAC"),
            )))
            .await;
        fail(close::UNAUTHORIZED, "unauthorized").await;
        return None;
    }
    // 4. WELCOME
    let _ = out
        .send(Out::Msg(encode(
            prove_id,
            Frame::Welcome(Welcome {
                expires: wire_time(lookup.ctx.expires_ms),
            }),
        )))
        .await;
    Some((lookup, ()))
}

/// A bus event forwarded to the connection, tagged with its subscription generation.
struct Forwarded {
    space: [u8; 16],
    generation: u64,
    event: Result<Arc<SpaceEvent>, ()>,
}

/// Position, access and head come from one snapshot. A receiver opened
/// before this snapshot also covers changes between the check and the ACK.
struct StartPosition {
    expiry_ms: Option<Ms>,
    backlog: bool,
}

fn validate_positions(
    tx: &mut (impl crate::store::ReadTx + ?Sized),
    st: &AppState,
    caller: &Caller,
    spaces: &[SubscribeSpace],
    now: Ms,
) -> ApiResult<Vec<StartPosition>> {
    let session = caller.ctx()?;
    tx.prefetch(
        &mut session.check_keys().chain(
            spaces
                .iter()
                .flat_map(|s| space_keys(&s.space_id.0, &session.account_id)),
        ),
    )?;
    crate::auth::session::lookup_session_tx(&st.chains, tx, &session.token_hash, now)?;
    let mut starts = Vec::with_capacity(spaces.len());
    for s in spaces {
        let sid = s.space_id.0;
        let a = authorize_space(&st.chains, tx, &caller.principal, sid, Need::Read, now)
            .map_err(|e| e.space_id(sid))?;
        let h = a
            .head
            .ok_or_else(|| ApiError::internal("space without head"))?;
        if s.seq.saturating_add(1) < h.oldest_seq {
            return Err(ApiError::new(ErrorCode::SeqTruncated)
                .oldest_seq(h.oldest_seq)
                .space_id(sid));
        }
        if s.seq > h.seq || s.keyring_n >= h.keyring_len {
            return Err(ApiError::invalid("position beyond the space's head").space_id(sid));
        }
        starts.push(StartPosition {
            expiry_ms: a
                .member
                .filter(|m| m.kind == "machine")
                .and_then(|m| m.expiry_ms),
            backlog: s.seq < h.seq || s.keyring_n + 1 < h.keyring_len,
        });
    }
    Ok(starts)
}

struct PendingSub {
    rx: broadcast::Receiver<Arc<SpaceEvent>>,
    start: StartPosition,
}

/// One subscribed space (S-11.5).
struct Sub {
    generation: u64,
    task: JoinHandle<()>,
    /// Newest keyring index delivered.
    delivered_n: u32,
    /// Newest log position delivered.
    delivered_seq: u64,
    /// A machine member's expiry: pushes stop after it (spec 7.9).
    expiry_ms: Option<Ms>,
}

impl Drop for Sub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Conn {
    st: AppState,
    session: SessionCtx,
    handle: ConnHandle,
    out: mpsc::Sender<Out>,
    subs: HashMap<[u8; 16], Sub>,
    ev_tx: mpsc::Sender<Forwarded>,
    ev_rx: mpsc::Receiver<Forwarded>,
    notes: broadcast::Receiver<Arc<Notify>>,
    reauth: tokio::sync::watch::Receiver<u64>,
    next_generation: u64,
    pending: Option<Pending>,
    last_rx: tokio::time::Instant,
    last_ping: tokio::time::Instant,
    closed: bool,
}

/// Why the loop ends.
enum Flow {
    Continue,
    Close(u16, &'static str),
}

impl Conn {
    fn new(st: AppState, lookup: SessionLookup, out: mpsc::Sender<Out>) -> Conn {
        let handle = st.hub.register_conn(
            lookup.ctx.account_id,
            lookup.ctx.device_id,
            lookup.ctx.token_hash,
        );
        let notes = st.hub.account_bus(lookup.ctx.account_id);
        let reauth = handle.reauth_receiver();
        let (ev_tx, ev_rx) = mpsc::channel(4096);
        let now = tokio::time::Instant::now();
        Conn {
            st,
            session: lookup.ctx,
            handle,
            out,
            subs: HashMap::new(),
            ev_tx,
            ev_rx,
            notes,
            reauth,
            next_generation: 1,
            pending: None,
            last_rx: now,
            last_ping: now,
            closed: false,
        }
    }

    fn id(&self) -> ConnId {
        self.handle.id()
    }

    fn caller(&self) -> Caller {
        Caller::session(
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            self.session.clone(),
        )
    }

    fn principal(&self) -> Principal {
        self.caller().principal
    }

    /// Queues a durable message (waits for space, closes on timeout).
    async fn send(&mut self, b: Bytes) {
        if self.closed {
            return;
        }
        match tokio::time::timeout(SEND_TIMEOUT, self.out.send(Out::Msg(b))).await {
            Ok(Ok(())) => {}
            _ => self.closed = true,
        }
    }

    async fn close(&mut self, code: u16, reason: &'static str) {
        if !self.closed {
            let _ =
                tokio::time::timeout(SEND_TIMEOUT, self.out.send(Out::Close(code, reason))).await;
            self.closed = true;
        }
    }

    async fn validate_session(&self) -> Option<Flow> {
        match lookup_session(&self.st, self.session.token_hash).await {
            Ok(_) => None,
            Err(e) if *e.code() == ErrorCode::Unauthorized => {
                Some(Flow::Close(close::UNAUTHORIZED, "session ended"))
            }
            Err(_) => Some(Flow::Close(close::GOING_AWAY, "session unavailable")),
        }
    }

    async fn main_loop(&mut self, stream: &mut SplitStream<WebSocket>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while !self.closed {
            let flow = tokio::select! {
                biased;
                _ = self.handle.killed() => Flow::Close(close::UNAUTHORIZED, "session ended"),
                m = next_incoming(stream) => {
                    self.last_rx = tokio::time::Instant::now();
                    match m {
                        Incoming::Binary(b) => self.on_message(b).await,
                        Incoming::Text => Flow::Close(close::UNSUPPORTED, "text messages are not supported"),
                        Incoming::TooBig => Flow::Close(close::TOO_BIG, "message too big"),
                        Incoming::Closed => {
                            self.closed = true;
                            Flow::Continue
                        }
                    }
                }
                // Before pushes (biased): a chain change that dropped a key is applied
                // before any event committed after it (AUTHZ-2).
                _ = reauth_requested(&mut self.reauth) => {
                    let all: Vec<[u8; 16]> = self.subs.keys().copied().collect();
                    self.reauthorize(&all).await;
                    Flow::Continue
                }
                Some(ev) = self.ev_rx.recv() => {
                    self.on_event(ev).await;
                    Flow::Continue
                }
                n = self.notes.recv() => {
                    match n {
                        Ok(n) => {
                            let b = encode(0, Frame::Notify(NotifyFrame {
                                r#ref: n.r#ref.clone(),
                                kind: n.kind.as_str().to_string(),
                            }));
                            self.send(b).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            self.notes = self.st.hub.account_bus(self.session.account_id);
                        }
                    }
                    Flow::Continue
                }
                _ = tick.tick() => self.on_tick().await,
            };
            if let Flow::Close(code, reason) = flow {
                self.close(code, reason).await;
            }
        }
    }

    async fn on_tick(&mut self) -> Flow {
        if self.st.now_ms() >= self.session.expires_ms {
            return Flow::Close(close::UNAUTHORIZED, "session expired");
        }
        let now = tokio::time::Instant::now();
        if now.duration_since(self.last_rx) >= IDLE_CLOSE {
            return Flow::Close(close::GOING_AWAY, "idle");
        }
        if now.duration_since(self.last_ping) >= PING_EVERY {
            self.last_ping = now;
            self.send(encode(0, Frame::Ping)).await;
        }
        Flow::Continue
    }

    /// S-11.4: one client message.
    async fn on_message(&mut self, b: Bytes) -> Flow {
        let (ty, id, body) = match split_message(&b) {
            Ok((t, i, body)) => (t.to_string(), i, body.to_vec()),
            Err(e) => {
                self.send(reject(0, ApiError::invalid(format!("message: {e}"))))
                    .await;
                return Flow::Continue;
            }
        };
        match ty.as_str() {
            "PING" => {
                self.send(encode(id, Frame::Pong)).await;
                Flow::Continue
            }
            "PONG" => Flow::Continue,
            "APPEND" => {
                if let Err(e) = self.charge().await {
                    self.send(reject(id, e)).await;
                    return Flow::Continue;
                }
                let r = self.append(Bytes::from(body)).await;
                let reply = match r {
                    Ok((seq, head)) => encode(
                        id,
                        Frame::Ack(Ack {
                            seq: Some(seq),
                            head: Some(Head(head)),
                            ..Ack::default()
                        }),
                    ),
                    Err(e) => reject(id, e),
                };
                self.send(reply).await;
                Flow::Continue
            }
            "KEYRING_APPEND" => {
                if let Err(e) = self.charge().await {
                    self.send(reject(id, e)).await;
                    return Flow::Continue;
                }
                let reply = match append_keyring(&self.st, self.caller(), &body).await {
                    Ok(r) => encode(id, Frame::Ack(keyring_ack(&r))),
                    Err(e) => reject(id, e),
                };
                self.send(reply).await;
                Flow::Continue
            }
            "LIVE" => {
                self.live(id, &b, &body).await;
                Flow::Continue
            }
            "SUBSCRIBE" | "UNSUBSCRIBE" | "HELLO" | "PROVE" => {
                let m = match fsync_proto::from_slice::<Message>(&b) {
                    Ok(m) => m,
                    Err(e) => {
                        self.send(reject(id, ApiError::invalid(format!("{ty}: {e}"))))
                            .await;
                        return Flow::Continue;
                    }
                };
                match m.frame {
                    Frame::Subscribe(s) => {
                        if let Err(e) = self.charge().await {
                            self.send(reject(id, e)).await;
                            return Flow::Continue;
                        }
                        self.subscribe(id, s.spaces).await;
                        Flow::Continue
                    }
                    Frame::Unsubscribe(u) => {
                        for s in u.spaces {
                            self.subs.remove(&s.0);
                        }
                        self.send(encode(id, Frame::Ack(Ack::default()))).await;
                        Flow::Continue
                    }
                    Frame::Hello(h) => {
                        self.refresh_hello(id, h.session_token, h.client_nonce)
                            .await
                    }
                    Frame::Prove(p) => self.refresh_prove(id, p.mac).await,
                    _ => Flow::Continue,
                }
            }
            _ => {
                self.send(reject(
                    id,
                    ApiError::invalid(format!("unknown or unexpected message type {ty}")),
                ))
                .await;
                Flow::Continue
            }
        }
    }

    /// The per-account bucket of realtime requests (S-7.12).
    async fn charge(&self) -> ApiResult<()> {
        self.st
            .limits()
            .request(
                &format!("a:{}", hex::encode(self.session.account_id)),
                self.st.rate.account_rate(),
            )
            .await
    }

    /// APPEND: exactly `POST .../log` (S-11.4).
    async fn append(&self, body: Bytes) -> ApiResult<(u64, [u8; 32])> {
        let b: Batch =
            fsync_proto::from_slice(&body).map_err(|d| ApiError::invalid(format!("batch: {d}")))?;
        let r = commit::append(&self.st, self.caller(), b.space_id.0, body).await?;
        Ok((r.seq, r.head.0))
    }

    /// LIVE (S-11.4): relayed to the space's other subscribers, never stored.
    async fn live(&mut self, id: u64, whole: &[u8], body: &[u8]) {
        let m = match fsync_proto::from_slice::<Message>(whole) {
            Ok(Message {
                frame: Frame::Live(l),
                ..
            }) => l,
            _ => {
                self.send(reject(id, ApiError::invalid("malformed LIVE")))
                    .await;
                return;
            }
        };
        let space = m.space_id.0;
        // A machine member's subscription ends at its expiry (spec 7.9; AUTHZ-2).
        if self
            .subs
            .get(&space)
            .is_some_and(|s| s.expiry_ms.is_some_and(|e| e <= self.st.now_ms()))
        {
            self.subs.remove(&space);
        }
        if !self.subs.contains_key(&space) {
            self.send(reject(
                id,
                ApiError::new(ErrorCode::NotMember).space_id(space),
            ))
            .await;
            return;
        }
        if m.device_id.0 != self.session.device_id {
            self.send(reject(
                id,
                ApiError::invalid("LIVE device_id is not the session device"),
            ))
            .await;
            return;
        }
        if m.ct.len() > MAX_LIVE_CT {
            self.send(reject(
                id,
                ApiError::invalid("LIVE ct larger than 65,536 bytes"),
            ))
            .await;
            return;
        }
        let key = format!("live:{}:{}", self.id(), hex::encode(space));
        if !self.st.rate.try_take(&key, live_rate()) {
            return;
        }
        let frame = Bytes::from(message_bytes("LIVE", 0, body));
        let from = self.id();
        if !self.st.cfg.cluster {
            self.st
                .hub
                .publish_space(space, SpaceEvent::Live { from, frame });
            return;
        }
        let st = self.st.clone();
        let caller = self.caller();
        // LIVE is best effort. Check authority against the same snapshot
        // that queues the frame, even before a removal reaches this node.
        let result = crate::store::run_write_retries(
            self.st.meta.clone(),
            move |tx| {
                let now = st.now_ms();
                caller.ctx()?.require_current(&st, tx, now)?;
                authorize_space(&st.chains, tx, &caller.principal, space, Need::Read, now)?;
                st.coordination.send_live(tx, space, from, &frame)?;
                Ok::<_, ApiError>(())
            },
            0,
        )
        .await;
        if let Err(e) = result
            && matches!(
                *e.code(),
                ErrorCode::Unauthorized
                    | ErrorCode::NotMember
                    | ErrorCode::KeyNotHeld
                    | ErrorCode::NotFound
            )
        {
            self.subs.remove(&space);
            self.send(reject(id, e)).await;
        }
    }

    /// A refresh HELLO after WELCOME (S-11.2): same account and device, else close 4401.
    async fn refresh_hello(&mut self, id: u64, token: String, client_nonce: [u8; 32]) -> Flow {
        let lookup = match hello_session(&self.st, &token).await {
            Ok(l) => l,
            Err(e) => {
                self.send(reject(id, e)).await;
                return Flow::Close(close::UNAUTHORIZED, "unauthorized");
            }
        };
        if lookup.ctx.account_id != self.session.account_id
            || lookup.ctx.device_id != self.session.device_id
        {
            self.send(reject(
                id,
                ApiError::unauthorized().detail("a refreshed session must be the same device's"),
            ))
            .await;
            return Flow::Close(close::UNAUTHORIZED, "unauthorized");
        }
        let Ok(server_nonce) = crate::ids::random_bytes::<32>() else {
            self.send(reject(id, ApiError::internal("randomness")))
                .await;
            return Flow::Continue;
        };
        self.pending = Some(Pending {
            lookup,
            client_nonce,
            server_nonce,
        });
        self.send(encode(id, Frame::Challenge(Challenge { server_nonce })))
            .await;
        Flow::Continue
    }

    async fn refresh_prove(&mut self, id: u64, mac: [u8; 32]) -> Flow {
        let Some(p) = self.pending.take() else {
            self.send(reject(
                id,
                ApiError::invalid("PROVE without a pending HELLO"),
            ))
            .await;
            return Flow::Continue;
        };
        if p.lookup
            .key
            .verify_connect_mac(&p.client_nonce, &p.server_nonce, &mac)
            .is_err()
        {
            self.send(reject(
                id,
                ApiError::unauthorized().detail("bad connect MAC"),
            ))
            .await;
            return Flow::Close(close::UNAUTHORIZED, "unauthorized");
        }
        self.handle.set_session(p.lookup.ctx.token_hash);
        self.session = p.lookup.ctx;
        if let Some(flow) = self.validate_session().await {
            return flow;
        }
        self.send(encode(
            id,
            Frame::Welcome(Welcome {
                expires: wire_time(self.session.expires_ms),
            }),
        ))
        .await;
        Flow::Continue
    }

    /// Validate the entire request before recording any position. Recheck
    /// authorization and truncation while writing each small group. If access
    /// changes halfway through, no new subscription or push is installed.
    /// Earlier groups only recorded positions a current member had presented.
    async fn prepare_subscriptions(&self, spaces: &[SubscribeSpace]) -> ApiResult<Vec<PendingSub>> {
        const GROUP: usize = 12;
        let st = self.st.clone();
        let caller = self.caller();
        let list = spaces.to_vec();
        run_read(self.st.meta.clone(), move |tx| {
            validate_positions(tx, &st, &caller, &list, st.now_ms()).map(|_| ())
        })
        .await?;
        let mut pending = Vec::with_capacity(spaces.len());
        for part in spaces.chunks(GROUP) {
            // Listen before the final head read. Unchanged subscriptions
            // need no extra catch-up transaction per space. Lagged receivers
            // always replay from the last delivered position.
            let receivers: Vec<_> = part
                .iter()
                .map(|s| self.st.hub.space_bus(s.space_id.0))
                .collect();
            let st = self.st.clone();
            let caller = self.caller();
            let group = part.to_vec();
            let starts = run_write(self.st.meta.clone(), move |tx| {
                let now = st.now_ms();
                let starts = validate_positions(tx, &st, &caller, &group, now)?;
                let session = caller.ctx()?;
                tx.prefetch_for_update(&mut group.iter().map(|s| {
                    (
                        tables::position::TABLE,
                        tables::position::key(&s.space_id.0, &session.device_id),
                    )
                }))?;
                for s in &group {
                    record_position(
                        tx,
                        &s.space_id.0,
                        &session.account_id,
                        &session.device_id,
                        s.seq,
                        now,
                    )?;
                }
                Ok::<_, ApiError>(starts)
            })
            .await?;
            pending.extend(
                receivers
                    .into_iter()
                    .zip(starts)
                    .map(|(rx, start)| PendingSub { rx, start }),
            );
        }
        Ok(pending)
    }

    /// SUBSCRIBE (S-11.4): all-or-nothing validation, positions, `ACK {}`, then per space
    /// bus subscription, backlog and live pushes.
    async fn subscribe(&mut self, id: u64, spaces: Vec<SubscribeSpace>) {
        if spaces.len() > MAX_SUBSCRIBE_PER_MESSAGE {
            self.send(reject(
                id,
                ApiError::invalid("at most 1,000 spaces per SUBSCRIBE"),
            ))
            .await;
            return;
        }
        let new: usize = spaces
            .iter()
            .filter(|s| !self.subs.contains_key(&s.space_id.0))
            .count();
        if self.subs.len() + new > MAX_SUBSCRIPTIONS {
            self.send(reject(
                id,
                ApiError::invalid("at most 10,000 subscriptions per connection"),
            ))
            .await;
            return;
        }
        let pending = match self.prepare_subscriptions(&spaces).await {
            Ok(e) => e,
            Err(e) => {
                self.send(reject(id, e)).await;
                return;
            }
        };
        self.send(encode(id, Frame::Ack(Ack::default()))).await;
        for (s, PendingSub { rx, start }) in spaces.iter().zip(pending) {
            if self.closed {
                return;
            }
            let sid = s.space_id.0;
            let generation = self.next_generation;
            self.next_generation += 1;
            let task = spawn_forwarder(sid, generation, rx, self.ev_tx.clone());
            self.subs.insert(
                sid,
                Sub {
                    generation,
                    task,
                    delivered_n: s.keyring_n,
                    delivered_seq: s.seq,
                    expiry_ms: start.expiry_ms,
                },
            );
            if start.backlog {
                self.catch_up(sid).await;
            }
        }
    }

    /// Pushes everything after the subscription's delivered position from the store
    /// (backlog, gaps, lag; S-11.4, S-11.5).
    async fn catch_up(&mut self, space: [u8; 16]) {
        loop {
            let Some(sub) = self.subs.get(&space) else {
                return;
            };
            let (after_n, after_seq) = (sub.delivered_n, sub.delivered_seq);
            let st = self.st.clone();
            let caller = self.caller();
            let r = run_read(self.st.meta.clone(), move |tx| {
                let now = st.now_ms();
                caller.ctx()?.require_current(&st, tx, now)?;
                let a = authorize_space(&st.chains, tx, &caller.principal, space, Need::Read, now)?;
                let h = a
                    .head
                    .ok_or_else(|| ApiError::internal("space without head"))?;
                let mut entries: Vec<(u32, Vec<u8>)> = Vec::new();
                if after_n + 1 < h.keyring_len {
                    let prefix = tables::keyring::prefix1(&space);
                    let from = tables::keyring::key(&space, after_n + 1);
                    let mut buf = Vec::new();
                    let r = KeyRange::prefix(&prefix, &mut buf)
                        .with_start(std::ops::Bound::Included(from.as_slice()));
                    let mut size = 0usize;
                    for (k, row) in tables::keyring::T.scan_capped(
                        tx,
                        r,
                        KEYRING_PER_MESSAGE,
                        Dir::Asc,
                        KEYRING_MAX_BYTES,
                    )? {
                        if !entries.is_empty() && size + row.entry.len() > KEYRING_MAX_BYTES {
                            break;
                        }
                        size += row.entry.len();
                        entries.push((tables::keyring::decode_key(&k)?.n, row.entry));
                    }
                }
                let mut records: Vec<(u64, [u8; 32], Vec<u8>)> = Vec::new();
                if after_seq < h.seq {
                    if after_seq + 1 < h.oldest_seq {
                        return Err(ApiError::new(ErrorCode::SeqTruncated)
                            .oldest_seq(h.oldest_seq)
                            .space_id(space));
                    }
                    let prefix = tables::log::prefix1(&space);
                    let from = tables::log::key(&space, after_seq + 1);
                    let mut buf = Vec::new();
                    let r = KeyRange::prefix(&prefix, &mut buf)
                        .with_start(std::ops::Bound::Included(from.as_slice()));
                    let mut size = 0usize;
                    for (k, row) in tables::log::T.scan_capped(
                        tx,
                        r,
                        BATCHES_PER_MESSAGE,
                        Dir::Asc,
                        BATCHES_MAX_BYTES,
                    )? {
                        if !records.is_empty() && size + row.batch.len() > BATCHES_MAX_BYTES {
                            break;
                        }
                        size += row.batch.len();
                        records.push((tables::log::decode_key(&k)?.seq, row.head, row.batch));
                    }
                }
                Ok::<_, ApiError>((entries, records))
            })
            .await;
            let (entries, records) = match r {
                Ok(x) => x,
                Err(e) => {
                    // After SUBSCRIBE has been acknowledged, a temporary read
                    // failure must make the client reconnect and resume. A
                    // silent unsubscribe would leave a live but stale socket.
                    match e.code() {
                        ErrorCode::NotMember | ErrorCode::KeyNotHeld | ErrorCode::NotFound => {}
                        ErrorCode::SeqTruncated => self.send(reject(0, e)).await,
                        ErrorCode::Unauthorized => {
                            self.close(close::UNAUTHORIZED, "session ended").await
                        }
                        _ => self.close(close::GOING_AWAY, "backlog unavailable").await,
                    }
                    self.subs.remove(&space);
                    return;
                }
            };
            if entries.is_empty() && records.is_empty() {
                return;
            }
            if !entries.is_empty() {
                let last = entries.last().map(|(n, _)| *n).unwrap_or(after_n);
                let raw: Vec<&[u8]> = entries.iter().map(|(_, e)| e.as_slice()).collect();
                let b = message_bytes(
                    "KEYRING",
                    0,
                    &keyring_body(&fsync_proto::ids::SpaceId(space), &raw),
                );
                self.send(Bytes::from(b)).await;
                if let Some(s) = self.subs.get_mut(&space) {
                    s.delivered_n = s.delivered_n.max(last);
                }
            }
            if !records.is_empty() {
                let last = records.last().map(|(s, _, _)| *s).unwrap_or(after_seq);
                let refs: Vec<(u64, Head, &[u8])> = records
                    .iter()
                    .map(|(s, h, b)| (*s, Head(*h), b.as_slice()))
                    .collect();
                let b = message_bytes(
                    "BATCHES",
                    0,
                    &batches_body(&fsync_proto::ids::SpaceId(space), &refs),
                );
                self.send(Bytes::from(b)).await;
                if let Some(s) = self.subs.get_mut(&space) {
                    s.delivered_seq = s.delivered_seq.max(last);
                }
            }
            if self.closed {
                return;
            }
        }
    }

    /// Re-runs `authorize_space(Read)` for `spaces` (spec 14.2, AUTHZ-2): a subscription
    /// the device no longer reaches is dropped; a machine member's expiry is refreshed.
    async fn reauthorize(&mut self, spaces: &[[u8; 16]]) {
        if spaces.is_empty() {
            return;
        }
        let st = self.st.clone();
        let p = self.principal();
        let session = self.session.clone();
        let list = spaces.to_vec();
        let r = run_read(self.st.meta.clone(), move |tx| {
            let now = st.now_ms();
            tx.prefetch(
                &mut session
                    .check_keys()
                    .chain(list.iter().flat_map(|s| space_keys(s, &session.account_id))),
            )?;
            session.require_current(&st, tx, now)?;
            let mut out = Vec::with_capacity(list.len());
            for s in &list {
                let a = match authorize_space(&st.chains, tx, &p, *s, Need::Read, now) {
                    Ok(a) => Some(a),
                    Err(e)
                        if matches!(
                            e.code(),
                            ErrorCode::NotMember | ErrorCode::KeyNotHeld | ErrorCode::NotFound
                        ) =>
                    {
                        None
                    }
                    Err(e) => return Err(e),
                };
                out.push((
                    *s,
                    a.map(|a| {
                        a.member
                            .filter(|m| m.kind == "machine")
                            .and_then(|m| m.expiry_ms)
                    }),
                ));
            }
            Ok::<_, ApiError>(out)
        })
        .await;
        let results = match r {
            Ok(results) => results,
            Err(e) => {
                // Never send a queued event on a stale subscription.
                if *e.code() == ErrorCode::Unauthorized {
                    self.close(close::UNAUTHORIZED, "session ended").await;
                } else {
                    self.close(close::GOING_AWAY, "membership unavailable")
                        .await;
                }
                return;
            }
        };
        for (s, res) in results {
            match res {
                Some(exp) => {
                    if let Some(sub) = self.subs.get_mut(&s) {
                        sub.expiry_ms = exp;
                    }
                }
                None => {
                    self.subs.remove(&s);
                }
            }
        }
    }

    // Large keyring updates travel as an exact range through the cluster.
    // The subscription was valid immediately before this event. Include
    // its final removal entry, never a later entry, then recheck membership
    // before processing the next event, just as on the inline path.
    async fn keyring_range(&mut self, space: [u8; 16], mut first: u32, last: u32) {
        use std::ops::Bound::Included;
        while first <= last && !self.closed {
            let st = self.st.clone();
            let caller = self.caller();
            let part = run_read(self.st.meta.clone(), move |tx| {
                caller.ctx()?.require_current(&st, tx, st.now_ms())?;
                let start = tables::keyring::key(&space, first);
                let end = tables::keyring::key(&space, last);
                let range = KeyRange::all()
                    .with_start(Included(&start))
                    .with_end(Included(&end));
                let mut entries = Vec::new();
                let mut size = 0;
                for (k, row) in tables::keyring::T.scan_capped(
                    tx,
                    range,
                    KEYRING_PER_MESSAGE,
                    Dir::Asc,
                    KEYRING_MAX_BYTES,
                )? {
                    if tables::keyring::decode_key(&k)?.n != first + entries.len() as u32 {
                        return Err(ApiError::internal("missing keyring entry"));
                    }
                    if !entries.is_empty() && size + row.entry.len() > KEYRING_MAX_BYTES {
                        break;
                    }
                    size += row.entry.len();
                    entries.push(row.entry);
                }
                if entries.is_empty() {
                    return Err(ApiError::internal("keyring unavailable"));
                }
                Ok(entries)
            })
            .await;
            let entries = match part {
                Ok(v) => v,
                Err(e) if *e.code() == ErrorCode::Unauthorized => {
                    self.close(close::UNAUTHORIZED, "session ended").await;
                    return;
                }
                Err(_) => {
                    self.close(close::GOING_AWAY, "keyring unavailable").await;
                    return;
                }
            };
            let raw: Vec<_> = entries.iter().map(Vec::as_slice).collect();
            let through = first + (entries.len() as u32 - 1);
            let b = message_bytes(
                "KEYRING",
                0,
                &keyring_body(&fsync_proto::ids::SpaceId(space), &raw),
            );
            self.send(Bytes::from(b)).await;
            if let Some(sub) = self.subs.get_mut(&space) {
                sub.delivered_n = through;
            }
            if through == last {
                break;
            }
            first = through + 1;
        }
        self.reauthorize(&[space]).await;
    }

    /// S-11.5: one bus event of a subscription.
    async fn on_event(&mut self, f: Forwarded) {
        let Some(sub) = self.subs.get(&f.space) else {
            return;
        };
        if sub.generation != f.generation {
            return;
        }
        if sub.expiry_ms.is_some_and(|e| e <= self.st.now_ms()) {
            self.subs.remove(&f.space);
            return;
        }
        let space = f.space;
        let Ok(ev) = f.event else {
            // Lagged: re-read from the store.
            self.catch_up(space).await;
            return;
        };
        match &*ev {
            SpaceEvent::LogAdvanced { seq } => {
                if *seq > sub.delivered_seq {
                    self.catch_up(space).await;
                }
            }
            SpaceEvent::KeyringRange { first_n, last_n } => {
                if *first_n > sub.delivered_n.saturating_add(1) {
                    self.catch_up(space).await;
                } else if *last_n > sub.delivered_n {
                    self.keyring_range(space, sub.delivered_n + 1, *last_n)
                        .await;
                }
            }
            SpaceEvent::Keyring { first_n, entries } => {
                let dn = sub.delivered_n;
                if *first_n > dn.saturating_add(1) {
                    self.catch_up(space).await;
                    return;
                }
                let skip = (dn + 1).saturating_sub(*first_n) as usize;
                let new: Vec<&[u8]> = entries.iter().skip(skip).map(|b| b.as_ref()).collect();
                if new.is_empty() {
                    return;
                }
                let last = *first_n + entries.len() as u32 - 1;
                for chunk in keyring_chunks(&new) {
                    let b = message_bytes(
                        "KEYRING",
                        0,
                        &keyring_body(&fsync_proto::ids::SpaceId(space), chunk),
                    );
                    self.send(Bytes::from(b)).await;
                }
                if let Some(s) = self.subs.get_mut(&space) {
                    s.delivered_n = last;
                }
                // The entries may have removed the member, moved its membership to a key
                // this device does not hold, or shortened a machine's expiry (spec 14.2,
                // 7.9; AUTHZ-2): re-authorize before anything else of this space is pushed.
                self.reauthorize(&[space]).await;
            }
            SpaceEvent::Batches { records } => {
                let ds = sub.delivered_seq;
                let Some(first) = records.first().map(|r| r.0) else {
                    return;
                };
                if first > ds.saturating_add(1) {
                    self.catch_up(space).await;
                    return;
                }
                let new: Vec<(u64, Head, &[u8])> = records
                    .iter()
                    .filter(|r| r.0 > ds)
                    .map(|(s, h, b)| (*s, Head(*h), b.as_ref()))
                    .collect();
                if new.is_empty() {
                    return;
                }
                let last = new.last().map(|r| r.0).unwrap_or(ds);
                for chunk in new.chunks(BATCHES_PER_MESSAGE) {
                    let b = message_bytes(
                        "BATCHES",
                        0,
                        &batches_body(&fsync_proto::ids::SpaceId(space), chunk),
                    );
                    self.send(Bytes::from(b)).await;
                }
                if let Some(s) = self.subs.get_mut(&space) {
                    s.delivered_seq = last;
                }
            }
            SpaceEvent::Live { from, frame } => {
                if *from != self.id() && !self.closed {
                    // Dropped when the queue is full (S-11.6).
                    let _ = self.out.try_send(Out::Msg(frame.clone()));
                }
            }
            SpaceEvent::Removed { subject } => {
                if *subject == self.session.account_id {
                    self.subs.remove(&space);
                }
            }
            SpaceEvent::Deleted => {
                self.subs.remove(&space);
            }
        }
    }
}

fn spawn_forwarder(
    space: [u8; 16],
    generation: u64,
    mut rx: broadcast::Receiver<Arc<SpaceEvent>>,
    tx: mpsc::Sender<Forwarded>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(e) => Ok(e),
                Err(broadcast::error::RecvError::Lagged(_)) => Err(()),
                Err(broadcast::error::RecvError::Closed) => return,
            };
            if tx
                .send(Forwarded {
                    space,
                    generation,
                    event,
                })
                .await
                .is_err()
            {
                return;
            }
        }
    })
}

/// Splits keyring entries into `KEYRING` pushes of at most [`KEYRING_PER_MESSAGE`] entries
/// and [`KEYRING_MAX_BYTES`] (at least one entry each; INT-1).
pub fn keyring_chunks<'a>(entries: &'a [&'a [u8]]) -> Vec<&'a [&'a [u8]]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut size = 0usize;
    for (i, e) in entries.iter().enumerate() {
        let full = i - start >= KEYRING_PER_MESSAGE || size + e.len() > KEYRING_MAX_BYTES;
        if i > start && full {
            out.push(&entries[start..i]);
            start = i;
            size = 0;
        }
        size += e.len();
    }
    if start < entries.len() {
        out.push(&entries[start..]);
    }
    out
}

/// The `ACK` of a `KEYRING_APPEND` (S-11.3, SI-19).
pub fn keyring_ack(r: &KeyringAppendResponse) -> Ack {
    Ack {
        seq: None,
        head: None,
        spaces: r
            .spaces
            .iter()
            .map(|s| AckSpace {
                space_id: s.space_id,
                keyring_n: s.keyring_n,
                keyring_hash: s.keyring_hash,
            })
            .collect(),
        batches: r
            .batches
            .iter()
            .map(|b| AckBatch {
                seq: b.seq,
                head: b.head,
                space_id: b.space_id,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S-11.4 push chunking, INT-1: at most 1,000 entries and 8 MiB per `KEYRING`
    /// message, at least one entry each, order kept.
    #[test]
    fn keyring_chunks_by_count_and_bytes() {
        let small = vec![0u8; 10];
        let entries: Vec<&[u8]> = (0..2500).map(|_| small.as_slice()).collect();
        let c = keyring_chunks(&entries);
        assert_eq!(
            c.iter().map(|x| x.len()).collect::<Vec<_>>(),
            [1000, 1000, 500]
        );
        let big = vec![0u8; 5 << 20];
        let huge = vec![0u8; 20 << 20];
        let entries: Vec<&[u8]> = vec![&big, &big, &small, &huge, &small];
        let c = keyring_chunks(&entries);
        assert_eq!(c.iter().map(|x| x.len()).collect::<Vec<_>>(), [1, 2, 1, 1]);
        assert!(keyring_chunks(&[]).is_empty());
    }
}
