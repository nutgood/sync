//! P-384 helpers shared by the KEM and the signature (crypto.md C-4.2, C-5.1).

use p384::elliptic_curve::sec1::ToSec1Point;
use p384::{PublicKey, SecretKey};
use zeroize::Zeroize;

/// Length of an uncompressed SEC1 point.
pub(crate) const POINT_LEN: usize = 97;

/// `p384_scalar(ctx, input)` (C-5.1): 48-byte blocks from one derive-key XOF stream until one
/// is in `[1, n-1]`. No iteration cap; the first block is rejected with probability < 2^-190.
pub(crate) fn p384_scalar(ctx: &'static str, input: &[u8]) -> SecretKey {
    // This derivation reads a BLAKE3 stream directly, outside hash::kdf.
    #[cfg(feature = "playground-meter")]
    crate::meter::count("derive", ctx);
    let mut h = blake3::Hasher::new_derive_key(ctx);
    h.update(input);
    let mut r = h.finalize_xof();
    h.zeroize();
    // Filled in place (no by-value copy) and wiped after use (C-24).
    let mut block = p384::FieldBytes::default();
    let sk = loop {
        r.fill(block.as_mut_slice());
        if let Ok(sk) = SecretKey::from_bytes(&block) {
            break sk;
        }
    };
    block.as_mut_slice().zeroize();
    r.zeroize();
    sk
}

/// Strict point parse (C-4.2): exactly 97 bytes, `0x04` prefix, on the curve. The identity
/// has no uncompressed encoding, so it cannot pass.
pub(crate) fn parse_point(b: &[u8]) -> Option<PublicKey> {
    if b.len() != POINT_LEN || b[0] != 0x04 {
        return None;
    }
    PublicKey::from_sec1_bytes(b).ok()
}

/// Uncompressed SEC1 encoding.
pub(crate) fn encode_point(p: &PublicKey) -> [u8; POINT_LEN] {
    let enc = p.as_affine().to_sec1_point(false);
    let mut out = [0u8; POINT_LEN];
    out.copy_from_slice(enc.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crypto.md C-5.1: 0 and values >= n are rejected by SecretKey::from_bytes, so the loop
    /// only returns valid scalars; the result is deterministic.
    #[test]
    fn scalar_deterministic_and_valid() {
        assert!(SecretKey::from_bytes(&[0u8; 48].into()).is_err());
        assert!(SecretKey::from_bytes(&[0xffu8; 48].into()).is_err());
        let a = p384_scalar("fsync kem keygen p384 v1", &[1u8; 32]);
        let b = p384_scalar("fsync kem keygen p384 v1", &[1u8; 32]);
        assert_eq!(a.to_bytes(), b.to_bytes());
        let c = p384_scalar("fsync sig keygen p384 v1", &[1u8; 32]);
        assert_ne!(a.to_bytes(), c.to_bytes());
        // The first block is the first 48 XOF bytes.
        let mut first = [0u8; 48];
        crate::hash::kdf_xof_bytes(&[1u8; 32], "fsync kem keygen p384 v1", &[], &mut first);
        assert_eq!(a.to_bytes().as_slice(), &first);
    }

    /// crypto.md C-4.2: compressed, hybrid, off-curve, wrong length and identity are rejected.
    #[test]
    fn strict_point_parse() {
        let sk = p384_scalar("fsync kem keygen p384 v1", &[3u8; 32]);
        let enc = encode_point(&sk.public_key());
        assert!(parse_point(&enc).is_some());
        let compressed = sk.public_key().as_affine().to_sec1_point(true);
        assert!(parse_point(compressed.as_bytes()).is_none());
        let mut hybrid = enc;
        hybrid[0] = 0x06 | (enc[96] & 1);
        assert!(parse_point(&hybrid).is_none());
        let mut off = enc;
        off[96] ^= 1;
        assert!(parse_point(&off).is_none());
        assert!(parse_point(&enc[..96]).is_none());
        assert!(parse_point(&[0u8; 1]).is_none());
        let mut ident = [0u8; 97];
        ident[0] = 0x04;
        assert!(parse_point(&ident).is_none());
    }
}
