//! Bound application work independently of the blocking pool and the
//! control plane. A backlog of writers always leaves slots for reads.
use super::*;
use crate::store::retry::Queue;
use std::hash::{BuildHasher, RandomState};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

const REQUESTS: usize = 64;
const WRITES: usize = 48;

pub(super) struct Limits {
    requests: Semaphore,
    writers: Semaphore,
    queues: Vec<Queue>,
    hash: RandomState,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            requests: Semaphore::new(REQUESTS),
            writers: Semaphore::new(WRITES),
            queues: (0..4096).map(|_| Arc::new(Mutex::default())).collect(),
            hash: RandomState::new(),
        }
    }
}

impl Limits {
    pub(super) fn enter(
        &self,
        write: bool,
    ) -> Result<(SemaphorePermit<'_>, Option<SemaphorePermit<'_>>)> {
        fn acquire(s: &Semaphore) -> Result<SemaphorePermit<'_>> {
            s.try_acquire().map_err(|_| StoreError::PoolBusy)
        }
        let writer = write.then(|| acquire(&self.writers)).transpose()?;
        Ok((acquire(&self.requests)?, writer))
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_is_released_and_reads_have_a_reserve() {
        let limits = Limits::default();
        let writers: Vec<_> = (0..WRITES).map(|_| limits.enter(true).unwrap()).collect();
        assert!(matches!(limits.enter(true), Err(StoreError::PoolBusy)));
        let readers: Vec<_> = (WRITES..REQUESTS)
            .map(|_| limits.enter(false).unwrap())
            .collect();
        assert!(matches!(limits.enter(false), Err(StoreError::PoolBusy)));
        drop(writers);
        let _writer = limits.enter(true).unwrap();
        drop(readers);
    }
}
