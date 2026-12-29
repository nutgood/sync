//! Optional per-operation observation. Normal transfers need no handle.
//! Each operation runs on the client's local executor. Only its own polls
//! see the handle, even when reads, writes and the sync loop interleave.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    future::{Future, poll_fn},
    rc::{Rc, Weak},
    task::{Poll, Waker},
};

use crate::{Error, Event, HostError, ProtoErrorCode, SpaceId, Sync, inner::Inner};

/// State of one read or one atomic write, including a batch of files.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum TransferPhase {
    /// The handle has not run yet.
    #[default]
    Idle,
    /// Reading, verifying, preparing or writing bytes locally.
    Active,
    /// The local outbox transaction has started. Await its result.
    Committing,
    /// Locally durable, waiting for the verified log. Safe to go offline.
    Pending,
    /// The outbox stopped this write. A successful retry can still confirm it.
    Blocked(ProtoErrorCode),
    /// Confirmed by the verified space log at this sequence number.
    Synced(u64),
    /// Completed locally (for example, a download).
    Complete,
    /// Stopped before publication or removed from the outbox.
    Cancelled,
    /// The operation returned an error before enqueueing a write.
    Failed,
}

/// Snapshot of a single transfer. The byte counters are deliberately separate.
/// Deduplication, compression and retries can all change network traffic.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    /// Current phase.
    pub phase: TransferPhase,
    /// Input bytes consumed by the chunker, across all files in this operation.
    pub prepared_bytes: u64,
    /// Verified bytes returned to the caller or accepted by its sink.
    pub delivered_bytes: u64,
    /// Encrypted bytes remaining in the durable upload jobs. Zero alone does
    /// not mean the write is confirmed. Check [`TransferPhase::Synced`].
    pub pending_bytes: u64,
    /// Space and durable intent ID, once locally committed. Also usable with
    /// [`crate::Space::pending`] and [`crate::Space::cancel_pending`].
    pub intent: Option<(SpaceId, u64)>,
}

struct State {
    owner: Weak<Inner>,
    progress: RefCell<TransferProgress>,
    stop: Cell<bool>,
    wake: RefCell<Option<Waker>>,
    /// The write in the outbox transaction that started last.
    commit: Cell<Option<(SpaceId, u64)>>,
    /// This handle's entry in [`Transfers::pending`].
    key: Cell<Option<(SpaceId, u64)>>,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(key) = self.key.get()
            && let Some(inner) = self.owner.upgrade()
        {
            inner.transfers.pending.borrow_mut().remove(&key);
        }
    }
}

/// A one-use handle for progress and cancellation. Clones observe the same
/// operation. The handle retains neither the client nor its encryption keys.
#[derive(Clone)]
pub struct Transfer(Rc<State>);

impl Sync {
    /// Create a handle for a single read or atomic write on this client.
    ///
    /// ```no_run
    /// # async fn demo(sync: fsync_client::Sync, space: fsync_client::Space,
    /// # source: fsync_client::PutSource) -> Result<(), fsync_client::Error> {
    /// let upload = sync.transfer();
    /// let node = upload.run(space.put("/clip", source, Default::default())).await?;
    /// // The handle continues to track this write while the outbox runs.
    /// sync.flush().await?;
    /// println!("{:?}", upload.progress());
    /// # Ok(()) }
    /// ```
    pub fn transfer(&self) -> Transfer {
        Transfer(Rc::new(State {
            owner: self.inner.me.clone(),
            progress: RefCell::default(),
            stop: Cell::new(false),
            wake: RefCell::default(),
            commit: Cell::default(),
            key: Cell::default(),
        }))
    }
}

impl Transfer {
    /// Current progress, including confirmation after [`Self::run`] returns.
    pub fn progress(&self) -> TransferProgress {
        self.0.progress.borrow().clone()
    }

    /// Request cancellation, waking even a stalled source or sink. Returns
    /// false once local commit has started or the operation has ended.
    /// After local commit use [`crate::Space::cancel_pending`], which also
    /// checks that the server cannot already be processing the write.
    pub fn cancel(&self) -> bool {
        if !matches!(
            self.0.progress.borrow().phase,
            TransferPhase::Idle | TransferPhase::Active
        ) {
            return false;
        }
        self.0.stop.set(true);
        let wake = self.0.wake.take();
        if let Some(waker) = wake {
            waker.wake();
        }
        true
    }

    /// Run one transfer (including `put_many`) on the creating client.
    /// Drive the returned future to completion, using [`Self::cancel`] to
    /// interrupt it. Keep the sync loop and unrelated tasks outside the scope.
    pub async fn run<T>(&self, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        use TransferPhase::*;
        let state = &self.0;
        let inner = state.owner.upgrade().ok_or(Error::NoAccount)?;
        if state.progress.borrow().phase != Idle {
            return Err(Error::InvalidArgument(
                "transfer handle already used".into(),
            ));
        }
        state.progress.borrow_mut().phase = Active;
        let _guard = Running(state, &inner);
        let result = {
            futures::pin_mut!(work);
            poll_fn(|cx| {
                if state.stop.get() {
                    return Poll::Ready(Err(HostError::Cancelled.into()));
                }
                state.wake.replace(Some(cx.waker().clone()));
                let slot = &inner.transfers.active;
                let _restore = Restore(slot, slot.replace(Some(state.clone())));
                work.as_mut().poll(cx)
            })
            .await
        };
        // The work future and its staging holds have been dropped. Do not
        // hide the original operation error behind a temporary storage error.
        if result.is_err() {
            let _ = crate::objects::reap(&inner).await;
        }
        let mut p = state.progress.borrow_mut();
        if matches!(p.phase, Active | Committing) {
            p.phase = match &result {
                Ok(_) => Complete,
                Err(Error::Host(HostError::Cancelled)) => Cancelled,
                Err(_) => Failed,
            };
        }
        result
    }
}

struct Running<'a>(&'a Rc<State>, &'a Inner);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let Self(state, inner) = self;
        state.wake.take();
        let mut progress = state.progress.borrow_mut();
        match (&progress.phase, state.commit.get()) {
            (TransferPhase::Active, _) => progress.phase = TransferPhase::Cancelled,
            // Dropped while the store was writing. The next scan of the
            // outbox finds out whether the write exists.
            (TransferPhase::Committing, Some(key)) => inner.transfers.follow(state, key),
            _ => {}
        }
    }
}

struct Restore<'a>(&'a RefCell<Option<Rc<State>>>, Option<Rc<State>>);

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.0.replace(self.1.take());
    }
}

#[derive(Default)]
pub(crate) struct Transfers {
    active: RefCell<Option<Rc<State>>>,
    pending: RefCell<HashMap<(SpaceId, u64), Weak<State>>>,
}

impl Transfers {
    pub fn prepared(&self, bytes: usize) {
        if let Some(state) = &*self.active.borrow() {
            state.progress.borrow_mut().prepared_bytes += bytes as u64;
        }
    }

    pub fn delivered(&self, bytes: usize) {
        if let Some(state) = &*self.active.borrow() {
            state.progress.borrow_mut().delivered_bytes += bytes as u64;
        }
    }

    fn follow(&self, state: &Rc<State>, key: (SpaceId, u64)) {
        state.key.set(Some(key));
        self.pending.borrow_mut().insert(key, Rc::downgrade(state));
    }

    /// Settle handles whose caller was dropped during the local commit.
    /// `queued` holds every write in the outbox and its remaining bytes.
    pub fn settle(&self, queued: &HashMap<(SpaceId, u64), u64>) {
        let states: Vec<_> = self
            .pending
            .borrow()
            .iter()
            .filter_map(|(key, state)| Some((*key, state.upgrade()?)))
            .collect();
        for ((space, id), state) in states {
            if state.progress.borrow().phase != TransferPhase::Committing {
                continue;
            }
            match queued.get(&(space, id)) {
                Some(&bytes) => self.update(space, id, TransferPhase::Pending, Some(bytes)),
                None => self.unlanded(space, id),
            }
        }
    }

    /// The store never kept this write, so another one can use its ID.
    pub fn unlanded(&self, space: SpaceId, id: u64) {
        let state = self.pending.borrow_mut().remove(&(space, id));
        if let Some(state) = state.and_then(|state| state.upgrade()) {
            state.key.set(None);
            state.progress.borrow_mut().phase = TransferPhase::Cancelled;
        }
    }

    pub fn committing(&self, space: SpaceId, id: u64) -> Result<(), Error> {
        if let Some(state) = &*self.active.borrow() {
            if state.stop.get() {
                return Err(HostError::Cancelled.into());
            }
            let mut p = state.progress.borrow_mut();
            if p.phase == TransferPhase::Active {
                p.phase = TransferPhase::Committing;
                state.commit.set(Some((space, id)));
            }
        }
        Ok(())
    }

    pub fn queued(&self, space: SpaceId, id: u64, bytes: u64) {
        if let Some(state) = &*self.active.borrow() {
            let mut p = state.progress.borrow_mut();
            if p.phase == TransferPhase::Committing {
                p.intent = Some((space, id));
                p.pending_bytes = bytes;
                p.phase = TransferPhase::Pending;
                self.follow(state, (space, id));
            }
        }
    }

    pub fn update(&self, space: SpaceId, id: u64, phase: TransferPhase, bytes: Option<u64>) {
        let state = self
            .pending
            .borrow()
            .get(&(space, id))
            .and_then(Weak::upgrade);
        if let Some(state) = state {
            let mut p = state.progress.borrow_mut();
            p.phase = phase;
            p.intent = Some((space, id));
            if let Some(bytes) = bytes {
                p.pending_bytes = bytes;
            }
        }
    }

    pub fn observe(&self, event: &Event) {
        match event {
            Event::WriteCommitted { space, intent, seq } => {
                self.update(*space, *intent, TransferPhase::Synced(*seq), Some(0))
            }
            Event::WriteBlocked {
                space,
                intent,
                code,
            } => self.update(*space, *intent, TransferPhase::Blocked(code.clone()), None),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ByteSink, ByteSource, LocalFuture, PutOptions, PutSource,
        objects::tests::{data, setup},
    };
    use futures::FutureExt;
    use pollster::block_on;

    #[test]
    fn one_handle_follows_a_batch_through_quota_and_verified_confirmation() {
        let (server, sync, space) = setup("progress@example.org");
        let transfer = sync.transfer();
        let files = vec![
            (
                "/one".into(),
                data(8, 800_000).into(),
                PutOptions::default(),
            ),
            ("/two".into(), data(2, 3).into(), PutOptions::default()),
        ];
        let nodes = block_on(transfer.run(space.put_many(files))).unwrap();
        let queued = transfer.progress();
        assert_eq!(queued.phase, TransferPhase::Pending);
        assert_eq!(queued.prepared_bytes, 800_003);
        assert!(queued.pending_bytes > 0);
        assert_eq!(
            queued.intent,
            Some((space.id(), block_on(space.pending()).unwrap()[0].intent))
        );
        assert!(!transfer.cancel());
        assert!(block_on(transfer.run(nodes[0].read_all())).is_err());
        let limit = server.state.borrow().used_bytes;
        server.set_quota(Some(limit + 100));
        block_on(sync.flush()).unwrap();
        assert_eq!(
            transfer.progress().phase,
            TransferPhase::Blocked(ProtoErrorCode::QuotaExceeded)
        );
        server.set_quota(None);
        block_on(sync.retry_blocked()).unwrap();
        assert_eq!(transfer.progress().phase, TransferPhase::Pending);
        block_on(sync.flush()).unwrap();
        let progress = transfer.progress();
        assert_eq!(progress.pending_bytes, 0);
        let seq = block_on(nodes[0].versions()).unwrap()[0].seq.unwrap();
        assert_eq!(progress.phase, TransferPhase::Synced(seq));
        assert_eq!(progress.intent, queued.intent);
        let download = sync.transfer();
        let mut sink = Vec::new();
        block_on(download.run(nodes[0].read(Some((91, 599_999))).read_to(&mut sink))).unwrap();
        assert_eq!(download.progress().delivered_bytes, 599_999 - 91);
        assert_eq!(download.progress().phase, TransferPhase::Complete);
        assert_eq!(transfer.progress(), progress);
        drop(transfer);
        assert!(sync.inner.transfers.pending.borrow().is_empty());
    }

    struct Stall(bool);

    impl ByteSource for Stall {
        fn read<'a>(&'a mut self, buf: &'a mut [u8]) -> LocalFuture<'a, Result<usize, HostError>> {
            if self.0 {
                return Box::pin(std::future::pending());
            }
            buf[..128].fill(6);
            self.0 = true;
            Box::pin(std::future::ready(Ok(128)))
        }
    }

    impl ByteSink for Stall {
        fn write<'a>(&'a mut self, _: &'a [u8]) -> LocalFuture<'a, Result<(), HostError>> {
            Box::pin(std::future::pending())
        }
    }

    #[test]
    fn cancelling_a_stalled_operation_does_not_leak_into_another_poll() {
        let (_, sync, space) = setup("interrupt@example.org");
        let first = sync.transfer();
        let mut upload = Box::pin(first.run(space.put(
            "/never",
            PutSource::reader(Stall(false)),
            Default::default(),
        )));
        assert!(upload.as_mut().now_or_never().is_none());
        assert_eq!(first.progress().prepared_bytes, 128);
        let other = sync.transfer();
        let node =
            block_on(other.run(space.put("/keep", vec![4, 5].into(), Default::default()))).unwrap();
        assert_eq!(other.progress().prepared_bytes, 2);
        assert!(first.cancel());
        assert!(matches!(
            block_on(upload),
            Err(Error::Host(HostError::Cancelled))
        ));
        assert_eq!(first.progress().phase, TransferPhase::Cancelled);
        assert!(block_on(space.node("/never")).unwrap().is_none());
        assert_eq!(block_on(space.pending()).unwrap().len(), 1);
        let read = sync.transfer();
        let mut sink = Stall(true);
        let mut download = Box::pin(read.run(node.read_to(&mut sink)));
        assert!(download.as_mut().now_or_never().is_none());
        assert_eq!(read.progress().delivered_bytes, 0);
        assert!(read.cancel());
        assert!(matches!(
            block_on(download),
            Err(Error::Host(HostError::Cancelled))
        ));
        assert_eq!(block_on(node.read_all()).unwrap(), [4, 5]);
        block_on(space.cancel_pending(other.progress().intent.unwrap().1)).unwrap();
        assert_eq!(other.progress().phase, TransferPhase::Cancelled);
        assert!(block_on(space.pending()).unwrap().is_empty());
    }

    #[test]
    fn a_dropped_commit_that_never_landed_does_not_follow_the_next_write() {
        let (_, sync, space) = setup("dropped@example.org");
        let transfers = &sync.inner.transfers;
        let begin = |id| {
            let handle = sync.transfer();
            let mut run = Box::pin(handle.run(async {
                transfers.committing(space.id(), id)?;
                std::future::pending::<Result<(), Error>>().await
            }));
            assert!(run.as_mut().now_or_never().is_none());
            drop(run);
            assert_eq!(handle.progress().phase, TransferPhase::Committing);
            handle
        };
        // Its ID is still free, so the store gives it to the next write.
        let next = block_on(sync.inner.db.next_intent(1)).unwrap().0;
        let lost = begin(next);
        block_on(space.mkdir("/next")).unwrap();
        assert_eq!(block_on(space.pending()).unwrap()[0].intent, next);
        assert_eq!(lost.progress().phase, TransferPhase::Cancelled);
        assert_eq!(lost.progress().intent, None);
        let lost = begin(next + 1);
        block_on(crate::outbox::refresh_counts(&sync.inner)).unwrap();
        assert_eq!(lost.progress().phase, TransferPhase::Cancelled);
        assert!(transfers.pending.borrow().is_empty());
    }
}
