//! Outcome of the latest readiness probe. A metrics scrape must never touch storage,
//! so it reports what the router's own probe found and how long ago that was.
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::time::Duration;

use crate::runtime::Instant;

/// The dependencies of a readiness probe, in a fixed order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Check {
    ObjectStore,
    Pools,
    Replication,
    Volume,
    Metadata,
}

impl Check {
    pub const ALL: [Check; 5] = [
        Check::ObjectStore,
        Check::Pools,
        Check::Replication,
        Check::Volume,
        Check::Metadata,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Check::ObjectStore => "object_store",
            Check::Pools => "pools",
            Check::Replication => "replication",
            Check::Volume => "volume",
            Check::Metadata => "metadata",
        }
    }
}

#[derive(Default)]
pub struct Readiness {
    step: AtomicU8,
    last: Mutex<Option<(Instant, Option<Check>)>>,
}

impl Readiness {
    /// Note the check in progress. A probe that runs out of time blames this one,
    /// even if an earlier probe is the one still waiting for it.
    pub fn enter(&self, check: Check) {
        self.step.store(check as u8, Relaxed);
    }

    pub fn current(&self) -> Check {
        Check::ALL[usize::from(self.step.load(Relaxed))]
    }

    pub fn record(&self, result: Result<(), Check>) {
        *self.last.lock().unwrap() = Some((Instant::now(), result.err()));
    }

    /// Age of the latest completed probe and the check it failed. `None` before the first.
    pub fn last(&self) -> Option<(Duration, Option<Check>)> {
        self.last
            .lock()
            .unwrap()
            .map(|(at, failed)| (at.elapsed(), failed))
    }
}
