//! Suite identifiers (crypto.md C-1.1, spec 4.1).

use crate::CryptoError;

/// A cryptographic suite. Only suite 1 exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Suite {
    /// `p384-mlkem768-mldsa65`: composite ML-KEM-768 + ECDH P-384, composite ML-DSA-65 +
    /// ECDSA P-384, XChaCha20-Poly1305, BLAKE3, STREAM with 64 KiB segments.
    P384MlKem768MlDsa65 = 1,
}

/// Suite 1.
pub const SUITE_1: Suite = Suite::P384MlKem768MlDsa65;

impl Suite {
    /// The suite byte that prefixes every key, ciphertext, signature and wrap (C-4).
    pub const fn id(self) -> u8 {
        self as u8
    }

    /// The discovery `suites[].name`.
    pub const fn name(self) -> &'static str {
        match self {
            Suite::P384MlKem768MlDsa65 => "p384-mlkem768-mldsa65",
        }
    }

    /// Parses a suite byte. `0x00` is reserved and `0x02`..=`0xFF` are unassigned; both are
    /// [`CryptoError::UnsupportedSuite`] (C-1.1).
    pub fn from_id(id: u8) -> Result<Suite, CryptoError> {
        match id {
            1 => Ok(Suite::P384MlKem768MlDsa65),
            other => Err(CryptoError::UnsupportedSuite(other)),
        }
    }

    /// Looks a suite up by its discovery name (exact, case-sensitive).
    pub fn from_name(name: &str) -> Result<Suite, CryptoError> {
        match name {
            "p384-mlkem768-mldsa65" => Ok(Suite::P384MlKem768MlDsa65),
            _ => Err(CryptoError::UnsupportedSuite(0)),
        }
    }
}

/// Checks the leading suite byte of an encoded object. Empty input is a length error.
pub(crate) fn check_leading(what: &'static str, b: &[u8]) -> Result<Suite, CryptoError> {
    match b.first() {
        None => Err(CryptoError::BadLength { what, got: 0 }),
        Some(&id) => Suite::from_id(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crypto.md C-1.1: suite 1 is `p384-mlkem768-mldsa65` (spec 4.1).
    #[test]
    fn suite_one() {
        assert_eq!(SUITE_1.id(), 1);
        assert_eq!(SUITE_1.name(), "p384-mlkem768-mldsa65");
        assert_eq!(Suite::from_id(1), Ok(SUITE_1));
        assert_eq!(Suite::from_name("p384-mlkem768-mldsa65"), Ok(SUITE_1));
        assert!(Suite::from_name("P384-MLKEM768-MLDSA65").is_err());
    }

    /// crypto.md C-1.1: 0x00 reserved and 0x02..=0xFF MUST be rejected with UnsupportedSuite.
    #[test]
    fn reserved_and_unassigned_rejected() {
        for id in (0u8..=255).filter(|&i| i != 1) {
            assert_eq!(Suite::from_id(id), Err(CryptoError::UnsupportedSuite(id)));
        }
        assert_eq!(
            check_leading("x", &[]),
            Err(CryptoError::BadLength { what: "x", got: 0 })
        );
    }
}
