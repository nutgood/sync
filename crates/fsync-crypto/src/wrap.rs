//! Key wraps (crypto.md C-12; spec 4.1 "Key wrap to a KEM key", 4.3, 4.4).
//!
//! Every wrapped secret is 32 bytes. [`kem_wrap`] (1234 B) and [`sym_wrap`] (73 B) are the
//! only wrap constructions; their associated data is built only here from the typed
//! [`KemWrapAd`] / [`SymWrapAd`].

use zeroize::Zeroizing;

use crate::aead::{cipher, open_raw, seal_raw};
use crate::kem::{CIPHERTEXT_LEN, KemCiphertext, KemKeyPair, KemPublicKey};
use crate::secret::{AeadKey, KemSharedSecret};
use crate::suite::{SUITE_1, check_leading};
use crate::{CryptoError, ctx, hash};

/// `KemCiphertext (1186) ‖ aead_ct (32 + 16)` (C-4.1).
pub const KEM_WRAP_LEN: usize = CIPHERTEXT_LEN + 32 + 16;
/// `0x01 ‖ nonce (24) ‖ aead_ct (32 + 16)` (C-4.1).
pub const SYM_WRAP_LEN: usize = 1 + 24 + 32 + 16;

/// KEM-wrap associated-data variants (C-12.2). Integers are big-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KemWrapAd {
    /// `0x01`: `SEK_e` to a member's account key.
    EpochKeyToMember {
        /// Space.
        space_id: [u8; 16],
        /// Epoch `e`.
        epoch: u32,
        /// Member ID.
        member: [u8; 32],
        /// Stable account key ID.
        key_id: [u8; 32],
        /// Account key generation.
        key_gen: u32,
    },
    /// `0x02`: `SEK_e` to a share-link member.
    EpochKeyToLink {
        /// Space.
        space_id: [u8; 16],
        /// Epoch `e`.
        epoch: u32,
        /// Link member ID.
        link_id: [u8; 32],
    },
    /// `0x03`: `SEK_e` to the parent space's mount key.
    EpochKeyToParentMount {
        /// Child space.
        space_id: [u8; 16],
        /// Child epoch.
        epoch: u32,
        /// Parent space.
        parent_space_id: [u8; 16],
        /// Parent mount key ID.
        mount_key_id: [u8; 32],
    },
    /// `0x04`: bridge key of break epoch `e` to a member.
    BridgeKeyToMember {
        /// Space.
        space_id: [u8; 16],
        /// Break epoch.
        epoch: u32,
        /// Member ID.
        member: [u8; 32],
        /// Stable account key ID.
        key_id: [u8; 32],
        /// Account key generation.
        key_gen: u32,
    },
    /// `0x05`: bridge key to a link.
    BridgeKeyToLink {
        /// Space.
        space_id: [u8; 16],
        /// Break epoch.
        epoch: u32,
        /// Link member ID.
        link_id: [u8; 32],
    },
    /// `0x06`: bridge key to the parent's pre-break mount key (C-13.4).
    BridgeKeyToParentMount {
        /// Child space.
        space_id: [u8; 16],
        /// Break epoch.
        epoch: u32,
        /// Parent space.
        parent_space_id: [u8; 16],
        /// Parent mount key ID current before the break.
        mount_key_id: [u8; 32],
    },
    /// `0x07`: account-key seed to a device.
    AccountKeyToDevice {
        /// Account.
        account_id: [u8; 32],
        /// Stable account key ID.
        key_id: [u8; 32],
        /// Generation of the wrapped key.
        generation: u32,
        /// Recipient device.
        device_id: [u8; 16],
    },
    /// `0x08`: recoverable account-key seed to the primary key.
    AccountKeyToPrimary {
        /// Account.
        account_id: [u8; 32],
        /// Stable account key ID.
        key_id: [u8; 32],
        /// Generation of the wrapped key.
        generation: u32,
        /// Generation of the primary key the wrap is made to.
        primary_generation: u32,
    },
    /// `0x09`: `K_inv` to an admin's account key (C-20).
    InviteMacKeyToAdmin {
        /// Space.
        space_id: [u8; 16],
        /// Invitation.
        invite_id: [u8; 16],
        /// Admin member ID.
        member: [u8; 32],
        /// Admin's account key ID.
        key_id: [u8; 32],
        /// Admin's account key generation.
        key_gen: u32,
    },
    /// `0x0A`: primary account-key seed to the master KEM key (C-18.4).
    AccountKeyToMaster {
        /// Account.
        account_id: [u8; 32],
        /// Stable key ID of the primary key.
        key_id: [u8; 32],
        /// Generation of the wrapped primary key.
        generation: u32,
    },
    /// 0x0B owner recovery of one shared descriptor key.
    ReferenceRecovery {
        /// Digest of the canonical purpose-specific binding.
        binding: [u8; 32],
    },
    /// 0x0C owner recovery of one distribution key.
    ReferenceGenerationRecovery {
        /// Digest of the canonical purpose-specific binding.
        binding: [u8; 32],
    },
    /// 0x0D current-only descriptor key to an approved audience.
    ReferenceCurrent {
        /// Digest of the canonical purpose-specific binding.
        binding: [u8; 32],
    },
    /// 0x0E distribution key to an approved audience.
    ReferenceGeneration {
        /// Digest of the canonical purpose-specific binding.
        binding: [u8; 32],
    },
    /// 0x0F, one native import's audience key for an enrolled device.
    ServerShareToDevice {
        /// Native plaintext root.
        space_id: [u8; 16],
        /// Unique key named by this owner grant.
        key_id: [u8; 32],
        /// Recipient's personal account.
        account_id: [u8; 32],
        /// Enrolled recipient device.
        device_id: [u8; 16],
    },
}

impl KemWrapAd {
    /// The purpose byte (C-12.2).
    pub fn purpose(&self) -> u8 {
        match self {
            KemWrapAd::EpochKeyToMember { .. } => 0x01,
            KemWrapAd::EpochKeyToLink { .. } => 0x02,
            KemWrapAd::EpochKeyToParentMount { .. } => 0x03,
            KemWrapAd::BridgeKeyToMember { .. } => 0x04,
            KemWrapAd::BridgeKeyToLink { .. } => 0x05,
            KemWrapAd::BridgeKeyToParentMount { .. } => 0x06,
            KemWrapAd::AccountKeyToDevice { .. } => 0x07,
            KemWrapAd::AccountKeyToPrimary { .. } => 0x08,
            KemWrapAd::InviteMacKeyToAdmin { .. } => 0x09,
            KemWrapAd::AccountKeyToMaster { .. } => 0x0A,
            KemWrapAd::ReferenceRecovery { .. } => 0x0B,
            KemWrapAd::ReferenceGenerationRecovery { .. } => 0x0C,
            KemWrapAd::ReferenceCurrent { .. } => 0x0D,
            KemWrapAd::ReferenceGeneration { .. } => 0x0E,
            KemWrapAd::ServerShareToDevice { .. } => 0x0F,
        }
    }

    fn fields(&self, out: &mut Vec<u8>) {
        match *self {
            KemWrapAd::ServerShareToDevice {
                space_id,
                key_id,
                account_id,
                device_id,
            } => {
                out.extend_from_slice(&space_id);
                out.extend_from_slice(&key_id);
                out.extend_from_slice(&account_id);
                out.extend_from_slice(&device_id);
            }
            KemWrapAd::ReferenceRecovery { binding }
            | KemWrapAd::ReferenceGenerationRecovery { binding }
            | KemWrapAd::ReferenceCurrent { binding }
            | KemWrapAd::ReferenceGeneration { binding } => out.extend_from_slice(&binding),
            KemWrapAd::EpochKeyToMember {
                space_id,
                epoch,
                member,
                key_id,
                key_gen,
            }
            | KemWrapAd::BridgeKeyToMember {
                space_id,
                epoch,
                member,
                key_id,
                key_gen,
            } => {
                out.extend_from_slice(&space_id);
                out.extend_from_slice(&epoch.to_be_bytes());
                out.extend_from_slice(&member);
                out.extend_from_slice(&key_id);
                out.extend_from_slice(&key_gen.to_be_bytes());
            }
            KemWrapAd::EpochKeyToLink {
                space_id,
                epoch,
                link_id,
            }
            | KemWrapAd::BridgeKeyToLink {
                space_id,
                epoch,
                link_id,
            } => {
                out.extend_from_slice(&space_id);
                out.extend_from_slice(&epoch.to_be_bytes());
                out.extend_from_slice(&link_id);
            }
            KemWrapAd::EpochKeyToParentMount {
                space_id,
                epoch,
                parent_space_id,
                mount_key_id,
            }
            | KemWrapAd::BridgeKeyToParentMount {
                space_id,
                epoch,
                parent_space_id,
                mount_key_id,
            } => {
                out.extend_from_slice(&space_id);
                out.extend_from_slice(&epoch.to_be_bytes());
                out.extend_from_slice(&parent_space_id);
                out.extend_from_slice(&mount_key_id);
            }
            KemWrapAd::AccountKeyToDevice {
                account_id,
                key_id,
                generation,
                device_id,
            } => {
                out.extend_from_slice(&account_id);
                out.extend_from_slice(&key_id);
                out.extend_from_slice(&generation.to_be_bytes());
                out.extend_from_slice(&device_id);
            }
            KemWrapAd::AccountKeyToPrimary {
                account_id,
                key_id,
                generation,
                primary_generation,
            } => {
                out.extend_from_slice(&account_id);
                out.extend_from_slice(&key_id);
                out.extend_from_slice(&generation.to_be_bytes());
                out.extend_from_slice(&primary_generation.to_be_bytes());
            }
            KemWrapAd::InviteMacKeyToAdmin {
                space_id,
                invite_id,
                member,
                key_id,
                key_gen,
            } => {
                out.extend_from_slice(&space_id);
                out.extend_from_slice(&invite_id);
                out.extend_from_slice(&member);
                out.extend_from_slice(&key_id);
                out.extend_from_slice(&key_gen.to_be_bytes());
            }
            KemWrapAd::AccountKeyToMaster {
                account_id,
                key_id,
                generation,
            } => {
                out.extend_from_slice(&account_id);
                out.extend_from_slice(&key_id);
                out.extend_from_slice(&generation.to_be_bytes());
            }
        }
    }

    /// `KEM_WRAP_AD ‖ u8 suite ‖ u8 purpose ‖ recipient_fp (32) ‖ fields` (C-12.2), with
    /// `recipient_fp = kem_fingerprint(recipient)`.
    pub fn to_bytes(&self, recipient: &KemPublicKey) -> Vec<u8> {
        let mut out = Vec::with_capacity(ctx::KEM_WRAP_AD.len() + 2 + 32 + 120);
        out.extend_from_slice(ctx::KEM_WRAP_AD.as_bytes());
        out.push(recipient.as_bytes()[0]);
        out.push(self.purpose());
        out.extend_from_slice(&recipient.fingerprint());
        self.fields(&mut out);
        out
    }
}

/// Symmetric-wrap associated-data variants (C-12.3). Integers are big-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SymWrapAd {
    /// `0x11`: FK under `K_fk(node)` of epoch `e`.
    FileKey {
        /// Space.
        space_id: [u8; 16],
        /// Epoch of `K_fk`.
        epoch: u32,
        /// Version ID (`manifest_id` for a snapshot).
        version_id: [u8; 32],
    },
    /// `0x12`: STK under `K_meta`.
    MetaStk {
        /// Space.
        space_id: [u8; 16],
        /// Epoch.
        epoch: u32,
    },
    /// `0x13`: DK under `K_meta`.
    MetaDk {
        /// Space.
        space_id: [u8; 16],
        /// Epoch.
        epoch: u32,
    },
    /// `0x14`: mount key seed under `K_meta`.
    MetaMountSeed {
        /// Space.
        space_id: [u8; 16],
        /// Epoch.
        epoch: u32,
    },
    /// `0x15`: `SEK_{e-1}` under `K_hist(SEK_e)`.
    History {
        /// Space.
        space_id: [u8; 16],
        /// Epoch `e`.
        epoch: u32,
    },
    /// `0x16`: `SEK_{e-1}` under the bridge key `B_e`.
    Bridge {
        /// Space.
        space_id: [u8; 16],
        /// Break epoch `e`.
        epoch: u32,
    },
    /// 0x17 dedicated audience seed under its epoch key.
    ReferenceAudience {
        /// Digest of the canonical purpose-specific binding.
        binding: [u8; 32],
    },
    /// 0x18 one descriptor key under an object distribution key.
    ReferenceRevision {
        /// Digest of the canonical purpose-specific binding.
        binding: [u8; 32],
    },
}

impl SymWrapAd {
    /// The purpose byte (C-12.3).
    pub fn purpose(&self) -> u8 {
        match self {
            SymWrapAd::FileKey { .. } => 0x11,
            SymWrapAd::MetaStk { .. } => 0x12,
            SymWrapAd::MetaDk { .. } => 0x13,
            SymWrapAd::MetaMountSeed { .. } => 0x14,
            SymWrapAd::History { .. } => 0x15,
            SymWrapAd::Bridge { .. } => 0x16,
            SymWrapAd::ReferenceAudience { .. } => 0x17,
            SymWrapAd::ReferenceRevision { .. } => 0x18,
        }
    }

    /// `SYM_WRAP_AD ‖ u8 suite ‖ u8 purpose ‖ fields` (C-12.3).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ctx::SYM_WRAP_AD.len() + 2 + 52);
        out.extend_from_slice(ctx::SYM_WRAP_AD.as_bytes());
        out.push(SUITE_1.id());
        out.push(self.purpose());
        match *self {
            SymWrapAd::ReferenceAudience { binding } | SymWrapAd::ReferenceRevision { binding } => {
                out.extend_from_slice(&binding)
            }
            SymWrapAd::FileKey {
                space_id,
                epoch,
                version_id,
            } => {
                out.extend_from_slice(&space_id);
                out.extend_from_slice(&epoch.to_be_bytes());
                out.extend_from_slice(&version_id);
            }
            SymWrapAd::MetaStk { space_id, epoch }
            | SymWrapAd::MetaDk { space_id, epoch }
            | SymWrapAd::MetaMountSeed { space_id, epoch }
            | SymWrapAd::History { space_id, epoch }
            | SymWrapAd::Bridge { space_id, epoch } => {
                out.extend_from_slice(&space_id);
                out.extend_from_slice(&epoch.to_be_bytes());
            }
        }
        out
    }
}

/// `okm = KDF_56(ss, KEM_WRAP_KEY, "")`: `Kw = okm[0..32]`, `Nw = okm[32..56]` (C-12.1).
fn wrap_key(ss: &KemSharedSecret) -> (Zeroizing<[u8; 32]>, [u8; 24]) {
    let mut okm = Zeroizing::new([0u8; 56]);
    hash::kdf_xof(ss.expose_secret(), ctx::KEM_WRAP_KEY, &[], okm.as_mut());
    let mut kw = Zeroizing::new([0u8; 32]);
    kw.copy_from_slice(&okm[..32]);
    let mut nw = [0u8; 24];
    nw.copy_from_slice(&okm[32..]);
    (kw, nw)
}

/// KEM wrap of a 32-byte secret to `to` (C-12.1). 1234 bytes.
pub fn kem_wrap(
    to: &KemPublicKey,
    secret: &[u8; 32],
    ad: &KemWrapAd,
) -> Result<Vec<u8>, CryptoError> {
    let (kct, ss) = to.encapsulate()?;
    Ok(finish_kem_wrap(to, &kct, &ss, secret, ad))
}

/// Derandomized KEM wrap for test vectors (`(m, e)` as in C-6.2).
#[cfg(any(test, feature = "test-vectors"))]
pub fn kem_wrap_derand(
    to: &KemPublicKey,
    secret: &[u8; 32],
    ad: &KemWrapAd,
    m: &[u8; 32],
    e: &[u8; 32],
) -> Vec<u8> {
    let (kct, ss) = to.encaps_inner(m, e);
    finish_kem_wrap(to, &kct, &ss, secret, ad)
}

fn finish_kem_wrap(
    to: &KemPublicKey,
    kct: &KemCiphertext,
    ss: &KemSharedSecret,
    secret: &[u8; 32],
    ad: &KemWrapAd,
) -> Vec<u8> {
    let (kw, nw) = wrap_key(ss);
    let mut out = Vec::with_capacity(KEM_WRAP_LEN);
    out.extend_from_slice(kct.as_bytes());
    out.extend_from_slice(&seal_raw(&cipher(&kw), &nw, &ad.to_bytes(to), secret));
    out
}

/// Opens a KEM wrap with the recipient's key pair and the same AD (C-12.1). A ciphertext
/// that does not parse is [`CryptoError::InvalidCiphertext`]; a wrong key, AD or tampered
/// wrap is [`CryptoError::DecryptFailed`].
pub fn kem_unwrap(
    kp: &KemKeyPair,
    wrap: &[u8],
    ad: &KemWrapAd,
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    check_leading("KemWrap", wrap)?;
    if wrap.len() != KEM_WRAP_LEN {
        return Err(CryptoError::BadLength {
            what: "KemWrap",
            got: wrap.len(),
        });
    }
    let kct = KemCiphertext::from_bytes(&wrap[..CIPHERTEXT_LEN])?;
    let ss = kp.decapsulate(&kct)?;
    let (kw, nw) = wrap_key(&ss);
    let pt = Zeroizing::new(open_raw(
        &cipher(&kw),
        &nw,
        &ad.to_bytes(kp.public_key()),
        &wrap[CIPHERTEXT_LEN..],
    )?);
    to_secret32(&pt)
}

/// Symmetric wrap: `0x01 ‖ N ‖ Seal(K, N, AD, secret)`, `N` random (C-12.3). 73 bytes.
pub fn sym_wrap(
    key: &AeadKey,
    secret: &[u8; 32],
    ad: &SymWrapAd,
) -> Result<[u8; SYM_WRAP_LEN], CryptoError> {
    let nonce = crate::rng::random24()?;
    Ok(sym_wrap_inner(key, secret, ad, &nonce))
}

/// Symmetric wrap with a caller-chosen nonce, for test vectors only (C-26).
#[cfg(any(test, feature = "test-vectors"))]
pub fn sym_wrap_with_nonce(
    key: &AeadKey,
    secret: &[u8; 32],
    ad: &SymWrapAd,
    nonce: &[u8; 24],
) -> [u8; SYM_WRAP_LEN] {
    sym_wrap_inner(key, secret, ad, nonce)
}

fn sym_wrap_inner(
    key: &AeadKey,
    secret: &[u8; 32],
    ad: &SymWrapAd,
    nonce: &[u8; 24],
) -> [u8; SYM_WRAP_LEN] {
    let ct = seal_raw(&cipher(key.expose_secret()), nonce, &ad.to_bytes(), secret);
    let mut out = [0u8; SYM_WRAP_LEN];
    out[0] = SUITE_1.id();
    out[1..25].copy_from_slice(nonce);
    out[25..].copy_from_slice(&ct);
    out
}

/// Opens a 73-byte symmetric wrap (C-12.3).
pub fn sym_unwrap(
    key: &AeadKey,
    wrap: &[u8],
    ad: &SymWrapAd,
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    check_leading("SymWrap", wrap)?;
    if wrap.len() != SYM_WRAP_LEN {
        return Err(CryptoError::BadLength {
            what: "SymWrap",
            got: wrap.len(),
        });
    }
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&wrap[1..25]);
    let pt = Zeroizing::new(open_raw(
        &cipher(key.expose_secret()),
        &nonce,
        &ad.to_bytes(),
        &wrap[25..],
    )?);
    to_secret32(&pt)
}

fn to_secret32(pt: &[u8]) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    if pt.len() != 32 {
        return Err(CryptoError::DecryptFailed);
    }
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(pt);
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::secret::KeySeed;

    pub(crate) fn all_kem_ads() -> Vec<KemWrapAd> {
        let s = [0x11; 16];
        let m = [0x22; 32];
        let k = [0x33; 32];
        vec![
            KemWrapAd::EpochKeyToMember {
                space_id: s,
                epoch: 5,
                member: m,
                key_id: k,
                key_gen: 2,
            },
            KemWrapAd::EpochKeyToLink {
                space_id: s,
                epoch: 5,
                link_id: m,
            },
            KemWrapAd::EpochKeyToParentMount {
                space_id: s,
                epoch: 5,
                parent_space_id: [0x44; 16],
                mount_key_id: k,
            },
            KemWrapAd::BridgeKeyToMember {
                space_id: s,
                epoch: 5,
                member: m,
                key_id: k,
                key_gen: 2,
            },
            KemWrapAd::BridgeKeyToLink {
                space_id: s,
                epoch: 5,
                link_id: m,
            },
            KemWrapAd::BridgeKeyToParentMount {
                space_id: s,
                epoch: 5,
                parent_space_id: [0x44; 16],
                mount_key_id: k,
            },
            KemWrapAd::AccountKeyToDevice {
                account_id: m,
                key_id: k,
                generation: 3,
                device_id: [0x55; 16],
            },
            KemWrapAd::AccountKeyToPrimary {
                account_id: m,
                key_id: k,
                generation: 3,
                primary_generation: 4,
            },
            KemWrapAd::InviteMacKeyToAdmin {
                space_id: s,
                invite_id: [0x66; 16],
                member: m,
                key_id: k,
                key_gen: 2,
            },
            KemWrapAd::AccountKeyToMaster {
                account_id: m,
                key_id: k,
                generation: 3,
            },
            KemWrapAd::ReferenceRecovery {
                binding: [0x59; 32],
            },
            KemWrapAd::ReferenceGenerationRecovery {
                binding: [0x59; 32],
            },
            KemWrapAd::ReferenceCurrent {
                binding: [0x59; 32],
            },
            KemWrapAd::ReferenceGeneration {
                binding: [0x59; 32],
            },
            KemWrapAd::ServerShareToDevice {
                space_id: s,
                key_id: k,
                account_id: m,
                device_id: [0x55; 16],
            },
        ]
    }

    pub(crate) fn all_sym_ads() -> Vec<SymWrapAd> {
        let s = [0x11; 16];
        vec![
            SymWrapAd::FileKey {
                space_id: s,
                epoch: 7,
                version_id: [0x77; 32],
            },
            SymWrapAd::MetaStk {
                space_id: s,
                epoch: 7,
            },
            SymWrapAd::MetaDk {
                space_id: s,
                epoch: 7,
            },
            SymWrapAd::MetaMountSeed {
                space_id: s,
                epoch: 7,
            },
            SymWrapAd::History {
                space_id: s,
                epoch: 7,
            },
            SymWrapAd::Bridge {
                space_id: s,
                epoch: 7,
            },
            SymWrapAd::ReferenceAudience {
                binding: [0x59; 32],
            },
            SymWrapAd::ReferenceRevision {
                binding: [0x59; 32],
            },
        ]
    }

    /// crypto.md C-12.2: exact AD layouts and purpose bytes (spec 4.1: AD binds space, epoch
    /// and recipient).
    #[test]
    fn kem_ad_layout() {
        let kp = KemKeyPair::from_seed(&KeySeed::from_bytes([1; 32]));
        let fp = kp.public_key().fingerprint();
        let ads = all_kem_ads();
        let field_lens = [88, 52, 68, 88, 52, 68, 84, 72, 100, 68, 32, 32, 32, 32, 96];
        for (i, ad) in ads.iter().enumerate() {
            let b = ad.to_bytes(kp.public_key());
            assert_eq!(ad.purpose(), i as u8 + 1);
            assert!(b.starts_with(b"fsync kem wrap v1"));
            let r = &b[ctx::KEM_WRAP_AD.len()..];
            assert_eq!(r[0], 1);
            assert_eq!(r[1], i as u8 + 1);
            assert_eq!(&r[2..34], &fp);
            assert_eq!(r.len() - 34, field_lens[i], "fields of {ad:?}");
        }
        // Explicit byte check of 0x01.
        let b = ads[0].to_bytes(kp.public_key());
        let f = &b[ctx::KEM_WRAP_AD.len() + 34..];
        assert_eq!(&f[..16], &[0x11; 16]);
        assert_eq!(&f[16..20], &5u32.to_be_bytes());
        assert_eq!(&f[20..52], &[0x22; 32]);
        assert_eq!(&f[52..84], &[0x33; 32]);
        assert_eq!(&f[84..88], &2u32.to_be_bytes());
        // 0x0F: swapping the two same-width IDs must fail this check.
        let b = ads[14].to_bytes(kp.public_key());
        let f = &b[ctx::KEM_WRAP_AD.len() + 34..];
        assert_eq!(&f[..16], &[0x11; 16]);
        assert_eq!(&f[16..48], &[0x33; 32]);
        assert_eq!(&f[48..80], &[0x22; 32]);
        assert_eq!(&f[80..], &[0x55; 16]);
    }

    /// crypto.md C-12.3: exact AD layouts.
    #[test]
    fn sym_ad_layout() {
        for (i, ad) in all_sym_ads().iter().enumerate() {
            let b = ad.to_bytes();
            assert!(b.starts_with(b"fsync sym wrap v1"));
            let r = &b[ctx::SYM_WRAP_AD.len()..];
            assert_eq!(r[0], 1);
            assert_eq!(r[1], 0x11 + i as u8);
            if i >= 6 {
                assert_eq!(&r[2..], &[0x59; 32]);
                continue;
            }
            assert_eq!(&r[2..18], &[0x11; 16]);
            assert_eq!(&r[18..22], &7u32.to_be_bytes());
            assert_eq!(r.len(), if i == 0 { 54 } else { 22 });
        }
    }

    /// crypto.md C-12.1: round trip for every purpose; wrong AD, wrong recipient, tampering,
    /// bad suite and bad length fail.
    #[test]
    fn kem_wrap_round_trip_and_rejects() {
        let kp = KemKeyPair::from_seed(&KeySeed::from_bytes([2; 32]));
        let other = KemKeyPair::from_seed(&KeySeed::from_bytes([3; 32]));
        let ads = all_kem_ads();
        let secret = [0x5a; 32];
        for (i, ad) in ads.iter().enumerate() {
            let w = kem_wrap(kp.public_key(), &secret, ad).unwrap();
            assert_eq!(w.len(), KEM_WRAP_LEN);
            assert_eq!(*kem_unwrap(&kp, &w, ad).unwrap(), secret);
            // another purpose with the same fields does not open
            let wrong = &ads[(i + 1) % ads.len()];
            assert_eq!(kem_unwrap(&kp, &w, wrong), Err(CryptoError::DecryptFailed));
            assert_eq!(kem_unwrap(&other, &w, ad), Err(CryptoError::DecryptFailed));
        }
        let ad = ads[0];
        let w = kem_wrap_derand(kp.public_key(), &secret, &ad, &[1; 32], &[2; 32]);
        assert_eq!(
            w,
            kem_wrap_derand(kp.public_key(), &secret, &ad, &[1; 32], &[2; 32])
        );
        // change one AD field: epoch
        let KemWrapAd::EpochKeyToMember {
            space_id,
            member,
            key_id,
            key_gen,
            ..
        } = ad
        else {
            unreachable!()
        };
        let ad2 = KemWrapAd::EpochKeyToMember {
            space_id,
            epoch: 6,
            member,
            key_id,
            key_gen,
        };
        assert_eq!(kem_unwrap(&kp, &w, &ad2), Err(CryptoError::DecryptFailed));
        // tamper AEAD part and ML-KEM part
        let mut t = w.clone();
        t[KEM_WRAP_LEN - 1] ^= 1;
        assert_eq!(kem_unwrap(&kp, &t, &ad), Err(CryptoError::DecryptFailed));
        let mut t = w.clone();
        t[100] ^= 1;
        assert_eq!(kem_unwrap(&kp, &t, &ad), Err(CryptoError::DecryptFailed));
        let mut t = w.clone();
        t[1185] ^= 1;
        assert_eq!(
            kem_unwrap(&kp, &t, &ad),
            Err(CryptoError::InvalidCiphertext)
        );
        let mut t = w.clone();
        t[0] = 9;
        assert_eq!(
            kem_unwrap(&kp, &t, &ad),
            Err(CryptoError::UnsupportedSuite(9))
        );
        assert!(matches!(
            kem_unwrap(&kp, &w[..KEM_WRAP_LEN - 1], &ad),
            Err(CryptoError::BadLength { .. })
        ));
        assert!(matches!(
            kem_unwrap(&kp, &[], &ad),
            Err(CryptoError::BadLength { .. })
        ));
    }

    /// crypto.md C-12.3: round trip per purpose, random nonce, rejects.
    #[test]
    fn sym_wrap_round_trip_and_rejects() {
        let k = AeadKey::from_bytes([4; 32]);
        let secret = [0xa5; 32];
        let ads = all_sym_ads();
        for (i, ad) in ads.iter().enumerate() {
            let w = sym_wrap(&k, &secret, ad).unwrap();
            assert_eq!(w.len(), 73);
            assert_eq!(w[0], 1);
            assert_eq!(*sym_unwrap(&k, &w, ad).unwrap(), secret);
            let w2 = sym_wrap(&k, &secret, ad).unwrap();
            assert_ne!(w[1..25], w2[1..25]);
            let wrong = &ads[(i + 1) % ads.len()];
            assert_eq!(sym_unwrap(&k, &w, wrong), Err(CryptoError::DecryptFailed));
            assert_eq!(
                sym_unwrap(&AeadKey::from_bytes([5; 32]), &w, ad),
                Err(CryptoError::DecryptFailed)
            );
        }
        let ad = ads[0];
        let w = sym_wrap_with_nonce(&k, &secret, &ad, &[9; 24]);
        for i in 1..73 {
            let mut t = w;
            t[i] ^= 1;
            assert_eq!(sym_unwrap(&k, &t, &ad), Err(CryptoError::DecryptFailed));
        }
        let mut t = w;
        t[0] = 0;
        assert_eq!(
            sym_unwrap(&k, &t, &ad),
            Err(CryptoError::UnsupportedSuite(0))
        );
        assert!(matches!(
            sym_unwrap(&k, &w[..72], &ad),
            Err(CryptoError::BadLength { .. })
        ));
        let ad_other_version = SymWrapAd::FileKey {
            space_id: [0x11; 16],
            epoch: 7,
            version_id: [0x78; 32],
        };
        assert_eq!(
            sym_unwrap(&k, &w, &ad_other_version),
            Err(CryptoError::DecryptFailed)
        );
    }
}
