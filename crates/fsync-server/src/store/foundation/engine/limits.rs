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

    pub(super) fn gate(&self, table: Table, key: &[u8]) -> Queue {
        let i = self.hash.hash_one((table.id(), key)) as usize % self.queues.len();
        self.queues[i].clone()
    }
}

impl Tx<'_> {
    /// Quota is shared across an owner's independent files. Give that key
    /// priority even when a transaction touches individual counters first.
    /// Otherwise serialize commit attempts on the first checked addition.
    pub(super) fn counter_update(&mut self, table: Table, key: &[u8]) -> Result<()> {
        if self.plan.as_ref().is_none_or(|p| p.queued()) {
            return Ok(());
        }
        if table == Table::AcctReserved {
            self.counter_gate = None;
            self.claim(self.store.limits.gate(table, key))?;
        } else if self.counter_gate.is_none() {
            self.counter_gate = Some(self.store.limits.gate(table, key));
        }
        Ok(())
    }

    /// Never wait inside an open transaction. If busy, give run_write a
    /// single queue for this callback. A retry gets a new read version
    /// after reaching the front. FoundationDB still validates every commit.
    pub(super) fn claim(&mut self, gate: Queue) -> Result<()> {
        let Some(plan) = &mut self.plan else {
            return Ok(());
        };
        if self.turn.is_some() || plan.queued() {
            return Ok(());
        }
        plan.queue(gate.clone());
        let turn = gate.try_lock_owned();
        plan.local_miss = turn.is_err();
        self.turn = Some(turn.map_err(|_| StoreError::Conflict)?);
        Ok(())
    }
}

pub(super) use crate::store::retry::Turn;
