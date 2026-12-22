//! STREAM over XChaCha20-Poly1305 with 64 KiB segments (crypto.md C-9, spec 4.1, 5.2).
//!
//! Nonce of segment `i` of `n`: `prefix (19) ‖ u32_be(i) ‖ last` with `last = 0x01` iff
//! `i == n - 1` (RustCrypto `StreamBE32` layout). The same associated data authenticates every
//! segment. The plaintext must not be empty.

use chacha20poly1305::XChaCha20Poly1305;

use crate::CryptoError;
use crate::aead::{cipher, open_raw, seal_raw};
use crate::secret::AeadKey;

/// Plaintext bytes per segment.
pub const SEGMENT_LEN: usize = 65536;
/// Tag bytes per segment.
pub const TAG_LEN: usize = 16;
/// Sealed bytes of a full segment.
pub const SEALED_SEGMENT_LEN: usize = SEGMENT_LEN + TAG_LEN;
/// Most segments a STREAM may have (`n <= 2^32 - 1`, C-9.2).
pub const MAX_SEGMENTS: u32 = u32::MAX;
/// Largest plaintext a STREAM may carry.
pub const MAX_PLAINTEXT_LEN: u64 = MAX_SEGMENTS as u64 * SEGMENT_LEN as u64;

/// `n = ceil(pt_len / 65536)` (C-9.2). Returns 0 for 0 (an empty STREAM is not allowed) and
/// saturates at `u32::MAX` beyond [`MAX_PLAINTEXT_LEN`].
pub fn segment_count(pt_len: u64) -> u32 {
    let n = pt_len.div_ceil(SEGMENT_LEN as u64);
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// `len(F) + 16 n` (C-9.2), saturating.
pub fn sealed_len(pt_len: u64) -> u64 {
    pt_len.saturating_add(TAG_LEN as u64 * pt_len.div_ceil(SEGMENT_LEN as u64))
}

/// The 24-byte nonce of segment `index` (C-9.2).
pub fn segment_nonce(prefix: &[u8; 19], index: u32, last: bool) -> [u8; 24] {
    let mut n = [0u8; 24];
    n[..19].copy_from_slice(prefix);
    n[19..23].copy_from_slice(&index.to_be_bytes());
    n[23] = u8::from(last);
    n
}

/// Seals `pt` as a STREAM (C-9.2). Output length is [`sealed_len`]`(pt.len())`.
///
/// # Panics
/// If `pt` is empty or longer than [`MAX_PLAINTEXT_LEN`]; chunk frames are always 4 bytes
/// or more and at most a few MiB.
pub fn seal(key: &AeadKey, prefix: &[u8; 19], ad: &[u8], pt: &[u8]) -> Vec<u8> {
    assert!(!pt.is_empty(), "STREAM plaintext must not be empty (C-9.2)");
    assert!(
        pt.len() as u64 <= MAX_PLAINTEXT_LEN,
        "STREAM plaintext too long (C-9.2)"
    );
    let c = cipher(key.expose_secret());
    let n = pt.len().div_ceil(SEGMENT_LEN);
    let mut out = Vec::with_capacity(pt.len() + TAG_LEN * n);
    for (i, seg) in pt.chunks(SEGMENT_LEN).enumerate() {
        // n <= MAX_SEGMENTS was checked above, so i fits in u32.
        let idx = i as u32;
        let nonce = segment_nonce(prefix, idx, i + 1 == n);
        out.extend_from_slice(&seal_raw(&c, &nonce, ad, seg));
    }
    out
}

/// Opens a whole STREAM. The segment layout follows from `ct.len()`: every segment but the
/// last is 65552 bytes and the last is 17..=65552 bytes. Every tag is verified; truncation,
/// extension and reordering fail (C-9.3). Any failure is [`CryptoError::DecryptFailed`].
pub fn open(
    key: &AeadKey,
    prefix: &[u8; 19],
    ad: &[u8],
    ct: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if ct.len() <= TAG_LEN {
        return Err(CryptoError::DecryptFailed);
    }
    let n = ct.len().div_ceil(SEALED_SEGMENT_LEN);
    let last_len = ct.len() - (n - 1) * SEALED_SEGMENT_LEN;
    if last_len <= TAG_LEN || n as u64 > MAX_SEGMENTS as u64 {
        return Err(CryptoError::DecryptFailed);
    }
    let c = cipher(key.expose_secret());
    let mut out = Vec::with_capacity(ct.len() - TAG_LEN * n);
    for (i, seg) in ct.chunks(SEALED_SEGMENT_LEN).enumerate() {
        let nonce = segment_nonce(prefix, i as u32, i + 1 == n);
        out.extend_from_slice(&open_raw(&c, &nonce, ad, seg)?);
    }
    Ok(out)
}

/// Opens one sealed segment for a ranged read (C-9.3). The caller knows `len(F)`, hence `n`
/// and whether `index` is last. A non-last segment must be exactly 65552 bytes; a last one
/// 17..=65552 bytes.
pub fn open_segment(
    key: &AeadKey,
    prefix: &[u8; 19],
    ad: &[u8],
    index: u32,
    last: bool,
    sealed_segment: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let len = sealed_segment.len();
    let ok_len = if last {
        len > TAG_LEN && len <= SEALED_SEGMENT_LEN
    } else {
        len == SEALED_SEGMENT_LEN
    };
    // n <= 2^32 - 1, so the largest index is 2^32 - 2.
    if !ok_len || index == u32::MAX {
        return Err(CryptoError::DecryptFailed);
    }
    let nonce = segment_nonce(prefix, index, last);
    open_raw(&cipher(key.expose_secret()), &nonce, ad, sealed_segment)
}

/// Incremental STREAM sealer for a plaintext of known total length. Each call to
/// [`seal_next`](Self::seal_next) takes exactly the next segment: 65536 bytes, except the
/// last which takes the remainder.
pub struct StreamSealer {
    cipher: XChaCha20Poly1305,
    prefix: [u8; 19],
    ad: Vec<u8>,
    n: u32,
    next: u32,
    total: u64,
}

impl StreamSealer {
    /// Starts a STREAM over `total_pt_len` bytes (`1 ..= MAX_PLAINTEXT_LEN`).
    pub fn new(
        key: &AeadKey,
        prefix: &[u8; 19],
        ad: &[u8],
        total_pt_len: u64,
    ) -> Result<Self, CryptoError> {
        if total_pt_len == 0 || total_pt_len > MAX_PLAINTEXT_LEN {
            return Err(CryptoError::BadLength {
                what: "STREAM plaintext",
                got: usize::try_from(total_pt_len).unwrap_or(usize::MAX),
            });
        }
        Ok(StreamSealer {
            cipher: cipher(key.expose_secret()),
            prefix: *prefix,
            ad: ad.to_vec(),
            n: segment_count(total_pt_len),
            next: 0,
            total: total_pt_len,
        })
    }

    /// Number of segments.
    pub fn segment_count(&self) -> u32 {
        self.n
    }

    /// Segments not yet sealed.
    pub fn remaining(&self) -> u32 {
        self.n - self.next
    }

    /// True once every segment has been sealed.
    pub fn is_finished(&self) -> bool {
        self.next == self.n
    }

    /// Plaintext length the next call must receive (0 when finished).
    pub fn next_segment_len(&self) -> usize {
        if self.is_finished() {
            0
        } else if self.next + 1 == self.n {
            (self.total - u64::from(self.next) * SEGMENT_LEN as u64) as usize
        } else {
            SEGMENT_LEN
        }
    }

    /// Seals the next segment. A wrong size, or a call after the last segment, is
    /// [`CryptoError::BadLength`].
    pub fn seal_next(&mut self, seg: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let want = self.next_segment_len();
        if self.is_finished() || seg.len() != want {
            return Err(CryptoError::BadLength {
                what: "STREAM segment",
                got: seg.len(),
            });
        }
        let last = self.next + 1 == self.n;
        let nonce = segment_nonce(&self.prefix, self.next, last);
        let out = seal_raw(&self.cipher, &nonce, &self.ad, seg);
        self.next += 1;
        Ok(out)
    }
}

impl core::fmt::Debug for StreamSealer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamSealer")
            .field("segments", &self.n)
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::aead;

    pub(crate) fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn key() -> AeadKey {
        AeadKey::from_bytes([0x42; 32])
    }
    const P: [u8; 19] = [7u8; 19];

    /// crypto.md C-9.2: lengths, segment count and segment layout (spec 5.2 step 3).
    #[test]
    fn construction() {
        for len in [1usize, 2, 65535, 65536, 65537, 131072, 131073] {
            let pt = pattern(len);
            let ct = seal(&key(), &P, b"\x01\x01", &pt);
            let n = segment_count(len as u64) as usize;
            assert_eq!(n, len.div_ceil(SEGMENT_LEN));
            assert_eq!(ct.len() as u64, sealed_len(len as u64));
            assert_eq!(ct.len(), len + 16 * n);
            // Each segment is the plain AEAD of its slice with the C-9.2 nonce.
            for i in 0..n {
                let s = &pt[i * SEGMENT_LEN..((i + 1) * SEGMENT_LEN).min(len)];
                let nonce = segment_nonce(&P, i as u32, i + 1 == n);
                let expect = aead::seal(&key(), &nonce, b"\x01\x01", s);
                let start = i * SEALED_SEGMENT_LEN;
                assert_eq!(&ct[start..start + expect.len()], &expect[..]);
                assert_eq!(
                    open_segment(&key(), &P, b"\x01\x01", i as u32, i + 1 == n, &expect).unwrap(),
                    s
                );
            }
            assert_eq!(open(&key(), &P, b"\x01\x01", &ct).unwrap(), pt);
        }
        assert_eq!(segment_count(0), 0);
        assert_eq!(sealed_len(0), 0);
        assert_eq!(segment_count(u64::MAX), u32::MAX);
        assert_eq!(sealed_len(u64::MAX), u64::MAX);
    }

    /// crypto.md C-9.2: nonce = prefix ‖ u32_be(i) ‖ last flag (spec 5.2, S-9).
    #[test]
    fn nonce_layout() {
        let n = segment_nonce(&[0xAB; 19], 0x01020304, true);
        assert_eq!(&n[..19], &[0xAB; 19]);
        assert_eq!(&n[19..23], &[1, 2, 3, 4]);
        assert_eq!(n[23], 1);
        assert_eq!(segment_nonce(&[0; 19], 5, false)[23], 0);
    }

    /// crypto.md C-9.3 / spec 5.2 "Readers MUST verify every segment tag": truncation,
    /// reordering, dropped last flag, extension, tampered AD fail.
    #[test]
    fn adversarial() {
        let pt = pattern(3 * SEGMENT_LEN + 10);
        let ad = b"\x01\x01";
        let ct = seal(&key(), &P, ad, &pt);
        // Truncate to whole segments: the new last segment was sealed with last = 0.
        assert_eq!(
            open(&key(), &P, ad, &ct[..2 * SEALED_SEGMENT_LEN]),
            Err(CryptoError::DecryptFailed)
        );
        // Truncate inside the last segment.
        assert_eq!(
            open(&key(), &P, ad, &ct[..ct.len() - 1]),
            Err(CryptoError::DecryptFailed)
        );
        // Swap segments 0 and 1.
        let mut sw = ct.clone();
        let (a, b) = sw.split_at_mut(SEALED_SEGMENT_LEN);
        a.swap_with_slice(&mut b[..SEALED_SEGMENT_LEN]);
        assert_eq!(open(&key(), &P, ad, &sw), Err(CryptoError::DecryptFailed));
        // Extend with an extra byte.
        let mut ext = ct.clone();
        ext.push(0);
        assert_eq!(open(&key(), &P, ad, &ext), Err(CryptoError::DecryptFailed));
        // Different AD (e.g. a flipped header byte, C-9.4).
        assert_eq!(
            open(&key(), &P, b"\x01\x02", &ct),
            Err(CryptoError::DecryptFailed)
        );
        // Different prefix.
        assert_eq!(
            open(&key(), &[8; 19], ad, &ct),
            Err(CryptoError::DecryptFailed)
        );
        // A flipped bit anywhere in segment 2.
        let mut t = ct.clone();
        t[2 * SEALED_SEGMENT_LEN + 5] ^= 0x80;
        assert_eq!(open(&key(), &P, ad, &t), Err(CryptoError::DecryptFailed));
        // Segment read with the wrong index or last flag.
        let s1 = &ct[SEALED_SEGMENT_LEN..2 * SEALED_SEGMENT_LEN];
        assert!(open_segment(&key(), &P, ad, 1, false, s1).is_ok());
        assert_eq!(
            open_segment(&key(), &P, ad, 2, false, s1),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(
            open_segment(&key(), &P, ad, 1, true, s1),
            Err(CryptoError::DecryptFailed)
        );
        // Short non-last segment, empty last segment, oversized segment, index u32::MAX.
        assert_eq!(
            open_segment(&key(), &P, ad, 0, false, &ct[..100]),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(
            open_segment(&key(), &P, ad, 0, true, &ct[..16]),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(
            open_segment(&key(), &P, ad, 0, true, &ct[..SEALED_SEGMENT_LEN + 1]),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(
            open_segment(&key(), &P, ad, u32::MAX, true, &ct[..20]),
            Err(CryptoError::DecryptFailed)
        );
        // Empty and tag-only inputs.
        assert_eq!(open(&key(), &P, ad, &[]), Err(CryptoError::DecryptFailed));
        assert_eq!(
            open(&key(), &P, ad, &[0; 16]),
            Err(CryptoError::DecryptFailed)
        );
        // A full segment followed by a 16-byte remainder is not a valid layout.
        let mut odd = ct[..SEALED_SEGMENT_LEN].to_vec();
        odd.extend_from_slice(&[0; 16]);
        assert_eq!(open(&key(), &P, ad, &odd), Err(CryptoError::DecryptFailed));
    }

    /// crypto.md C-9.2: STREAM plaintext must not be empty.
    #[test]
    #[should_panic(expected = "must not be empty")]
    fn empty_plaintext_panics() {
        let _ = seal(&key(), &P, b"", b"");
    }

    /// crypto.md C-26 StreamSealer: incremental output equals one-shot seal; sizes enforced.
    #[test]
    fn sealer() {
        let pt = pattern(2 * SEGMENT_LEN + 3);
        let mut s = StreamSealer::new(&key(), &P, b"ad", pt.len() as u64).unwrap();
        assert_eq!(s.segment_count(), 3);
        let mut out = Vec::new();
        assert!(matches!(
            s.seal_next(&pt[..10]),
            Err(CryptoError::BadLength { .. })
        ));
        for chunk in pt.chunks(SEGMENT_LEN) {
            assert_eq!(s.next_segment_len(), chunk.len());
            out.extend(s.seal_next(chunk).unwrap());
        }
        assert!(s.is_finished());
        assert_eq!(s.remaining(), 0);
        assert!(s.seal_next(&[]).is_err());
        assert!(s.seal_next(&[1]).is_err());
        assert_eq!(out, seal(&key(), &P, b"ad", &pt));
        assert!(StreamSealer::new(&key(), &P, b"", 0).is_err());
        assert!(StreamSealer::new(&key(), &P, b"", MAX_PLAINTEXT_LEN + 1).is_err());
        // exact multiple of the segment size
        let pt = pattern(SEGMENT_LEN);
        let mut s = StreamSealer::new(&key(), &P, b"", pt.len() as u64).unwrap();
        let o = s.seal_next(&pt).unwrap();
        assert!(s.is_finished());
        assert_eq!(o, seal(&key(), &P, b"", &pt));
    }
}
