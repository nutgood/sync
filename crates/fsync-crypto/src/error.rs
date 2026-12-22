//! Errors (crypto.md C-25).

/// Every failure of this crate. No variant ever carries secret material (C-24).
#[derive(Debug, thiserror::Error, PartialEq, Eq, Clone, Copy)]
pub enum CryptoError {
    /// A suite byte that is reserved (`0x00`) or unassigned (`0x02`..=`0xFF`) (C-1.1).
    #[error("unsupported suite {0}")]
    UnsupportedSuite(u8),
    /// An encoded object or input has the wrong length.
    #[error("bad length for {what}: {got}")]
    BadLength {
        /// Which object.
        what: &'static str,
        /// Length that was given.
        got: usize,
    },
    /// A public key failed validation (C-4.2).
    #[error("invalid public key")]
    InvalidPublicKey,
    /// A KEM ciphertext failed validation or decapsulation (C-6.3).
    #[error("invalid ciphertext")]
    InvalidCiphertext,
    /// A signature is not in the strict encoding (C-4.2, C-7.5).
    #[error("malformed signature")]
    MalformedSignature,
    /// A well-formed signature did not verify (C-7.3).
    #[error("signature verification failed")]
    BadSignature,
    /// AEAD open failed (C-8.3).
    #[error("decryption failed")]
    DecryptFailed,
    /// Kept for proto's padding checks (C-11); crypto never returns it.
    #[error("bad padding")]
    BadPadding,
    /// A MAC did not verify.
    #[error("bad MAC")]
    BadMac,
    /// FSMK1 string is malformed (C-18.2).
    #[error("master key: bad format")]
    BadMasterKeyFormat,
    /// FSMK1 checksum mismatch (C-18.2 step 5).
    #[error("master key: bad checksum")]
    BadMasterKeyChecksum,
    /// The platform RNG failed (C-23).
    #[error("randomness unavailable")]
    Rng,
}
