//! Space events waiting for one connection.
//!
//! A task per subscription moves events out of the hub at once, so a slow connection never
//! makes the hub retain them, and never waits while it holds a payload:
//!
//! - payloads share a budget of [`MAX_BYTES`]; a durable event over it is queued as the
//!   position to read from the store, in the same place, so a removed member still gets
//!   the keyring range with its removal;
//! - `LIVE` frames only use half of the budget and of the queue, and are dropped over it;
//! - when the queue is full, the subscription's events are dropped until one marker, which
//!   makes the connection read everything it missed from the store, gets a place.

use std::sync::Arc;

use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinHandle;

use crate::hub::{SpaceEvent, SpaceReceiver};

/// Most payload bytes queued for a connection, including the event it is handling.
pub(super) const MAX_BYTES: usize = 4 << 20;
const MAX_EVENTS: usize = 4096;

/// An event tagged with its subscription generation. Its payload counts against the budget
/// until this is dropped.
pub(super) struct Forwarded {
    pub space: [u8; 16],
    pub generation: u64,
    /// `None`: events were lost, read them from the store.
    pub event: Option<Arc<SpaceEvent>>,
    pub room: Option<OwnedSemaphorePermit>,
}

/// The sending side of a connection's event queue.
#[derive(Clone)]
pub(super) struct EventQueue {
    tx: mpsc::Sender<Forwarded>,
    budget: Arc<Semaphore>,
}

impl EventQueue {
    pub(super) fn new() -> (EventQueue, mpsc::Receiver<Forwarded>) {
        let (tx, rx) = mpsc::channel(MAX_EVENTS);
        let budget = Arc::new(Semaphore::new(MAX_BYTES));
        (EventQueue { tx, budget }, rx)
    }

    /// Forwards a subscription's events until the task is aborted.
    pub(super) fn forward(
        &self,
        space: [u8; 16],
        generation: u64,
        mut rx: SpaceReceiver,
    ) -> JoinHandle<()> {
        let queue = self.clone();
        tokio::spawn(async move {
            let item = |event, room| Forwarded {
                space,
                generation,
                event,
                room,
            };
            loop {
                let lost = match rx.recv().await {
                    Ok(event) => match queue.admit(event) {
                        None => false,
                        Some((event, room)) => match queue.tx.try_send(item(Some(event), room)) {
                            Ok(()) => false,
                            Err(TrySendError::Full(_)) => true,
                            Err(TrySendError::Closed(_)) => return,
                        },
                    },
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => return,
                };
                if lost {
                    let Some(place) = queue.place(&mut rx).await else {
                        return;
                    };
                    place.send(item(None, None));
                }
            }
        })
    }

    /// Takes budget for an event's payload, or what is queued instead of it.
    fn admit(
        &self,
        event: Arc<SpaceEvent>,
    ) -> Option<(Arc<SpaceEvent>, Option<OwnedSemaphorePermit>)> {
        let bytes = payload(&event);
        if bytes == 0 {
            return Some((event, None));
        }
        if matches!(*event, SpaceEvent::Live { .. })
            && (self.budget.available_permits() < MAX_BYTES / 2 + bytes
                || self.tx.capacity() <= MAX_EVENTS / 2)
        {
            return None;
        }
        let permits = u32::try_from(bytes).unwrap_or(u32::MAX);
        match self.budget.clone().try_acquire_many_owned(permits) {
            Ok(room) => Some((event, Some(room))),
            Err(_) => position(&event).map(|p| (Arc::new(p), None)),
        }
    }

    /// Waits for a place in the queue. Events published meanwhile are read and dropped.
    async fn place(&self, rx: &mut SpaceReceiver) -> Option<mpsc::Permit<'_, Forwarded>> {
        // One future for the whole wait, which keeps its turn among the subscriptions.
        let mut place = std::pin::pin!(self.tx.reserve());
        loop {
            tokio::select! {
                biased;
                place = &mut place => return place.ok(),
                event = rx.recv() => {
                    if matches!(event, Err(RecvError::Closed)) {
                        return None;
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

    fn drain(rx: &mut mpsc::Receiver<Forwarded>) -> Vec<Option<SpaceEvent>> {
        let mut out = Vec::new();
        while let Ok(f) = rx.try_recv() {
            out.push(f.event.map(|e| (*e).clone()));
        }
        out
    }

    /// Past the budget durable events become positions in the same order, and their
    /// budget comes back as they are handled.
    #[tokio::test]
    async fn durable_payloads_over_the_budget_become_positions() {
        let hub = Hub::new();
        let (queue, mut rx) = EventQueue::new();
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
        assert!(queue.budget.available_permits() < mib);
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
        assert_eq!(queue.budget.available_permits(), MAX_BYTES);
        publish(&hub, batches(5, mib)).await;
        assert!(drain(&mut rx) == [Some(batches(5, mib))]);
        task.abort();
    }

    /// `LIVE` leaves half of the budget to durable events.
    #[tokio::test]
    async fn live_is_dropped_first() {
        let hub = Hub::new();
        let (queue, mut rx) = EventQueue::new();
        let task = queue.forward(S, 1, hub.space_bus(S));
        for _ in 0..100 {
            publish(&hub, live(64 << 10)).await;
        }
        assert_eq!(queue.budget.available_permits(), MAX_BYTES / 2);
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
        let (queue, mut rx) = EventQueue::new();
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
        assert_eq!(queue.budget.available_permits(), MAX_BYTES);
        let mut got = Vec::new();
        while let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            got.push((f.space, f.event.map(|e| (*e).clone())));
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
}
