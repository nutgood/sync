//! Ordered, bounded work for a trusted local adapter.
//! Only a single chunk's derived key leaves the writer for each operation.

use std::{collections::VecDeque, future::Future, pin::Pin};

use fsync_crypto::secret::ChunkKey;

use super::{ChunkError, ChunkRef, ObjectWriter, SealedChunk};
use crate::{chunk_id, container, data::data_material};

/// Completion of a local seal. None requests the in-process fallback.
pub type SealResult = Pin<Box<dyn Future<Output = Option<Vec<u8>>>>>;

/// Immediately start the same operation as [`container::seal`] on a
/// trusted local worker. The implementation must never persist keys.
pub type StartSeal = Box<dyn FnMut(&ChunkKey, &[u8; 19], &[u8]) -> SealResult>;

struct Pending {
    key: ChunkKey,
    nonce: [u8; 19],
    data: Vec<u8>,
    result: SealResult,
}

/// A short-lived ordered queue. The writer still chooses the boundaries,
/// derives the keys, hashes the output and assembles the manifest.
pub struct ScanPipeline<'a> {
    writer: &'a mut ObjectWriter,
    start: Option<StartSeal>,
    pending: VecDeque<Pending>,
}

impl ObjectWriter {
    /// Wrap a sequence of independently scanned blocks. Call
    /// [`ScanPipeline::flush`] before returning to the serial writer.
    pub fn pipeline(&mut self, start: Option<StartSeal>) -> ScanPipeline<'_> {
        // Host sealers implement the encrypted profile only.
        let start = match self.storage {
            super::Storage::E2ee(_) => start,
            super::Storage::Plaintext(..) => None,
        };
        ScanPipeline {
            writer: self,
            start,
            pending: VecDeque::new(),
        }
    }
}

impl Drop for ScanPipeline<'_> {
    fn drop(&mut self) {
        if !self.pending.is_empty() {
            self.writer.failed.get_or_insert(ChunkError::BadRange);
        }
    }
}

impl ScanPipeline<'_> {
    /// Start all eligible chunks of this block, then make room for the next.
    /// Only five previous chunks plus the cuts in one 1 MiB scan block
    /// can be outstanding, even if the first worker is stalled.
    pub async fn push(
        &mut self,
        bytes: &[u8],
        hits: &[u32],
    ) -> Result<Vec<SealedChunk>, ChunkError> {
        let Some(start) = &mut self.start else {
            return self.writer.write_scanned(bytes, hits);
        };
        if let Some(e) = &self.writer.failed {
            return Err(e.clone());
        }
        let jobs = self
            .writer
            .scanned_inner(bytes, hits, |writer, tasks| {
                let data = std::mem::take(&mut writer.buf);
                let (key, nonce) = data_material(&writer.space, &data)?;
                let result = start(&key, &nonce, &data);
                tasks.push(Pending {
                    key,
                    nonce,
                    data,
                    result,
                });
                Ok(())
            })
            .inspect_err(|e| self.writer.failed = Some(e.clone()))?;
        self.pending.extend(jobs);
        self.drain(5).await
    }

    /// Deliver the remaining containers in file order, including on a
    /// mid-file transition back to ordinary sequential scanning.
    pub async fn flush(&mut self) -> Result<Vec<SealedChunk>, ChunkError> {
        if let Some(e) = &self.writer.failed {
            return Err(e.clone());
        }
        self.drain(0).await
    }

    async fn drain(&mut self, keep: usize) -> Result<Vec<SealedChunk>, ChunkError> {
        let mut out = Vec::new();
        // Cancellation here must not let a caller finalize a file with a gap,
        // including while the last item has been popped but not yet recorded.
        self.writer.failed = Some(ChunkError::BadRange);
        while self.pending.len() > keep {
            let Pending {
                key,
                nonce,
                data,
                result,
            } = self.pending.pop_front().expect("pending job");
            let len = data.len() as u32;
            let container = match result.await {
                Some(c) if c.len() as u64 == container::container_len(len.into()) => c,
                _ => container::seal(&key.as_aead_key(), &nonce, &data)?,
            };
            let id = chunk_id(&container);
            out.push(SealedChunk { id, container });
            if let Some(sub) = self.writer.add_ref(ChunkRef {
                id,
                key,
                nonce,
                len,
            })? {
                out.push(sub);
            }
        }
        self.writer.failed = None;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BoundaryScanner,
        chunker::{SCAN_BLOCK, tests::keys},
        consts::WINDOW,
        keys::tests::tv,
        manifest::tests::fk,
        writer::write_all,
    };
    use std::{
        future::{pending, ready},
        task::{Context, Poll, Waker},
    };

    fn once<T>(f: impl Future<Output = T>) -> Poll<T> {
        std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop()))
    }

    fn done<T>(f: impl Future<Output = Result<T, ChunkError>>) -> T {
        match once(f) {
            Poll::Ready(value) => value.unwrap(),
            Poll::Pending => panic!("synchronous test helper stalled"),
        }
    }

    #[test]
    fn queued_seals_match_the_serial_writer_on_worker_failure_and_mid_file_fallback() {
        let keys = keys();
        let scanner = BoundaryScanner::from_material(&keys.scanner_material());
        let data = tv("seal", 14 * SCAN_BLOCK + 27);
        let (mut expected, mut complete) = write_all(&keys, fk(), &data, None).unwrap();
        expected.append(&mut complete.sealed);
        for (parallel, blocks) in [(false, 15), (true, 15), (true, 8)] {
            let mut jobs = 0;
            let worker: StartSeal = Box::new(move |key, nonce, bytes| {
                jobs += 1;
                let result = match jobs % 3 {
                    0 => None,
                    1 => Some(vec![0; 17]),
                    _ => Some(container::seal(&key.as_aead_key(), nonce, bytes).unwrap()),
                };
                Box::pin(ready(result))
            });
            let mut writer = ObjectWriter::new(keys.clone(), fk());
            let mut pipe = writer.pipeline(parallel.then_some(worker));
            let mut actual = Vec::new();
            for (i, piece) in data.chunks(SCAN_BLOCK).take(blocks).enumerate() {
                let start = i * SCAN_BLOCK;
                let cuts = scanner
                    .candidates(
                        &data[start.saturating_sub(WINDOW - 1)..start + piece.len()],
                        i == 0,
                    )
                    .unwrap();
                actual.extend(done(pipe.push(piece, &cuts)));
                assert!(pipe.pending.len() <= 5);
            }
            actual.extend(done(pipe.flush()));
            drop(pipe);
            let mut tail = &data[(blocks * SCAN_BLOCK).min(data.len())..];
            while !tail.is_empty() {
                let p = writer.write(tail).unwrap();
                actual.extend(p.sealed);
                tail = &tail[p.consumed..];
            }
            let result = writer.finish(None).unwrap();
            actual.extend(result.sealed);
            assert_eq!(result.manifest_id, complete.manifest_id);
            assert_eq!(result.edges_hash, complete.edges_hash);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn abandoning_or_cancelling_the_last_seal_cannot_finalize_a_short_file() {
        for cancel in [false, true] {
            let mut writer = ObjectWriter::new(keys(), fk());
            let mut pipe = writer.pipeline(Some(Box::new(|_, _, _| Box::pin(pending()))));
            let data = vec![0; SCAN_BLOCK];
            for _ in 0..4 {
                assert!(done(pipe.push(&data, &[])).is_empty());
            }
            assert_eq!(pipe.pending.len(), 1);
            if cancel {
                assert!(once(pipe.flush()).is_pending());
                assert!(pipe.pending.is_empty());
            }
            drop(pipe);
            assert_eq!(writer.finish(None).unwrap_err(), ChunkError::BadRange);
        }
    }
}
