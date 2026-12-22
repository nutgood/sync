//! Device key pairs and the derived `device_id` (crypto.md C-0.3, C-4.3, C-5.4, S-25).

use crate::kem::KemKeyPair;
use crate::secret::KeySeed;
use crate::sig::SigKeyPair;
use crate::{CryptoError, ctx, hash};

/// A device's `DKem` and `DSig` key pairs (spec 4.2). The single device-key type.
#[derive(Debug)]
pub struct DeviceKeys {
    /// `DKem`.
    pub kem: KemKeyPair,
    /// `DSig`.
    pub sig: SigKeyPair,
}

impl DeviceKeys {
    /// Fresh seeds; returns the derived `device_id` (encoding.md E-4), not a random one.
    pub fn generate() -> Result<([u8; 16], DeviceKeys), CryptoError> {
        let kem = KeySeed::generate()?;
        let sig = KeySeed::generate()?;
        let keys = DeviceKeys::from_seeds(&kem, &sig);
        Ok((keys.device_id(), keys))
    }

    /// Rebuilds the key pairs from stored seeds (C-5.5).
    pub fn from_seeds(kem: &KeySeed, sig: &KeySeed) -> DeviceKeys {
        DeviceKeys {
            kem: KemKeyPair::from_seed(kem),
            sig: SigKeyPair::from_seed(sig),
        }
    }

    /// `H(DEVICE_ID, u32le(len(dsig_public)) ‖ dsig_public ‖ dkem_public)[0..16]`
    /// (encoding.md E-4; the `u32le` is encoding.md's preimage, C-4.3).
    pub fn device_id(&self) -> [u8; 16] {
        device_id_of(
            self.sig.public_key().as_bytes(),
            self.kem.public_key().as_bytes(),
        )
    }
}

/// `device_id` from encoded public keys (same formula as [`DeviceKeys::device_id`]).
pub fn device_id_of(dsig_public: &[u8], dkem_public: &[u8]) -> [u8; 16] {
    // Public keys are at most a few KiB, so the length always fits in u32.
    let len = u32::try_from(dsig_public.len()).unwrap_or(u32::MAX);
    let h = hash::hash(
        ctx::DEVICE_ID,
        &[&len.to_le_bytes(), dsig_public, dkem_public],
    );
    let mut id = [0u8; 16];
    id.copy_from_slice(&h[..16]);
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crypto.md C-4.3 / encoding.md E-4: device_id is derived from the public keys, and
    /// generate() returns exactly that ID.
    #[test]
    fn derived_device_id() {
        let (id, keys) = DeviceKeys::generate().unwrap();
        assert_eq!(id, keys.device_id());
        let again = DeviceKeys::from_seeds(keys.kem.seed(), keys.sig.seed());
        assert_eq!(again.device_id(), id);
        let mut pre = Vec::new();
        pre.extend_from_slice(b"fsync device id v1");
        pre.extend_from_slice(&2050u32.to_le_bytes());
        pre.extend_from_slice(keys.sig.public_key().as_bytes());
        pre.extend_from_slice(keys.kem.public_key().as_bytes());
        assert_eq!(&blake3::hash(&pre).as_bytes()[..16], &id);
        let (id2, _) = DeviceKeys::generate().unwrap();
        assert_ne!(id, id2);
    }
}
