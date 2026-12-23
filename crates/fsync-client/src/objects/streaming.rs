//! Opportunistic staging for an explicitly streamed file. The durable
//! outbox remains authoritative, even when the network or this worker stops.
//! Only sealed containers enter this queue. The final manifest, edges
//! and signed write always go through the normal outbox after local commit.
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use fsync_chunk::SealedChunk;
use fsync_proto::ids::SpaceId;
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt, StreamExt, future::Shared};

use super::upload::{GROUP_BYTES, Target, have, put_group};
use crate::inner::{Inner, SpaceCell, SpaceStatus};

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

struct File {
    space: SpaceId,
    epoch: u32,
    locality: [u8; 32],
    phase: Cell<Phase>,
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
    file: Rc<File>,
    chunks: Vec<SealedChunk>,
    bytes: u64,
}

impl Stream {
    pub(super) fn start(
        inner: &Inner,
        cell: &SpaceCell,
        epoch: u32,
        locality: [u8; 32],
    ) -> Option<Self> {
        if !available(inner, cell)
            || inner.status.borrow().pending_batches != 0
            || inner
                .streaming
                .sender
                .borrow()
                .as_ref()
                .is_none_or(|s| s.is_closed())
        {
            return None;
        }
        Some(Self {
            file: Rc::new(File {
                space: cell.id,
                epoch,
                locality,
                phase: Cell::new(Phase::First),
            }),
            chunks: Vec::new(),
            bytes: 0,
        })
    }

    pub(super) fn push(&mut self, inner: &Inner, chunk: SealedChunk) {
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
        inner
            .streaming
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

/// This worker lives inside Sync::run and stops with it. No detached tasks
/// retain the account, keys or a network session across sign-out.
pub(crate) async fn run(inner: &Inner) {
    let limit = inner.host.stream_window;
    let (tx, rx) = mpsc::channel(limit - 1);
    inner.streaming.limit.set(limit);
    *inner.streaming.sender.borrow_mut() = Some(tx);
    rx.for_each_concurrent(limit, |group| async move {
        if send(inner, &group).await.is_err() {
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
        let file = Rc::new(File {
            space: space.id(),
            epoch: 0,
            locality: [1; 32],
            phase: Cell::new(Phase::Ready(Pace {
                width: 4,
                bytes: GROUP_BYTES,
            })),
        });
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
