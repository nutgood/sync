//! CPU workers for the native adapter. No async client state or long-lived
//! space keys cross threads. Output always returns to the ordered writer.

use std::{
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
};

use fsync_chunk::{
    BoundaryScanner, ChunkRef, StartSeal, chunker::SCAN_BLOCK, consts::WINDOW, container,
    open_data_chunk,
};
use fsync_client::{
    ByteSource, ChunkVerifier, Host, HostError, LocalFuture, PutSource, ScannedBlock,
    ScannedSource, TransferWorkers,
};
use futures_util::stream::{self, LocalBoxStream, StreamExt, TryStreamExt};
use tokio::runtime::{Handle, Runtime};

const MIN_PARALLEL: u64 = 4 << 20;

/// Apply native transfer defaults to a custom host (for example, one with
/// an application-specific transport). [`crate::native_host`] already does
/// this. The portable path remains available on single-core devices and
/// when the current executor has no Tokio runtime.
pub fn with_native_transfers(host: Host) -> Host {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let window = match cores {
        0..=2 => 2,
        3..=7 => 4,
        _ => 8,
    };
    let host = host.with_stream_window(window);
    if cores < 2 {
        host
    } else {
        host.with_transfer_workers(Workers { window })
    }
}

// All accounts share a pool. Only its blocking workers run, on demand.
// Queued CPU work must not depend on the client polling a particular
// result or even running its event loop.
fn cpu_pool(threads: usize) -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(threads)
        .thread_name("fsync-cpu")
        .build()
}

fn offload<T: Send + 'static>(
    task: impl FnOnce() -> Option<T> + Send + 'static,
) -> LocalFuture<'static, Option<T>> {
    static CPU: OnceLock<Option<Runtime>> = OnceLock::new();
    let pool = CPU.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        cpu_pool(cpus.clamp(1, 12)).ok()
    });
    match pool {
        Some(pool) => offload_in(pool, task),
        None => Box::pin(async { None }), // Use the portable implementation.
    }
}

fn offload_in<T: Send + 'static>(
    pool: &Runtime,
    task: impl FnOnce() -> Option<T> + Send + 'static,
) -> LocalFuture<'static, Option<T>> {
    // Submit eagerly. A scan can be buffered while the writer waits for
    // a later seal. Only the result future keeps queued input alive, so a
    // cancellation releases it before the pool gets to this job.
    let input = Arc::new(Mutex::new(Some(task)));
    let queued = Arc::downgrade(&input);
    let result = pool.spawn_blocking(move || {
        let run = queued.upgrade()?.lock().ok()?.take()?;
        run()
    });
    Box::pin(async move {
        let value = result.await.ok().flatten();
        drop(input);
        value
    })
}

#[derive(Clone, Copy)]
struct Workers {
    window: usize,
}

impl TransferWorkers for Workers {
    fn prepare(&self, source: PutSource) -> PutSource {
        let size = source.size_hint();
        if size.is_some_and(|n| n < MIN_PARALLEL) || Handle::try_current().is_err() {
            return source;
        }
        let input = match source {
            PutSource::Bytes(bytes) => Input::Memory(bytes, 0),
            PutSource::Reader(source) => Input::Stream(source),
            PutSource::Scanned(_) => return source,
        };
        PutSource::Scanned(Box::new(Parallel {
            input: Some(input),
            blocks: None,
            size,
            window: self.window,
        }))
    }

    fn verifier(&self, bytes: u64) -> Option<Rc<dyn ChunkVerifier>> {
        if bytes >= MIN_PARALLEL && Handle::try_current().is_ok() {
            Some(Rc::new(*self))
        } else {
            None
        }
    }
}

impl ChunkVerifier for Workers {
    fn verify<'a>(
        &'a self,
        reference: &'a ChunkRef,
        sealed: &'a [u8],
    ) -> LocalFuture<'a, Option<Vec<u8>>> {
        let reference = reference.clone();
        let sealed = sealed.to_vec();
        offload(move || open_data_chunk(&reference, &sealed).ok())
    }
}

enum Input {
    Memory(Vec<u8>, usize),
    Stream(Box<dyn ByteSource>),
}

impl Input {
    /// Short reads do not mark the end of a block. Only zero means EOF.
    async fn fill(&mut self, dst: &mut [u8]) -> Result<usize, HostError> {
        match self {
            Self::Memory(bytes, pos) => {
                let len = dst.len().min(bytes.len() - *pos);
                dst[..len].copy_from_slice(&bytes[*pos..*pos + len]);
                *pos += len;
                Ok(len)
            }
            Self::Stream(source) => {
                let mut pos = 0;
                while pos < dst.len() {
                    let n = source.read(&mut dst[pos..]).await?;
                    if n > dst.len() - pos {
                        return Err(HostError::Other("invalid byte source count".into()));
                    }
                    if n == 0 {
                        break;
                    }
                    pos += n;
                }
                Ok(pos)
            }
        }
    }
}

type Blocks = LocalBoxStream<'static, Result<ScannedBlock, HostError>>;

fn blocks(source: Input, scanner: BoundaryScanner, window: usize) -> Blocks {
    // Keep only a rolling overlap plus a bounded number of raw blocks.
    // Retain each block until its result arrives so the core can switch to
    // serial scanning at any boundary, including while draining the queue.
    let state = (source, Arc::new(scanner), Vec::new(), false);
    stream::try_unfold(state, |(mut source, scanner, prefix, eof)| async move {
        if eof {
            return Ok(None);
        }
        let skip = prefix.len();
        let mut bytes = prefix;
        bytes.resize(skip + SCAN_BLOCK, 0);
        let n = source.fill(&mut bytes[skip..]).await?;
        if n == 0 {
            return Ok(None);
        }
        bytes.truncate(skip + n);
        let eof = n < SCAN_BLOCK;
        let prefix = bytes[bytes.len().saturating_sub(WINDOW - 1)..].to_vec();
        let raw = Arc::new(bytes);
        let job = {
            let raw = raw.clone();
            let scanner = scanner.clone();
            offload(move || scanner.candidates(&raw, skip == 0))
        };
        let result = async move {
            let candidates = job.await;
            let mut bytes = Arc::unwrap_or_clone(raw);
            bytes.drain(..skip);
            Ok(ScannedBlock { bytes, candidates })
        };
        Ok(Some((result, (source, scanner, prefix, eof))))
    })
    .try_buffered(window)
    .boxed_local()
}

struct Parallel {
    input: Option<Input>,
    blocks: Option<Blocks>,
    size: Option<u64>,
    window: usize,
}

impl ScannedSource for Parallel {
    fn size_hint(&self) -> Option<u64> {
        self.size
    }

    fn sealer(&self) -> Option<StartSeal> {
        Some(Box::new(|key, nonce, bytes| {
            let key = key.clone();
            let nonce = *nonce;
            let bytes = bytes.to_vec();
            offload(move || container::seal(&key.as_aead_key(), &nonce, &bytes).ok())
        }))
    }

    fn next_block<'a>(
        &'a mut self,
        material: Option<&'a [u8; 176]>,
    ) -> LocalFuture<'a, Result<ScannedBlock, HostError>> {
        Box::pin(async move {
            if let Some(input) = self.input.take() {
                let material =
                    material.ok_or_else(|| HostError::Other("missing scan keys".into()))?;
                let scanner = BoundaryScanner::from_material(material);
                self.blocks = Some(blocks(input, scanner, self.window));
            }
            let queue = self.blocks.as_mut().expect("initialized");
            let block = queue.try_next().await?.unwrap_or(ScannedBlock {
                bytes: Vec::new(),
                candidates: None,
            });
            self.size = self
                .size
                .map(|n| n.saturating_sub(block.bytes.len() as u64));
            Ok(block)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_chunk::{SpaceChunking, seal_data_chunk};
    use fsync_crypto::secret::DedupKey;

    // Occupy the only worker until the caller drops the sender. Wait
    // for it to start so the next job really does have to queue.
    fn saturated() -> (Runtime, std::sync::mpsc::Sender<()>) {
        let pool = cpu_pool(1).unwrap();
        let (started, ready) = std::sync::mpsc::channel();
        let (busy, release) = std::sync::mpsc::channel();
        pool.spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = release.recv();
        });
        ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        (pool, busy)
    }

    fn caller() -> Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    // The writer needs its seal before it asks for the next scan. The
    // buffered scan can also belong to a different, now idle account.
    #[test]
    fn a_buffered_result_cannot_block_the_next_job() {
        for same_runtime in [true, false] {
            let (cpu, busy) = saturated();
            let a = caller();
            let b = caller();
            let mut scan = {
                let _caller = a.enter();
                offload_in(&cpu, || Some(1))
            };
            a.block_on(async {
                assert!(futures_util::poll!(&mut scan).is_pending());
                tokio::task::yield_now().await;
            });
            let writer = if same_runtime { &a } else { &b };
            writer.block_on(async {
                let seal = offload_in(&cpu, || Some(2));
                drop(busy);
                let result = tokio::time::timeout(std::time::Duration::from_secs(3), seal)
                    .await
                    .expect("the writer must make progress before it consumes the scan");
                assert_eq!(result, Some(2));
            });
            assert_eq!(a.block_on(scan), Some(1));
        }
    }

    #[test]
    fn cancelling_a_queued_job_releases_its_input() {
        let (cpu, busy) = saturated();
        let a = caller();
        let (input, mut dropped) = tokio::sync::oneshot::channel();
        a.block_on(async {
            let mut work = offload_in(&cpu, move || input.send(()).ok());
            assert!(futures_util::poll!(&mut work).is_pending());
            tokio::task::yield_now().await;
            drop(work);
        });
        // No more polls on A, and the worker still has no free slot.
        assert_eq!(
            dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
        drop(busy);
        assert_eq!(caller().block_on(offload_in(&cpu, || Some(42))), Some(42));
    }

    struct ShortReads(Vec<u8>, usize);

    impl ByteSource for ShortReads {
        fn read<'a>(&'a mut self, buf: &'a mut [u8]) -> LocalFuture<'a, Result<usize, HostError>> {
            let n = (self.0.len() - self.1).min(buf.len()).min(1543);
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Box::pin(std::future::ready(Ok(n)))
        }
    }

    #[tokio::test]
    async fn scanner_handles_overlap_short_reads_and_the_final_byte_in_order() {
        let keys = SpaceChunking::new(&DedupKey::from_bytes([31; 32]));
        let material = keys.scanner_material();
        let scanner = BoundaryScanner::from_material(&material);
        let mut bytes = vec![0; 9 * SCAN_BLOCK + 1];
        fsync_crypto::hash::kdf_xof(&[19; 32], "fsync chunk v1", &[b"test"], &mut bytes);
        let workers = Workers { window: 4 };
        for input in [
            PutSource::Bytes(bytes.clone()),
            PutSource::reader(ShortReads(bytes.clone(), 0)),
        ] {
            let PutSource::Scanned(mut source) = workers.prepare(input) else {
                panic!("serial")
            };
            let mut first = Some(&*material);
            for (i, expected) in bytes.chunks(SCAN_BLOCK).enumerate() {
                let start = i * SCAN_BLOCK;
                let overlap = start.saturating_sub(WINDOW - 1);
                let candidates =
                    scanner.candidates(&bytes[overlap..start + expected.len()], i == 0);
                let block = source.next_block(first.take()).await.unwrap();
                assert_eq!(block.bytes, expected);
                assert_eq!(block.candidates, candidates);
            }
            assert!(source.next_block(None).await.unwrap().bytes.is_empty());
        }
        assert!(matches!(
            workers.prepare(vec![1; 1024].into()),
            PutSource::Bytes(_)
        ));
    }

    #[tokio::test]
    async fn worker_seals_match_the_portable_writer_and_invalid_data_is_never_returned() {
        let keys = SpaceChunking::new(&DedupKey::from_bytes([77; 32]));
        let bytes = vec![40; 704_701];
        let (reference, sealed) = seal_data_chunk(&keys, &bytes).unwrap();
        let workers = Workers { window: 2 };
        let PutSource::Scanned(source) = workers.prepare(PutSource::reader(ShortReads(vec![], 0)))
        else {
            panic!("serial")
        };
        let mut result = source.sealer().unwrap()(&reference.key, &reference.nonce, &bytes)
            .await
            .unwrap();
        assert_eq!(result, sealed.container);
        let worker = workers.verifier(1 << 25).unwrap();
        assert_eq!(worker.verify(&reference, &result).await.unwrap(), bytes);
        result[9] ^= 1;
        assert!(worker.verify(&reference, &result).await.is_none());
    }

    #[test]
    fn no_tokio_runtime_keeps_the_portable_path() {
        let workers = Workers { window: 2 };
        assert!(workers.verifier(1 << 25).is_none());
        assert!(matches!(
            workers.prepare(PutSource::reader(ShortReads(vec![], 0))),
            PutSource::Reader(_)
        ));
    }
}
