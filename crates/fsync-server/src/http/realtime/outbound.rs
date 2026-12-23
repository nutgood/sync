//! Messages waiting for one client.
//!
//! The queue is bounded by messages and by [`MAX_BYTES`]. A message counts until the socket
//! took all of it. Producers reserve room before they build or read what they send, so they
//! hold nothing uncounted while they wait. A message larger than the whole budget goes
//! alone.
//!
//! Only the writer decides that a client is too slow: it gives up on a message the client
//! does not take in time. A producer may wait for as long as the writer makes progress.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message as WsMessage};
use bytes::Bytes;
use futures_util::{Sink, SinkExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinHandle;

/// Most bytes queued for a client, including the message being written.
pub(super) const MAX_BYTES: usize = 8 << 20;
/// A client must take a message within `stall` plus its length at this rate per second.
const MIN_RATE: usize = 32 << 10;
/// How long a client may take to receive what precedes the close frame.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

/// The writer is gone: the connection is over.
#[derive(Debug)]
pub(super) struct Disconnected;

/// Bytes set aside in the queue.
pub(super) struct Room(OwnedSemaphorePermit);

enum Out {
    Msg(Bytes, Room),
    Close(u16, &'static str),
}

/// The sending side of a client's queue.
#[derive(Clone)]
pub(super) struct Outbox {
    tx: mpsc::Sender<Out>,
    budget: Arc<Semaphore>,
    discard: Arc<AtomicBool>,
}

pub(super) struct Writer(JoinHandle<()>);

fn permits(bytes: usize) -> u32 {
    bytes.min(MAX_BYTES) as u32
}

impl Outbox {
    /// Starts writing to `sink`.
    pub(super) fn start<S>(sink: S, messages: usize, stall: Duration) -> (Outbox, Writer)
    where
        S: Sink<WsMessage> + Unpin + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(messages);
        let out = Outbox {
            tx,
            budget: Arc::new(Semaphore::new(MAX_BYTES)),
            discard: Arc::default(),
        };
        let (budget, discard) = (out.budget.clone(), out.discard.clone());
        let task = tokio::spawn(write(sink, rx, budget, discard, stall));
        (out, Writer(task))
    }

    /// Room for `bytes` if there is some now.
    pub(super) fn try_reserve(&self, bytes: usize) -> Option<Room> {
        let budget = self.budget.clone();
        budget.try_acquire_many_owned(permits(bytes)).ok().map(Room)
    }

    /// Waits for room for `bytes`. Cancel-safe.
    pub(super) async fn reserve(&self, bytes: usize) -> Result<Room, Disconnected> {
        let budget = self.budget.clone();
        let room = budget.acquire_many_owned(permits(bytes)).await;
        room.map(Room).map_err(|_| Disconnected)
    }

    /// Queues a message, first adjusting `room` to its length.
    pub(super) async fn send(&self, message: Bytes, mut room: Room) -> Result<(), Disconnected> {
        let (held, need) = (room.0.num_permits(), message.len().min(MAX_BYTES));
        if held > need {
            drop(room.0.split(held - need));
        } else if held < need {
            room.0.merge(self.reserve(need - held).await?.0);
        }
        let sent = self.tx.send(Out::Msg(message, room)).await;
        sent.map_err(|_| Disconnected)
    }

    /// Queues a transient message, unless less than half of the queue would stay free.
    pub(super) fn try_send_transient(&self, message: &Bytes) {
        if self.budget.available_permits() < MAX_BYTES / 2 + message.len()
            || self.tx.capacity() <= self.tx.max_capacity() / 2
        {
            return;
        }
        if let Some(room) = self.try_reserve(message.len()) {
            let _ = self.tx.try_send(Out::Msg(message.clone(), room));
        }
    }

    /// Closes the connection after the queued messages.
    pub(super) async fn close(&self, code: u16, reason: &'static str) {
        let close = self.tx.send(Out::Close(code, reason));
        let _ = tokio::time::timeout(CLOSE_GRACE, close).await;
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
        if tokio::time::timeout(CLOSE_GRACE, &mut self.0)
            .await
            .is_err()
        {
            self.0.abort();
        }
    }
}

async fn write<S>(
    mut sink: S,
    mut rx: mpsc::Receiver<Out>,
    budget: Arc<Semaphore>,
    discard: Arc<AtomicBool>,
    stall: Duration,
) where
    S: Sink<WsMessage> + Unpin,
{
    let mut stalled = false;
    while let Some(out) = rx.recv().await {
        // `_room` is released once the message is written.
        let (len, message, _room) = match out {
            Out::Msg(..) if discard.load(Ordering::Acquire) => continue,
            Out::Msg(b, room) => (b.len(), WsMessage::Binary(b), Some(room)),
            Out::Close(code, reason) => {
                let reason = reason.into();
                (0, WsMessage::Close(Some(CloseFrame { code, reason })), None)
            }
        };
        let closing = matches!(message, WsMessage::Close(_));
        let limit = stall + Duration::from_secs((len / MIN_RATE) as u64);
        let sent = tokio::time::timeout(limit, sink.send(message)).await;
        stalled = !matches!(sent, Ok(Ok(())));
        if closing || stalled {
            break;
        }
    }
    // Wakes the producers. Messages still queued are dropped with the receiver.
    budget.close();
    drop(rx);
    if !stalled {
        let _ = tokio::time::timeout(CLOSE_GRACE, sink.close()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

        async fn next_len(&mut self) -> usize {
            self.next().await.into_data().len()
        }
    }

    fn start(stall: Duration) -> (Outbox, Writer, Client) {
        let (tx, rx) = mpsc::unbounded_channel();
        let reads = Arc::new(Semaphore::new(0));
        let sink = sink::unfold((tx, reads.clone()), |(tx, reads), m| async move {
            reads.acquire().await.unwrap().forget();
            tx.send(m).map(|()| (tx, reads))
        });
        let (out, writer) = Outbox::start(Box::pin(sink), 256, stall);
        (out, writer, Client { reads, rx })
    }

    async fn blocked<T>(f: impl Future<Output = T>) -> bool {
        tokio::time::timeout(Duration::from_millis(50), f)
            .await
            .is_err()
    }

    #[tokio::test]
    async fn producers_wait_for_bytes_and_unused_room_is_returned() {
        let (out, _writer, mut client) = start(STALL);
        // Reserved for a full page, but a small one was read.
        let room = out.reserve(MAX_BYTES).await.unwrap();
        assert!(out.try_reserve(1).is_none());
        out.send(message(MAX_BYTES / 2), room).await.unwrap();
        // More than was reserved.
        let room = out.reserve(1).await.unwrap();
        out.send(message(MAX_BYTES / 2), room).await.unwrap();
        assert!(blocked(out.reserve(1)).await);
        for _ in 0..2 {
            assert_eq!(client.next_len().await, MAX_BYTES / 2);
        }
        // Larger than the budget: alone, not never.
        let room = tokio::time::timeout(SOON, out.reserve(2 * MAX_BYTES))
            .await
            .unwrap()
            .unwrap();
        out.send(message(2 * MAX_BYTES), room).await.unwrap();
        assert!(out.try_reserve(1).is_none());
        assert_eq!(client.next_len().await, 2 * MAX_BYTES);
    }

    #[tokio::test]
    async fn transient_messages_leave_half_of_the_queue() {
        let (out, _writer, _client) = start(STALL);
        for _ in 0..1000 {
            out.try_send_transient(&message(64 << 10));
        }
        assert_eq!(out.budget.available_permits(), MAX_BYTES / 2);
        let (out, _writer, _client) = start(STALL);
        for _ in 0..1000 {
            out.try_send_transient(&message(1));
        }
        assert!(out.tx.capacity() >= 128);
    }

    /// A stalled client releases the queue and wakes a waiting producer.
    #[tokio::test]
    async fn a_stalled_client_is_disconnected() {
        let (out, writer, _client) = start(Duration::from_millis(100));
        for _ in 0..3 {
            let room = out.reserve(1).await.unwrap();
            out.send(message(1), room).await.unwrap();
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
                WsMessage::Close(Some(c)) => break assert_eq!(c.code, 4401),
                _ => before += 1,
            }
        }
        assert!(before <= 2, "{before} messages after the discard");
    }
}
