//! BLAKE3 hash, MAC and KDF modes with context strings (crypto.md C-2).

use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// `H(ctx, m) = BLAKE3.hash(ctx || m)`; `m` is the concatenation of `parts` (C-2.1).
pub fn hash(ctx: &'static str, parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Hasher::new(ctx);
    for p in parts {
        h.update(p);
    }
    h.finalize()
}

/// `MAC(K, ctx, m) = BLAKE3.keyed_hash(K, ctx || m)` (C-2.2).
pub fn mac(key: &[u8; 32], ctx: &'static str, parts: &[&[u8]]) -> [u8; 32] {
    let mut h = MacHasher::new(key, ctx);
    for p in parts {
        h.update(p);
    }
    h.finalize()
}

/// `KDF(K, ctx, info) = BLAKE3.derive_key(context = ctx, key_material = K || info)` (C-2.3).
pub fn kdf(key: &[u8; 32], ctx: &'static str, info: &[&[u8]]) -> Zeroizing<[u8; 32]> {
    let mut out = Zeroizing::new([0u8; 32]);
    kdf_xof(key, ctx, info, out.as_mut());
    out
}

/// `KDF_n(K, ctx, info)`: the first `out.len()` bytes of the derive-key XOF over `K || info`
/// (C-2.4). `KDF_32 = KDF`.
pub fn kdf_xof(key: &[u8; 32], ctx: &'static str, info: &[&[u8]], out: &mut [u8]) {
    kdf_xof_bytes(key, ctx, info, out);
}

/// KDF-XOF over arbitrary key material (used by C-5.1 / C-5.2 where the input is a seed).
pub(crate) fn kdf_xof_bytes(key: &[u8], ctx: &'static str, info: &[&[u8]], out: &mut [u8]) {
    #[cfg(feature = "playground-meter")]
    crate::meter::count("derive", ctx);
    let mut h = blake3::Hasher::new_derive_key(ctx);
    h.update(key);
    for i in info {
        h.update(i);
    }
    let mut r = h.finalize_xof();
    r.fill(out);
    r.zeroize();
    h.zeroize();
}

/// Plain BLAKE3 with no context. Only for the request-MAC `body_hash` (C-17.3, S-11).
pub fn plain_hash(data: &[u8]) -> [u8; 32] {
    #[cfg(feature = "playground-meter")]
    crate::meter::count("hash", "");
    *blake3::hash(data).as_bytes()
}

/// Constant-time equality of two byte strings (C-2.7). Different lengths compare unequal;
/// lengths are not secret.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Streaming `H` (C-2.1) or plain BLAKE3 (`new_plain`).
#[derive(Clone)]
pub struct Hasher(blake3::Hasher);

impl Hasher {
    /// Starts `H(ctx, ·)`.
    pub fn new(ctx: &'static str) -> Self {
        #[cfg(feature = "playground-meter")]
        crate::meter::count("hash", ctx);
        let mut h = blake3::Hasher::new();
        h.update(ctx.as_bytes());
        Hasher(h)
    }

    /// Plain BLAKE3 with no context (request body hash, C-17.3).
    pub fn new_plain() -> Self {
        #[cfg(feature = "playground-meter")]
        crate::meter::count("hash", "");
        Hasher(blake3::Hasher::new())
    }

    /// Absorbs more message bytes.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// Returns the 32-byte digest.
    pub fn finalize(self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }
}

impl core::fmt::Debug for Hasher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Hasher")
    }
}

/// Streaming `MAC` (C-2.2). Zeroizes its keyed state on drop.
pub struct MacHasher(blake3::Hasher);

impl MacHasher {
    /// Starts `MAC(key, ctx, ·)`.
    pub fn new(key: &[u8; 32], ctx: &'static str) -> Self {
        #[cfg(feature = "playground-meter")]
        crate::meter::count("mac", ctx);
        let mut h = blake3::Hasher::new_keyed(key);
        h.update(ctx.as_bytes());
        MacHasher(h)
    }

    /// Absorbs more message bytes.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// Returns the 32-byte tag.
    pub fn finalize(self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }

    /// Compares the tag with `expected` in constant time (C-2.7).
    pub fn verify(self, expected: &[u8; 32]) -> bool {
        let tag = self.finalize();
        bool::from(tag.ct_eq(expected))
    }
}

impl Drop for MacHasher {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl core::fmt::Debug for MacHasher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("MacHasher(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx;

    const K: [u8; 32] = {
        let mut k = [0u8; 32];
        let mut i = 0;
        while i < 32 {
            k[i] = i as u8;
            i += 1;
        }
        k
    };

    /// crypto.md C-2.1: H(ctx, m) = BLAKE3(ctx || m); parts concatenate.
    #[test]
    fn hash_is_prefix_mode() {
        let a = hash(ctx::CHUNK_ID, &[b"ab", b"c"]);
        let b = *blake3::hash(b"fsync chunk id v1abc").as_bytes();
        assert_eq!(a, b);
        let mut h = Hasher::new(ctx::CHUNK_ID);
        h.update(b"a");
        h.update(b"bc");
        assert_eq!(h.finalize(), a);
    }

    /// crypto.md C-2.2: MAC(K, ctx, m) = keyed_hash(K, ctx || m).
    #[test]
    fn mac_is_keyed_prefix_mode() {
        let a = mac(&K, ctx::NODE_TAG, &[b"x", b"yz"]);
        assert_eq!(
            a,
            *blake3::keyed_hash(&K, b"fsync node tag v1xyz").as_bytes()
        );
        let mut m = MacHasher::new(&K, ctx::NODE_TAG);
        m.update(b"xyz");
        assert!(m.verify(&a));
        let mut m = MacHasher::new(&K, ctx::NODE_TAG);
        m.update(b"xyZ");
        assert!(!m.verify(&a));
    }

    /// crypto.md C-2.3 and C-27 known answer: KDF(00..1f, OP_KEY, "").
    #[test]
    fn kdf_known_answer() {
        let k = kdf(&K, ctx::OP_KEY, &[]);
        assert_eq!(
            hex::encode(*k),
            "fb3f0f5cf52c875d9ad29da6c14a711f02af39235271c90118a6052c2a885aed"
        );
        let mut info_kdf = blake3::Hasher::new_derive_key(ctx::FILE_KEY_WRAP);
        info_kdf.update(&K);
        info_kdf.update(&[9u8; 16]);
        assert_eq!(
            *kdf(&K, ctx::FILE_KEY_WRAP, &[&[9u8; 16]]),
            *info_kdf.finalize().as_bytes()
        );
    }

    /// crypto.md C-2.1 and implementation note crypto-3: the BLAKE3 backend (SIMD/NEON C by
    /// default, portable Rust with `blake3-pure`) never changes the output. Input spans many
    /// 1 KiB chunks so the parallel compression paths run. Run with and without the feature.
    #[test]
    fn multi_chunk_known_answer_is_backend_independent() {
        let input: Vec<u8> = (0..16 * 1024 + 1).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            hex::encode(hash(ctx::CHUNK_ID, &[&input])),
            "1bc5c8f74ed0178e35e65a961d9c2341ed23601cfba59603335fec4c78524795"
        );
    }

    /// crypto.md C-2.4: KDF_32 = KDF, and KDF_n is a prefix of KDF_m for n < m.
    #[test]
    fn kdf_xof_prefix_property() {
        let mut a = [0u8; 72];
        kdf_xof(&K, ctx::CHUNKER_HASH_A, &[], &mut a);
        let mut b = [0u8; 32];
        kdf_xof(&K, ctx::CHUNKER_HASH_A, &[], &mut b);
        assert_eq!(&a[..32], &b);
        assert_eq!(*kdf(&K, ctx::CHUNKER_HASH_A, &[]), b);
    }

    /// crypto.md C-2.5: different contexts give different outputs in every mode.
    #[test]
    fn domain_separation() {
        assert_ne!(hash(ctx::TOMBSTONE, &[]), hash(ctx::MOVED, &[]));
        assert_ne!(
            mac(&K, ctx::NODE_TAG, &[]),
            mac(&K, ctx::TREE_LOCALITY, &[])
        );
        assert_ne!(*kdf(&K, ctx::OP_KEY, &[]), *kdf(&K, ctx::META_KEY, &[]));
    }

    /// crypto.md C-2.7: constant-time compare semantics.
    #[test]
    fn ct_eq_semantics() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(ct_eq(b"", b""));
    }

    /// crypto.md C-17.3 / S-11: plain hash has no context.
    #[test]
    fn plain() {
        assert_eq!(plain_hash(b""), *blake3::hash(b"").as_bytes());
        let mut h = Hasher::new_plain();
        h.update(b"body");
        assert_eq!(h.finalize(), plain_hash(b"body"));
    }
}
