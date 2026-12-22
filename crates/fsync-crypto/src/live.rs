//! Live messages (crypto.md C-16; spec 6.6; encoding.md E-12.1).
//!
//! ```text
//! K_live_enc      = KDF(K_live, LIVE_ENC_KEY, "")
//! K_live_mac(dev) = KDF(K_live, LIVE_MAC_KEY, device_id)
//! hdr             = space_id(16) ‖ u32_be(epoch) ‖ device_id(16) ‖ u64_be(counter)
//! ct              = nonce(24) ‖ Seal(K_live_enc, nonce, LIVE_AD ‖ hdr, padded)
//! mac             = MAC(K_live_mac(device_id), LIVE_MAC, hdr ‖ u64_be(seq) ‖ head(32) ‖ ct)
//! ```
//! Padding is proto's (C-11). Receivers verify `mac` before decrypting and drop a message
//! whose `counter` is not above the last seen for `(space_id, device_id)`;
//! [`ReplayGuard`] implements that rule.

use std::collections::BTreeMap;

use zeroize::Zeroizing;

use crate::aead::{cipher, open_raw, seal_raw};
use crate::secret::LiveRoot;
use crate::{CryptoError, ctx, hash};

/// Length of the encoded header.
pub const HEADER_LEN: usize = 16 + 4 + 16 + 8;

/// The fields bound into a live message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LiveHeader {
    /// Space.
    pub space_id: [u8; 16],
    /// Newest epoch the sender holds.
    pub epoch: u32,
    /// Sending device.
    pub device_id: [u8; 16],
    /// Per-`(space_id, device_id)` counter, starting at 1.
    pub counter: u64,
}

impl LiveHeader {
    /// `space_id ‖ u32_be(epoch) ‖ device_id ‖ u64_be(counter)`.
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[..16].copy_from_slice(&self.space_id);
        b[16..20].copy_from_slice(&self.epoch.to_be_bytes());
        b[20..36].copy_from_slice(&self.device_id);
        b[36..].copy_from_slice(&self.counter.to_be_bytes());
        b
    }
}

fn enc_key(root: &LiveRoot) -> Zeroizing<[u8; 32]> {
    hash::kdf(root.expose_secret(), ctx::LIVE_ENC_KEY, &[])
}

fn mac_key(root: &LiveRoot, device_id: &[u8; 16]) -> Zeroizing<[u8; 32]> {
    hash::kdf(root.expose_secret(), ctx::LIVE_MAC_KEY, &[device_id])
}

fn aead_ad(h: &LiveHeader) -> Vec<u8> {
    [ctx::LIVE_AD.as_bytes(), &h.to_bytes()].concat()
}

/// Encrypts already padded plaintext; returns `nonce ‖ ciphertext ‖ tag` (`Live.ct`).
pub fn seal(root: &LiveRoot, h: &LiveHeader, padded: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let nonce = crate::rng::random24()?;
    Ok(seal_with_nonce_inner(root, h, padded, &nonce))
}

/// [`seal`] with a caller-chosen nonce, for test vectors only.
#[cfg(any(test, feature = "test-vectors"))]
pub fn seal_with_nonce(
    root: &LiveRoot,
    h: &LiveHeader,
    padded: &[u8],
    nonce: &[u8; 24],
) -> Vec<u8> {
    seal_with_nonce_inner(root, h, padded, nonce)
}

fn seal_with_nonce_inner(
    root: &LiveRoot,
    h: &LiveHeader,
    padded: &[u8],
    nonce: &[u8; 24],
) -> Vec<u8> {
    let k = enc_key(root);
    let mut out = Vec::with_capacity(24 + padded.len() + 16);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&seal_raw(&cipher(&k), nonce, &aead_ad(h), padded));
    out
}

/// Decrypts `Live.ct`; the result is still padded (proto strips it).
pub fn open(root: &LiveRoot, h: &LiveHeader, ct: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if ct.len() < 24 + 16 {
        return Err(CryptoError::DecryptFailed);
    }
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&ct[..24]);
    let k = enc_key(root);
    open_raw(&cipher(&k), &nonce, &aead_ad(h), &ct[24..])
}

/// `Live.mac` (C-16).
pub fn mac(root: &LiveRoot, h: &LiveHeader, seq: u64, head: &[u8; 32], ct: &[u8]) -> [u8; 32] {
    let k = mac_key(root, &h.device_id);
    hash::mac(
        &k,
        ctx::LIVE_MAC,
        &[&h.to_bytes(), &seq.to_be_bytes(), head, ct],
    )
}

/// Verifies `Live.mac` in constant time; a mismatch is [`CryptoError::BadMac`].
pub fn verify_mac(
    root: &LiveRoot,
    h: &LiveHeader,
    seq: u64,
    head: &[u8; 32],
    ct: &[u8],
    mac_value: &[u8; 32],
) -> Result<(), CryptoError> {
    if hash::ct_eq(&mac(root, h, seq, head, ct), mac_value) {
        Ok(())
    } else {
        Err(CryptoError::BadMac)
    }
}

/// Receiver-side replay rule of C-16: accept a message only if its `counter` is greater than
/// the last accepted one for its `(space_id, device_id)`. Call [`check`](Self::check) after
/// the MAC verified; it records the counter on success.
///
/// Spec 6.6 / C-16: any space member can compute any device's live MAC key, so a MAC-valid
/// header proves only membership. Callers must therefore:
/// - call `check` only for a `device_id` in the space's current device set (otherwise a member
///   can mint arbitrary device ids to grow the table); the table is additionally capped at
///   [`capacity`](Self::capacity) pairs and refuses (fails closed on) new pairs beyond it;
/// - expect that a malicious member can send `counter = u64::MAX` under another device's id,
///   which silences that device's live messages at this receiver. Live messages are advisory
///   (state converges through batches), so the client recovers with [`reset`](Self::reset)
///   (e.g. when that device's `device_seq` advances in a committed batch) or
///   [`forget_space`](Self::forget_space) (e.g. on epoch change or leaving the space).
#[derive(Clone, Debug)]
pub struct ReplayGuard {
    last: BTreeMap<([u8; 16], [u8; 16]), u64>,
    capacity: usize,
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }
}

impl ReplayGuard {
    /// Default maximum number of tracked `(space_id, device_id)` pairs.
    pub const DEFAULT_CAPACITY: usize = 65_536;

    /// An empty guard with [`DEFAULT_CAPACITY`](Self::DEFAULT_CAPACITY).
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty guard tracking at most `capacity` pairs.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            last: BTreeMap::new(),
            capacity,
        }
    }

    /// `true` and records the counter if it is new; `false` for a replay or out-of-order
    /// message, or for a new pair when the guard is full. Counter 0 is never valid (counters
    /// start at 1).
    pub fn check(&mut self, h: &LiveHeader) -> bool {
        let key = (h.space_id, h.device_id);
        let full = self.last.len() >= self.capacity;
        match self.last.get_mut(&key) {
            Some(last) if h.counter > *last => {
                *last = h.counter;
                true
            }
            Some(_) => false,
            None if h.counter == 0 || full => false,
            None => {
                self.last.insert(key, h.counter);
                true
            }
        }
    }

    /// Last accepted counter for a pair (0 if none).
    pub fn last(&self, space_id: &[u8; 16], device_id: &[u8; 16]) -> u64 {
        self.last
            .get(&(*space_id, *device_id))
            .copied()
            .unwrap_or(0)
    }

    /// Forgets one pair, so its next counter >= 1 is accepted again.
    pub fn reset(&mut self, space_id: &[u8; 16], device_id: &[u8; 16]) {
        self.last.remove(&(*space_id, *device_id));
    }

    /// Forgets every pair of a space.
    pub fn forget_space(&mut self, space_id: &[u8; 16]) {
        self.last.retain(|(s, _), _| s != space_id);
    }

    /// Number of tracked pairs.
    pub fn len(&self) -> usize {
        self.last.len()
    }

    /// `true` if no pair is tracked.
    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }

    /// Maximum number of tracked pairs.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::SpaceEpochKey;

    fn hdr(counter: u64) -> LiveHeader {
        LiveHeader {
            space_id: [1; 16],
            epoch: 3,
            device_id: [2; 16],
            counter,
        }
    }

    /// crypto.md C-16 (spec 6.6): seal/open and MAC; the layout is exact.
    #[test]
    fn round_trip_and_layout() {
        let root = SpaceEpochKey::from_bytes([7; 32]).live_root();
        let h = hdr(1);
        let ct = seal(&root, &h, &[0u8; 240]).unwrap();
        assert_eq!(ct.len(), 24 + 240 + 16);
        assert_eq!(open(&root, &h, &ct).unwrap(), vec![0u8; 240]);
        let head = [9u8; 32];
        let m = mac(&root, &h, 5, &head, &ct);
        verify_mac(&root, &h, 5, &head, &ct, &m).unwrap();
        // exact construction
        let ke = hash::kdf(root.expose_secret(), ctx::LIVE_ENC_KEY, &[]);
        let km = hash::kdf(root.expose_secret(), ctx::LIVE_MAC_KEY, &[&[2u8; 16]]);
        let ad = [b"fsync live ad v1".as_slice(), &h.to_bytes()].concat();
        let mut nonce = [0u8; 24];
        nonce.copy_from_slice(&ct[..24]);
        assert_eq!(
            crate::aead::open(
                &crate::secret::AeadKey::from_bytes(*ke),
                &nonce,
                &ad,
                &ct[24..]
            )
            .unwrap(),
            vec![0u8; 240]
        );
        let mut mac_in = h.to_bytes().to_vec();
        mac_in.extend_from_slice(&5u64.to_be_bytes());
        mac_in.extend_from_slice(&head);
        mac_in.extend_from_slice(&ct);
        assert_eq!(m, hash::mac(&km, ctx::LIVE_MAC, &[&mac_in]));
        assert_eq!(h.to_bytes()[16..20], 3u32.to_be_bytes());
        assert_eq!(h.to_bytes()[36..], 1u64.to_be_bytes());
    }

    /// crypto.md C-16: tampered header fields, seq, head, ct, or another device's key fail.
    #[test]
    fn tampering() {
        let root = SpaceEpochKey::from_bytes([7; 32]).live_root();
        let h = hdr(4);
        let ct = seal(&root, &h, b"payload").unwrap();
        let head = [9u8; 32];
        let m = mac(&root, &h, 5, &head, &ct);
        for h2 in [
            LiveHeader { counter: 5, ..h },
            LiveHeader { epoch: 4, ..h },
            LiveHeader {
                space_id: [0; 16],
                ..h
            },
            LiveHeader {
                device_id: [3; 16],
                ..h
            },
        ] {
            assert_eq!(
                verify_mac(&root, &h2, 5, &head, &ct, &m),
                Err(CryptoError::BadMac)
            );
            assert_eq!(open(&root, &h2, &ct), Err(CryptoError::DecryptFailed));
        }
        assert_eq!(
            verify_mac(&root, &h, 6, &head, &ct, &m),
            Err(CryptoError::BadMac)
        );
        assert_eq!(
            verify_mac(&root, &h, 5, &[8; 32], &ct, &m),
            Err(CryptoError::BadMac)
        );
        let mut t = ct.clone();
        t[30] ^= 1;
        assert_eq!(
            verify_mac(&root, &h, 5, &head, &t, &m),
            Err(CryptoError::BadMac)
        );
        assert_eq!(open(&root, &h, &t), Err(CryptoError::DecryptFailed));
        let mut t = ct.clone();
        t[0] ^= 1; // nonce
        assert_eq!(open(&root, &h, &t), Err(CryptoError::DecryptFailed));
        assert_eq!(open(&root, &h, &ct[..39]), Err(CryptoError::DecryptFailed));
        let other = SpaceEpochKey::from_bytes([8; 32]).live_root();
        assert_eq!(
            verify_mac(&other, &h, 5, &head, &ct, &m),
            Err(CryptoError::BadMac)
        );
        assert_eq!(open(&other, &h, &ct), Err(CryptoError::DecryptFailed));
    }

    /// crypto.md C-16: per-device MAC keys differ (S-7).
    #[test]
    fn per_device_mac_keys() {
        let root = SpaceEpochKey::from_bytes([7; 32]).live_root();
        assert_ne!(*mac_key(&root, &[1; 16]), *mac_key(&root, &[2; 16]));
        assert_ne!(*enc_key(&root), *mac_key(&root, &[1; 16]));
    }

    /// crypto.md C-16: replayed and out-of-order counters are dropped per (space, device).
    #[test]
    fn replay_guard() {
        let mut g = ReplayGuard::new();
        assert!(!g.check(&hdr(0)));
        assert!(g.check(&hdr(1)));
        assert!(!g.check(&hdr(1)));
        assert!(g.check(&hdr(3)));
        assert!(!g.check(&hdr(2)));
        assert_eq!(g.last(&[1; 16], &[2; 16]), 3);
        let other_dev = LiveHeader {
            device_id: [5; 16],
            ..hdr(1)
        };
        assert!(g.check(&other_dev));
        let other_space = LiveHeader {
            space_id: [5; 16],
            ..hdr(1)
        };
        assert!(g.check(&other_space));
    }

    /// Reviewer finding: the table is bounded, and a silenced device (u64::MAX) or a whole
    /// space can be reset by the caller.
    #[test]
    fn replay_guard_bounds_and_reset() {
        let mut g = ReplayGuard::with_capacity(2);
        let dev = |d: u8, c: u64| LiveHeader {
            device_id: [d; 16],
            ..hdr(c)
        };
        assert!(g.check(&dev(1, 1)));
        assert!(g.check(&dev(2, 1)));
        // Full: a new pair is refused, known pairs still advance.
        assert!(!g.check(&dev(3, 1)));
        assert_eq!(g.len(), 2);
        assert!(g.check(&dev(1, 2)));
        // A forged u64::MAX silences device 1 until reset.
        assert!(g.check(&dev(1, u64::MAX)));
        assert!(!g.check(&dev(1, 3)));
        g.reset(&[1; 16], &[1; 16]);
        assert!(g.check(&dev(1, 3)));
        // forget_space drops only that space's pairs.
        let mut g = ReplayGuard::new();
        assert!(g.check(&dev(1, 5)));
        let other = LiveHeader {
            space_id: [9; 16],
            ..dev(1, 5)
        };
        assert!(g.check(&other));
        g.forget_space(&[1; 16]);
        assert_eq!(g.last(&[1; 16], &[1; 16]), 0);
        assert_eq!(g.last(&[9; 16], &[1; 16]), 5);
        assert!(!g.is_empty());
        assert_eq!(g.capacity(), ReplayGuard::DEFAULT_CAPACITY);
    }
}
