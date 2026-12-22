//! Chunk and manifest crypto (crypto.md C-9.4, C-14; spec 5.2, 5.3). Framing and padding
//! belong to the chunker (chunker.md); this module gives the keys, nonce prefixes and IDs.

use crate::ctx;
use crate::hash::{self, Hasher};
use crate::secret::{AeadKey, ChunkKey, FileKey};
use crate::suite::SUITE_1;

/// Chunk container format version (spec 5.2 step 3).
pub const FORMAT_VERSION: u8 = 1;

/// The 2-byte header `version ‖ suite`; also the STREAM AD of every segment (C-9.4).
pub const fn header() -> [u8; 2] {
    [FORMAT_VERSION, SUITE_1.id()]
}

/// STREAM nonce prefix `P = h[0..19]` (C-14.2).
pub fn nonce_prefix(h: &[u8; 32]) -> [u8; 19] {
    let mut p = [0u8; 19];
    p.copy_from_slice(&h[..19]);
    p
}

/// `chunk_id = H(CHUNK_ID, ciphertext)` over the full container incl. header (C-14.3).
pub fn chunk_id(ciphertext: &[u8]) -> [u8; 32] {
    hash::hash(ctx::CHUNK_ID, &[ciphertext])
}

/// Streaming [`chunk_id`] (server staging).
#[derive(Clone, Debug)]
pub struct ChunkIdHasher(Hasher);

impl ChunkIdHasher {
    /// Starts `H(CHUNK_ID, ·)`.
    pub fn new() -> Self {
        ChunkIdHasher(Hasher::new(ctx::CHUNK_ID))
    }

    /// Absorbs more ciphertext.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// The chunk ID.
    pub fn finalize(self) -> [u8; 32] {
        self.0.finalize()
    }
}

impl Default for ChunkIdHasher {
    fn default() -> Self {
        Self::new()
    }
}

/// `(RK = KDF(FK, MANIFEST_KEY, ""), 0^19)` (C-14.4, chunker.md C-12.1).
pub fn manifest_root_key(fk: &FileKey) -> (AeadKey, [u8; 19]) {
    (
        AeadKey::from_zeroizing(hash::kdf(fk.expose_secret(), ctx::MANIFEST_KEY, &[])),
        [0u8; 19],
    )
}

/// `(SK = KDF(FK, MANIFEST_SUB_KEY, hs), hs[0..19])` with
/// `hs = MAC(FK, MANIFEST_SUB_MAC, sub_body)` (C-14.4, chunker.md C-12.2).
pub fn manifest_sub_key(fk: &FileKey, sub_body: &[u8]) -> (AeadKey, [u8; 19]) {
    let hs = hash::mac(fk.expose_secret(), ctx::MANIFEST_SUB_MAC, &[sub_body]);
    (
        AeadKey::from_zeroizing(hash::kdf(fk.expose_secret(), ctx::MANIFEST_SUB_KEY, &[&hs])),
        nonce_prefix(&hs),
    )
}

impl ChunkKey {
    /// `CK` as the STREAM key (C-14.2).
    pub fn as_aead_key(&self) -> AeadKey {
        AeadKey::from_zeroizing(self.zeroizing_copy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::DedupKey;
    use crate::{pad, stream};

    /// Spec 5.2 steps 1-4 end to end with crypto's pieces (C-9.4, C-14.1-14.3): deterministic
    /// for a given DK and data; container length matches chunker.md C-8.5 examples.
    #[test]
    fn chunk_pipeline() {
        let dk = DedupKey::from_bytes([1; 32]);
        let data = b"hello chunk";
        let h = dk.chunk_mac(data);
        let ck = dk.chunk_key(&h);
        let f = pad::padme(4 + data.len() as u64) as usize;
        let mut frame = (data.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(data);
        frame.resize(f, 0);
        let mut container = header().to_vec();
        container.extend(stream::seal(
            &ck.as_aead_key(),
            &nonce_prefix(&h),
            &header(),
            &frame,
        ));
        assert_eq!(container.len() as u64, 2 + stream::sealed_len(f as u64));
        let id = chunk_id(&container);
        // deterministic
        let h2 = dk.chunk_mac(data);
        let mut c2 = header().to_vec();
        c2.extend(stream::seal(
            &dk.chunk_key(&h2).as_aead_key(),
            &nonce_prefix(&h2),
            &header(),
            &frame,
        ));
        assert_eq!(chunk_id(&c2), id);
        // streaming id
        let mut s = ChunkIdHasher::new();
        s.update(&container[..5]);
        s.update(&container[5..]);
        assert_eq!(s.finalize(), id);
        assert_eq!(id, hash::hash(ctx::CHUNK_ID, &[&container]));
        // open
        let pt = stream::open(
            &ck.as_aead_key(),
            &nonce_prefix(&h),
            &container[..2],
            &container[2..],
        )
        .unwrap();
        assert_eq!(pt, frame);
        // a flipped header byte fails every segment (C-9.4)
        assert!(
            stream::open(
                &ck.as_aead_key(),
                &nonce_prefix(&h),
                &[1, 2],
                &container[2..]
            )
            .is_err()
        );
        // chunker.md C-8.5: container_len(1) = 23
        assert_eq!(2 + stream::sealed_len(pad::padme(4 + 1)), 23);
        assert_eq!(2 + stream::sealed_len(pad::padme(4 + 262_144)), 270_418);
    }

    /// crypto.md C-14.4: root key with zero prefix; sub keys synthetic-IV style.
    #[test]
    fn manifest_keys() {
        let fk = FileKey::from_bytes([2; 32]);
        let (rk, p) = manifest_root_key(&fk);
        assert_eq!(p, [0; 19]);
        assert_eq!(
            rk.expose_secret(),
            &*hash::kdf(&[2; 32], ctx::MANIFEST_KEY, &[])
        );
        let (sk1, p1) = manifest_sub_key(&fk, b"body1");
        let (sk1b, p1b) = manifest_sub_key(&fk, b"body1");
        let (sk2, p2) = manifest_sub_key(&fk, b"body2");
        assert!(sk1.ct_eq(&sk1b));
        assert_eq!(p1, p1b);
        assert!(!sk1.ct_eq(&sk2));
        assert_ne!(p1, p2);
        let hs = hash::mac(&[2; 32], ctx::MANIFEST_SUB_MAC, &[b"body1"]);
        assert_eq!(p1, nonce_prefix(&hs));
        assert_eq!(
            sk1.expose_secret(),
            &*hash::kdf(&[2; 32], ctx::MANIFEST_SUB_KEY, &[&hs])
        );
    }

    /// Spec 5.2 step 3: header bytes.
    #[test]
    fn header_bytes() {
        assert_eq!(header(), [1, 1]);
    }
}
