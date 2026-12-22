//! Padmé length padding (crypto.md C-10, spec 5.2). Crypto defines no op or live padding
//! (C-11 is withdrawn; proto pads with encoding.md E-9.4).

/// `Padme(L)` (C-10). `L <= 2` returns `L` (S-14). The specified domain is `L <= 2^62`.
/// The function is total: the formula is applied unchanged whenever `L + mask` fits in a
/// `u64`, and when it would overflow (only `L > 2^64 - 2^57`) `L` itself is returned. So for
/// every `u64` the result is `>= L`, and the function stays monotonic and idempotent.
pub fn padme(len: u64) -> u64 {
    if len <= 2 {
        return len;
    }
    let e = 63 - u64::from(len.leading_zeros()); // floor(log2 L), >= 1
    let s = 64 - u64::from(e.leading_zeros()); // floor(log2 E) + 1
    let mask = (1u64 << (e - s)) - 1;
    match len.checked_add(mask) {
        Some(v) => v & !mask,
        None => len,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crypto.md C-10 known answers (spec 5.2).
    pub(crate) const KAT: &[(u64, u64)] = &[
        (0, 0),
        (1, 1),
        (2, 2),
        (3, 3),
        (4, 4),
        (5, 5),
        (7, 7),
        (8, 8),
        (9, 10),
        (16, 16),
        (17, 18),
        (100, 104),
        (1000, 1024),
        (4100, 4352),
        (65540, 67584),
        (262148, 270336),
        (1048580, 1081344),
        (4194308, 4325376),
    ];

    /// crypto.md C-10 known answers and S-14.
    #[test]
    fn known_answers() {
        for &(l, p) in KAT {
            assert_eq!(padme(l), p, "padme({l})");
        }
    }

    /// crypto.md C-10: idempotent, monotonic, never shrinks, overhead bound (spec 5.2: at
    /// most ~12% for small chunks, ≤ 3.1% for ≥ 256 KiB).
    #[test]
    fn properties() {
        let mut prev = 0;
        for l in 0..200_000u64 {
            let p = padme(l);
            assert!(p >= l);
            assert!(p >= prev);
            assert_eq!(padme(p), p);
            if l >= 262_144 {
                assert!((p - l) * 1000 <= l * 31);
            }
            prev = p;
        }
        for l in [1u64 << 40, (1 << 62) - 1, 1 << 62] {
            let p = padme(l);
            assert!(p >= l);
            assert_eq!(padme(p), p);
        }
        // Out-of-domain input: total, never shrinks, monotonic, idempotent (reviewer finding:
        // the old saturating form returned 2^64 - 2^57 for u64::MAX).
        let edge = u64::MAX - (1u64 << 57) + 1; // 2^64 - 2^57, bucket-aligned
        let mut prev = padme((1 << 62) + 1);
        assert!(prev > 1 << 62);
        for l in [
            (1u64 << 63) + 1,
            edge - 1,
            edge,
            edge + 1,
            u64::MAX - 1,
            u64::MAX,
        ] {
            let p = padme(l);
            assert!(p >= l, "padme({l}) = {p}");
            assert!(p >= prev);
            assert_eq!(padme(p), p);
            prev = p;
        }
        assert_eq!(padme(edge - 1), edge);
        assert_eq!(padme(u64::MAX), u64::MAX);
        // API max_chunk_bytes check (C-9.4): 2 + Padme(4 + 4 MiB) + 16 * 66 = 4326434.
        let f = padme(4 + 4 * 1024 * 1024);
        assert_eq!(
            2 + f + 16 * crate::stream::segment_count(f) as u64,
            4_326_434
        );
    }
}
