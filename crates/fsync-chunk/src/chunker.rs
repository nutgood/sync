//! The keyed content-defined chunking algorithm (chunker.md C-6) with the C-7 performance
//! strategy (skip, batched AES).

use std::sync::Arc;

use aes::cipher::BlockCipherEncrypt;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::consts::{MAX_CHUNK, MIN_CHUNK, WINDOW};
use crate::keys::{BoundaryScanner, SpaceChunking, WORDS, is_cut};

/// Chunk byte position at which the rolling state restarts (C-7.1): `MIN_CHUNK - 64`.
const RESTART: u64 = MIN_CHUNK - WINDOW as u64;
/// Positions hashed and encrypted together (C-7.2).
const BATCH: usize = 64;

/// The C-6/C-7 boundary state machine without its keys (so one-shot callers can borrow a
/// `&SpaceChunking`). Zeroizes its state on drop.
pub(crate) struct CutState {
    /// Bytes in the current (unterminated) chunk.
    pos: u64,
    /// `ring[q % 64]` = chunk byte `q`, for the last 64 bytes of earlier calls.
    ring: [u8; WINDOW],
    a: [u64; WORDS],
    b: [u64; WORDS],
    blocks: [aes::Block; BATCH],
}

impl Drop for CutState {
    fn drop(&mut self) {
        self.ring.zeroize();
        self.a.zeroize();
        self.b.zeroize();
        for b in &mut self.blocks {
            b.zeroize();
        }
    }
}

/// Size of one independent look-ahead block. Well below MAX_CHUNK - MIN_CHUNK,
/// so the normal scanner cannot synthesize a forced boundary inside a block.
pub const SCAN_BLOCK: usize = 1 << 20;

impl BoundaryScanner {
    /// Return candidate end positions relative to one file block. The first
    /// block starts at byte zero. Subsequent blocks include the previous
    /// WINDOW - 1 bytes as a prefix, excluded from the returned positions.
    /// The writer decides which candidates are eligible in file order.
    /// None requests ordinary sequential processing, including for a block
    /// with unusually dense candidates. Memory is bounded for all inputs.
    pub fn candidates(&self, data: &[u8], first: bool) -> Option<Vec<u32>> {
        let prefix = WINDOW - 1;
        let (windows, mut pos) = if first {
            if data.len() < MIN_CHUNK as usize {
                return Some(Vec::new());
            }
            (&data[RESTART as usize..], MIN_CHUNK as usize - 1)
        } else {
            (data, 0)
        };
        if windows.len().checked_sub(prefix)?.checked_add(pos)? > SCAN_BLOCK {
            return None;
        }
        let mut hits = Vec::new();
        let mut tail = windows;
        let mut state = CutState::new();
        while tail.len() > prefix {
            // Reuse the serial scanner, starting at the warmup for a single
            // complete window. A hit resets its rolling state.
            state.pos = RESTART;
            let Some(used) = state.next_cut(self, tail) else {
                break;
            };
            let n = used - prefix;
            pos += n;
            hits.push(pos as u32);
            if hits.len() > 1024 {
                return None;
            }
            tail = &tail[n..];
        }
        Some(hits)
    }
}

impl CutState {
    pub(crate) fn new() -> Self {
        CutState {
            pos: 0,
            ring: [0; WINDOW],
            a: [0; WORDS],
            b: [0; WORDS],
            blocks: [aes::Block::default(); BATCH],
        }
    }

    fn reset(&mut self) {
        self.pos = 0;
        self.a = [0; WORDS];
        self.b = [0; WORDS];
    }

    /// See [`Chunker::next_cut`].
    pub(crate) fn next_cut(&mut self, keys: &BoundaryScanner, input: &[u8]) -> Option<usize> {
        let n = input.len();
        let pos0 = self.pos;
        let mut i = 0usize;

        // C-7.1 skip: no work for chunk bytes before the restart point.
        if self.pos < RESTART {
            let skip = (RESTART - self.pos).min(n as u64) as usize;
            i += skip;
            self.pos += skip as u64;
        }

        let (ta, tb) = (&*keys.ta, &*keys.tb);

        // C-7.1 warm-up: roll bytes RESTART ..= MIN_CHUNK - 2 with b_old = 0, no test.
        while i < n && self.pos < MIN_CHUNK - 1 {
            ta.roll(&mut self.a, input[i], 0);
            tb.roll(&mut self.b, input[i], 0);
            i += 1;
            self.pos += 1;
        }

        // C-6: test candidate lengths MIN_CHUNK ..= MAX_CHUNK - 1; force MAX_CHUNK.
        while i < n {
            if self.pos == MAX_CHUNK - 1 {
                // C-6.3: length MAX_CHUNK is never tested; the chunk ends here.
                self.reset();
                return Some(i + 1);
            }
            let room = (MAX_CHUNK - 1 - self.pos) as usize;
            let batch = BATCH.min(n - i).min(room);
            for k in 0..batch {
                let j = i + k;
                let p = self.pos + k as u64;
                let b_new = input[j];
                // b_old = chunk byte p - 64, or 0 while that falls before the restart point.
                let b_old = if p < MIN_CHUNK {
                    0
                } else if j >= WINDOW {
                    input[j - WINDOW]
                } else {
                    self.ring[((p - WINDOW as u64) % WINDOW as u64) as usize]
                };
                ta.roll(&mut self.a, b_new, b_old);
                tb.roll(&mut self.b, b_new, b_old);
                let blk = &mut self.blocks[k];
                blk[..8].copy_from_slice(&self.a[0].to_le_bytes());
                blk[8..].copy_from_slice(&self.b[0].to_le_bytes());
            }
            // C-7.2: one call so hardware backends pipeline the blocks; work past a cut
            // inside the batch is discarded.
            keys.aes.encrypt_blocks(&mut self.blocks[..batch]);
            if let Some(k) = self.blocks[..batch].iter().position(|c| is_cut(c)) {
                self.reset();
                return Some(i + k + 1);
            }
            i += batch;
            self.pos += batch as u64;
        }

        // Keep the last 64 bytes for b_old lookups in the next call.
        let tail = n.min(WINDOW);
        for (j, &byte) in input.iter().enumerate().skip(n - tail) {
            let q = pos0 + j as u64;
            self.ring[(q % WINDOW as u64) as usize] = byte;
        }
        None
    }
}

/// Streaming boundary finder (C-6, C-7). Keeps a 64-byte history and the rolling state;
/// never buffers data. Boundaries depend only on DK and the data, not on how the input is
/// split across calls (C-6.7). Zeroizes its state on drop.
pub struct Chunker {
    keys: Arc<SpaceChunking>,
    state: CutState,
}

impl ZeroizeOnDrop for Chunker {}

impl core::fmt::Debug for Chunker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Chunker")
            .field("pending", &self.state.pos)
            .finish_non_exhaustive()
    }
}

impl Chunker {
    /// A chunker at the start of a chunk.
    pub fn new(keys: Arc<SpaceChunking>) -> Self {
        Chunker {
            keys,
            state: CutState::new(),
        }
    }

    /// Continues the current chunk with `input`. `Some(n)`: the chunk ends after
    /// `input[..n]` (`n >= 1`) and the chunker has reset; call again with `input[n..]`.
    /// `None`: all of `input` belongs to the current chunk. The end of the object is the
    /// caller's to handle: whatever is pending then is the last chunk (C-6.4).
    pub fn next_cut(&mut self, input: &[u8]) -> Option<usize> {
        self.state.next_cut(&self.keys.scanner, input)
    }

    /// Bytes in the current (unterminated) chunk.
    pub fn pending(&self) -> u64 {
        self.state.pos
    }
}

/// All chunk lengths of `data` (C-6), in order; empty for empty `data`.
pub fn chunk_lengths(keys: &SpaceChunking, data: &[u8]) -> Vec<u32> {
    let mut c = CutState::new();
    let mut out = Vec::new();
    let mut rest = data;
    while let Some(n) = c.next_cut(&keys.scanner, rest) {
        out.push(n as u32);
        rest = &rest[n..];
    }
    if !rest.is_empty() {
        out.push(rest.len() as u32);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::keys::tests::tv;
    use fsync_crypto::secret::DedupKey;

    pub(crate) fn keys() -> Arc<SpaceChunking> {
        SpaceChunking::new(&DedupKey::from_bytes(core::array::from_fn(|i| i as u8)))
    }

    /// The literal C-6 algorithm: test every candidate length with `cut_decision` on the
    /// 64 bytes ending there (no skip, no batching, no rolling).
    fn reference_lengths(keys: &SpaceChunking, d: &[u8], limit: usize) -> Vec<u32> {
        let n = d.len();
        let mut a = 0usize;
        let mut out = Vec::new();
        while a < n && out.len() < limit {
            let r = n - a;
            let mut len = None;
            let hi = (MAX_CHUNK as usize - 1).min(r);
            for l in MIN_CHUNK as usize..=hi {
                let w: &[u8; 64] = d[a + l - 64..a + l].try_into().unwrap();
                if keys.cut_decision(w) {
                    len = Some(l);
                    break;
                }
            }
            let l = len.unwrap_or(r.min(MAX_CHUNK as usize));
            out.push(l as u32);
            a += l;
        }
        out
    }

    fn stream_lengths(keys: &Arc<SpaceChunking>, d: &[u8], piece: usize) -> Vec<u32> {
        let mut c = Chunker::new(Arc::clone(keys));
        let mut out = Vec::new();
        let mut cur = 0u64;
        for mut p in d.chunks(piece) {
            while let Some(n) = c.next_cut(p) {
                out.push((cur + n as u64) as u32);
                cur = 0;
                p = &p[n..];
            }
            cur += p.len() as u64;
            assert_eq!(c.pending(), cur);
        }
        if cur > 0 {
            out.push(cur as u32);
        }
        out
    }

    /// chunker.md C-6 / C-7.2: the optimized streaming chunker (skip, batched AES,
    /// rolling state) equals the literal per-candidate algorithm. 8 MiB checks the first
    /// chunks in full.
    #[test]
    fn equals_reference_algorithm_c6() {
        let k = keys();
        let d = tv("fsync chunker reference", 8 << 20);
        let fast = chunk_lengths(&k, &d);
        let slow = reference_lengths(&k, &d, 2);
        assert_eq!(&fast[..slow.len()], &slow[..]);
        assert_eq!(
            fast.iter().map(|&l| u64::from(l)).sum::<u64>(),
            d.len() as u64
        );
    }

    /// chunker.md C-6.2 / C-6.3 / C-6.4 / C-6.5: bounds on chunk lengths; small objects are
    /// one chunk; the last chunk may be short.
    #[test]
    fn length_bounds_c6() {
        let k = keys();
        let d = tv("fsync bounds", 12 << 20);
        let l = chunk_lengths(&k, &d);
        assert!(l.len() > 2);
        for &x in &l[..l.len() - 1] {
            assert!(
                u64::from(x) >= MIN_CHUNK && u64::from(x) <= MAX_CHUNK,
                "{x}"
            );
        }
        assert!(u64::from(*l.last().unwrap()) <= MAX_CHUNK);
        // spec 5.1: objects smaller than the minimum form a single chunk.
        for n in [1usize, 4096, MIN_CHUNK as usize - 1, MIN_CHUNK as usize] {
            assert_eq!(chunk_lengths(&k, &d[..n]), vec![n as u32]);
        }
        assert!(chunk_lengths(&k, &[]).is_empty());
    }

    /// chunker.md C-6.3: a repeating window that never cuts gives forced 4 MiB chunks.
    #[test]
    fn forced_cut_at_max_c6_3() {
        let k = keys();
        // Find a byte whose constant window does not cut (probability 1 - 2^-20 each).
        let b = (0u8..=255).find(|&b| !k.cut_decision(&[b; 64])).unwrap();
        let d = vec![b; 2 * MAX_CHUNK as usize + 5];
        assert_eq!(
            chunk_lengths(&k, &d),
            vec![MAX_CHUNK as u32, MAX_CHUNK as u32, 5]
        );
    }

    /// chunker.md C-6.7: boundaries do not depend on write sizes (C-17.1 streaming check on
    /// a smaller stream; the full 20 MiB check is in the vector test).
    #[test]
    fn streaming_independent_of_split_c6_7() {
        let k = keys();
        let d = tv("fsync split", 6 << 20);
        let whole = chunk_lengths(&k, &d);
        for piece in [1usize, 7, 63, 64, 65, 4096, 1_000_003] {
            assert_eq!(stream_lengths(&k, &d, piece), whole, "piece {piece}");
        }
    }

    /// chunker.md C-6.7: CDC resynchronizes after an insertion.
    #[test]
    fn resynchronizes_after_insert_c6_7() {
        let k = keys();
        let d = tv("fsync resync", 16 << 20);
        let a = chunk_lengths(&k, &d);
        let mut e = d.clone();
        e.insert(1_000_000, 0x5a);
        let b = chunk_lengths(&k, &e);
        // The tails agree once boundaries resynchronize.
        let tail = a.len().min(b.len()) - 2;
        assert!(tail >= 1);
        assert_eq!(a[a.len() - tail..], b[b.len() - tail..]);
    }

    /// chunker.md C-6.2: the state restart is unobservable: a cut window never needs bytes
    /// of the previous chunk, so a fresh chunker on the remainder gives the same lengths.
    #[test]
    fn chunk_independent_of_previous_c6_2() {
        let k = keys();
        let d = tv("fsync prev", 6 << 20);
        let l = chunk_lengths(&k, &d);
        let first = l[0] as usize;
        assert_eq!(chunk_lengths(&k, &d[first..]), l[1..].to_vec());
    }
}
