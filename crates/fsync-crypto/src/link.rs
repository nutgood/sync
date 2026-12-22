//! Share links (crypto.md C-19; spec 7.6, 14.2; API Conventions "Link").

use crate::kem::KemKeyPair;
use crate::secret::{BearerToken, KeySeed, LinkSecret};
use crate::sig::SigKeyPair;
use crate::{ctx, hash};

impl LinkSecret {
    /// The link member's KEM key: `KemKeyPair::from_seed(KDF(L, LINK_KEM_SEED, ""))`.
    pub fn kem_key_pair(&self) -> KemKeyPair {
        KemKeyPair::from_seed(&KeySeed::from_zeroizing(hash::kdf(
            self.expose_secret(),
            ctx::LINK_KEM_SEED,
            &[],
        )))
    }

    /// The link's signing key (write links): `SigKeyPair::from_seed(KDF(L, LINK_SIG_SEED, ""))`.
    pub fn sig_key_pair(&self) -> SigKeyPair {
        SigKeyPair::from_seed(&KeySeed::from_zeroizing(hash::kdf(
            self.expose_secret(),
            ctx::LINK_SIG_SEED,
            &[],
        )))
    }

    /// `bearer = KDF(L, LINK_BEARER, "")`, sent as `Authorization: FSync-Link
    /// <base64url_nopad(bearer)>`.
    pub fn bearer(&self) -> BearerToken {
        BearerToken::from_zeroizing(hash::kdf(self.expose_secret(), ctx::LINK_BEARER, &[]))
    }
}

/// `bearer_hash = H(LINK_BEARER_HASH, bearer)`, stored in the link's keyring entry.
pub fn bearer_hash(bearer: &[u8; 32]) -> [u8; 32] {
    hash::hash(ctx::LINK_BEARER_HASH, &[bearer])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crypto.md C-19: derivations are distinct and deterministic; bearer hash formula.
    #[test]
    fn link_derivations() {
        let l = LinkSecret::from_bytes([5; 32]);
        let kem = l.kem_key_pair();
        let sig = l.sig_key_pair();
        assert_eq!(kem.public_key(), l.kem_key_pair().public_key());
        assert!(kem.seed().ct_eq(&KeySeed::from_zeroizing(hash::kdf(
            &[5; 32],
            ctx::LINK_KEM_SEED,
            &[]
        ))));
        assert!(!kem.seed().ct_eq(sig.seed()));
        let b = l.bearer();
        assert!(!b.ct_eq(&BearerToken::from_bytes(*kem.seed().expose_secret())));
        let bh = bearer_hash(b.expose_secret());
        assert_eq!(
            bh,
            *blake3::hash(&[b"fsync link bearer hash v1".as_slice(), b.expose_secret()].concat())
                .as_bytes()
        );
        assert_ne!(bh, *b.expose_secret());
        let other = LinkSecret::from_bytes([6; 32]);
        assert_ne!(other.kem_key_pair().public_key(), kem.public_key());
    }
}
