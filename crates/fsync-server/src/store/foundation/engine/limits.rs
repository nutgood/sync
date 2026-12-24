//! Bound application work independently of the blocking pool and the
//! control plane. A backlog of writers always leaves slots for reads.
use super::*;
use crate::store::Work;
use crate::store::retry::Queue;
use std::hash::{BuildHasher, RandomState};
use tokio::sync::{Mutex, Semaphore};

pub(super) struct Limits {
    reads: Arc<Semaphore>,
    writes: Arc<Semaphore>,
    rates: Arc<Semaphore>,
    reports: Arc<Semaphore>,
    workers: Arc<Semaphore>,
    queues: Vec<Queue>,
    hash: RandomState,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            reads: Arc::new(Semaphore::new(48)),
            writes: Arc::new(Semaphore::new(48)),
            rates: Arc::new(Semaphore::new(32)),
            workers: Arc::new(Semaphore::new(8)),
            reports: Arc::new(Semaphore::new(2)),
            queues: (0..4096).map(|_| Arc::new(Mutex::default())).collect(),
            hash: RandomState::new(),
        }
    }
}

impl Limits {
    pub(super) fn slots(&self, work: Work) -> Arc<Semaphore> {
        match work {
            Work::Read => self.reads.clone(),
            Work::Write => self.writes.clone(),
            Work::RateLimit => self.rates.clone(),
            Work::Report => self.reports.clone(),
            Work::Maintenance => self.workers.clone(),
        }
    }

    fn gate(&self, owner: &[u8]) -> Queue {
        let i = self.hash.hash_one(owner) as usize % self.queues.len();
        self.queues[i].clone()
    }
}

impl Tx<'_> {
    /// A reservation update is a checked read/modify/write on shared quota.
    /// Never wait inside an open transaction. If busy, hand the queue to
    /// run_write so this request gets a fresh read version on its turn.
    /// Take at most one local gate, even for multi-owner transactions.
    pub(super) fn reserve(&mut self, key: &[u8]) -> Result<()> {
        let Some(plan) = &mut self.plan else {
            return Ok(());
        };
        if self.turn.is_some() || plan.queued() {
            return Ok(());
        }
        let gate = self.store.limits.gate(key);
        plan.queue(gate.clone());
        self.turn = Some(gate.try_lock_owned().map_err(|_| StoreError::Conflict)?);
        Ok(())
    }
}

pub(super) use crate::store::retry::Turn;
