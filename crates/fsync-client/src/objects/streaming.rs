//! Opportunistic staging for large writes. The durable
//! outbox remains authoritative, even when the network or this worker stops.
//! Only sealed containers enter this queue. The final manifest, edges
//! and signed write always go through the normal outbox after local commit.
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use fsync_chunk::SealedChunk;
use fsync_proto::ids::SpaceId;
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt, StreamExt, future::Shared};

use super::upload::{GROUP_BYTES, Target, have, put_group};
use crate::inner::{Inner, SpaceCell, SpaceStatus};

/// Smaller inputs fit in the first few outbox groups. An early probe
/// adds a round trip but saves little local preparation time.
const EARLY_BYTES: u64 = 16 << 20;

#[derive(Clone, Copy)]
pub(super) struct Pace {
    pub width: usize,
    pub bytes: u64,
}

impl Pace {
    pub(super) fn measured(bytes: u64, elapsed_ms: u64) -> Self {
        // One sample includes the reservation round trip. Stay conservative
        // on slow uplinks, but do not treat latency as a hard bandwidth cap.
        let per_second = bytes.saturating_mul(1000) / elapsed_ms.max(1);
        // Allow one request per 256 KiB/s of measured bandwidth. Even
        // maximum-sized indivisible chunks can share the uplink at this
        // rate without approaching the sixty-second request timeout.
        let width = (per_second / (256 << 10)).clamp(1, 8) as usize;
        // Amortize the reservation and PUT over about twelve seconds
        // of traffic across all slots until full-size groups fit.
        let bytes = if per_second >= 4 << 20 {
            GROUP_BYTES
        } else {
            (per_second * 12 / width as u64).clamp(1 << 20, GROUP_BYTES)
        };
        Self { width, bytes }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    First,
    Measuring,
    Ready(Pace),
    Failed,
}

impl Phase {
    fn acknowledged(self, bytes: u64, elapsed_ms: u64) -> Self {
        match self {
            // A deduplication hit tells us nothing about the link.
            Self::Measuring if bytes == 0 => Self::First,
            Self::Measuring => Self::Ready(Pace::measured(bytes, elapsed_ms)),
            Self::Ready(previous) if bytes > 0 => {
                // A short first chunk or a busy browser can underestimate
                // the link. Larger samples can correct it. Each concurrent
                // request sees only its share, so don't shrink on contention.
                let sample = Pace::measured(bytes, elapsed_ms);
                Self::Ready(Pace {
                    width: previous.width.max(sample.width),
                    bytes: previous.bytes.max(sample.bytes),
                })
            }
            _ => self,
        }
    }
}

pub(super) struct File {
    space: SpaceId,
    epoch: u32,
    locality: [u8; 32],
    phase: Cell<Phase>,
    abort: RefCell<Option<oneshot::Sender<()>>>,
    stopped: Shared<oneshot::Receiver<()>>,
}

impl File {
    fn new(space: SpaceId, epoch: u32, locality: [u8; 32]) -> Self {
        let (abort, stopped) = oneshot::channel();
        Self {
            space,
            epoch,
            locality,
            phase: Cell::new(Phase::First),
            abort: RefCell::new(Some(abort)),
            stopped: stopped.shared(),
        }
    }

    pub(super) fn cancel(&self) {
        self.phase.set(Phase::Failed);
        if let Some(tx) = self.abort.take() {
            let _ = tx.send(());
        }
    }
}

struct Group {
    file: Rc<File>,
    chunks: Vec<SealedChunk>,
    done: oneshot::Sender<()>,
}

struct Receipt {
    file: Rc<File>,
    done: Shared<oneshot::Receiver<()>>,
}

#[derive(Default)]
pub(crate) struct Queue {
    sender: RefCell<Option<mpsc::Sender<Group>>>,
    // Without a background loop one write may drive its own queue. Never
    // route other jobs through a future their caller may stop polling.
    temporary: RefCell<Weak<Queue>>,
    limit: Cell<usize>,
    // Includes queued and in-flight work. One receipt per group, not
    // per chunk. Completed receipts are reclaimed on the next offer.
    receipts: RefCell<Vec<Receipt>>,
}

fn available(inner: &Inner, cell: &SpaceCell) -> bool {
    let status = inner.status.borrow();
    status.online
        && status.blocked.is_empty()
        && !inner.shutdown.get()
        && *cell.status.borrow() == SpaceStatus::Ok
}

impl Queue {
    fn running(&self) -> bool {
        self.sender
            .borrow()
            .as_ref()
            .is_some_and(|s| !s.is_closed())
    }

    fn offer(&self, file: &Rc<File>, chunks: Vec<SealedChunk>) {
        let width = match file.phase.get() {
            Phase::First => 1,
            Phase::Ready(pace) => pace.width,
            Phase::Measuring | Phase::Failed => return,
        };
        let mut sender = self.sender.borrow_mut();
        let Some(tx) = sender.as_mut() else { return };
        let mut receipts = self.receipts.borrow_mut();
        receipts.retain(|r| r.done.clone().now_or_never().is_none());
        if receipts.len() >= self.limit.get().min(width) {
            // A slow link must never delay an offline-capable local write.
            // The durable Pending copy will be picked up by the outbox.
            return;
        }
        let (done, rx) = oneshot::channel();
        if tx
            .try_send(Group {
                file: file.clone(),
                chunks,
                done,
            })
            .is_ok()
        {
            if matches!(file.phase.get(), Phase::First) {
                file.phase.set(Phase::Measuring);
            }
            receipts.push(Receipt {
                file: file.clone(),
                done: rx.shared(),
            });
        }
    }

    /// Wait only for this file's outstanding requests before probing have().
    /// Success, failure and worker cancellation all lead to the same probe.
    pub(super) async fn settle(&self, space: SpaceId, locality: [u8; 32]) -> Option<Pace> {
        // Keep the capacity charged while waiting, even if this job is
        // cancelled and another file starts before the network completes.
        let waiting: Vec<_> = self
            .receipts
            .borrow()
            .iter()
            .filter(|r| r.file.space == space && r.file.locality == locality)
            .map(|r| (r.file.clone(), r.done.clone()))
            .collect();
        let mut pace = None;
        for (file, done) in waiting {
            let _ = done.await;
            if let Phase::Ready(rate) = file.phase.get() {
                pace = Some(rate);
            }
        }
        self.receipts
            .borrow_mut()
            .retain(|r| r.done.peek().is_none());
        pace
    }
}

/// A bounded group builder. Leave the final tail and root to the outbox.
pub(super) struct Stream {
    pub(super) temporary: Option<Rc<Queue>>,
    file: Rc<File>,
    skip: u64,
    chunks: Vec<SealedChunk>,
    bytes: u64,
}

/// Hints can accelerate a probe, never truncate input or change the format.
/// With no hint we wait for evidence of a large source on disk.
pub(super) struct Start {
    skip: u64,
    temporary: Option<Rc<Queue>>,
}

impl Start {
    pub(super) fn plan(
        inner: &Inner,
        cell: &SpaceCell,
        source: &crate::PutSource,
        explicit: bool,
    ) -> Option<Self> {
        if inner.host.upload_policy == crate::UploadPolicy::AfterCommit
            || inner.host.upload_preflight.is_some()
            || !available(inner, cell)
            || inner.status.borrow().pending_batches != 0
        {
            return None;
        }
        let skip = match source.size_hint() {
            _ if explicit => 0,
            Some(bytes) if bytes < EARLY_BYTES => return None,
            Some(_) => 0,
            None => EARLY_BYTES,
        };
        let temporary = if inner.streaming.running() {
            None
        } else {
            let mut slot = inner.streaming.temporary.borrow_mut();
            if slot.strong_count() > 0 {
                return None;
            }
            let queue = Rc::new(Queue::default());
            *slot = Rc::downgrade(&queue);
            Some(queue)
        };
        Some(Self { skip, temporary })
    }

    pub(super) fn begin(self, cell: &SpaceCell, epoch: u32, locality: [u8; 32]) -> Stream {
        Stream {
            temporary: self.temporary,
            skip: self.skip,
            file: Rc::new(File::new(cell.id, epoch, locality)),
            chunks: Vec::new(),
            bytes: 0,
        }
    }
}

impl Stream {
    pub(super) fn file(&self) -> Rc<File> {
        self.file.clone()
    }

    pub(super) fn push(&mut self, inner: &Inner, chunk: SealedChunk) {
        self.skip = self.skip.saturating_sub(chunk.container.len() as u64);
        if self.skip > 0 {
            return;
        }
        // Start one small request. Until it completes, never fill a
        // desktop-sized window on an uplink of unknown capacity.
        let limit = match self.file.phase.get() {
            Phase::First => 2 << 20,
            Phase::Measuring => GROUP_BYTES,
            Phase::Ready(pace) => pace.bytes,
            Phase::Failed => return,
        };
        let size = chunk.container.len() as u64;
        if size > GROUP_BYTES {
            return;
        }
        if self.bytes > 0 && self.bytes + size > limit {
            self.submit(inner);
        }
        self.bytes += size;
        self.chunks.push(chunk);
        if self.bytes >= limit - (1 << 19) {
            self.submit(inner);
        }
    }

    fn submit(&mut self, inner: &Inner) {
        self.bytes = 0;
        self.temporary
            .as_deref()
            .unwrap_or(&inner.streaming)
            .offer(&self.file, std::mem::take(&mut self.chunks));
    }
}

async fn send(inner: &Inner, group: &Group) -> Result<(), crate::Error> {
    let file = &group.file;
    let Some(cell) = inner.space_cell(&file.space) else {
        return Ok(());
    };
    if matches!(file.phase.get(), Phase::Failed)
        || !available(inner, &cell)
        || cell.view().and_then(|v| v.state.current_epoch()) != Some(file.epoch)
    {
        return Ok(());
    }
    let target = Target::of(&cell);
    let ids: Vec<_> = group.chunks.iter().map(|c| c.id).collect();
    let held = have(inner, &target, &ids).await?;
    let missing: Vec<_> = group
        .chunks
        .iter()
        .filter(|c| !held.contains(&c.id))
        .map(|c| (c.id, file.locality, c.container.as_slice()))
        .collect();
    let start = inner.now_ms();
    put_group(inner, &target, &missing).await?;
    let bytes = missing.iter().map(|item| item.2.len() as u64).sum();
    let elapsed = inner.now_ms().saturating_sub(start);
    file.phase
        .set(file.phase.get().acknowledged(bytes, elapsed));
    Ok(())
}

impl crate::Sync {
    /// Keep in-flight uploads alive across a series of writes and a flush,
    /// without starting the realtime loop. A single write can overlap
    /// preparation and upload on its own. Applications driving [`Self::run`]
    /// already have a shared worker.
    /// Dropping this future stops its worker. Durable writes stay in the outbox.
    pub async fn with_transfers<T>(&self, command: impl Future<Output = T>) -> T {
        if self.inner.streaming.running() {
            return command.await;
        }
        self.inner.streaming.drive(&self.inner, command).await
    }
}

impl Queue {
    pub(super) async fn drive<T>(&self, inner: &Inner, command: impl Future<Output = T>) -> T {
        let background = run_queue(inner, self);
        futures::pin_mut!(background, command);
        // Poll the worker first so the sender exists before a synchronous
        // source starts producing data. Never await the network on return.
        match futures::future::select(background, command).await {
            futures::future::Either::Right((output, _)) => output,
            futures::future::Either::Left((_, command)) => command.await,
        }
    }
}

/// The worker lives inside Sync::run or a short-lived command. No detached
/// tasks retain the account, keys or a network session across sign-out.
pub(crate) async fn run(inner: &Inner) {
    run_queue(inner, &inner.streaming).await;
}

async fn run_queue(inner: &Inner, queue: &Queue) {
    let limit = inner.host.stream_window;
    let (tx, rx) = mpsc::channel(limit - 1);
    queue.limit.set(limit);
    *queue.sender.borrow_mut() = Some(tx);
    rx.for_each_concurrent(limit, |group| async move {
        // Dropping the send future also drops the host request. A cancelled
        // input must not occupy the link or hold back the next upload.
        if let futures::future::Either::Right((Err(_), _)) = futures::future::select(
            group.file.stopped.clone(),
            std::pin::pin!(send(inner, &group)),
        )
        .await
        {
            group.file.phase.set(Phase::Failed);
        }
        let _ = group.done.send(());
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::tests::{data, setup};
    use crate::{ByteSource, HostError, LocalFuture, PutSource};
    use pollster::block_on;

    // Stop exactly at EOF, after a full early upload group, until the test
    // decides whether the source completed or failed.
    struct Paused {
        bytes: Vec<u8>,
        offset: usize,
        end: oneshot::Receiver<Result<usize, HostError>>,
    }
    impl ByteSource for Paused {
        fn read<'a>(&'a mut self, dst: &'a mut [u8]) -> LocalFuture<'a, Result<usize, HostError>> {
            Box::pin(async move {
                if self.offset == self.bytes.len() {
                    return (&mut self.end).await.unwrap();
                }
                let n = dst.len().min(self.bytes.len() - self.offset);
                dst[..n].copy_from_slice(&self.bytes[self.offset..self.offset + n]);
                self.offset += n;
                Ok(n)
            })
        }
    }

    #[test]
    fn the_probe_sets_a_bounded_upload_budget() {
        let slow = Pace::measured(2 << 20, 8_000);
        assert_eq!((slow.width, slow.bytes), (1, 3 << 20));
        let mobile = Pace::measured(1 << 20, 1_200);
        assert_eq!(mobile.width, 3);
        assert!((3 << 20..4 << 20).contains(&mobile.bytes));
        let medium = Pace::measured(2 << 20, 1_600);
        assert_eq!((medium.width, medium.bytes), (5, 3 << 20));
        let fast = Pace::measured(2 << 20, 0);
        assert_eq!((fast.width, fast.bytes), (8, GROUP_BYTES));
    }

    #[test]
    fn a_small_or_delayed_probe_does_not_limit_a_whole_transfer() {
        assert!(matches!(Phase::Measuring.acknowledged(0, 5), Phase::First));
        let slow = Phase::Measuring.acknowledged(256 << 10, 520);
        assert!(matches!(slow, Phase::Ready(Pace { width: 1, .. })));
        let fast = slow.acknowledged(2 << 20, 105);
        for phase in [
            fast,
            fast.acknowledged(0, 5),
            fast.acknowledged(1 << 20, 2500),
        ] {
            assert!(matches!(
                phase,
                Phase::Ready(Pace {
                    width: 8,
                    bytes: GROUP_BYTES
                })
            ));
        }
        assert!(matches!(
            Phase::Failed.acknowledged(2 << 20, 100),
            Phase::Failed
        ));
    }

    #[test]
    fn cancelling_a_wait_does_not_free_capacity_early() {
        let (_, _, space) = setup("window@example.org");
        let queue = Queue::default();
        let (tx, mut rx) = mpsc::channel(1);
        queue.limit.set(1);
        *queue.sender.borrow_mut() = Some(tx);
        let file = Rc::new(File::new(space.id(), 0, [1; 32]));
        file.phase.set(Phase::Ready(Pace {
            width: 4,
            bytes: GROUP_BYTES,
        }));
        queue.offer(&file, Vec::new());
        let first = block_on(rx.next()).unwrap();
        assert!(
            queue
                .settle(file.space, file.locality)
                .now_or_never()
                .is_none()
        );
        queue.offer(&file, Vec::new());
        assert!(rx.next().now_or_never().is_none());
        first.done.send(()).unwrap();
        block_on(queue.settle(file.space, file.locality));
        assert!(queue.receipts.borrow().is_empty());
        queue.offer(&file, Vec::new());
        assert!(rx.next().now_or_never().flatten().is_some());
    }

    #[test]
    fn a_plain_put_drives_uploads_until_it_returns_or_is_dropped() {
        let (srv, sync, space) = setup("one-shot@example.org");
        sync.inner.set_online(true);
        for complete in [false, true] {
            let (end, rx) = oneshot::channel();
            let source = PutSource::reader(Paused {
                bytes: data(if complete { 38 } else { 39 }, 27 << 20),
                offset: 0,
                end: rx,
            });
            let before = srv.state.borrow().chunks.len();
            let mut put = Box::pin(space.put("/movie", source, Default::default()));
            assert!(put.as_mut().now_or_never().is_none());
            let queue = sync.inner.streaming.temporary.borrow().upgrade().unwrap();
            let tag = queue.receipts.borrow()[0].file.locality;
            {
                let done = Box::pin(queue.settle(space.id(), tag));
                assert!(matches!(
                    block_on(futures::future::select(put.as_mut(), done)),
                    futures::future::Either::Right(_)
                ));
            }
            assert!(srv.state.borrow().chunks.len() > before);
            assert!(block_on(space.node("/movie")).unwrap().is_none());
            // A paused source cannot own the background queue. Another
            // operation must be able to write and flush independently.
            assert!(!sync.inner.streaming.running());
            block_on(space.put("/other", vec![1].into(), Default::default())).unwrap();
            block_on(sync.flush()).unwrap();
            drop(queue);
            if complete {
                end.send(Ok(0)).unwrap();
                block_on(put).unwrap();
                block_on(space.flush()).unwrap();
                assert!(block_on(space.pending()).unwrap().is_empty());
            } else {
                drop(put);
                assert!(block_on(space.node("/movie")).unwrap().is_none());
            }
            assert!(sync.inner.streaming.temporary.borrow().upgrade().is_none());
        }
    }

    #[test]
    fn ordinary_uploads_can_stage_before_eof_and_recheck_the_winner() {
        let (srv, sync, space) = setup("default-stream@example.org");
        let node = block_on(space.put("/existing", vec![1].into(), Default::default())).unwrap();
        block_on(sync.flush()).unwrap();
        sync.inner.set_online(true);
        let version = block_on(node.versions()).unwrap()[0].id;
        for action in ["put", "create", "replace"] {
            let (end, rx) = oneshot::channel();
            let source = PutSource::reader(Paused {
                bytes: data(action.len() as u8, 27 << 20),
                offset: 0,
                end: rx,
            });
            let before = srv.state.borrow().chunks.len();
            let mut task = Box::pin(sync.with_transfers(async {
                match action {
                    "put" => {
                        space.put("/new", source, Default::default()).await?;
                    }
                    "create" => {
                        space
                            .node("/")
                            .await?
                            .unwrap()
                            .create_file("new", source, Default::default())
                            .await?;
                    }
                    _ => {
                        node.write_if_current(version, source, Default::default())
                            .await?;
                    }
                }
                Ok::<_, crate::Error>(())
            }));
            assert!(task.as_mut().now_or_never().is_none());
            let queue = &sync.inner.streaming;
            let tag = queue
                .receipts
                .borrow()
                .last()
                .expect("early request")
                .file
                .locality;
            let done = Box::pin(queue.settle(space.id(), tag));
            assert!(matches!(
                block_on(futures::future::select(task.as_mut(), done)),
                futures::future::Either::Right(_)
            ));
            assert!(srv.state.borrow().chunks.len() > before, "{action}");
            assert!(block_on(space.pending()).unwrap().is_empty());
            if action == "replace" {
                block_on(node.write(vec![2].into(), Default::default())).unwrap();
                end.send(Ok(0)).unwrap();
                assert!(matches!(
                    block_on(task),
                    Err(crate::Error::InvalidArgument(_))
                ));
                assert_eq!(block_on(node.read_all()).unwrap(), vec![2]);
            } else {
                end.send(Err(HostError::Cancelled)).unwrap();
                assert!(block_on(task).is_err());
                assert!(block_on(space.node("/new")).unwrap().is_none());
            }
            assert!(!sync.inner.streaming.running());
        }
    }

    #[test]
    fn after_commit_policy_and_transactions_never_stage_early() {
        let server = crate::testing::flows::server();
        for deferred in [true, false] {
            let host = crate::Host::new(
                server.clone(),
                crate::MemoryStore::new(),
                server.clock.clone(),
            )
            .with_id_tokens(crate::testing::TestIdTokens::new(if deferred {
                "deferred@example.org"
            } else {
                "tx@example.org"
            }))
            .with_upload_policy(if deferred {
                crate::UploadPolicy::AfterCommit
            } else {
                crate::UploadPolicy::Automatic
            });
            let sync = block_on(crate::Sync::open(crate::testing::config("device"), host)).unwrap();
            crate::testing::flows::signed_up(&sync);
            let space = block_on(sync.create_space("files")).unwrap();
            block_on(sync.flush()).unwrap();
            sync.inner.set_online(true);
            let source = PutSource::Bytes(data(35, 20 << 20));
            let before = server.state.borrow().log.len();
            block_on(sync.with_transfers(async {
                if deferred {
                    space
                        .node("/")
                        .await
                        .unwrap()
                        .unwrap()
                        .create_file_streaming("x", source, Default::default())
                        .await
                        .unwrap();
                } else {
                    let mut tx = space.tx();
                    tx.put("/x", source, Default::default()).await.unwrap();
                    tx.commit().await.unwrap();
                }
                assert!(sync.inner.streaming.receipts.borrow().is_empty());
            }));
            assert_eq!(server.state.borrow().log.len(), before);
            block_on(sync.flush()).unwrap();
        }
    }

    #[test]
    fn blob_input_releases_the_space_and_stages_only_durable_ciphertext() {
        let (srv, sync, space) = setup("blob-staging@example.org");
        sync.inner.set_online(true);
        let original = data(101, 28 << 20);
        let (send, end) = oneshot::channel();
        let source = PutSource::reader(Paused {
            bytes: original.clone(),
            offset: 0,
            end,
        });
        let blobs = space.blobs();
        let mut put =
            Box::pin(sync.with_transfers(blobs.put("raw", source, "application/octet-stream")));
        let before = srv.state.borrow().chunks.len();
        assert!(put.as_mut().now_or_never().is_none());
        let settled = Box::pin(sync.inner.streaming.settle(space.id(), [0; 32]));
        assert!(matches!(
            block_on(futures::future::select(put.as_mut(), settled)),
            futures::future::Either::Right(_)
        ));
        assert!(srv.state.borrow().chunks.len() > before);
        // An unbounded input stream must never hold the state lock.
        assert!(space.cell().unwrap().state.try_lock().is_some());
        assert!(block_on(blobs.list()).unwrap().is_empty());
        assert!(block_on(space.pending()).unwrap().is_empty());
        send.send(Ok(0)).unwrap();
        let blob = block_on(put).unwrap();
        block_on(sync.flush()).unwrap();
        let peer = crate::testing::flows::second_device(&srv, &sync, "blob-staging@example.org");
        let remote = block_on(peer.space("files")).unwrap();
        let mut read = block_on(remote.blobs().get_by_id(blob.id(), None)).unwrap();
        assert_eq!(block_on(read.read_to_end()).unwrap(), original);
    }

    #[test]
    fn guarded_stream_objects_stay_local_until_history_is_checked() {
        let (srv, sync, space) = setup("guarded-staging@example.org");
        sync.inner.set_online(true);
        let events = space.stream("db", 1).unwrap();
        let payload = data(72, 19 << 20);
        let writer = block_on(events.reader()).unwrap().guarded();
        let before = srv.state.borrow().log.len();
        block_on(sync.with_transfers(writer.append(&payload))).unwrap();
        assert!(sync.inner.streaming.receipts.borrow().is_empty());
        assert_eq!(srv.state.borrow().log.len(), before);
        block_on(sync.flush()).unwrap();
        let page = block_on(block_on(events.reader()).unwrap().read(0, 1)).unwrap();
        assert_eq!(page[0].data, payload);
    }

    #[test]
    fn dropping_a_stalled_write_stops_queued_network_requests() {
        let (srv, sync, space) = setup("abandoned@example.org");
        sync.inner.set_online(true);
        let before = srv.state.borrow().chunks.len();
        let mut worker = Box::pin(run(&sync.inner));
        assert!(worker.as_mut().now_or_never().is_none());
        let (_end, rx) = oneshot::channel();
        let input = Paused {
            bytes: data(33, 8 << 20),
            offset: 0,
            end: rx,
        };
        let root = block_on(space.node("/")).unwrap().unwrap();
        let mut write = Box::pin(root.create_file_streaming(
            "abandoned",
            PutSource::reader(input),
            Default::default(),
        ));
        assert!(write.as_mut().now_or_never().is_none());
        assert!(!sync.inner.streaming.receipts.borrow().is_empty());
        drop(write);
        assert!(worker.as_mut().now_or_never().is_none());
        block_on(sync.flush()).unwrap();
        assert_eq!(before, srv.state.borrow().chunks.len());
        assert!(
            block_on(sync.inner.db.blob_list(crate::BlobKind::Pending))
                .unwrap()
                .is_empty()
        );
        assert!(block_on(space.pending()).unwrap().is_empty());
    }

    #[test]
    fn cancelled_upload_reclaims_its_disk_space_before_returning() {
        let (_, sync, space) = setup("abort@example.org");
        let pending = || {
            let mut chunks = block_on(sync.inner.db.blob_list(crate::BlobKind::Pending)).unwrap();
            chunks.sort();
            chunks
        };
        let shared = data(71, 9 << 20);
        let keep = block_on(space.put("/keep", shared.clone().into(), Default::default())).unwrap();
        let durable = pending();
        let (_end, rx) = oneshot::channel();
        let input = Paused {
            bytes: [shared.clone(), data(72, 13 << 20)].concat(),
            offset: 0,
            end: rx,
        };
        let job = sync.transfer();
        let mut write =
            Box::pin(job.run(space.put("/abort", PutSource::reader(input), Default::default())));
        assert!(write.as_mut().now_or_never().is_none());
        assert!(pending().len() > durable.len());
        assert!(job.cancel());
        assert!(matches!(
            block_on(write),
            Err(crate::Error::Host(HostError::Cancelled))
        ));
        assert!(pending() == durable, "cancel left staged files on disk");
        assert_eq!(block_on(keep.read_all()).unwrap().len(), shared.len());
        assert_eq!(block_on(space.pending()).unwrap().len(), 1);
    }

    #[test]
    fn interrupted_input_never_publishes_or_registers_a_manifest() {
        let (srv, sync, space) = setup("stream@example.org");
        sync.inner.set_online(true);
        let root = block_on(space.node("/")).unwrap().unwrap();
        let mut worker = Box::pin(run(&sync.inner));
        assert!(worker.as_mut().now_or_never().is_none());
        let (end, rx) = oneshot::channel();
        let input = Paused {
            bytes: data(41, 20 << 20),
            offset: 0,
            end: rx,
        };
        let mut write = Box::pin(root.create_file_streaming(
            "test",
            PutSource::Reader(Box::new(input)),
            Default::default(),
        ));
        let before = srv.state.borrow().chunks.len();
        assert!(write.as_mut().now_or_never().is_none());
        let queue = &sync.inner.streaming;
        let tag = queue
            .receipts
            .borrow()
            .first()
            .expect("at least one queued group")
            .file
            .locality;
        block_on(async {
            let completed = queue.settle(space.id(), tag);
            futures::pin_mut!(completed);
            assert!(matches!(
                futures::future::select(worker.as_mut(), completed).await,
                futures::future::Either::Right(_)
            ));
        });
        assert!(srv.state.borrow().chunks.len() > before);
        assert!(block_on(space.node("/test")).unwrap().is_none());
        assert!(block_on(space.pending()).unwrap().is_empty());
        end.send(Err(HostError::Cancelled)).unwrap();
        assert!(block_on(write).is_err());
        assert!(block_on(space.pending()).unwrap().is_empty());
        assert!(block_on(space.node("/test")).unwrap().is_none());
        assert!(
            block_on(sync.inner.db.blob_list(crate::BlobKind::Pending))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stopped_worker_and_failed_reservations_leave_complete_local_files() {
        let (srv, sync, space) = setup("restart@example.org");
        let root = block_on(space.node("/")).unwrap().unwrap();
        let original = data(79, 20 << 20);
        for (i, mode) in ["dropped", "quota", "offline"].into_iter().enumerate() {
            let payload = &original[i..];
            sync.inner.set_online(mode != "offline");
            let mut worker = Box::pin(run(&sync.inner));
            assert!(worker.as_mut().now_or_never().is_none());
            let node = block_on(root.create_file_streaming(
                mode,
                PutSource::Bytes(payload.to_vec()),
                Default::default(),
            ))
            .unwrap();
            assert_eq!(block_on(node.read_all()).unwrap(), payload);
            if mode == "quota" {
                srv.set_quota(Some(0));
                assert!(worker.as_mut().now_or_never().is_none());
                srv.set_quota(None);
            }
            if mode == "offline" {
                assert!(sync.inner.streaming.receipts.borrow().is_empty());
            }
            drop(worker);
            sync.inner.set_online(true);
            block_on(sync.flush()).unwrap();
            assert!(block_on(space.pending()).unwrap().is_empty());
            assert!(block_on(node.versions()).unwrap()[0].seq.is_some());
        }
        let other = crate::testing::flows::second_device(&srv, &sync, "restart@example.org");
        let replica = block_on(other.space("files")).unwrap();
        for (i, name) in ["/dropped", "/quota", "/offline"].into_iter().enumerate() {
            let node = block_on(replica.node(name)).unwrap().unwrap();
            assert_eq!(block_on(node.read_all()).unwrap(), &original[i..]);
        }
    }
}
