//! Invitation secret (crypto.md C-20; spec 7.4 "Trust"; API `Acceptance.mac`).
//!
//! `K_inv` is wrapped to admins with [`kem_wrap`](crate::wrap::kem_wrap) and
//! [`KemWrapAd::InviteMacKeyToAdmin`](crate::wrap::KemWrapAd::InviteMacKeyToAdmin).
//! `Acceptance.sig` is `SigKeyPair::sign(ctx::ACCEPTANCE_SIG, &[proto signing input])`.

use crate::secret::{InviteSecret, MacKey};
use crate::{CryptoError, ctx, hash};

impl InviteSecret {
    /// `K_inv = KDF(I, INVITE_MAC_KEY, "")`.
    pub fn mac_key(&self) -> MacKey {
        MacKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::INVITE_MAC_KEY, &[]))
    }
}

/// `Acceptance.mac = MAC(K_inv, INVITE_ACCEPT_MAC, mac_input)`; `mac_input` is proto's
/// `Acceptance::mac_input()` = `cbor(acceptance \ {mac, sig})`.
pub fn acceptance_mac(key: &MacKey, mac_input: &[u8]) -> [u8; 32] {
    hash::mac(key.expose_secret(), ctx::INVITE_ACCEPT_MAC, &[mac_input])
}

/// Constant-time check of `Acceptance.mac`. An absent MAC is the caller's failure; any
/// length other than 32 or a mismatch is [`CryptoError::BadMac`] (C-20 completion rule).
pub fn verify_acceptance_mac(
    key: &MacKey,
    mac_input: &[u8],
    mac: &[u8],
) -> Result<(), CryptoError> {
    if hash::ct_eq(&acceptance_mac(key, mac_input), mac) {
        Ok(())
    } else {
        Err(CryptoError::BadMac)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kem::KemKeyPair;
    use crate::secret::KeySeed;
    use crate::wrap::{KemWrapAd, kem_unwrap, kem_wrap};

    /// crypto.md C-20 (spec 7.4): K_inv derivation, MAC and constant-time verify; only an
    /// admin who can unwrap K_inv verifies the MAC.
    #[test]
    fn invite_flow() {
        let i = InviteSecret::from_bytes([1; 32]);
        let k = i.mac_key();
        assert_eq!(
            k.expose_secret(),
            &*hash::kdf(&[1; 32], ctx::INVITE_MAC_KEY, &[])
        );
        let input = b"cbor(acceptance minus mac and sig)";
        let mac = acceptance_mac(&k, input);
        assert_eq!(
            mac,
            hash::mac(k.expose_secret(), ctx::INVITE_ACCEPT_MAC, &[input])
        );
        verify_acceptance_mac(&k, input, &mac).unwrap();
        assert_eq!(
            verify_acceptance_mac(&k, b"other", &mac),
            Err(CryptoError::BadMac)
        );
        assert_eq!(
            verify_acceptance_mac(&k, input, &[]),
            Err(CryptoError::BadMac)
        );
        assert_eq!(
            verify_acceptance_mac(&k, input, &mac[..31]),
            Err(CryptoError::BadMac)
        );
        let mut bad = mac;
        bad[0] ^= 1;
        assert_eq!(
            verify_acceptance_mac(&k, input, &bad),
            Err(CryptoError::BadMac)
        );
        // Wrap K_inv to an admin; the admin recovers the same key.
        let admin = KemKeyPair::from_seed(&KeySeed::from_bytes([2; 32]));
        let ad = KemWrapAd::InviteMacKeyToAdmin {
            space_id: [3; 16],
            invite_id: [4; 16],
            member: [5; 32],
            key_id: [6; 32],
            key_gen: 0,
        };
        let w = kem_wrap(admin.public_key(), k.expose_secret(), &ad).unwrap();
        let k2 = MacKey::from_zeroizing(kem_unwrap(&admin, &w, &ad).unwrap());
        verify_acceptance_mac(&k2, input, &mac).unwrap();
        // A different invite ID does not unwrap.
        let ad2 = KemWrapAd::InviteMacKeyToAdmin {
            space_id: [3; 16],
            invite_id: [9; 16],
            member: [5; 32],
            key_id: [6; 32],
            key_gen: 0,
        };
        assert_eq!(
            kem_unwrap(&admin, &w, &ad2).unwrap_err(),
            CryptoError::DecryptFailed
        );
    }
}
