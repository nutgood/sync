//! Realtime channel (API "Realtime channel"; server.md S-11; spec 12.1, 12.2):
//! `GET /v1/realtime`, a WebSocket with subprotocol `fsync.v1`.
//!
//! One task per connection runs a `select!` loop over the socket, the per-space bus
//! events of its subscriptions (forwarded by one small task per subscription), its
//! account's notifications, the kill signal of the hub and a one-second tick (session
//! expiry, keepalive, inactivity). Requests are processed strictly in arrival order
//! (S-11.4). Both the events waiting for the loop ([`events`]) and the messages waiting for
//! the client ([`outbound`]) are bounded in bytes. For a slow client `LIVE` frames are
//! dropped first and durable events are read back from the store (S-11.5, S-11.6). The loop
//! ends the connection when a removal may have been lost that way: the client learns it by
//! reconnecting. All connections of the process share the limits of [`Realtime`].
//!
//! The public handler takes [`crate::auth::PublicIp`] so it is charged to the per-IP
//! bucket (S-7.12); authentication is in-band (S-11.2).

mod budget;
mod events;
mod outbound;
mod socket;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use crate::runtime::JoinHandle;
#[cfg(not(target_arch = "wasm32"))]
use axum::Router;
#[cfg(not(target_arch = "wasm32"))]
use axum::extract::{Request, State};
#[cfg(not(target_arch = "wasm32"))]
use axum::response::{IntoResponse, Response};
#[cfg(not(target_arch = "wasm32"))]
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
use tokio::sync::{OwnedSemaphorePermit, broadcast, mpsc};

#[cfg(not(target_arch = "wasm32"))]
use crate::auth::PublicIp;
use crate::auth::session::{SessionLookup, lookup_session};
use crate::auth::{Principal, SessionCtx};
use crate::clock::Ms;
use crate::domain::commit::{self, Caller};
use crate::domain::keyring::append_keyring;
use crate::domain::state::{Need, authorize_space, space_keys, wire_time};
use crate::domain::truncation::record_position;
use crate::error::{ApiError, ApiResult};
use crate::hub::{
    AccountReceiver, ConnHandle, ConnId, SpaceEvent, SpaceReceiver, reauth_requested,
};
use crate::ratelimit::live_rate;
use crate::state::AppState;
use crate::store::tables;
use crate::store::{Dir, KeyRange, ReadTx, StoreError, WriteBudget, run_read, run_write_retries};
use budget::Share;
pub use budget::{Realtime, RealtimeActivity};
use events::{EventQueue, Forwarded, Queued};
use outbound::{Outbox, Room};
use socket::{Inbox, Incoming, Outgoing, Received};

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
/// server-review-1). A single entry is at most 16 MiB (`MAX_ENTRY_BYTES`). Small enough
/// for a slow client to receive a push before it takes the connection for dead.
pub const KEYRING_MAX_BYTES: usize = 2 << 20;
/// Largest message accepted before `WELCOME` (HELLO and PROVE are small; DOS-4).
pub const MAX_HANDSHAKE_MESSAGE: usize = 4096;
pub const BATCHES_PER_MESSAGE: usize = 100;
pub const BATCHES_MAX_BYTES: usize = 2 << 20;
/// Largest relayed `LIVE` ciphertext (S-11.4).
pub const MAX_LIVE_CT: usize = 65_536;
/// Bytes of a push around each of its entries or records, at most.
const RECORD_OVERHEAD: usize = 64;
/// The rest of a push, at most.
const PUSH_OVERHEAD: usize = 128;
/// Outbound queue (S-11.6).
pub const OUT_QUEUE: usize = 256;
/// How long a client may take none of what is written to it.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// Suggested wait after an upgrade refused for lack of capacity.
#[cfg(not(target_arch = "wasm32"))]
const RETRY_AFTER_SECS: u64 = 10;

/// Close codes (S-11.1, S-11.2).
pub mod close {
    pub const GOING_AWAY: u16 = 1001;
    pub const UNSUPPORTED: u16 = 1003;
    pub const TOO_BIG: u16 = 1009;
    pub const HANDSHAKE: u16 = 4400;
    pub const UNAUTHORIZED: u16 = 4401;
}

#[cfg(not(target_arch = "wasm32"))]
pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/realtime", get(upgrade))
}

/// `GET /v1/realtime`: requires the `fsync.v1` subprotocol (else 400
/// `invalid_request`) and a free connection slot (else 503 `unavailable`).
#[cfg(not(target_arch = "wasm32"))]
async fn upgrade(State(st): State<AppState>, _ip: PublicIp, request: Request) -> Response {
    let (response, socket) = match socket::upgrade(request) {
        Ok(upgrade) => upgrade,
        Err(e) => return e.into_response(),
    };
    let Some(share) = st.realtime.admit() else {
        return ApiError::unavailable()
            .detail("too many realtime connections")
            .retry_after(RETRY_AFTER_SECS)
            .into_response();
    };
    crate::runtime::spawn(async move {
        if let Some(socket) = socket.await {
            let (sink, inbox) = socket::split(socket);
            run(st, share, sink, inbox).await;
        }
    });
    response
}

/// Connect to the ordinary realtime service over a bounded in-process byte
/// stream. Only the HTTP upgrade is skipped. Both ends still use WebSocket
/// frames, HELLO/CHALLENGE/PROVE, the hub and the subscription limits.
#[cfg(target_arch = "wasm32")]
pub async fn connect(
    st: AppState,
) -> ApiResult<tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>> {
    let share = st.realtime.admit().ok_or_else(ApiError::unavailable)?;
    let (client, server) = socket::pair().await;
    let (sink, inbox) = socket::split(server);
    wasm_bindgen_futures::spawn_local(run(st, share, sink, inbox));
    Ok(client)
}

fn encode(id: u64, frame: Frame) -> Bytes {
    Bytes::from(Message::new(id, frame).to_cbor())
}

fn reject(id: u64, e: ApiError) -> Bytes {
    encode(id, Frame::Reject(e.into_problem()))
}

fn live_too_big() -> ApiError {
    ApiError::invalid("LIVE ct larger than 65,536 bytes")
}

/// The session behind a `HELLO` (S-11.2 step 2).
async fn hello_session(st: &AppState, token: &str) -> ApiResult<SessionLookup> {
    let th = crate::ids::token_hash(token);
    lookup_session(st, th).await
}

/// How a connection whose session lookup failed is closed. Only a session known to be
/// invalid may look like a logout to the client.
fn refusal(e: &ApiError) -> (u16, &'static str) {
    if *e.code() == ErrorCode::Unauthorized {
        (close::UNAUTHORIZED, "unauthorized")
    } else {
        (close::GOING_AWAY, "session unavailable")
    }
}

/// A pending (re)authentication: HELLO answered with CHALLENGE, waiting for PROVE.
struct Pending {
    lookup: SessionLookup,
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
}

async fn run(st: AppState, share: Arc<Share>, sink: Outgoing, mut inbox: Inbox) {
    let mut restarts = st.coordination.restarts();
    if !st.serving() {
        return;
    }
    let (out, writer) = Outbox::start(sink, share.clone(), OUT_QUEUE, SEND_TIMEOUT);
    let lookup = tokio::select! {
        biased;
        () = st.coordination.draining() => {
            out.close(close::GOING_AWAY, "server restarting").await;
            None
        }
        lookup = handshake(&st, &mut inbox, &out) => lookup,
    };
    if let Some(lookup) = lookup {
        inbox.authenticated(share.clone());
        let mut c = Conn::new(st, share, lookup, out.clone());
        // Register before re-reading so a concurrent logout either invalidates
        // the read or reaches the registered connection. Cover the gap between
        // HELLO and PROVE as well as a dropped cluster lease.
        if let Some(Flow::Close(code, reason)) = c.validate_session().await {
            c.close(code, reason).await;
        } else {
            tokio::select! {
                biased;
                _ = restarts.changed() => c.close(close::GOING_AWAY, "server restarting").await,
                _ = c.main_loop(&mut inbox) => {}
            }
        }
    }
    drop(out);
    writer.finish().await;
}

/// S-11.2: HELLO → CHALLENGE → PROVE → WELCOME within 10 s; anything else closes 4400,
/// authentication failures `REJECT unauthorized` and close 4401.
async fn handshake(st: &AppState, inbox: &mut Inbox, out: &Outbox) -> Option<SessionLookup> {
    let deadline = crate::runtime::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let fail = |code: u16, reason: &'static str| {
        let out = out.clone();
        async move { out.close(code, reason).await }
    };
    let send = |b: Bytes| async move {
        if let Ok(room) = out.reserve(b.len()).await {
            let _ = out.send(b, room).await;
        }
    };
    // 1. HELLO
    let m = match crate::runtime::time::timeout_at(deadline, inbox.next())
        .await
        .ok()
    {
        Some(Incoming::Binary(m)) if m.bytes.len() <= MAX_HANDSHAKE_MESSAGE => {
            fsync_proto::from_slice::<Message>(&m.bytes).ok()
        }
        Some(Incoming::Binary(_) | Incoming::TooBig) => {
            fail(close::TOO_BIG, "handshake message too big").await;
            return None;
        }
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
            let (code, reason) = refusal(&e);
            send(reject(hello_id, e)).await;
            fail(code, reason).await;
            return None;
        }
    };
    let Ok(server_nonce) = crate::ids::random_bytes::<32>() else {
        fail(close::HANDSHAKE, "internal error").await;
        return None;
    };
    send(encode(
        hello_id,
        Frame::Challenge(Challenge { server_nonce }),
    ))
    .await;
    // 3. PROVE
    let m = match crate::runtime::time::timeout_at(deadline, inbox.next())
        .await
        .ok()
    {
        Some(Incoming::Binary(m)) if m.bytes.len() <= MAX_HANDSHAKE_MESSAGE => {
            fsync_proto::from_slice::<Message>(&m.bytes).ok()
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
        send(reject(
            prove_id,
            ApiError::unauthorized().detail("bad connect MAC"),
        ))
        .await;
        fail(close::UNAUTHORIZED, "unauthorized").await;
        return None;
    }
    // 4. WELCOME
    send(encode(
        prove_id,
        Frame::Welcome(Welcome {
            expires: wire_time(lookup.ctx.expires_ms),
        }),
    ))
    .await;
    Some(lookup)
}

/// Position, access and head come from one snapshot. A receiver opened
/// before this snapshot also covers changes between the check and the ACK.
struct StartPosition {
    expiry_ms: Option<Ms>,
    can_send_live: bool,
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
            .ok_or_else(|| ApiError::internal("space without head").space_id(sid))?;
        if s.seq.saturating_add(1) < h.oldest_seq {
            return Err(ApiError::new(ErrorCode::SeqTruncated)
                .oldest_seq(h.oldest_seq)
                .space_id(sid));
        }
        if s.seq > h.seq || s.keyring_n >= h.keyring_len {
            return Err(ApiError::invalid("position beyond the space's head").space_id(sid));
        }
        starts.push(StartPosition {
            can_send_live: !a.via_primary,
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
    rx: SpaceReceiver,
    start: StartPosition,
}

// Keep the storage cause until the last retry. Several distinct failures
// map to the same 503. Never log space IDs, credentials or backend messages.
struct SubscribeFailure {
    cause: &'static str,
    error: ApiError,
}

impl From<StoreError> for SubscribeFailure {
    fn from(error: StoreError) -> Self {
        let cause = match error {
            StoreError::Conflict => "conflict",
            StoreError::Interrupted => "interrupted",
            StoreError::PoolBusy => "pool_busy",
            StoreError::Superseded => "superseded",
            _ => "store",
        };
        Self {
            cause,
            error: error.into(),
        }
    }
}

impl From<ApiError> for SubscribeFailure {
    fn from(error: ApiError) -> Self {
        Self {
            cause: "callback",
            error,
        }
    }
}

#[derive(Default)]
struct SubscriptionProgress {
    callbacks: AtomicUsize,
    width: AtomicUsize,
}

impl SubscriptionProgress {
    fn attempt(&self, width: usize) {
        self.callbacks.fetch_add(1, Relaxed);
        self.width.store(width, Relaxed);
    }

    fn failed(
        &self,
        stage: &str,
        start: crate::runtime::Instant,
        failure: SubscribeFailure,
    ) -> ApiError {
        if failure.error.status().is_server_error() {
            tracing::warn!(
                stage,
                cause = failure.cause,
                callbacks = self.callbacks.load(Relaxed),
                width = self.width.load(Relaxed),
                elapsed_ms = start.elapsed().as_millis() as u64,
                "SUBSCRIBE failed"
            );
        }
        failure.error
    }
}

const POSITION_PAGE: usize = 256;

// Every head read during an optimistic write adds a possible conflict with
// a concurrent append. A hot first space stays in every prefix. Shrink
// by four per commit conflict so five of the nine normal attempts can run with
// just that space. A lock conflict before the callback finishes keeps
// the current width so the store can queue for those same locks.
fn position_prefix(len: usize, attempt: u32) -> usize {
    len.checked_shr(attempt.saturating_mul(2))
        .unwrap_or_default()
        .max(1)
        .min(len)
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
    can_send_live: bool,
    _slot: OwnedSemaphorePermit,
}

impl Drop for Sub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Conn {
    st: AppState,
    share: Arc<Share>,
    session: SessionCtx,
    handle: ConnHandle,
    out: Outbox,
    subs: HashMap<[u8; 16], Sub>,
    events: EventQueue,
    ev_rx: mpsc::Receiver<Forwarded>,
    notes: AccountReceiver,
    server_access: tokio::sync::watch::Receiver<()>,
    reauth: tokio::sync::watch::Receiver<u64>,
    next_generation: u64,
    pending: Option<Pending>,
    last_rx: crate::runtime::time::Instant,
    last_ping: crate::runtime::time::Instant,
    closed: bool,
}

/// Why the loop ends.
enum Flow {
    Continue,
    Close(u16, &'static str),
}

impl Conn {
    fn new(st: AppState, share: Arc<Share>, lookup: SessionLookup, out: Outbox) -> Conn {
        let handle = st.hub.register_conn(
            lookup.ctx.account_id,
            lookup.ctx.device_id,
            lookup.ctx.token_hash,
        );
        let notes = st.hub.account_bus(lookup.ctx.account_id);
        let reauth = handle.reauth_receiver();
        let server_access = st.hub.server_access();
        let (events, ev_rx) = EventQueue::new(share.clone());
        let now = crate::runtime::time::Instant::now();
        Conn {
            st,
            share,
            session: lookup.ctx,
            handle,
            out,
            subs: HashMap::new(),
            events,
            ev_rx,
            notes,
            server_access,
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

    /// Waits for room for `bytes` in the outbound queue. `None`: the connection is over.
    /// A session that ends meanwhile closes it at once, whatever the client reads.
    async fn reserve(&mut self, bytes: usize) -> Option<Room> {
        if self.closed {
            return None;
        }
        if self.handle.is_killed() {
            self.revoke().await;
            return None;
        }
        if let Some(room) = self.out.try_reserve(bytes) {
            return Some(room);
        }
        let room = tokio::select! {
            biased;
            _ = self.handle.killed() => None,
            room = self.out.reserve(bytes) => Some(room),
        };
        match room {
            Some(Ok(room)) => return Some(room),
            Some(Err(_)) => self.closed = true,
            None => self.revoke().await,
        }
        None
    }

    /// Queues a message in the room reserved for it.
    async fn send_in(&mut self, room: Room, b: Bytes) {
        let sent = tokio::select! {
            biased;
            _ = self.handle.killed() => None,
            sent = self.out.send(b, room) => Some(sent),
        };
        match sent {
            Some(Ok(())) => {}
            Some(Err(_)) => self.closed = true,
            None => self.revoke().await,
        }
    }

    /// Queues a message, waiting for as long as the client makes progress.
    async fn send(&mut self, b: Bytes) {
        if let Some(room) = self.reserve(b.len()).await {
            self.send_in(room, b).await;
        }
    }

    /// Queues a push of `items`, built once there is room for it.
    async fn push<T>(
        &mut self,
        items: &[T],
        len: impl Fn(&T) -> usize,
        build: impl FnOnce(&[T]) -> Vec<u8>,
    ) {
        let bytes = PUSH_OVERHEAD
            + items
                .iter()
                .map(|i| len(i) + RECORD_OVERHEAD)
                .sum::<usize>();
        if let Some(room) = self.reserve(bytes).await {
            self.send_in(room, Bytes::from(build(items))).await;
        }
    }

    async fn close(&mut self, code: u16, reason: &'static str) {
        if !self.closed {
            self.closed = true;
            self.out.close(code, reason).await;
        }
    }

    /// The session ended: nothing that is still queued is sent.
    async fn revoke(&mut self) {
        self.out.discard();
        self.close(close::UNAUTHORIZED, "session ended").await;
    }

    /// The client may have missed the entry that ended its access to a space.
    async fn access_lost(&mut self) {
        self.close(close::GOING_AWAY, "membership changed").await;
    }

    /// The process has no room for what the client asked. It may find some elsewhere, or
    /// later.
    async fn shed(&mut self) {
        self.share.shed();
        self.close(close::GOING_AWAY, "server busy").await;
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

    async fn main_loop(&mut self, inbox: &mut Inbox) {
        let mut tick = crate::runtime::time::interval(Duration::from_secs(1));
        #[cfg(not(target_arch = "wasm32"))]
        tick.set_missed_tick_behavior(crate::runtime::time::MissedTickBehavior::Delay);
        // A shutdown waits for the message being processed. Losing the admission
        // session instead cancels this loop.
        let st = self.st.clone();
        let mut draining = std::pin::pin!(st.coordination.draining());
        while !self.closed {
            let flow = tokio::select! {
                biased;
                _ = self.handle.killed() => {
                    self.revoke().await;
                    Flow::Continue
                }
                _ = self.out.disconnected() => {
                    self.closed = true;
                    Flow::Continue
                }
                () = &mut draining => Flow::Close(close::GOING_AWAY, "server restarting"),
                m = inbox.next() => {
                    self.last_rx = crate::runtime::time::Instant::now();
                    match m {
                        Incoming::Binary(m) => {
                            let flow = self.on_message(m).await;
                            self.last_rx = crate::runtime::time::Instant::now();
                            flow
                        }
                        Incoming::Text => Flow::Close(close::UNSUPPORTED, "text messages are not supported"),
                        Incoming::TooBig => Flow::Close(close::TOO_BIG, "message too big"),
                        Incoming::Busy => {
                            self.shed().await;
                            Flow::Continue
                        }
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
                    self.reauthorize(&all, false).await;
                    Flow::Continue
                }
                // Before pushes too: a steady stream of them must not outlive the session.
                _ = tick.tick() => self.on_tick().await,
                Some(ev) = self.ev_rx.recv() => {
                    let start = crate::runtime::time::Instant::now();
                    self.on_event(ev).await;
                    // Nothing is read meanwhile, which is not the client's silence.
                    self.last_rx += start.elapsed();
                    Flow::Continue
                }
                Ok(()) = self.server_access.changed() => {
                    // The list is always fetched with regular authorization.
                    // No space ID, location, role or name goes to this socket.
                    self.send(encode(0, Frame::Notify(NotifyFrame {
                        r#ref: String::new(),
                        kind: "spaces_changed".into(),
                    }))).await;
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
            };
            if let Flow::Close(code, reason) = flow {
                self.close(code, reason).await;
            }
        }
    }

    fn expired(&self) -> Option<Flow> {
        (self.st.now_ms() >= self.session.expires_ms)
            .then_some(Flow::Close(close::UNAUTHORIZED, "session expired"))
    }

    async fn on_tick(&mut self) -> Flow {
        if let Some(flow) = self.expired() {
            return flow;
        }
        let now = crate::runtime::time::Instant::now();
        if now.duration_since(self.last_rx) >= IDLE_CLOSE {
            return Flow::Close(close::GOING_AWAY, "idle");
        }
        if now.duration_since(self.last_ping) >= PING_EVERY {
            self.last_ping = now;
            self.send(encode(0, Frame::Ping)).await;
        }
        Flow::Continue
    }

    /// S-11.4: one client message. It may be large, so it is dropped before a reply waits
    /// for the client.
    async fn on_message(&mut self, message: Received) -> Flow {
        // Messages are read before the tick. A backlog must not outlive the session.
        if let Some(flow) = self.expired() {
            return flow;
        }
        let b = &message.bytes;
        let (ty, id, body) = match split_message(b) {
            Ok((t, i, body)) => (t.to_string(), i, b.slice_ref(body)),
            Err(e) => {
                let reply = reject(0, ApiError::invalid(format!("message: {e}")));
                drop(message);
                self.send(reply).await;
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
                let r = match self.charge().await {
                    Ok(()) => self.append(body).await,
                    Err(e) => {
                        drop(body);
                        Err(e)
                    }
                };
                drop(message);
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
                let r = match self.charge().await {
                    Ok(()) => append_keyring(&self.st, self.caller(), &body).await,
                    Err(e) => Err(e),
                };
                drop((message, body));
                let reply = match r {
                    Ok(r) => encode(id, Frame::Ack(keyring_ack(&r))),
                    Err(e) => reject(id, e),
                };
                self.send(reply).await;
                Flow::Continue
            }
            "LIVE" => {
                // The envelope and the other members of a LIVE take far less.
                if message.bytes.len() > MAX_LIVE_CT + 4096 {
                    drop((message, body));
                    self.send(reject(id, live_too_big())).await;
                } else {
                    self.live(id, &message.bytes, &body).await;
                }
                Flow::Continue
            }
            "SUBSCRIBE" | "UNSUBSCRIBE" | "HELLO" | "PROVE" => {
                let m = fsync_proto::from_slice::<Message>(b);
                drop((message, body));
                let m = match m {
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
                drop((message, body));
                let ty: String = ty.chars().take(64).collect();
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
        // A primary reader may subscribe to the app's changes. Sending
        // presence requires a direct grant even on a single-node server.
        if self.subs.get(&space).is_some_and(|s| !s.can_send_live) {
            self.send(reject(
                id,
                ApiError::new(ErrorCode::KeyNotHeld).space_id(space),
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
            self.send(reject(id, live_too_big())).await;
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
        let result = run_write_retries(
            self.st.meta.clone(),
            move |tx| {
                let now = st.now_ms();
                caller.ctx()?.require_current(&st, tx, now)?;
                authorize_space(&st.chains, tx, &caller.principal, space, Need::Member, now)?;
                st.coordination.send_live(tx, space, from, &frame)?;
                Ok::<_, ApiError>(())
            },
            WriteBudget::Once,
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
                let (code, reason) = refusal(&e);
                self.send(reject(id, e)).await;
                return Flow::Close(code, reason);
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
        // One SUBSCRIBE can contain 1,000 positions. Four commits suffice
        // without contention. Release the shared turn between pages so
        // other reconnects can progress.
        let st = self.st.clone();
        let caller = self.caller();
        let list = spaces.to_vec();
        let start = crate::runtime::Instant::now();
        // Two replicas can keep changing the same head and device position
        // for the entire normal retry window. Share one deadline across the
        // message for extra retries of optimistic commits.
        let budget = if self.st.cfg.foundationdb.enabled() {
            WriteBudget::Reconnect(start + Duration::from_secs(4))
        } else {
            WriteBudget::Standard
        };
        let progress = Arc::new(SubscriptionProgress::default());
        let validation = progress.clone();
        let turn = self.share.subscribe_turn().await;
        run_read(self.st.meta.clone(), move |tx| {
            validation.attempt(list.len());
            validate_positions(tx, &st, &caller, &list, st.now_ms())?;
            Ok::<_, SubscribeFailure>(())
        })
        .await
        .map_err(|e| progress.failed("validation", start, e))?;
        drop(turn);
        let mut pending = Vec::with_capacity(spaces.len());
        let mut remaining = spaces;
        let mut width = POSITION_PAGE;
        while !remaining.is_empty() {
            let part = &remaining[..remaining.len().min(width)];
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
            let mut commit_attempts = 0;
            progress.callbacks.store(0, Relaxed);
            progress.width.store(0, Relaxed);
            let writing = progress.clone();
            let _turn = self.share.subscribe_turn().await;
            let starts = run_write_retries(
                self.st.meta.clone(),
                move |tx| {
                    let group = &group[..position_prefix(group.len(), commit_attempts)];
                    writing.attempt(group.len());
                    let now = st.now_ms();
                    let starts = validate_positions(tx, &st, &caller, group, now)?;
                    let session = caller.ctx()?;
                    tx.prefetch_for_update(&mut group.iter().map(|s| {
                        (
                            tables::position::TABLE,
                            tables::position::key(&s.space_id.0, &session.device_id),
                        )
                    }))?;
                    for s in group {
                        record_position(
                            tx,
                            &s.space_id.0,
                            &session.account_id,
                            &session.device_id,
                            s.seq,
                            now,
                        )
                        .map_err(|e| ApiError::from(e).space_id(s.space_id.0))?;
                    }
                    commit_attempts += 1;
                    Ok::<_, SubscribeFailure>(starts)
                },
                budget,
            )
            .await
            .map_err(|e| progress.failed("positions", start, e))?;
            // Only the committed prefix can be installed. Drop the other
            // receivers and get a fresh snapshot for the next page. Grow
            // back toward the usual width after a page without conflict.
            let done = starts.len();
            debug_assert!(done > 0 && done <= part.len());
            remaining = &remaining[done..];
            width = if done < part.len() {
                done
            } else {
                (width * 2).min(POSITION_PAGE)
            };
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
        let Some(mut slots) = self.share.subscriptions(spaces.len()) else {
            self.shed().await;
            return;
        };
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
            let Some(slot) = slots.split(1) else {
                return;
            };
            let sid = s.space_id.0;
            let generation = self.next_generation;
            self.next_generation += 1;
            let task = self.events.forward(sid, generation, rx);
            self.subs.insert(
                sid,
                Sub {
                    generation,
                    task,
                    delivered_n: s.keyring_n,
                    delivered_seq: s.seq,
                    expiry_ms: start.expiry_ms,
                    can_send_live: start.can_send_live,
                    _slot: slot,
                },
            );
            if start.backlog {
                self.catch_up(sid).await;
            }
        }
    }

    /// Pushes everything after the subscription's delivered position from the store
    /// (backlog, gaps, lag; S-11.4, S-11.5), one page at a time. A page is read once the
    /// outbound queue has room for it, a small one while the process is short of memory.
    async fn catch_up(&mut self, space: [u8; 16]) {
        let mut bytes = self.page_bytes();
        loop {
            let Some(room) = self.reserve(bytes).await else {
                return;
            };
            let Some(sub) = self.subs.get(&space) else {
                return;
            };
            let (after_n, after_seq) = (sub.delivered_n, sub.delivered_seq);
            let st = self.st.clone();
            let caller = self.caller();
            let turn = self.share.read_turn().await;
            let r = run_read(self.st.meta.clone(), move |tx| {
                read_page(tx, &st, &caller, space, (after_n, after_seq), bytes)
            })
            .await;
            drop(turn);
            let page = match r {
                Ok(page) => page,
                Err(e) => {
                    self.subs.remove(&space);
                    // After SUBSCRIBE has been acknowledged, a temporary read
                    // failure must make the client reconnect and resume. A
                    // silent unsubscribe would leave a live but stale socket.
                    match e.code() {
                        ErrorCode::NotFound => {}
                        ErrorCode::NotMember | ErrorCode::KeyNotHeld => self.access_lost().await,
                        ErrorCode::SeqTruncated => {
                            drop(room);
                            self.send(reject(0, e)).await;
                        }
                        ErrorCode::Unauthorized => self.revoke().await,
                        _ => self.close(close::GOING_AWAY, "backlog unavailable").await,
                    }
                    return;
                }
            };
            if let Some(needs) = page.needs {
                bytes = needs;
                continue;
            }
            if let Some(push) = page.push {
                self.send_in(room, push).await;
            }
            if let Some(sub) = self.subs.get_mut(&space) {
                sub.delivered_n = page.through_n;
                sub.delivered_seq = page.through_seq;
                sub.expiry_ms = page.expiry_ms;
                sub.can_send_live = page.can_send_live;
            }
            if self.closed || !page.more {
                return;
            }
            bytes = bytes.min(PAGE_BYTES).max(self.page_bytes());
        }
    }

    fn page_bytes(&self) -> usize {
        if self.share.scarce() {
            self.share.floor()
        } else {
            PAGE_BYTES
        }
    }

    /// Re-runs `authorize_space(Read)` for `spaces` (spec 14.2, AUTHZ-2): a subscription
    /// the device no longer reaches is dropped; a machine member's expiry is refreshed.
    /// `delivered`: the client has the keyring entries that may have ended its membership,
    /// unless the keyring has advanced past them since.
    async fn reauthorize(&mut self, spaces: &[[u8; 16]], delivered: bool) {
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
                    Ok(a) => Ok(a),
                    Err(e)
                        if matches!(
                            e.code(),
                            ErrorCode::NotMember | ErrorCode::KeyNotHeld | ErrorCode::NotFound
                        ) =>
                    {
                        // From the same snapshot. The entry that ended the access may
                        // still be queued behind the ones already delivered.
                        let keyring_len = tables::space_head::T
                            .get(tx, &tables::space_head::key(s))?
                            .filter(|_| *e.code() != ErrorCode::NotFound)
                            .map_or(0, |h| h.keyring_len);
                        Err((*e.code() == ErrorCode::NotMember, keyring_len))
                    }
                    Err(e) => return Err(e),
                };
                out.push((
                    *s,
                    a.map(|a| {
                        let expiry = a
                            .member
                            .filter(|m| m.kind == "machine")
                            .and_then(|m| m.expiry_ms);
                        (expiry, !a.via_primary)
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
                    self.revoke().await;
                } else {
                    self.close(close::GOING_AWAY, "membership unavailable")
                        .await;
                }
                return;
            }
        };
        for (s, res) in results {
            match res {
                Ok((exp, can_send_live)) => {
                    if let Some(sub) = self.subs.get_mut(&s) {
                        sub.expiry_ms = exp;
                        sub.can_send_live = can_send_live;
                    }
                }
                Err((removed, keyring_len)) => {
                    let Some(sub) = self.subs.remove(&s) else {
                        continue;
                    };
                    let missed = sub.delivered_n.saturating_add(1) < keyring_len;
                    if missed || (removed && !delivered) {
                        self.access_lost().await;
                        return;
                    }
                }
            }
        }
    }

    // Large keyring updates travel as an exact range through the cluster.
    // The subscription was valid immediately before this event. Include
    // its final removal entry, never a later entry, then recheck membership
    // before processing the next event, just as on the inline path.
    async fn keyring_range(&mut self, space: [u8; 16], mut first: u32, last: u32) {
        let mut bytes = self.page_bytes();
        while first <= last {
            let Some(room) = self.reserve(bytes).await else {
                return;
            };
            let st = self.st.clone();
            let caller = self.caller();
            let turn = self.share.read_turn().await;
            let part = run_read(self.st.meta.clone(), move |tx| {
                caller.ctx()?.require_current(&st, tx, st.now_ms())?;
                let entries = keyring_page(tx, &space, first, last, bytes)?;
                if entries.is_empty()
                    || !entries
                        .iter()
                        .map(|e| e.0)
                        .eq((first..).take(entries.len()))
                {
                    return Err(ApiError::internal("missing keyring entry"));
                }
                Ok(match oversized(entries.iter().map(|e| e.1.len()), bytes) {
                    Some(needs) => Err(needs),
                    None => Ok((entries.len() as u32, keyring_push(space, &entries))),
                })
            })
            .await;
            drop(turn);
            let (count, push) = match part {
                Ok(Ok(v)) => v,
                Ok(Err(needs)) => {
                    bytes = needs;
                    continue;
                }
                Err(e) if *e.code() == ErrorCode::Unauthorized => return self.revoke().await,
                Err(_) => return self.close(close::GOING_AWAY, "keyring unavailable").await,
            };
            self.send_in(room, push).await;
            if let Some(sub) = self.subs.get_mut(&space) {
                sub.delivered_n = first + count - 1;
            }
            first += count;
            bytes = bytes.min(PAGE_BYTES).max(self.page_bytes());
        }
        self.reauthorize(&[space], true).await;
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
        let (ev, _room) = match f.event {
            Queued::Event(ev, room) => (ev, room),
            Queued::Resync(resync) => {
                resync.start();
                self.catch_up(space).await;
                return;
            }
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
                let id = fsync_proto::ids::SpaceId(space);
                for chunk in keyring_chunks(&new) {
                    let build =
                        |chunk: &[&[u8]]| message_bytes("KEYRING", 0, &keyring_body(&id, chunk));
                    self.push(chunk, |e| e.len(), build).await;
                }
                if let Some(s) = self.subs.get_mut(&space) {
                    s.delivered_n = last;
                }
                // The entries may have removed the member, moved its membership to a key
                // this device does not hold, or shortened a machine's expiry (spec 14.2,
                // 7.9; AUTHZ-2): re-authorize before anything else of this space is pushed.
                self.reauthorize(&[space], true).await;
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
                let id = fsync_proto::ids::SpaceId(space);
                let len = |r: &(u64, Head, &[u8])| r.2.len();
                for chunk in chunks(&new, len, BATCHES_PER_MESSAGE, BATCHES_MAX_BYTES) {
                    let build = |chunk: &[(u64, Head, &[u8])]| {
                        message_bytes("BATCHES", 0, &batches_body(&id, chunk))
                    };
                    self.push(chunk, len, build).await;
                }
                if let Some(s) = self.subs.get_mut(&space) {
                    s.delivered_seq = last;
                }
            }
            SpaceEvent::Live { from, frame } => {
                if *from != self.id() && !self.closed {
                    // Dropped when the queue fills up (S-11.6).
                    self.out.try_send_transient(frame);
                }
            }
            SpaceEvent::Removed { subject } => {
                if *subject == self.session.account_id {
                    // A direct grant can give way to an existing server
                    // grant. Recheck before dropping that subscription.
                    self.reauthorize(&[space], true).await;
                }
            }
            SpaceEvent::ServerAccessChanged => {
                // An operator pause does not append a keyring entry.
                self.reauthorize(&[space], false).await;
            }
            SpaceEvent::Deleted => {
                self.subs.remove(&space);
            }
        }
    }
}

/// Size of the pushes read from the store.
const PAGE_BYTES: usize = BATCHES_MAX_BYTES;

/// One push of a subscription's backlog.
struct Page {
    /// `None` at the head.
    push: Option<Bytes>,
    /// Instead of a push: one entry or record is larger than the page. Wait for this size
    /// without holding it.
    needs: Option<usize>,
    through_n: u32,
    through_seq: u64,
    expiry_ms: Option<Ms>,
    can_send_live: bool,
    /// The head was further when this was read.
    more: bool,
}

/// The next page after a position: keyring entries while any are missing, then batches.
fn read_page(
    tx: &mut (impl ReadTx + ?Sized),
    st: &AppState,
    caller: &Caller,
    space: [u8; 16],
    (after_n, after_seq): (u32, u64),
    bytes: usize,
) -> ApiResult<Page> {
    let now = st.now_ms();
    caller.ctx()?.require_current(st, tx, now)?;
    let a = authorize_space(&st.chains, tx, &caller.principal, space, Need::Read, now)?;
    let h = a
        .head
        .ok_or_else(|| ApiError::internal("space without head"))?;
    let mut page = Page {
        push: None,
        needs: None,
        through_n: after_n,
        through_seq: after_seq,
        can_send_live: !a.via_primary,
        expiry_ms: a
            .member
            .filter(|m| m.kind == "machine")
            .and_then(|m| m.expiry_ms),
        more: false,
    };
    if after_seq < h.seq && after_seq + 1 < h.oldest_seq {
        return Err(ApiError::new(ErrorCode::SeqTruncated)
            .oldest_seq(h.oldest_seq)
            .space_id(space));
    }
    if after_n + 1 < h.keyring_len {
        let entries = keyring_page(tx, &space, after_n + 1, h.keyring_len - 1, bytes)?;
        let Some((last, _)) = entries.last() else {
            return Err(ApiError::internal("missing keyring entry"));
        };
        page.needs = oversized(entries.iter().map(|e| e.1.len()), bytes);
        if page.needs.is_some() {
            return Ok(page);
        }
        page.through_n = *last;
        page.push = Some(keyring_push(space, &entries));
    } else if after_seq < h.seq {
        let records = log_page(tx, &space, after_seq + 1, bytes)?;
        let Some(last) = records.last() else {
            return Err(ApiError::internal("missing log record"));
        };
        page.needs = oversized(records.iter().map(|r| r.2.len()), bytes);
        if page.needs.is_some() {
            return Ok(page);
        }
        page.through_seq = last.0;
        let refs: Vec<(u64, Head, &[u8])> = records
            .iter()
            .map(|(s, h, b)| (*s, Head(*h), b.as_slice()))
            .collect();
        let body = batches_body(&fsync_proto::ids::SpaceId(space), &refs);
        page.push = Some(Bytes::from(message_bytes("BATCHES", 0, &body)));
    }
    page.more = page.through_n + 1 < h.keyring_len || page.through_seq < h.seq;
    Ok(page)
}

/// Size of a push of these payloads if it is larger than `bytes`.
fn oversized(payloads: impl Iterator<Item = usize>, bytes: usize) -> Option<usize> {
    let size = PUSH_OVERHEAD + payloads.map(|len| len + RECORD_OVERHEAD).sum::<usize>();
    (size > bytes).then_some(size)
}

/// Keyring entries `first..=last`, as many as one push takes.
fn keyring_page(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    first: u32,
    last: u32,
    bytes: usize,
) -> ApiResult<Vec<(u32, Vec<u8>)>> {
    use std::ops::Bound::Included;
    let start = tables::keyring::key(space, first);
    let end = tables::keyring::key(space, last);
    let range = KeyRange::all()
        .with_start(Included(&start))
        .with_end(Included(&end));
    let limit = KEYRING_PER_MESSAGE;
    let mut entries: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut size = PUSH_OVERHEAD;
    for (k, row) in tables::keyring::T.scan_capped(tx, range, limit, Dir::Asc, bytes)? {
        size += row.entry.len() + RECORD_OVERHEAD;
        if !entries.is_empty() && size > bytes {
            break;
        }
        entries.push((tables::keyring::decode_key(&k)?.n, row.entry));
    }
    Ok(entries)
}

/// `(seq, head, raw batch)`.
type StoredRecord = (u64, [u8; 32], Vec<u8>);

/// Log records from `first` on, as many as one push takes.
fn log_page(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    first: u64,
    bytes: usize,
) -> ApiResult<Vec<StoredRecord>> {
    let prefix = tables::log::prefix1(space);
    let from = tables::log::key(space, first);
    let mut buf = Vec::new();
    let range =
        KeyRange::prefix(&prefix, &mut buf).with_start(std::ops::Bound::Included(from.as_slice()));
    let limit = BATCHES_PER_MESSAGE;
    let mut records: Vec<StoredRecord> = Vec::new();
    let mut size = PUSH_OVERHEAD;
    for (k, row) in tables::log::T.scan_capped(tx, range, limit, Dir::Asc, bytes)? {
        size += row.batch.len() + RECORD_OVERHEAD;
        if !records.is_empty() && size > bytes {
            break;
        }
        records.push((tables::log::decode_key(&k)?.seq, row.head, row.batch));
    }
    Ok(records)
}

fn keyring_push(space: [u8; 16], entries: &[(u32, Vec<u8>)]) -> Bytes {
    let raw: Vec<&[u8]> = entries.iter().map(|(_, e)| e.as_slice()).collect();
    let body = keyring_body(&fsync_proto::ids::SpaceId(space), &raw);
    Bytes::from(message_bytes("KEYRING", 0, &body))
}

/// Splits keyring entries into `KEYRING` pushes of at most [`KEYRING_PER_MESSAGE`] entries
/// and [`KEYRING_MAX_BYTES`] (at least one entry each; INT-1).
pub fn keyring_chunks<'a>(entries: &'a [&'a [u8]]) -> Vec<&'a [&'a [u8]]> {
    chunks(entries, |e| e.len(), KEYRING_PER_MESSAGE, KEYRING_MAX_BYTES)
}

/// Splits `items` in order into runs of at most `max_items` and `max_bytes`, or one item.
fn chunks<T>(
    items: &[T],
    len: impl Fn(&T) -> usize,
    max_items: usize,
    max_bytes: usize,
) -> Vec<&[T]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut size = 0usize;
    for (i, item) in items.iter().enumerate() {
        let full = i - start >= max_items || size + len(item) > max_bytes;
        if i > start && full {
            out.push(&items[start..i]);
            start = i;
            size = 0;
        }
        size += len(item);
    }
    if start < items.len() {
        out.push(&items[start..]);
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

    #[test]
    fn conflicting_position_pages_converge_to_a_single_space() {
        let sizes = (0..=crate::store::WRITE_RETRIES)
            .map(|attempt| position_prefix(POSITION_PAGE, attempt))
            .collect::<Vec<_>>();
        assert_eq!(sizes, [256, 64, 16, 4, 1, 1, 1, 1, 1]);
        for len in 1..=POSITION_PAGE {
            assert_eq!(position_prefix(len, 0), len);
            assert_eq!(position_prefix(len, 4), 1);
            assert_eq!(position_prefix(len, u32::MAX), 1);
        }
    }

    /// S-11.4 push chunking, INT-1: at most 1,000 entries and 2 MiB per `KEYRING`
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
        let big = vec![0u8; 5 << 18];
        let huge = vec![0u8; 5 << 20];
        let entries: Vec<&[u8]> = vec![&big, &big, &small, &huge, &small];
        let c = keyring_chunks(&entries);
        assert_eq!(c.iter().map(|x| x.len()).collect::<Vec<_>>(), [1, 2, 1, 1]);
        assert!(keyring_chunks(&[]).is_empty());
    }
}
