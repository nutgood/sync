//! XChaCha20-Poly1305 (crypto.md C-8).

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::CryptoError;
use crate::secret::AeadKey;

/// Nonce length.
pub const NONCE_LEN: usize = 24;
/// Tag length; `ct = ciphertext ‖ tag`.
pub const TAG_LEN: usize = 16;
/// Largest plaintext XChaCha20-Poly1305 can seal (RFC 8439 P_MAX = 2^38 - 64).
pub const MAX_PLAINTEXT_LEN: u64 = (1 << 38) - 64;

pub(crate) fn cipher(key: &[u8; 32]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(key.into())
}

pub(crate) fn seal_raw(c: &XChaCha20Poly1305, nonce: &[u8; 24], ad: &[u8], pt: &[u8]) -> Vec<u8> {
    #[cfg(feature = "playground-meter")]
    crate::meter::count("seal", "");
    assert!(
        (pt.len() as u64) <= MAX_PLAINTEXT_LEN,
        "plaintext longer than XChaCha20-Poly1305 P_MAX"
    );
    match c.encrypt(&XNonce::from(*nonce), Payload { msg: pt, aad: ad }) {
        Ok(ct) => ct,
        // Unreachable: the only failure is a plaintext longer than P_MAX, checked above.
        Err(_) => unreachable!("XChaCha20-Poly1305 seal within P_MAX cannot fail"),
    }
}

pub(crate) fn open_raw(
    c: &XChaCha20Poly1305,
    nonce: &[u8; 24],
    ad: &[u8],
    ct: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    #[cfg(feature = "playground-meter")]
    crate::meter::count("open", "");
    if ct.len() < TAG_LEN {
        return Err(CryptoError::DecryptFailed);
    }
    c.decrypt(&XNonce::from(*nonce), Payload { msg: ct, aad: ad })
        .map_err(|_| CryptoError::DecryptFailed)
}

/// Seals `pt` with associated data `ad` (C-8.1). Output is `len(pt) + 16` bytes.
///
/// # Panics
/// If `pt` is longer than [`MAX_PLAINTEXT_LEN`] (256 GiB), which no protocol object reaches.
pub fn seal(key: &AeadKey, nonce: &[u8; 24], ad: &[u8], pt: &[u8]) -> Vec<u8> {
    seal_raw(&cipher(key.expose_secret()), nonce, ad, pt)
}

/// Opens `ct = ciphertext ‖ tag`. Any failure is [`CryptoError::DecryptFailed`] with no
/// partial plaintext (C-8.3).
pub fn open(key: &AeadKey, nonce: &[u8; 24], ad: &[u8], ct: &[u8]) -> Result<Vec<u8>, CryptoError> {
    open_raw(&cipher(key.expose_secret()), nonce, ad, ct)
}

/// 24 random bytes for a long-lived key (C-8.2 rule 1).
pub fn random_nonce() -> Result<[u8; 24], CryptoError> {
    crate::rng::random24()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// draft-irtf-cfrg-xchacha-03 Appendix A.3.1 test vector (C-1.2 pinned AEAD).
    #[test]
    fn xchacha_draft_vector() {
        let key: [u8; 32] = core::array::from_fn(|i| 0x80 + i as u8);
        let nonce: [u8; 24] = core::array::from_fn(|i| 0x40 + i as u8);
        let ad = hex::decode("50515253c0c1c2c3c4c5c6c7").unwrap();
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let ct = seal(&AeadKey::from_bytes(key), &nonce, &ad, pt);
        let expect = "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb\
731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213b452\
2f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff9\
21f9664c97637da9768812f615c68b13b52e\
c0875924c1c7987947deafd8780acf49";
        assert_eq!(hex::encode(&ct), expect);
        assert_eq!(
            open(&AeadKey::from_bytes(key), &nonce, &ad, &ct).unwrap(),
            pt
        );
    }

    /// crypto.md C-8.3: tampering with ct, tag, AD, nonce or key fails with DecryptFailed.
    #[test]
    fn tamper_fails() {
        let k = AeadKey::from_bytes([1; 32]);
        let n = [2u8; 24];
        let ct = seal(&k, &n, b"ad", b"secret");
        assert_eq!(ct.len(), 6 + TAG_LEN);
        for i in 0..ct.len() {
            let mut b = ct.clone();
            b[i] ^= 0x01;
            assert_eq!(open(&k, &n, b"ad", &b), Err(CryptoError::DecryptFailed));
        }
        assert_eq!(open(&k, &n, b"ae", &ct), Err(CryptoError::DecryptFailed));
        assert_eq!(
            open(&k, &[3u8; 24], b"ad", &ct),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(
            open(&AeadKey::from_bytes([9; 32]), &n, b"ad", &ct),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(
            open(&k, &n, b"ad", &ct[..15]),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(
            open(&k, &n, b"ad", &ct[..ct.len() - 1]),
            Err(CryptoError::DecryptFailed)
        );
        assert_eq!(open(&k, &n, b"ad", &[]), Err(CryptoError::DecryptFailed));
    }

    /// crypto.md C-8.2 rule 1: random nonces differ.
    #[test]
    fn random_nonces() {
        assert_ne!(random_nonce().unwrap(), random_nonce().unwrap());
        let k = AeadKey::from_bytes([1; 32]);
        let ct = seal(&k, &[0; 24], b"", b"");
        assert_eq!(ct.len(), 16);
        assert_eq!(open(&k, &[0; 24], b"", &ct).unwrap(), b"");
    }
}
