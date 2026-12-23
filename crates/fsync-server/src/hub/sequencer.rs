//! Per-space async mutexes that exist only while someone holds or waits for them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::OwnedMutexGuard;

use super::{lock, remove_and_shrink};

type Space = [u8; 16];

#[derive(Default)]
struct Sequencer {
    mutex: Arc<tokio::sync::Mutex<()>>,
    /// Number of [`Seat`]s.
    seats: usize,
}

#[derive(Default)]
pub(super) struct Sequencers(Mutex<HashMap<Space, Sequencer>>);

/// A place at one sequencer: waiting for it until `guard` is set, then holding it.
struct Seat {
    all: Arc<Sequencers>,
    space: Space,
    mutex: Arc<tokio::sync::Mutex<()>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for Seat {
    fn drop(&mut self) {
        // Unlock before the sequencer can be removed and replaced by a new one.
        self.guard = None;
        let mut map = lock(&self.all.0);
        if let Some(s) = map.get_mut(&self.space) {
            s.seats -= 1;
            if s.seats == 0 {
                remove_and_shrink(&mut map, &self.space);
            }
        }
    }
}

/// Held while a transaction that touches the locked spaces runs and its events are
/// published (S-2.3).
pub struct SequencerGuard {
    _seats: Vec<Seat>,
    spaces: Vec<Space>,
}

impl SequencerGuard {
    /// The locked spaces, ascending.
    pub fn spaces(&self) -> &[Space] {
        &self.spaces
    }
}

impl Sequencers {
    /// Locks `spaces` (sorted and deduplicated here) in ascending order. Cancel-safe.
    pub(super) async fn lock(self: &Arc<Self>, spaces: &[Space]) -> SequencerGuard {
        let mut spaces = spaces.to_vec();
        spaces.sort_unstable();
        spaces.dedup();
        let mut seats: Vec<Seat> = Vec::with_capacity(spaces.len());
        {
            let mut map = lock(&self.0);
            for space in &spaces {
                let s = map.entry(*space).or_default();
                s.seats += 1;
                seats.push(Seat {
                    all: self.clone(),
                    space: *space,
                    mutex: s.mutex.clone(),
                    guard: None,
                });
            }
        }
        for seat in &mut seats {
            seat.guard = Some(seat.mutex.clone().lock_owned().await);
        }
        SequencerGuard {
            _seats: seats,
            spaces,
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.0).len()
    }
}
