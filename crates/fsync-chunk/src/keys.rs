//! DK-derived chunking material (chunker.md C-3), the Toeplitz hash (C-4) and the cut
//! decision (C-5).

use std::sync::Arc;

use aes::Aes256;
use aes::cipher::{BlockCipherEncrypt, KeyInit};
use fsync_crypto::secret::DedupKey;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::consts::{CUT_MASK, WINDOW};

/// Words of the 576-bit rolling state (C-4.2).
pub(crate) const WORDS: usize = 9;

/// The 575-bit Toeplitz key as nine little-endian words, bit 575 cleared (C-3.2).
pub(crate) fn key_words(tk: &[u8; 72]) -> [u64; WORDS] {
    let mut kw = [0u64; WORDS];
    for (j, w) in kw.iter_mut().enumerate() {
        let mut b = [0u8; 8];
        b.copy_from_slice(&tk[8 * j..8 * j + 8]);
        *w = u64::from_le_bytes(b);
    }
    kw[8] &= 0x7FFF_FFFF_FFFF_FFFF;
    kw
}

/// `k >> s` on a 576-bit integer (C-0.1: logical shift, bits shifted out are dropped).
fn shr576(k: &[u64; WORDS], s: usize) -> [u64; WORDS] {
    let mut out = [0u64; WORDS];
    let ws = s / 64;
    let bs = s % 64;
    for (j, o) in out.iter_mut().enumerate() {
        let src = j + ws;
        if src >= WORDS {
            break;
        }
        let lo = k[src] >> bs;
        let hi = if bs != 0 && src + 1 < WORDS {
            k[src + 1] << (64 - bs)
        } else {
            0
        };
        *o = lo | hi;
    }
    out
}

/// Precomputed rolling tables of one Toeplitz key (C-4.2).
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub(crate) struct Toeplitz {
    /// `NEW[b] = XOR_{m: bit m of b} (K >> (7 - m))`, 576 bits.
    pub(crate) new: [[u64; WORDS]; 256],
    /// `OLD[b] = (XOR_{m: bit m of b} (K >> (511 - m))) >> 8`, below `2^63`.
    pub(crate) old: [u64; 256],
}

impl Toeplitz {
    pub(crate) fn new(tk: &[u8; 72]) -> Box<Self> {
        let mut k = key_words(tk);
        let mut t = Box::new(Toeplitz {
            new: [[0u64; WORDS]; 256],
            old: [0u64; 256],
        });
        let mut new_m = [[0u64; WORDS]; 8];
        let mut old_m = [[0u64; WORDS]; 8];
        for m in 0..8 {
            new_m[m] = shr576(&k, 7 - m);
            old_m[m] = shr576(&k, 511 - m);
        }
        for b in 0..256usize {
            let mut n = [0u64; WORDS];
            let mut o = [0u64; WORDS];
            for m in 0..8 {
                if (b >> m) & 1 == 1 {
                    for j in 0..WORDS {
                        n[j] ^= new_m[m][j];
                        o[j] ^= old_m[m][j];
                    }
                }
            }
            t.new[b] = n;
            // `o` has at most 72 bits (C-4.2); `>> 8` leaves one word.
            t.old[b] = shr576(&o, 8)[0];
            debug_assert!(shr576(&o, 8)[1..].iter().all(|&w| w == 0));
            n.zeroize();
            o.zeroize();
        }
        new_m.zeroize();
        old_m.zeroize();
        k.zeroize();
        t
    }

    /// `A(w') = (A(w) >> 8) ^ OLD[b_old] ^ NEW[b_new]` (C-4.2).
    #[inline(always)]
    pub(crate) fn roll(&self, a: &mut [u64; WORDS], b_new: u8, b_old: u8) {
        let n = &self.new[b_new as usize];
        for j in 0..WORDS - 1 {
            a[j] = (a[j] >> 8) | (a[j + 1] << 56);
        }
        a[WORDS - 1] >>= 8;
        for j in 0..WORDS {
            a[j] ^= n[j];
        }
        a[0] ^= self.old[b_old as usize];
    }

    /// `T_K(w)` of one full window by rolling it in from `A = 0` (C-4.2).
    pub(crate) fn hash_window(&self, w: &[u8; WINDOW]) -> u64 {
        let mut a = [0u64; WORDS];
        for &b in w {
            self.roll(&mut a, b, 0);
        }
        let h = a[0];
        a.zeroize();
        h
    }
}

/// DK-derived chunking material for one space (C-3): the dedup key itself (for the C-9
/// chunk MAC and key), the two Toeplitz tables and the AES-256 key schedule. Secret:
/// zeroized on drop (every field zeroizes itself), `Debug` redacts. Callers cache one `Arc`
/// per DK (C-16).
pub struct SpaceChunking {
    dk: DedupKey,
    pub(crate) scanner: BoundaryScanner,
}

/// The derived material needed to find candidate boundaries in a separate
/// worker. This does not carry the space deduplication key or any file key.
pub struct BoundaryScanner {
    pub(crate) ta: Box<Toeplitz>,
    pub(crate) tb: Box<Toeplitz>,
    pub(crate) aes: Aes256,
}

// DedupKey, Toeplitz (derive) and Aes256 (`zeroize` feature) all zeroize on drop.
impl ZeroizeOnDrop for SpaceChunking {}
impl ZeroizeOnDrop for BoundaryScanner {}

impl BoundaryScanner {
    /// Initialize a worker with a copy of the three derived C-3 keys.
    pub fn from_material(bytes: &[u8; 176]) -> Self {
        Self::new(
            bytes[..72].try_into().expect("fixed length"),
            bytes[72..144].try_into().expect("fixed length"),
            bytes[144..].try_into().expect("fixed length"),
        )
    }

    fn new(a: &[u8; 72], b: &[u8; 72], aes: &[u8; 32]) -> Self {
        Self {
            ta: Toeplitz::new(a),
            tb: Toeplitz::new(b),
            aes: Aes256::new(aes.into()),
        }
    }
}

impl core::fmt::Debug for SpaceChunking {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SpaceChunking(<redacted>)")
    }
}

impl SpaceChunking {
    /// Derives `TK_a`, `TK_b` and `K_aes` from DK through crypto's wrappers (C-3.1) and
    /// precomputes the rolling tables (C-4.2).
    pub fn new(dk: &DedupKey) -> Arc<SpaceChunking> {
        let tka = dk.chunker_hash_key_a();
        let tkb = dk.chunker_hash_key_b();
        let kaes = dk.chunker_aes_key();
        Arc::new(SpaceChunking {
            dk: dk.clone(),
            scanner: BoundaryScanner::new(&tka, &tkb, &kaes),
        })
    }

    /// Export only the C-3 scanner keys to trusted workers inside the client.
    /// This secret material must not be persisted or sent to a server.
    pub fn scanner_material(&self) -> Zeroizing<[u8; 176]> {
        let mut material = Zeroizing::new([0; 176]);
        material[..72].copy_from_slice(&*self.dk.chunker_hash_key_a());
        material[72..144].copy_from_slice(&*self.dk.chunker_hash_key_b());
        material[144..].copy_from_slice(&*self.dk.chunker_aes_key());
        material
    }

    /// The space's dedup key (for the C-9 chunk MAC and chunk key).
    pub(crate) fn dedup_key(&self) -> &DedupKey {
        &self.dk
    }

    /// `(h_a, h_b) = (T_{K_a}(w), T_{K_b}(w))` (C-4.1), for tests and vectors.
    pub fn window_hashes(&self, window: &[u8; 64]) -> (u64, u64) {
        (
            self.scanner.ta.hash_window(window),
            self.scanner.tb.hash_window(window),
        )
    }

    /// The AES-256 output block `C = AES(K_aes, u64_le(h_a) || u64_le(h_b))` (C-5), for
    /// test vectors.
    pub fn cut_block(&self, window: &[u8; 64]) -> [u8; 16] {
        let (ha, hb) = self.window_hashes(window);
        let mut blk = aes::Block::default();
        blk[..8].copy_from_slice(&ha.to_le_bytes());
        blk[8..].copy_from_slice(&hb.to_le_bytes());
        self.scanner.aes.encrypt_block(&mut blk);
        let mut out = [0u8; 16];
        out.copy_from_slice(&blk);
        blk.zeroize();
        out
    }

    /// `cut(w)`: the low 20 bits of `C` read little-endian are zero (C-5, C-5.1).
    pub fn cut_decision(&self, window: &[u8; 64]) -> bool {
        is_cut(&self.cut_block(window))
    }
}

/// C-5.1: `u32_le(C[0..4]) & 0x000F_FFFF == 0`.
#[inline(always)]
pub(crate) fn is_cut(c: &[u8]) -> bool {
    u32::from_le_bytes([c[0], c[1], c[2], c[3]]) & CUT_MASK == 0
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Bit `i` of a byte string (C-0.2).
    fn bit(s: &[u8], i: usize) -> u64 {
        u64::from((s[i >> 3] >> (i & 7)) & 1)
    }

    /// The bit-by-bit definition of C-4.1:
    /// `T_K(w)_r = XOR_p (x_p AND K_{r - p + 511})`, with `K_i` = bit `i` of `TK` for
    /// `i < 575`.
    pub(crate) fn toeplitz_reference(tk: &[u8; 72], w: &[u8; 64]) -> u64 {
        let mut h = 0u64;
        for r in 0..64usize {
            let mut acc = 0u64;
            for p in 0..512usize {
                let x = bit(w, p);
                let ki = r + 511 - p;
                let k = if ki < 575 { bit(tk, ki) } else { 0 };
                acc ^= x & k;
            }
            h |= acc << r;
        }
        h
    }

    fn dk() -> DedupKey {
        DedupKey::from_bytes(core::array::from_fn(|i| i as u8))
    }

    /// Deterministic pseudo-random bytes (test-only).
    pub(crate) fn tv(label: &str, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        blake3::Hasher::new()
            .update(label.as_bytes())
            .finalize_xof()
            .fill(&mut out);
        out
    }

    /// chunker.md C-3.1 / C-3.2: key derivation goes through crypto's KDF_72 / KDF wrappers;
    /// bit 575 is ignored.
    #[test]
    fn key_derivation_c3() {
        let dk = dk();
        let tka = dk.chunker_hash_key_a();
        let mut expect = [0u8; 72];
        fsync_crypto::hash::kdf_xof(
            dk.expose_secret(),
            fsync_crypto::ctx::CHUNKER_HASH_A,
            &[],
            &mut expect,
        );
        assert_eq!(tka[..], expect[..]);
        let kw = key_words(&tka);
        assert_eq!(kw[8] >> 63, 0);
        assert_eq!(kw[0], u64::from_le_bytes(tka[..8].try_into().unwrap()));
        // Setting bit 575 does not change any hash.
        let mut tk2 = *tka;
        tk2[71] ^= 0x80;
        let w: [u8; 64] = tv("w", 64).try_into().unwrap();
        assert_eq!(
            Toeplitz::new(&tka).hash_window(&w),
            Toeplitz::new(&tk2).hash_window(&w)
        );
        assert_eq!(toeplitz_reference(&tka, &w), toeplitz_reference(&tk2, &w));
    }

    /// chunker.md C-3.3 / spec 5.1 "A new DK gives a new chunker".
    #[test]
    fn new_dk_new_chunker() {
        let a = SpaceChunking::new(&dk());
        let b = SpaceChunking::new(&DedupKey::from_bytes([9; 32]));
        let w: [u8; 64] = tv("x", 64).try_into().unwrap();
        assert_ne!(a.window_hashes(&w), b.window_hashes(&w));
        assert_ne!(a.cut_block(&w), b.cut_block(&w));
        // h_a and h_b are independent keys.
        let (ha, hb) = a.window_hashes(&w);
        assert_ne!(ha, hb);
    }

    /// chunker.md C-4.3: the rolling value equals the bit-by-bit definition of C-4.1 for
    /// 10,000 consecutive positions of pseudo-random data and the all-zero and all-0xFF
    /// windows.
    #[test]
    fn rolling_equals_definition_c4_1() {
        let dk = dk();
        let tka = dk.chunker_hash_key_a();
        let tkb = dk.chunker_hash_key_b();
        let ta = Toeplitz::new(&tka);
        let tb = Toeplitz::new(&tkb);
        for w in [[0u8; 64], [0xFF; 64]] {
            assert_eq!(ta.hash_window(&w), toeplitz_reference(&tka, &w));
            assert_eq!(tb.hash_window(&w), toeplitz_reference(&tkb, &w));
        }
        assert_eq!(ta.hash_window(&[0; 64]), 0);
        let data = tv("fsync c-4.3 rolling", 10_000 + 64);
        let mut a = [0u64; WORDS];
        let mut b = [0u64; WORDS];
        for (i, &byte) in data.iter().enumerate() {
            let old = if i >= 64 { data[i - 64] } else { 0 };
            ta.roll(&mut a, byte, old);
            tb.roll(&mut b, byte, old);
            if i >= 63 {
                let w: [u8; 64] = data[i - 63..=i].try_into().unwrap();
                assert_eq!(a[0], toeplitz_reference(&tka, &w), "a at {i}");
                assert_eq!(b[0], toeplitz_reference(&tkb, &w), "b at {i}");
            }
        }
    }

    /// chunker.md C-4.1: single-bit windows hit the expected diagonal of the key
    /// (`M[r][p] = K[r - p + 511]`), so all 575 key bits are used.
    #[test]
    fn toeplitz_diagonals() {
        let tk: [u8; 72] = tv("diag", 72).try_into().unwrap();
        let t = Toeplitz::new(&tk);
        for p in [0usize, 1, 7, 8, 255, 504, 511] {
            let mut w = [0u8; 64];
            w[p >> 3] = 1 << (p & 7);
            let h = t.hash_window(&w);
            for r in 0..64 {
                let ki = r + 511 - p;
                let k = if ki < 575 { bit(&tk, ki) } else { 0 };
                assert_eq!((h >> r) & 1, k, "p {p} r {r}");
            }
        }
    }

    /// chunker.md C-5 / C-5.1: cut iff the low 20 bits of the AES block, little-endian,
    /// are zero; the block is AES-256(K_aes, u64_le(h_a) || u64_le(h_b)).
    #[test]
    fn cut_decision_c5() {
        let s = SpaceChunking::new(&dk());
        let w: [u8; 64] = tv("cut", 64).try_into().unwrap();
        let (ha, hb) = s.window_hashes(&w);
        let k = dk().chunker_aes_key();
        let aes = Aes256::new((&*k).into());
        let mut blk = aes::Block::default();
        blk[..8].copy_from_slice(&ha.to_le_bytes());
        blk[8..].copy_from_slice(&hb.to_le_bytes());
        aes.encrypt_block(&mut blk);
        assert_eq!(s.cut_block(&w)[..], blk[..]);
        assert!(is_cut(&[0, 0, 0xF0, 0xFF]));
        assert!(!is_cut(&[0, 0, 0x01, 0]));
        assert!(!is_cut(&[1, 0, 0, 0]));
        assert!(!is_cut(&[0, 0x80, 0, 0]));
        assert_eq!(s.cut_decision(&w), is_cut(&blk));
    }

    /// chunker.md C-3.3 / C-16.2: Debug redacts.
    #[test]
    fn debug_redacts() {
        let s = SpaceChunking::new(&dk());
        assert_eq!(format!("{s:?}"), "SpaceChunking(<redacted>)");
    }
}
