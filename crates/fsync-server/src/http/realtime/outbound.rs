//! Messages waiting for one client.
//!
//! The queue is bounded by messages, by [`MAX_BYTES`] and by the process's budget. A message
//! counts until the socket took all of it. Producers reserve room before they build or read
//! what they send, so they hold nothing uncounted while they wait. A message larger than
//! the whole queue goes alone.
//!
//! A large message is written in fragments, which show whether the client makes progress.
//! Only the writer decides that it does not: after `stall`, or much sooner while others wait
//! for the shared bytes this client holds. A producer may wait for as long as the writer
//! makes progress.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::runtime::JoinHandle;
use bytes::Bytes;
use futures_util::{Sink, SinkExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};

use super::budget::{Charge, Share};

/// Most bytes queued for a client, including the message being written.
pub(super) const MAX_BYTES: usize = 8 << 20;
/// Largest WebSocket frame, which bounds the memory a connection keeps for writing.
const FRAGMENT: usize = 32 << 10;
/// How long a client may not take a fragment while others wait for its bytes.
const YIELD_AFTER: Duration = Duration::from_secs(3);
/// A client that takes each fragment within this time reads promptly.
const PROMPT: Duration = Duration::from_secs(1);
/// How long a client may take to receive what precedes the close frame.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

/// The writer is gone: the connection is over.
#[derive(Debug)]
pub(super) struct Disconnected;

/// Bytes set aside in the queue.
pub(super) struct Room {
    charge: Charge,
    /// Part of [`MAX_BYTES`], unless it is within the connection's floor.
    own: Option<OwnedSemaphorePermit>,
}

impl Room {
    pub(super) fn fits(&self, message: &[u8]) -> bool {
        // A message larger than everything shared is charged that much.
        message.len() <= self.charge.bytes() || self.charge.is_all_shared()
    }

    fn shrink(&mut self, bytes: usize) {
        self.charge.shrink(bytes);
        if let Some(own) = &mut self.own {
            drop(own.split(own.num_permits().saturating_sub(bytes)));
        }
    }
}

enum Out {
    Msg(Bytes, Room),
    Close(u16, &'static str),
}

/// The sending side of a client's queue.
#[derive(Clone)]
pub(super) struct Outbox {
    tx: mpsc::Sender<Out>,
    own: Arc<Semaphore>,
    share: Arc<Share>,
    discard: Arc<AtomicBool>,
}

pub(super) struct Writer(JoinHandle<()>);

impl Outbox {
    /// Starts writing to `sink`.
    pub(super) fn start<S>(
        sink: S,
        share: Arc<Share>,
        messages: usize,
        stall: Duration,
    ) -> (Outbox, Writer)
    where
        S: Sink<WsMessage> + Unpin + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(messages);
        let out = Outbox {
            tx,
            own: Arc::new(Semaphore::new(MAX_BYTES)),
            share,
            discard: Arc::default(),
        };
        let task = Write {
            sink,
            own: out.own.clone(),
            share: out.share.clone(),
            discard: out.discard.clone(),
            stall,
        };
        (out, Writer(crate::runtime::spawn(task.run(rx))))
    }

    /// Permits of the connection's own limit to take before shared bytes: all of them, so
    /// one message at a time, while shared bytes are scarce.
    fn own_permits(&self, bytes: usize) -> u32 {
        let own = if self.share.scarce() {
            MAX_BYTES
        } else {
            bytes.min(MAX_BYTES)
        };
        own as u32
    }

    /// Room for `bytes` if there is some now.
    pub(super) fn try_reserve(&self, bytes: usize) -> Option<Room> {
        if bytes <= self.share.floor()
            && let Some(charge) = self.share.try_floor(bytes)
        {
            return Some(Room { charge, own: None });
        }
        let permits = self.own_permits(bytes);
        let own = self.own.clone().try_acquire_many_owned(permits).ok()?;
        let charge = self.share.try_shared(bytes)?;
        let own = Some(own);
        let mut room = Room { charge, own };
        room.shrink(bytes);
        Some(room)
    }

    /// Waits for room for `bytes`. Cancel-safe.
    pub(super) async fn reserve(&self, bytes: usize) -> Result<Room, Disconnected> {
        if let Some(room) = self.try_reserve(bytes) {
            return Ok(room);
        }
        if bytes <= self.share.floor() {
            // Never waits for another client.
            let charge = self.share.wait_floor(bytes).await.ok_or(Disconnected)?;
            return Ok(Room { charge, own: None });
        }
        let own = self.own.clone().acquire_many_owned(self.own_permits(bytes));
        let own = Some(own.await.map_err(|_| Disconnected)?);
        let charge = tokio::select! {
            biased;
            _ = self.disconnected() => None,
            charge = self.share.wait_shared(bytes) => charge,
        };
        let charge = charge.ok_or(Disconnected)?;
        let mut room = Room { charge, own };
        room.shrink(bytes);
        Ok(room)
    }

    /// Queues a message that fits `room`, and gives back what it does not need.
    pub(super) async fn send(&self, message: Bytes, mut room: Room) -> Result<(), Disconnected> {
        debug_assert!(room.fits(&message));
        room.shrink(message.len());
        let sent = self.tx.send(Out::Msg(message, room)).await;
        sent.map_err(|_| Disconnected)
    }

    /// Queues a transient message, unless less than half of the queue would stay free or
    /// shared bytes are scarce.
    pub(super) fn try_send_transient(&self, message: &Bytes) {
        if self.share.scarce()
            || self.own.available_permits() < MAX_BYTES / 2 + message.len()
            || self.tx.capacity() <= self.tx.max_capacity() / 2
        {
            return;
        }
        let permits = message.len() as u32;
        if let Ok(own) = self.own.clone().try_acquire_many_owned(permits)
            && let Some(charge) = self.share.try_shared(message.len())
        {
            let own = Some(own);
            let _ = self
                .tx
                .try_send(Out::Msg(message.clone(), Room { charge, own }));
        }
    }

    /// Closes the connection after the queued messages.
    pub(super) async fn close(&self, code: u16, reason: &'static str) {
        let close = self.tx.send(Out::Close(code, reason));
        let _ = crate::runtime::time::timeout(CLOSE_GRACE, close).await;
    }

    /// Skips the queued messages. The one being written still completes.
    pub(super) fn discard(&self) {
        self.discard.store(true, Ordering::Release);
    }

    /// Resolves once the writer is gone.
    pub(super) async fn disconnected(&self) {
        self.tx.closed().await;
    }
}

impl Writer {
    /// Waits for the queued messages after every [`Outbox`] was dropped, for a limited time.
    pub(super) async fn finish(mut self) {
        if crate::runtime::time::timeout(CLOSE_GRACE, &mut self.0)
            .await
            .is_err()
        {
            self.0.abort();
        }
    }
}

struct Write<S> {
    sink: S,
    own: Arc<Semaphore>,
    share: Arc<Share>,
    discard: Arc<AtomicBool>,
    stall: Duration,
}

/// The client is gone or too slow.
struct Failed;

impl<S: Sink<WsMessage> + Unpin> Write<S> {
    async fn run(mut self, mut rx: mpsc::Receiver<Out>) {
        let mut failed = false;
        while let Some(out) = rx.recv().await {
            let (message, _room) = match out {
                Out::Msg(..) if self.discard.load(Ordering::Acquire) => continue,
                Out::Msg(message, room) => (message, room),
                Out::Close(code, reason) => {
                    let code = code.into();
                    let reason = reason.into();
                    let close = WsMessage::Close(Some(CloseFrame { code, reason }));
                    failed = self.write(close, true).await.is_err();
                    break;
                }
            };
            failed = self.message(message).await.is_err();
            if failed {
                break;
            }
        }
        // Wakes the producers. Messages still queued are dropped with the receiver.
        self.own.close();
        self.share.end();
        drop(rx);
        if !failed {
            let _ = crate::runtime::time::timeout(CLOSE_GRACE, self.sink.close()).await;
        }
    }

    async fn message(&mut self, mut rest: Bytes) -> Result<(), Failed> {
        if rest.len() <= FRAGMENT {
            return self.write(WsMessage::Binary(rest), true).await;
        }
        let mut kind = Data::Binary;
        let mut prompt = true;
        while !rest.is_empty() {
            let part = rest.split_to(FRAGMENT.min(rest.len()));
            let last = rest.is_empty();
            let frame = Frame::message(part, OpCode::Data(kind), last);
            let start = crate::runtime::time::Instant::now();
            self.write(WsMessage::Frame(frame), last).await?;
            prompt &= start.elapsed() < PROMPT;
            kind = Data::Continue;
        }
        self.share.set_prompt(prompt);
        Ok(())
    }

    /// Writes one frame. Without `flush` it may still wait in the socket's buffer, but the
    /// one before it does not.
    async fn write(&mut self, frame: WsMessage, flush: bool) -> Result<(), Failed> {
        let sink = &mut self.sink;
        let mut write = std::pin::pin!(async move {
            if flush {
                sink.send(frame).await
            } else {
                sink.feed(frame).await
            }
        });
        let start = crate::runtime::time::Instant::now();
        loop {
            let step = YIELD_AFTER.min(self.stall);
            if let Ok(written) = crate::runtime::time::timeout(step, &mut write).await {
                return written.map_err(|_| Failed);
            }
            if self.share.must_yield() {
                self.share.shed();
                return Err(Failed);
            }
            if start.elapsed() >= self.stall {
                return Err(Failed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::realtime::budget::{Realtime, test_realtime};
    use futures_util::sink;

    const STALL: Duration = Duration::from_secs(30);
    const SOON: Duration = Duration::from_secs(5);

    fn message(len: usize) -> Bytes {
        Bytes::from(vec![0; len])
    }

    /// A client that reads one message per call. Writing a message ends once it is read.
    struct Client {
        reads: Arc<Semaphore>,
        rx: mpsc::UnboundedReceiver<WsMessage>,
    }

    impl Client {
        async fn next(&mut self) -> WsMessage {
            self.reads.add_permits(1);
            let next = tokio::time::timeout(SOON, self.rx.recv());
            next.await.unwrap().unwrap()
        }

        /// Length of the next message, reassembled.
        async fn next_len(&mut self) -> usize {
            let mut len = 0;
            loop {
                match self.next().await {
                    WsMessage::Frame(f) => {
                        assert!(f.payload().len() <= FRAGMENT);
                        assert_eq!(f.header().opcode == OpCode::Data(Data::Binary), len == 0);
                        len += f.payload().len();
                        if f.header().is_final {
                            return len;
                        }
                    }
                    m => return m.into_data().len(),
                }
            }
        }
    }

    fn start(stall: Duration) -> (Outbox, Writer, Client) {
        start_in(&test_realtime(1, 64 << 20), stall)
    }

    fn start_in(rt: &Realtime, stall: Duration) -> (Outbox, Writer, Client) {
        let (tx, rx) = mpsc::unbounded_channel();
        let reads = Arc::new(Semaphore::new(0));
        let sink = sink::unfold((tx, reads.clone()), |(tx, reads), m| async move {
            reads.acquire().await.unwrap().forget();
            tx.send(m).map(|()| (tx, reads))
        });
        let (out, writer) = Outbox::start(Box::pin(sink), rt.admit().unwrap(), 256, stall);
        (out, writer, Client { reads, rx })
    }

    async fn blocked<T>(f: impl Future<Output = T>) -> bool {
        tokio::time::timeout(Duration::from_millis(50), f)
            .await
            .is_err()
    }

    async fn send(out: &Outbox, len: usize) {
        let room = tokio::time::timeout(SOON, out.reserve(len)).await;
        out.send(message(len), room.unwrap().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn producers_wait_for_bytes_and_unused_room_is_returned() {
        let (out, _writer, mut client) = start(STALL);
        // Reserved for a full page, but a small one was read.
        let room = out.reserve(MAX_BYTES).await.unwrap();
        assert!(out.try_reserve(MAX_BYTES / 2).is_none());
        out.send(message(MAX_BYTES / 2), room).await.unwrap();
        send(&out, MAX_BYTES / 2).await;
        assert!(blocked(out.reserve(MAX_BYTES / 2)).await);
        // The floor still takes small messages, up to its size.
        send(&out, out.share.floor()).await;
        assert!(blocked(out.reserve(1)).await);
        assert_eq!(client.next_len().await, MAX_BYTES / 2);
        assert_eq!(client.next_len().await, MAX_BYTES / 2);
        assert_eq!(client.next_len().await, out.share.floor());
        // Larger than the queue: alone, not never.
        send(&out, 2 * MAX_BYTES).await;
        assert!(out.try_reserve(MAX_BYTES / 2).is_none());
        assert_eq!(client.next_len().await, 2 * MAX_BYTES);
    }

    /// While shared bytes are scarce each client gets one message at a time. A client that
    /// does not read gives way to one that waits, which small messages never have to.
    #[tokio::test]
    async fn stalled_clients_give_way_to_waiting_ones() {
        let rt = test_realtime(8, 32 << 20);
        let mib = 1 << 20;
        let mut stalled = Vec::new();
        for _ in 0..4 {
            let (out, writer, client) = start_in(&rt, STALL);
            while let Some(room) = out.try_reserve(4 * mib) {
                out.send(message(4 * mib), room).await.unwrap();
            }
            stalled.push((out, writer, client));
        }
        let seen = rt.activity();
        assert!(seen.queue_bytes >= 24 * mib && seen.queue_bytes <= 32 * mib);
        let (out, _writer, mut client) = start_in(&rt, STALL);
        send(&out, 1000).await;
        assert_eq!(client.next_len().await, 1000);
        let start = std::time::Instant::now();
        let room = tokio::time::timeout(2 * YIELD_AFTER, out.reserve(8 * mib));
        let room = room.await.unwrap().unwrap();
        assert!(start.elapsed() > YIELD_AFTER / 2);
        out.send(message(8 * mib), room).await.unwrap();
        assert_eq!(client.next_len().await, 8 * mib);
        let shed = rt.activity().connections_shed;
        assert!((1..=4).contains(&shed), "{shed} were disconnected");
    }

    /// A client that took its last large message promptly does not queue behind others.
    #[tokio::test]
    async fn prompt_clients_have_their_own_lane() {
        let rt = test_realtime(8, 64 << 20);
        let mib = 1 << 20;
        let (out, _writer, mut client) = start_in(&rt, STALL);
        let (stalled, _stalled_writer, _stalled) = start_in(&rt, STALL);
        send(&out, mib).await;
        assert_eq!(client.next_len().await, mib);
        let _full = stalled.share.try_shared(100 * mib).unwrap();
        assert!(stalled.try_reserve(mib).is_none());
        let waiting = tokio::spawn(async move { stalled.reserve(mib).await.is_ok() });
        for _ in 0..3 {
            send(&out, mib).await;
            assert_eq!(client.next_len().await, mib);
        }
        // Only messages that leave room for other clients.
        assert!(blocked(out.reserve(MAX_BYTES)).await);
        waiting.abort();
    }

    #[tokio::test]
    async fn transient_messages_leave_half_of_the_queue() {
        let (out, _writer, _client) = start(STALL);
        for _ in 0..1000 {
            out.try_send_transient(&message(64 << 10));
        }
        assert_eq!(out.own.available_permits(), MAX_BYTES / 2);
        let (out, _writer, _client) = start(STALL);
        for _ in 0..1000 {
            out.try_send_transient(&message(1));
        }
        assert!(out.tx.capacity() >= 128);
        let (out, _writer, _client) = start(STALL);
        let _others = out.share.try_shared(40 << 20).unwrap();
        out.try_send_transient(&message(1));
        assert_eq!(out.tx.capacity(), 256, "shared bytes are scarce");
    }

    /// A stalled client releases the queue and wakes a waiting producer.
    #[tokio::test]
    async fn a_stalled_client_is_disconnected() {
        let (out, writer, _client) = start(Duration::from_millis(100));
        for _ in 0..3 {
            send(&out, 2 * out.share.floor()).await;
        }
        let waiting = out.reserve(MAX_BYTES);
        assert!(tokio::time::timeout(SOON, waiting).await.unwrap().is_err());
        tokio::time::timeout(SOON, out.disconnected())
            .await
            .unwrap();
        drop(out);
        tokio::time::timeout(SOON, writer.finish()).await.unwrap();
    }

    #[tokio::test]
    async fn discarded_messages_make_way_for_the_close_frame() {
        let (out, _writer, mut client) = start(STALL);
        for _ in 0..20 {
            let room = out.reserve(1).await.unwrap();
            out.send(message(1), room).await.unwrap();
        }
        out.discard();
        out.close(4401, "session ended").await;
        let mut before = 0;
        loop {
            match client.next().await {
                WsMessage::Close(Some(c)) => break assert_eq!(u16::from(c.code), 4401),
                _ => before += 1,
            }
        }
        assert!(before <= 2, "{before} messages after the discard");
    }
}
