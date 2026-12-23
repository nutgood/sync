//! Broadcast topics that cost memory only while they are used.
//!
//! A topic exists while it has a [`Receiver`]. It keeps an event only until every receiver
//! that was subscribed when it was published has read it, and at most `max_events` events
//! and `max_bytes` payload bytes. Past either limit the oldest events are evicted, and a
//! receiver that still needed one gets [`RecvError::Lagged`] once and continues with the
//! oldest event left, as with [`tokio::sync::broadcast`].
//!
//! Lock order: the topic map, then a ring. Tasks are woken with neither held, because
//! dropping a receiver takes both.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::Notify;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

use super::{lock, remove_and_shrink};

/// An empty ring gives back a buffer larger than this many events.
const KEEP_EVENTS: usize = 8;

struct Entry<T> {
    event: Arc<T>,
    bytes: usize,
    /// Receivers that have yet to read it. Never decreases from one entry to the next:
    /// whoever has not read an entry has not read any later one.
    unread: usize,
}

struct Ring<T> {
    entries: VecDeque<Entry<T>>,
    /// Position after the newest entry.
    end: u64,
    /// Payload bytes of `entries`.
    bytes: usize,
    receivers: usize,
    /// The bus is gone: nothing more will be published.
    closed: bool,
}

impl<T> Ring<T> {
    /// Position of the oldest entry.
    fn start(&self) -> u64 {
        self.end - self.entries.len() as u64
    }

    fn push(&mut self, event: Arc<T>, bytes: usize, max_events: usize, max_bytes: usize) {
        self.entries.push_back(Entry {
            event,
            bytes,
            unread: self.receivers,
        });
        self.end += 1;
        self.bytes += bytes;
        while self.entries.len() > max_events || self.bytes > max_bytes {
            self.pop();
        }
        self.release_buffer();
    }

    /// The next event for a receiver at position `next`.
    fn take(&mut self, next: &mut u64) -> Result<Arc<T>, TryRecvError> {
        let start = self.start();
        if *next < start {
            let missed = start - *next;
            *next = start;
            return Err(TryRecvError::Lagged(missed));
        }
        let Some(entry) = self.entries.get_mut((*next - start) as usize) else {
            return Err(if self.closed {
                TryRecvError::Closed
            } else {
                TryRecvError::Empty
            });
        };
        entry.unread -= 1;
        *next += 1;
        let event = entry.event.clone();
        self.drop_read();
        Ok(event)
    }

    /// Removes a receiver at position `next`.
    fn leave(&mut self, next: u64) {
        self.receivers -= 1;
        let read = next.saturating_sub(self.start()) as usize;
        for entry in self.entries.iter_mut().skip(read) {
            entry.unread -= 1;
        }
        self.drop_read();
    }

    /// Drops the entries every receiver has read.
    fn drop_read(&mut self) {
        while self.entries.front().is_some_and(|e| e.unread == 0) {
            self.pop();
        }
        self.release_buffer();
    }

    fn pop(&mut self) {
        if let Some(entry) = self.entries.pop_front() {
            self.bytes -= entry.bytes;
        }
    }

    fn release_buffer(&mut self) {
        if self.entries.is_empty() && self.entries.capacity() > KEEP_EVENTS {
            self.entries = VecDeque::new();
        }
    }
}

struct Topic<T> {
    ring: Mutex<Ring<T>>,
    published: Notify,
}

/// Topics by key.
pub(super) struct Bus<K, T> {
    topics: Mutex<HashMap<K, Arc<Topic<T>>>>,
    max_events: usize,
    max_bytes: usize,
}

impl<K: Copy + Eq + Hash, T> Bus<K, T> {
    pub(super) fn new(max_events: usize, max_bytes: usize) -> Arc<Self> {
        Arc::new(Bus {
            topics: Mutex::new(HashMap::new()),
            max_events,
            max_bytes,
        })
    }

    /// Receives everything published to `key` from now on.
    pub(super) fn subscribe(self: &Arc<Self>, key: K) -> Receiver<K, T> {
        let mut topics = lock(&self.topics);
        let topic = topics
            .entry(key)
            .or_insert_with(|| {
                Arc::new(Topic {
                    ring: Mutex::new(Ring {
                        entries: VecDeque::new(),
                        end: 0,
                        bytes: 0,
                        receivers: 0,
                        closed: false,
                    }),
                    published: Notify::new(),
                })
            })
            .clone();
        let next = {
            let mut ring = lock(&topic.ring);
            ring.receivers += 1;
            ring.end
        };
        Receiver {
            bus: Arc::downgrade(self),
            key,
            topic,
            next,
        }
    }

    /// Publishes an event with a payload of `bytes` to the current receivers of `key`.
    pub(super) fn publish(&self, key: &K, event: T, bytes: usize) {
        let topic = {
            let topics = lock(&self.topics);
            let Some(topic) = topics.get(key) else {
                return;
            };
            lock(&topic.ring).push(Arc::new(event), bytes, self.max_events, self.max_bytes);
            topic.clone()
        };
        topic.published.notify_waiters();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.topics).len()
    }
}

impl<K, T> Drop for Bus<K, T> {
    fn drop(&mut self) {
        for (_, topic) in std::mem::take(&mut *lock(&self.topics)) {
            lock(&topic.ring).closed = true;
            topic.published.notify_waiters();
        }
    }
}

/// A subscription to one topic. The last one to drop removes the topic.
pub struct Receiver<K: Copy + Eq + Hash, T> {
    bus: Weak<Bus<K, T>>,
    key: K,
    topic: Arc<Topic<T>>,
    /// Position of the next event to read.
    next: u64,
}

impl<K: Copy + Eq + Hash, T> Receiver<K, T> {
    /// The next event. Cancel-safe: an event is consumed only by returning it.
    pub async fn recv(&mut self) -> Result<Arc<T>, RecvError> {
        // A receiver with a backlog must not starve the other tasks of its thread.
        tokio::task::consume_budget().await;
        loop {
            // Created before the check, so it sees every publication after the check.
            let published = self.topic.published.notified();
            match lock(&self.topic.ring).take(&mut self.next) {
                Ok(event) => return Ok(event),
                Err(TryRecvError::Lagged(n)) => return Err(RecvError::Lagged(n)),
                Err(TryRecvError::Closed) => return Err(RecvError::Closed),
                Err(TryRecvError::Empty) => {}
            }
            published.await;
        }
    }

    /// The next event if there is one already.
    pub fn try_recv(&mut self) -> Result<Arc<T>, TryRecvError> {
        lock(&self.topic.ring).take(&mut self.next)
    }
}

impl<K: Copy + Eq + Hash, T> Drop for Receiver<K, T> {
    fn drop(&mut self) {
        let bus = self.bus.upgrade();
        // Held across the count and the removal, so no one can subscribe in between.
        let mut topics = bus.as_ref().map(|b| lock(&b.topics));
        let mut ring = lock(&self.topic.ring);
        ring.leave(self.next);
        if ring.receivers == 0
            && let Some(topics) = &mut topics
        {
            remove_and_shrink(topics, &self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const T: Duration = Duration::from_secs(5);

    fn bus(max_events: usize, max_bytes: usize) -> Arc<Bus<u8, u32>> {
        Bus::new(max_events, max_bytes)
    }

    fn now(rx: &mut Receiver<u8, u32>) -> Result<u32, TryRecvError> {
        rx.try_recv().map(|e| *e)
    }

    fn held(rx: &Receiver<u8, u32>) -> (usize, usize) {
        let ring = lock(&rx.topic.ring);
        (ring.entries.len(), ring.bytes)
    }

    #[test]
    fn lags_past_the_event_limit_then_resumes_in_order() {
        let bus = bus(4, usize::MAX);
        let mut slow = bus.subscribe(1);
        for i in 0..10 {
            bus.publish(&1, i, 1);
        }
        assert_eq!(now(&mut slow), Err(TryRecvError::Lagged(6)));
        for i in 6..10 {
            assert_eq!(now(&mut slow), Ok(i));
        }
        assert_eq!(now(&mut slow), Err(TryRecvError::Empty));
    }

    #[test]
    fn lags_past_the_byte_limit() {
        let bus = bus(100, 10);
        let mut slow = bus.subscribe(1);
        for i in 0..5 {
            bus.publish(&1, i, 4);
            assert!(held(&slow).1 <= 10);
        }
        assert_eq!(now(&mut slow), Err(TryRecvError::Lagged(3)));
        assert_eq!(now(&mut slow), Ok(3));
        // An event over the limit on its own is never retained, but is reported.
        bus.publish(&1, 5, 11);
        assert_eq!(held(&slow), (0, 0));
        assert_eq!(now(&mut slow), Err(TryRecvError::Lagged(2)));
        bus.publish(&1, 6, 10);
        assert_eq!(now(&mut slow), Ok(6));
    }

    #[test]
    fn an_event_is_held_only_for_receivers_that_need_it() {
        let bus = bus(100, 1000);
        let mut fast = bus.subscribe(1);
        let mut slow = bus.subscribe(1);
        for i in 0..50 {
            bus.publish(&1, i, 1);
        }
        let mut late = bus.subscribe(1);
        bus.publish(&1, 50, 1);
        for i in 0..=50 {
            assert_eq!(now(&mut fast), Ok(i));
        }
        assert_eq!(now(&mut slow), Ok(0));
        assert_eq!(held(&fast), (50, 50));
        drop(slow);
        assert_eq!(held(&fast), (1, 1), "only `late` still needs an event");
        assert_eq!(now(&mut late), Ok(50));
        assert_eq!(held(&fast), (0, 0));
        assert_eq!(lock(&fast.topic.ring).entries.capacity(), 0);
    }

    /// Dropping a lagged receiver must not touch entries it was never counted on, nor
    /// underflow on those already evicted.
    #[test]
    fn a_lagged_receiver_can_leave() {
        let bus = bus(2, usize::MAX);
        let lagged = bus.subscribe(1);
        let mut other = bus.subscribe(1);
        for i in 0..5 {
            bus.publish(&1, i, 1);
        }
        drop(lagged);
        assert_eq!(now(&mut other), Err(TryRecvError::Lagged(3)));
        assert_eq!(now(&mut other), Ok(3));
        assert_eq!(now(&mut other), Ok(4));
        assert_eq!(held(&other), (0, 0));
    }

    #[test]
    fn the_last_receiver_removes_its_topic() {
        let bus = bus(4, 4);
        let a = bus.subscribe(1);
        let b = bus.subscribe(1);
        let c = bus.subscribe(2);
        assert_eq!(bus.len(), 2);
        drop(a);
        assert_eq!(bus.len(), 2);
        drop(b);
        assert_eq!(bus.len(), 1);
        bus.publish(&1, 0, 1);
        drop(c);
        assert_eq!(bus.len(), 0);
        // A new topic does not replay anything.
        let mut again = bus.subscribe(1);
        assert_eq!(now(&mut again), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn cancelling_recv_loses_nothing() {
        let bus = bus(4, 4);
        let mut rx = bus.subscribe(1);
        {
            let mut recv = std::pin::pin!(rx.recv());
            tokio::select! {
                biased;
                _ = &mut recv => panic!("nothing was published"),
                _ = tokio::task::yield_now() => {}
            }
            bus.publish(&1, 7, 1);
            // Woken, then dropped without being polled again.
        }
        assert_eq!(now(&mut rx), Ok(7));
    }

    #[tokio::test]
    async fn receivers_drain_then_close_when_the_bus_is_gone() {
        let bus = bus(4, 4);
        let mut rx = bus.subscribe(1);
        let mut idle = bus.subscribe(2);
        let waiting = tokio::spawn(async move { idle.recv().await.map(|e| *e) });
        tokio::task::yield_now().await;
        bus.publish(&1, 7, 1);
        drop(bus);
        assert_eq!(now(&mut rx), Ok(7));
        assert_eq!(now(&mut rx), Err(TryRecvError::Closed));
        let closed = tokio::time::timeout(T, waiting).await.unwrap().unwrap();
        assert_eq!(closed, Err(RecvError::Closed));
    }

    /// Every receiver sees each publisher's events in one common order without a gap while
    /// others come and go, and nothing is left behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_publish_receive_and_churn() {
        const N: u32 = 5000;
        let bus = bus(N as usize, usize::MAX);
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let mut rx = bus.subscribe(1);
                tokio::spawn(async move {
                    for i in 0..N {
                        assert_eq!(*rx.recv().await.unwrap(), i);
                    }
                })
            })
            .collect();
        let churn: Vec<_> = (0..4)
            .map(|_| {
                let bus = bus.clone();
                tokio::spawn(async move {
                    for _ in 0..1000 {
                        let mut on = bus.subscribe(1);
                        let _other = bus.subscribe(2);
                        let _ = now(&mut on);
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        let publisher = {
            let bus = bus.clone();
            tokio::spawn(async move {
                for i in 0..N {
                    bus.publish(&1, i, 1);
                    bus.publish(&2, i, 1);
                    if i % 64 == 0 {
                        tokio::task::yield_now().await;
                    }
                }
            })
        };
        for task in readers.into_iter().chain(churn).chain([publisher]) {
            tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(bus.len(), 0);
    }
}
