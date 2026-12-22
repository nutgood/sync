//! Secret newtypes (crypto.md C-24).
//!
//! Each wraps `Zeroizing<[u8; 32]>`, zeroizes on drop, prints as `<redacted>`, and has no
//! `Display`, `Copy`, `PartialEq` or serde. Equality is [`ct_eq`](KeySeed::ct_eq) (constant
//! time). Bytes are exposed only through `expose_secret`. Methods that derive keys from these
//! types live in the modules that own the derivation (`space`, `chunk`, `master`, `link`,
//! `invite`, `session`).

use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::CryptoError;

macro_rules! secret32 {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Zeroize, ZeroizeOnDrop)]
        pub struct $name(Zeroizing<[u8; 32]>);

        impl $name {
            /// Wraps 32 secret bytes.
            pub fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(Zeroizing::new(bytes))
            }

            /// Wraps 32 secret bytes from a slice (e.g. an unwrapped or stored secret).
            pub fn from_slice(bytes: &[u8]) -> Result<Self, CryptoError> {
                let arr: &[u8; 32] = bytes.try_into().map_err(|_| CryptoError::BadLength {
                    what: stringify!($name),
                    got: bytes.len(),
                })?;
                let mut out = Zeroizing::new([0u8; 32]);
                out.copy_from_slice(arr);
                Ok(Self(out))
            }

            /// 32 fresh random bytes (C-23).
            pub fn generate() -> Result<Self, CryptoError> {
                let mut out = Zeroizing::new([0u8; 32]);
                crate::rng::fill(out.as_mut())?;
                Ok(Self(out))
            }

            /// The secret bytes. Callers must not copy them into non-zeroizing storage.
            pub fn expose_secret(&self) -> &[u8; 32] {
                &self.0
            }

            /// Constant-time equality.
            pub fn ct_eq(&self, other: &Self) -> bool {
                bool::from(self.0.as_ref().ct_eq(other.0.as_ref()))
            }

            #[allow(dead_code)]
            pub(crate) fn from_zeroizing(z: Zeroizing<[u8; 32]>) -> Self {
                Self(z)
            }

            /// Copies the secret into a fresh `Zeroizing` buffer without an intermediate
            /// by-value stack copy (C-24).
            #[allow(dead_code)]
            pub(crate) fn zeroizing_copy(&self) -> Zeroizing<[u8; 32]> {
                let mut out = Zeroizing::new([0u8; 32]);
                out.copy_from_slice(self.0.as_ref());
                out
            }
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                write!(f, concat!(stringify!($name), "(<redacted>)"))
            }
        }
    };
}

secret32!(
    /// The 32-byte seed of a composite key pair; it is the private key (C-5.5).
    KeySeed
);
secret32!(
    /// An XChaCha20-Poly1305 key (C-8).
    AeadKey
);
secret32!(
    /// A BLAKE3 MAC key (`K_state`, `K_bound`, `K_inv`, ...).
    MacKey
);
secret32!(
    /// Space epoch key `SEK_e` (C-13.1).
    SpaceEpochKey
);
secret32!(
    /// Space tag key STK (C-13.2).
    SpaceTagKey
);
secret32!(
    /// Dedup key DK (C-13.3).
    DedupKey
);
secret32!(
    /// File key FK, fresh per object version (C-14.5).
    FileKey
);
secret32!(
    /// Chunk key `CK = KDF(DK, CHUNK_KEY, h)` (C-14.1).
    ChunkKey
);
secret32!(
    /// History-break bridge key `B_e` (C-13.1, C-13.4).
    BridgeKey
);
secret32!(
    /// `K_live`, the live KDF root (C-16, S-7).
    LiveRoot
);
secret32!(
    /// Session key `K_sess` (C-17.2).
    SessionKey
);
secret32!(
    /// Hybrid KEM shared secret (C-6.4). Only ever used as KDF input.
    KemSharedSecret
);
secret32!(
    /// Master key secret `M` (C-18).
    MasterKey
);
secret32!(
    /// Share-link secret `L` (C-19).
    LinkSecret
);
secret32!(
    /// Invitation secret `I` (C-20).
    InviteSecret
);
secret32!(
    /// Share-link bearer token (C-19).
    BearerToken
);

impl MacKey {
    /// `MAC(self, ctx, parts)` (C-2.2).
    pub fn mac(&self, ctx: &'static str, parts: &[&[u8]]) -> [u8; 32] {
        crate::hash::mac(self.expose_secret(), ctx, parts)
    }

    /// Streaming `MAC(self, ctx, ·)`.
    pub fn mac_hasher(&self, ctx: &'static str) -> crate::hash::MacHasher {
        crate::hash::MacHasher::new(self.expose_secret(), ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crypto.md C-24: redacted Debug, constant-time equality, no secret in output.
    #[test]
    fn redacted_and_ct_eq() {
        let a = FileKey::from_bytes([7u8; 32]);
        let b = FileKey::from_slice(&[7u8; 32]).unwrap();
        let c = FileKey::from_bytes([8u8; 32]);
        assert!(a.ct_eq(&b));
        assert!(!a.ct_eq(&c));
        let dbg = format!("{a:?}");
        assert_eq!(dbg, "FileKey(<redacted>)");
        assert!(!dbg.contains('7'));
        assert_eq!(
            FileKey::from_slice(&[0u8; 31]).unwrap_err(),
            CryptoError::BadLength {
                what: "FileKey",
                got: 31
            }
        );
    }

    /// crypto.md C-24: zeroize clears the bytes.
    #[test]
    fn zeroize_clears() {
        let mut k = KeySeed::from_bytes([0xAA; 32]);
        k.zeroize();
        assert_eq!(k.expose_secret(), &[0u8; 32]);
    }

    /// crypto.md C-23: generated secrets are random.
    #[test]
    fn generate_random() {
        let a = SpaceEpochKey::generate().unwrap();
        let b = SpaceEpochKey::generate().unwrap();
        assert!(!a.ct_eq(&b));
    }
}
