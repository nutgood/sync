//! The ciphertext container of every data chunk, manifest and sub-manifest (chunker.md
//! C-8) and segment-range arithmetic (C-10).
//!
//! STREAM and its nonces are crypto's (`fsync_crypto::stream::{seal, open_segment}`,
//! crypto.md C-9.2); this module only frames, pads and checks.

use fsync_crypto::pad::padme;
use fsync_crypto::secret::AeadKey;
use fsync_crypto::stream;
use zeroize::Zeroizing;

use crate::consts::{
    FRAME_LEN_PREFIX, HEADER, HEADER_BYTES, MAX_CHUNK, MAX_CHUNK_CIPHERTEXT, SEGMENT, TAG,
};
use crate::error::ChunkError;

/// C-10.1 / C-10.5: the single definition lives in `fsync-proto` (the server uses it
/// there); re-exported for clients.
pub use fsync_proto::storage::{SEG, segment_byte_range};

/// `container_len(|P|) = 2 + F + 16 * nseg` with `F = Padme(4 + |P|)` (C-8.5). Saturates
/// for absurd inputs.
pub fn container_len(payload_len: u64) -> u64 {
    let f = padme(payload_len.saturating_add(FRAME_LEN_PREFIX));
    HEADER.saturating_add(f.saturating_add(TAG.saturating_mul(f.div_ceil(SEGMENT))))
}

/// Frame length `F = Padme(4 + |P|)` (C-8.1).
pub fn frame_len(payload_len: u64) -> u64 {
    padme(payload_len.saturating_add(FRAME_LEN_PREFIX))
}

/// Segments of a frame of `frame_len` bytes, `ceil(F / 65536)` (C-8.2).
fn nseg_of(frame_len: u64) -> u64 {
    frame_len.div_ceil(SEGMENT)
}

/// Layout of a valid container length (C-8.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// Number of STREAM segments.
    pub nseg: u32,
    /// Frame length `F`.
    pub frame_len: u64,
}

/// A length that is not a valid container length (C-8.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a valid container length")]
pub struct ShapeError;

impl From<ShapeError> for ChunkError {
    fn from(_: ShapeError) -> Self {
        ChunkError::BadShape
    }
}

/// Keyless shape check (C-8.7), for clients (the server never checks shape). Valid iff
/// `C >= 23`, `C - 2 = q * 65552 + rem` with `rem = 0, q >= 1` or `rem >= 17`, and
/// `F = C - 2 - 16 * nseg` satisfies `F >= 5` and `Padme(F) = F`.
pub fn shape(container_len: u64) -> Result<Shape, ShapeError> {
    if container_len < 23 {
        return Err(ShapeError);
    }
    let body = container_len - HEADER;
    let q = body / SEG;
    let rem = body % SEG;
    let nseg = if rem == 0 {
        q
    } else if rem > TAG {
        q + 1
    } else {
        return Err(ShapeError);
    };
    let nseg32 = u32::try_from(nseg).map_err(|_| ShapeError)?;
    let f = body - TAG * nseg;
    if f < 5 || padme(f) != f {
        return Err(ShapeError);
    }
    debug_assert_eq!(nseg_of(f), nseg);
    Ok(Shape {
        nseg: nseg32,
        frame_len: f,
    })
}

/// C-10.3: segments `(first, last)` holding data bytes `[x, y)` of a chunk of `len` data
/// bytes: `first = (x + 4) / 65536`, `last = (y + 3) / 65536`. `None` unless
/// `x < y <= len`.
pub fn segments_for(len: u32, x: u32, y: u32) -> Option<(u32, u32)> {
    if x >= y || y > len {
        return None;
    }
    let f = (u64::from(x) + 4) / SEGMENT;
    let l = (u64::from(y) + 3) / SEGMENT;
    // len <= u32::MAX, so both fit.
    Some((f as u32, l as u32))
}

/// Frames `payload` (C-8.1) and seals it with crypto's STREAM under `(key, prefix)` with
/// `ad = hdr` (C-8.4); returns `hdr || ct_0 || ... || ct_{nseg-1}`. `payload` must be
/// `1 ..= MAX_CHUNK` bytes (every chunk, manifest and sub-manifest body is).
pub fn seal(key: &AeadKey, prefix: &[u8; 19], payload: &[u8]) -> Result<Vec<u8>, ChunkError> {
    if payload.is_empty() {
        return Err(ChunkError::Empty);
    }
    if payload.len() as u64 > MAX_CHUNK {
        return Err(ChunkError::TooLarge);
    }
    let f = frame_len(payload.len() as u64) as usize;
    // The frame holds the plaintext (manifest bodies carry chunk keys, C-16.2): wiped on
    // drop. Pre-sized so it never reallocates.
    let mut frame = Zeroizing::new(Vec::with_capacity(f));
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame.resize(f, 0);
    let sealed = stream::seal(key, prefix, &HEADER_BYTES, &frame);
    let mut out = Vec::with_capacity(HEADER as usize + sealed.len());
    out.extend_from_slice(&HEADER_BYTES);
    out.extend_from_slice(&sealed);
    debug_assert_eq!(out.len() as u64, container_len(payload.len() as u64));
    Ok(out)
}

/// Opens a container (C-8.8) segment by segment with crypto's `open_segment`; no
/// plaintext is returned unless every check passes.
///
/// With `Some(len)` the container length must be `container_len(len)` and the frame prefix
/// must be `len`. With `None` (C-16.3) the length comes from [`shape`] and the frame
/// prefix, and must satisfy `1 <= len <= MAX_CHUNK` and `container_len(len) = |container|`.
/// Checks: shape, header `(0x01, 0x01)`, every tag with the right `last` flag, the length
/// prefix, zero padding.
///
/// Decrypted bytes are wiped on every error path (C-16.2). On success the payload is
/// returned in the frame's own allocation, whose spare capacity still holds frame bytes:
/// callers holding secrets wrap it in `Zeroizing`, which wipes the whole capacity.
pub fn open(
    key: &AeadKey,
    prefix: &[u8; 19],
    expected_payload_len: Option<u64>,
    container: &[u8],
) -> Result<Vec<u8>, ChunkError> {
    let clen = container.len() as u64;
    if let Some(len) = expected_payload_len {
        if len == 0 || len > MAX_CHUNK || container_len(len) != clen {
            return Err(ChunkError::LengthMismatch);
        }
    } else if clen > MAX_CHUNK_CIPHERTEXT {
        // container_len is monotonic: no payload <= MAX_CHUNK gives a longer container.
        return Err(ChunkError::TooLarge);
    }
    let sh = shape(clen)?;
    if container[..2] != HEADER_BYTES {
        return Err(ChunkError::BadHeader);
    }
    let mut frame = open_segments(key, prefix, sh.nseg, 0, &container[2..])?;
    debug_assert_eq!(frame.len() as u64, sh.frame_len);
    let len = u64::from(u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]));
    match expected_payload_len {
        Some(want) if want != len => return Err(ChunkError::LengthMismatch),
        Some(_) => {}
        None => {
            if len == 0 || len > MAX_CHUNK || container_len(len) != clen {
                return Err(ChunkError::LengthMismatch);
            }
        }
    }
    let end = (FRAME_LEN_PREFIX + len) as usize;
    if frame[end..].iter().any(|&b| b != 0) {
        return Err(ChunkError::NonZeroPadding);
    }
    frame.truncate(end);
    frame.drain(..FRAME_LEN_PREFIX as usize);
    Ok(core::mem::take(&mut *frame))
}

/// Opens consecutive sealed segments `first ..` of a container with `nseg` segments from
/// `bytes` (which starts at segment `first` and ends at a segment boundary or the end of
/// the container). Returns the concatenated frame bytes. Every tag is verified before
/// anything is returned (C-8.8). Plaintext is wiped on drop, including the segments
/// already opened when a later one fails (C-16.2); `out` is pre-sized to an upper bound
/// of the plaintext so it never reallocates (which would leave unwiped copies).
pub(crate) fn open_segments(
    key: &AeadKey,
    prefix: &[u8; 19],
    nseg: u32,
    first: u32,
    bytes: &[u8],
) -> Result<Zeroizing<Vec<u8>>, ChunkError> {
    let seg = SEG as usize;
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
    for (k, sealed) in bytes.chunks(seg).enumerate() {
        let i = first
            .checked_add(u32::try_from(k).map_err(|_| ChunkError::LengthMismatch)?)
            .ok_or(ChunkError::LengthMismatch)?;
        if i >= nseg {
            return Err(ChunkError::LengthMismatch);
        }
        let last = i + 1 == nseg;
        let pt = Zeroizing::new(
            stream::open_segment(key, prefix, &HEADER_BYTES, i, last, sealed)
                .map_err(|_| ChunkError::Auth { segment: i })?,
        );
        out.extend_from_slice(&pt);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> AeadKey {
        AeadKey::from_bytes([0x33; 32])
    }
    const P: [u8; 19] = [0x44; 19];

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 251) as u8 + 1).collect()
    }

    /// chunker.md C-8.5 examples and C-2.1 MAX_CHUNK_CIPHERTEXT (= API max_chunk_bytes).
    #[test]
    fn container_len_examples_c8_5() {
        assert_eq!(container_len(1), 23);
        assert_eq!(container_len(262_144), 270_418);
        assert_eq!(container_len(MAX_CHUNK), MAX_CHUNK_CIPHERTEXT);
        assert_eq!(container_len(MAX_CHUNK), 4_326_434);
        // C-13.1: a body fits in 4 MiB iff |body| <= 4_128_764.
        assert!(container_len(crate::consts::MAX_MANIFEST_BODY) <= 4_194_304);
        assert!(container_len(crate::consts::MAX_MANIFEST_BODY + 1) > 4_194_304);
        assert_eq!(frame_len(crate::consts::MAX_MANIFEST_BODY), 4_128_768);
        assert_eq!(container_len(u64::MAX), u64::MAX);
    }

    /// chunker.md C-8.7: shape check examples (C-17.2 `shape`) and every valid container
    /// length of payloads 1..=70_000 and around MAX_CHUNK is accepted with the right layout.
    #[test]
    fn shape_c8_7() {
        assert_eq!(shape(22), Err(ShapeError));
        assert_eq!(
            shape(23),
            Ok(Shape {
                nseg: 1,
                frame_len: 5
            })
        );
        assert_eq!(shape(2 + 65_552 + 16), Err(ShapeError));
        assert!(shape(4_326_434).is_ok());
        assert_eq!(shape(4_326_435), Err(ShapeError));
        assert_eq!(shape(0), Err(ShapeError));
        assert_eq!(
            shape(2 + SEG),
            Ok(Shape {
                nseg: 1,
                frame_len: 65_536
            })
        );
        let mut valid = std::collections::BTreeSet::new();
        for p in (1u64..=70_000).chain(MAX_CHUNK - 70_000..=MAX_CHUNK) {
            let c = container_len(p);
            let s = shape(c).unwrap();
            assert_eq!(s.frame_len, frame_len(p));
            assert_eq!(u64::from(s.nseg), frame_len(p).div_ceil(SEGMENT));
            valid.insert(c);
        }
        // Lengths in between that are not container lengths are rejected.
        for c in 23..container_len(70_000) {
            assert_eq!(shape(c).is_ok(), valid.contains(&c), "{c}");
        }
    }

    /// chunker.md C-8.1..C-8.4: frame = u32_le(len) || P || zeros, Padmé length, header,
    /// STREAM with ad = hdr, exactly crypto's seal.
    #[test]
    fn seal_layout_c8() {
        for n in [1usize, 59, 60, 61, 65_532, 65_533, 200_000] {
            let p = pattern(n);
            let c = seal(&key(), &P, &p).unwrap();
            assert_eq!(c.len() as u64, container_len(n as u64));
            assert_eq!(&c[..2], &[1, 1]);
            let f = frame_len(n as u64) as usize;
            let mut frame = (n as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(&p);
            frame.resize(f, 0);
            assert_eq!(c[2..], stream::seal(&key(), &P, &[1, 1], &frame)[..]);
            assert_eq!(open(&key(), &P, Some(n as u64), &c).unwrap(), p);
            assert_eq!(open(&key(), &P, None, &c).unwrap(), p);
        }
        assert_eq!(seal(&key(), &P, &[]), Err(ChunkError::Empty));
        assert_eq!(
            seal(&key(), &P, &vec![0; MAX_CHUNK as usize + 1]),
            Err(ChunkError::TooLarge)
        );
    }

    /// Re-seals a hand-built frame (to forge bad prefixes / padding with a valid tag).
    fn forge(frame: &[u8]) -> Vec<u8> {
        let mut c = HEADER_BYTES.to_vec();
        c.extend(stream::seal(&key(), &P, &HEADER_BYTES, frame));
        c
    }

    /// chunker.md C-8.8: every reader check fails closed (header, length, tags, last flag,
    /// length prefix, padding).
    #[test]
    fn open_rejects_c8_8() {
        let p = pattern(200_000);
        let c = seal(&key(), &P, &p).unwrap();
        let n = Some(p.len() as u64);
        // Header byte flipped (version or suite).
        for i in 0..2 {
            let mut t = c.clone();
            t[i] ^= 0x03;
            assert_eq!(open(&key(), &P, n, &t), Err(ChunkError::BadHeader));
        }
        // Tampered ciphertext in segment 1.
        let mut t = c.clone();
        t[2 + SEG as usize + 10] ^= 1;
        assert_eq!(
            open(&key(), &P, n, &t),
            Err(ChunkError::Auth { segment: 1 })
        );
        // Wrong key or prefix.
        assert_eq!(
            open(&AeadKey::from_bytes([0; 32]), &P, n, &c),
            Err(ChunkError::Auth { segment: 0 })
        );
        assert_eq!(
            open(&key(), &[0; 19], n, &c),
            Err(ChunkError::Auth { segment: 0 })
        );
        // Truncated / extended containers.
        assert_eq!(
            open(&key(), &P, n, &c[..c.len() - 1]),
            Err(ChunkError::LengthMismatch)
        );
        assert_eq!(
            open(&key(), &P, None, &c[..c.len() - 1]),
            Err(ChunkError::BadShape)
        );
        // Truncated to whole segments: shape may be valid, but the last flag is wrong.
        let cut = &c[..2 + SEG as usize];
        assert!(shape(cut.len() as u64).is_ok());
        assert_eq!(
            open(&key(), &P, None, cut),
            Err(ChunkError::Auth { segment: 0 })
        );
        // Wrong expected length.
        assert_eq!(
            open(&key(), &P, Some(199_000), &c),
            Err(ChunkError::LengthMismatch)
        );
        assert_eq!(
            open(&key(), &P, Some(0), &c),
            Err(ChunkError::LengthMismatch)
        );
        // Segments swapped (reordered).
        let mut sw = c.clone();
        let (a, b) = sw[2..].split_at_mut(SEG as usize);
        a.swap_with_slice(&mut b[..SEG as usize]);
        assert_eq!(
            open(&key(), &P, n, &sw),
            Err(ChunkError::Auth { segment: 0 })
        );
        // Oversized container with unknown length.
        assert_eq!(
            open(
                &key(),
                &P,
                None,
                &vec![1; MAX_CHUNK_CIPHERTEXT as usize + 1]
            ),
            Err(ChunkError::TooLarge)
        );
    }

    /// chunker.md C-8.8 / C-16.3: a correctly authenticated frame with a lying length
    /// prefix or non-zero padding is rejected.
    #[test]
    fn open_rejects_forged_frames_c8_8() {
        // 59-byte payload: frame 64 bytes, 1 byte of padding.
        let p = pattern(59);
        let mut frame = 59u32.to_le_bytes().to_vec();
        frame.extend_from_slice(&p);
        frame.resize(64, 0);
        assert_eq!(open(&key(), &P, Some(59), &forge(&frame)).unwrap(), p);
        // Non-zero padding byte.
        let mut f = frame.clone();
        f[63] = 1;
        assert_eq!(
            open(&key(), &P, Some(59), &forge(&f)),
            Err(ChunkError::NonZeroPadding)
        );
        assert_eq!(
            open(&key(), &P, None, &forge(&f)),
            Err(ChunkError::NonZeroPadding)
        );
        // Length prefix 58 with the same frame length: Some(59) mismatch; None accepts 58
        // only if padding is zero (it is not: byte 62 is data).
        let mut f = frame.clone();
        f[..4].copy_from_slice(&58u32.to_le_bytes());
        assert_eq!(
            open(&key(), &P, Some(59), &forge(&f)),
            Err(ChunkError::LengthMismatch)
        );
        assert_eq!(
            open(&key(), &P, None, &forge(&f)),
            Err(ChunkError::NonZeroPadding)
        );
        // Length prefix whose container_len differs from the frame (60 -> frame 64 too, so
        // use 61 -> frame 72).
        let mut f = frame.clone();
        f[..4].copy_from_slice(&61u32.to_le_bytes());
        assert_eq!(
            open(&key(), &P, None, &forge(&f)),
            Err(ChunkError::LengthMismatch)
        );
        // Zero and huge length prefixes.
        let mut f = frame.clone();
        f[..4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            open(&key(), &P, None, &forge(&f)),
            Err(ChunkError::LengthMismatch)
        );
        let mut f = frame;
        f[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            open(&key(), &P, None, &forge(&f)),
            Err(ChunkError::LengthMismatch)
        );
        // A frame whose length is not a Padmé output has an invalid shape.
        let odd = forge(&[1, 0, 0, 0, 9, 0, 0, 0, 0]); // F = 9, Padme(9) = 10
        assert_eq!(open(&key(), &P, None, &odd), Err(ChunkError::BadShape));
    }

    /// chunker.md C-16.2: decrypted frames are held in `Zeroizing` (wiped on every error
    /// path, e.g. a later segment failing), and `open` still returns exactly the payload.
    #[test]
    fn open_segments_wipes_plaintext_c16_2() {
        let p = pattern(200_000);
        let c = seal(&key(), &P, &p).unwrap();
        let frame: Zeroizing<Vec<u8>> = open_segments(&key(), &P, 4, 0, &c[2..]).unwrap();
        assert_eq!(&frame[..4], &200_000u32.to_le_bytes());
        assert_eq!(&frame[4..4 + p.len()], &p[..]);
        // Never reallocated: capacity is the pre-sized upper bound.
        assert_eq!(frame.capacity(), c.len() - 2);
        // Last segment tampered: earlier plaintext is dropped (wiped) with the error.
        let mut t = c.clone();
        let n = t.len();
        t[n - 1] ^= 1;
        assert_eq!(
            open_segments(&key(), &P, 4, 0, &t[2..]).map(|_| ()),
            Err(ChunkError::Auth { segment: 3 })
        );
        let out = open(&key(), &P, None, &c).unwrap();
        assert_eq!(out, p);
    }

    /// chunker.md C-10.3: data-offset to segment mapping.
    #[test]
    fn segments_for_c10_3() {
        assert_eq!(segments_for(100, 0, 1), Some((0, 0)));
        assert_eq!(segments_for(200_000, 65_531, 65_533), Some((0, 1)));
        assert_eq!(segments_for(200_000, 65_532, 65_533), Some((1, 1)));
        assert_eq!(segments_for(200_000, 0, 200_000), Some((0, 3)));
        assert_eq!(segments_for(200_000, 5, 5), None);
        assert_eq!(segments_for(200_000, 6, 5), None);
        assert_eq!(segments_for(200_000, 0, 200_001), None);
        // Agrees with proto's general form.
        for (x, y) in [
            (0u32, 1u32),
            (65_531, 65_533),
            (131_068, 131_069),
            (7, 199_999),
        ] {
            let (f, l) = segments_for(200_000, x, y).unwrap();
            assert_eq!(
                fsync_proto::storage::segments_for(u64::from(x), u64::from(y)),
                Some((u64::from(f), u64::from(l)))
            );
        }
    }
}
