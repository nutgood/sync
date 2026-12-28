//! Space events waiting for one connection.
//!
//! A task per subscription moves events out of the hub at once, so a slow connection never
//! makes the hub retain them, and never waits while it holds a payload:
//!
//! - events are charged to the connection's [`MAX_BYTES`] and to the process's budget; a
//!   durable event that does not fit is queued as the position to read from the store, in
//!   the same place, so a removed member still gets the keyring range with its removal;
//! - `LIVE` frames only use half of the queue and are dropped over it;
//! - when even a position does not fit, the subscription queues one marker, which makes the
//!   connection read from the store everything up to the time it handles it. Until then
//!   the subscription's events are dropped.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::runtime::JoinHandle;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use super::budget::{Charge, Share};
use crate::hub::{SpaceEvent, SpaceReceiver};

/// Most bytes queued for a connection, including the event it is handling.
pub(super) const MAX_BYTES: usize = 4 << 20;
const MAX_EVENTS: usize = 4096;
/// Charged for an event besides its payload.
const ENTRY_BYTES: usize = 192;

/// An event tagged with its subscription generation.
pub(super) struct Forwarded {
    pub space: [u8; 16],
    pub generation: u64,
    pub event: Queued,
}

pub(super) enum Queued {
    /// Charged until the room is dropped.
    Event(Arc<SpaceEvent>, EventRoom),
    Resync(Resync),
}

pub(super) struct EventRoom {
    _own: OwnedSemaphorePermit,
    _charge: Charge,
}

/// Events were dropped. Call [`Self::start`], then read the store.
pub(super) struct Resync(Arc<AtomicBool>);

impl Resync {
    /// Events published from now on are queued again.
    pub(super) fn start(self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The sending side of a connection's event queue.
#[derive(Clone)]
pub(super) struct EventQueue {
    tx: mpsc::Sender<Forwarded>,
    own: Arc<Semaphore>,
    share: Arc<Share>,
}

impl EventQueue {
    pub(super) fn new(share: Arc<Share>) -> (EventQueue, mpsc::Receiver<Forwarded>) {
        let (tx, rx) = mpsc::channel(MAX_EVENTS);
        let own = Arc::new(Semaphore::new(MAX_BYTES));
        (EventQueue { tx, own, share }, rx)
    }

    /// Forwards a subscription's events until the task is aborted.
    pub(super) fn forward(
        &self,
        space: [u8; 16],
        generation: u64,
        mut rx: SpaceReceiver,
    ) -> JoinHandle<()> {
        let queue = self.clone();
        crate::runtime::spawn(async move {
            let item = |event| Forwarded {
                space,
                generation,
                event,
            };
            let resync = Arc::new(AtomicBool::new(false));
            loop {
                let event = match rx.recv().await {
                    Err(RecvError::Closed) => return,
                    // Committed before the queued marker is handled, so covered by it.
                    _ if resync.load(Ordering::SeqCst) => continue,
                    Ok(event) => event,
                    Err(RecvError::Lagged(_)) => {
                        if !queue.mark(&resync, item, &mut rx).await {
                            return;
                        }
                        continue;
                    }
                };
                let live = matches!(*event, SpaceEvent::Live { .. });
                let sent = match queue.admit(event) {
                    Some((event, room)) => queue.tx.try_send(item(Queued::Event(event, room))),
                    None if live => Ok(()),
                    None if queue.mark(&resync, item, &mut rx).await => Ok(()),
                    None => return,
                };
                // Drops an event that was not queued before waiting.
                let full = match sent {
                    Ok(()) => false,
                    Err(TrySendError::Closed(_)) => return,
                    Err(TrySendError::Full(_event)) => true,
                };
                if full && !queue.mark(&resync, item, &mut rx).await {
                    return;
                }
            }
        })
    }

    fn room(&self, bytes: usize, live: bool) -> Option<EventRoom> {
        let permits = u32::try_from(bytes).ok()?;
        let _own = self.own.clone().try_acquire_many_owned(permits).ok()?;
        let _charge = if live {
            self.share.try_spare(bytes)?
        } else {
            self.share.try_event(bytes)?
        };
        Some(EventRoom { _own, _charge })
    }

    /// Room for an event, or for what is queued instead of it.
    fn admit(&self, event: Arc<SpaceEvent>) -> Option<(Arc<SpaceEvent>, EventRoom)> {
        let bytes = ENTRY_BYTES + payload(&event);
        if matches!(*event, SpaceEvent::Live { .. }) {
            if self.own.available_permits() < MAX_BYTES / 2 + bytes
                || self.tx.capacity() <= MAX_EVENTS / 2
            {
                return None;
            }
            return Some((event, self.room(bytes, true)?));
        }
        if let Some(room) = self.room(bytes, false) {
            return Some((event, room));
        }
        let position = Arc::new(position(&event)?);
        Some((position, self.room(ENTRY_BYTES, false)?))
    }

    /// Queues the subscription's marker. Events published while the queue is full are read
    /// and dropped. `false`: the connection or the hub is gone.
    async fn mark(
        &self,
        resync: &Arc<AtomicBool>,
        item: impl Fn(Queued) -> Forwarded,
        rx: &mut SpaceReceiver,
    ) -> bool {
        // One future for the whole wait, which keeps its turn among the subscriptions.
        let mut place = std::pin::pin!(self.tx.reserve());
        loop {
            tokio::select! {
                biased;
                place = &mut place => {
                    let Ok(place) = place else {
                        return false;
                    };
                    resync.store(true, Ordering::SeqCst);
                    place.send(item(Queued::Resync(Resync(resync.clone()))));
                    return true;
                }
                event = rx.recv() => {
                    if matches!(event, Err(RecvError::Closed)) {
                        return false;
                    }
                }
            }
        }
    }
}

/// Memory held by an event beyond its fixed size.
fn payload(event: &SpaceEvent) -> usize {
    match event {
        SpaceEvent::Keyring { entries, .. } => {
            entries.iter().map(|e| size_of_val(e) + e.len()).sum()
        }
        SpaceEvent::Batches { records } => records.iter().map(|r| size_of_val(r) + r.2.len()).sum(),
        SpaceEvent::Live { frame, .. } => frame.len(),
        SpaceEvent::LogAdvanced { .. }
        | SpaceEvent::KeyringRange { .. }
        | SpaceEvent::Removed { .. }
        | SpaceEvent::ServerAccessChanged
        | SpaceEvent::Deleted => 0,
    }
}

/// Where the store has a durable event's payload.
fn position(event: &SpaceEvent) -> Option<SpaceEvent> {
    match event {
        SpaceEvent::Keyring { first_n, entries } => Some(SpaceEvent::KeyringRange {
            first_n: *first_n,
            last_n: *first_n + (entries.len() as u32).saturating_sub(1),
        }),
        SpaceEvent::Batches { records } => Some(SpaceEvent::LogAdvanced {
            seq: records.last()?.0,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::realtime::budget::{Realtime, test_realtime};
    use crate::hub::Hub;
    use bytes::Bytes;
    use std::time::Duration;

    const S: [u8; 16] = [1; 16];

    fn batches(seq: u64, len: usize) -> SpaceEvent {
        SpaceEvent::Batches {
            records: vec![(seq, [0; 32], Bytes::from(vec![0; len]))],
        }
    }

    fn live(len: usize) -> SpaceEvent {
        SpaceEvent::Live {
            from: 9,
            frame: Bytes::from(vec![0; len]),
        }
    }

    /// Publishes and lets the forwarding task run.
    async fn publish(hub: &Hub, event: SpaceEvent) {
        hub.publish_space(S, event);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    /// A queue with the whole budget to itself.
    fn queue() -> (Realtime, EventQueue, mpsc::Receiver<Forwarded>) {
        let rt = test_realtime(1, 64 << 20);
        let (queue, rx) = EventQueue::new(rt.admit().unwrap());
        (rt, queue, rx)
    }

    /// The event, or `None` for a marker, which it starts.
    fn take(f: Forwarded) -> Option<SpaceEvent> {
        match f.event {
            Queued::Event(e, _) => Some((*e).clone()),
            Queued::Resync(r) => {
                r.start();
                None
            }
        }
    }

    fn drain(rx: &mut mpsc::Receiver<Forwarded>) -> Vec<Option<SpaceEvent>> {
        let mut out = Vec::new();
        while let Ok(f) = rx.try_recv() {
            out.push(take(f));
        }
        out
    }

    /// Past the budget durable events become positions in the same order, and their
    /// budget comes back as they are handled.
    #[tokio::test]
    async fn durable_payloads_over_the_budget_become_positions() {
        let hub = Hub::new();
        let (rt, queue, mut rx) = queue();
        let task = queue.forward(S, 1, hub.space_bus(S));
        let mib = 1 << 20;
        for seq in 1..=3 {
            publish(&hub, batches(seq, mib)).await;
        }
        publish(&hub, batches(4, mib)).await;
        publish(
            &hub,
            SpaceEvent::Keyring {
                first_n: 7,
                entries: vec![Bytes::from(vec![0; mib]); 2],
            },
        )
        .await;
        publish(&hub, SpaceEvent::Removed { subject: [2; 32] }).await;
        assert!(queue.own.available_permits() < mib);
        assert_eq!(
            rt.activity().queue_bytes,
            MAX_BYTES - queue.own.available_permits()
        );
        let mut want: Vec<_> = (1..=3).map(|seq| Some(batches(seq, mib))).collect();
        want.extend([
            Some(SpaceEvent::LogAdvanced { seq: 4 }),
            Some(SpaceEvent::KeyringRange {
                first_n: 7,
                last_n: 8,
            }),
            Some(SpaceEvent::Removed { subject: [2; 32] }),
        ]);
        assert!(drain(&mut rx) == want);
        assert_eq!(queue.own.available_permits(), MAX_BYTES);
        assert_eq!(rt.activity().queue_bytes, 0);
        publish(&hub, batches(5, mib)).await;
        assert!(drain(&mut rx) == [Some(batches(5, mib))]);
        task.abort();
    }

    /// `LIVE` leaves half of the budget to durable events.
    #[tokio::test]
    async fn live_is_dropped_first() {
        let hub = Hub::new();
        let (_rt, queue, mut rx) = queue();
        let task = queue.forward(S, 1, hub.space_bus(S));
        for _ in 0..100 {
            publish(&hub, live((64 << 10) - ENTRY_BYTES)).await;
        }
        assert_eq!(queue.own.available_permits(), MAX_BYTES / 2);
        publish(&hub, batches(1, 1 << 20)).await;
        let got = drain(&mut rx);
        assert_eq!(got.len(), 33);
        assert!(got[32] == Some(batches(1, 1 << 20)));
        // Nor does it fill the queue with small frames.
        for _ in 0..MAX_EVENTS {
            publish(&hub, live(1)).await;
        }
        assert_eq!(queue.tx.capacity(), MAX_EVENTS / 2);
        task.abort();
    }

    /// With a full queue every subscription keeps draining the hub, then queues one marker
    /// each, and events published after the marker follow it.
    #[tokio::test]
    async fn a_full_queue_leaves_one_marker_per_subscription() {
        let hub = Hub::new();
        let (_rt, queue, mut rx) = queue();
        let other = [2; 16];
        let tasks = [
            queue.forward(S, 1, hub.space_bus(S)),
            queue.forward(other, 2, hub.space_bus(other)),
        ];
        for _ in 0..MAX_EVENTS {
            publish(&hub, SpaceEvent::LogAdvanced { seq: 1 }).await;
        }
        assert_eq!(queue.tx.capacity(), 0);
        for seq in 2..500 {
            hub.publish_space(other, batches(seq, 1 << 20));
            publish(&hub, batches(seq, 1 << 20)).await;
        }
        assert_eq!(
            queue.own.available_permits(),
            MAX_BYTES - MAX_EVENTS * ENTRY_BYTES
        );
        let mut got = Vec::new();
        while let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            got.push((f.space, take(f)));
        }
        assert_eq!(got.len(), MAX_EVENTS + 2);
        let mut markers = got.split_off(MAX_EVENTS);
        markers.sort_by_key(|m| m.0);
        assert!(markers == [(S, None), (other, None)]);
        publish(&hub, batches(500, 1)).await;
        assert!(drain(&mut rx) == [Some(batches(500, 1))]);
        for t in tasks {
            t.abort();
        }
    }

    /// Without room in the process's budget a connection still queues a few small events,
    /// then a single marker, however much is published, and resumes once it is handled.
    #[tokio::test]
    async fn a_full_process_leaves_one_marker() {
        let hub = Hub::new();
        let (rt, queue, mut rx) = queue();
        let task = queue.forward(S, 1, hub.space_bus(S));
        let others = queue.share.try_shared(40 << 20).unwrap();
        publish(&hub, batches(1, 1000)).await;
        publish(&hub, live(10)).await;
        // Its position.
        publish(&hub, batches(2, 4000)).await;
        let few = drain(&mut rx);
        assert!(
            few == [
                Some(batches(1, 1000)),
                Some(SpaceEvent::LogAdvanced { seq: 2 })
            ]
        );
        publish(&hub, batches(3, 3800)).await;
        for seq in 4..100 {
            publish(&hub, live(10)).await;
            publish(&hub, batches(seq, 10)).await;
        }
        publish(&hub, SpaceEvent::Removed { subject: [2; 32] }).await;
        assert!(take(rx.try_recv().unwrap()) == Some(batches(3, 3800)));
        let marker = rx.try_recv().unwrap();
        assert!(rx.try_recv().is_err());
        drop(others);
        publish(&hub, batches(100, 10)).await;
        assert!(rx.try_recv().is_err(), "the marker covers it");
        assert!(take(marker).is_none());
        publish(&hub, batches(101, 10)).await;
        assert!(drain(&mut rx) == [Some(batches(101, 10))]);
        assert_eq!(rt.activity().queue_bytes, 0);
        task.abort();
    }
}
