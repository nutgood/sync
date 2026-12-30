//! Account: local identity (client.md C-6.1), derived state and key holdings (C-6.3),
//! pairing fingerprint (C-6.5), safety numbers (C-6.6) and the master key ceremony
//! (C-6.8). Chains are in [`chain`], entry builders in [`build`], flows in [`onboard`].

pub(crate) mod build;
pub(crate) mod chain;
pub(crate) mod onboard;

use std::collections::BTreeMap;
use std::rc::Rc;

use fsync_crypto::device::DeviceKeys;
use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::KeySeed;
use fsync_crypto::wrap::{KemWrapAd, kem_unwrap};
use fsync_crypto::{ctx, hash, rng};
use fsync_proto::chain::state::{AccountState, KeyInfo};
use fsync_proto::codec::{Encode, from_slice};
use fsync_proto::ids::{AccountId, DeviceId, KeyId};
use zeroize::Zeroizing;

pub use fsync_proto::api::KeyChoice;

use crate::error::Error;
use crate::host::{StoreError, WriteBatch};
use crate::inner::{Identity, Inner};
use crate::session::Creds;
use crate::store::{
    DeviceSeeds, EnrollmentRecord, IdentityRecord, IdentityState, akey_name, meta_key, put_secret,
    secret_key, table,
};

/// The account state of this device (C-3.1). Named so that it never collides with proto's
/// `chain::AccountState`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountStatus {
    /// No account on this device.
    NoAccount,
    /// Created; the master key ceremony is pending (C-6.8). Space operations are refused.
    MasterKeyUnconfirmed {
        /// The account.
        account_id: AccountId,
    },
    /// Waiting for another device to approve (C-18.2).
    PendingEnrollment {
        /// Enrollment ID.
        enrollment_id: String,
        /// Server-chosen code.
        code: String,
        /// Fingerprint of this device's keys (C-6.5).
        fingerprint: String,
    },
    /// Ready.
    Ready {
        /// The account.
        account_id: AccountId,
        /// This device.
        device_id: DeviceId,
    },
    /// A reset is pending (`GET /v1/me`).
    Reset {
        /// When it takes effect (ms).
        effective_at_ms: u64,
    },
}

/// Result of [`crate::Sync::sign_up`] (C-3.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignUpOutcome {
    /// Created; the ceremony is pending.
    Created {
        /// The new account.
        account_id: AccountId,
    },
    /// The identity is already bound to an account (C-22 SI-13).
    AccountExists {
        /// The account, when the server says.
        account_id: Option<AccountId>,
    },
}

/// What the host shows during the master key ceremony (C-6.8).
#[derive(Clone, PartialEq, Eq)]
pub struct MasterKeyCeremony {
    /// `"FSMK1-XXXX-..."`, 15 groups (spec 4.6).
    pub text: String,
    /// The 37 raw bytes; the host renders the QR code.
    pub qr_payload: Vec<u8>,
    /// 1-based group indices to re-enter, distinct, chosen at random.
    pub ask_groups: [u8; 2],
}

impl core::fmt::Debug for MasterKeyCeremony {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MasterKeyCeremony")
            .field("ask_groups", &self.ask_groups)
            .finish_non_exhaustive()
    }
}

impl Drop for MasterKeyCeremony {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.text);
        zeroize::Zeroize::zeroize(&mut self.qr_payload);
    }
}

/// A pending enrollment request of this device (C-3.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingEnrollment {
    /// Enrollment ID.
    pub enrollment_id: String,
    /// Server-chosen code.
    pub code: String,
    /// Fingerprint (C-6.5).
    pub fingerprint: String,
    /// Expiry (ms).
    pub expires_at_ms: u64,
}

/// Result of [`crate::Sync::await_enrollment`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrollmentOutcome {
    /// Approved with this key.
    Approved {
        /// Key choice the approver made.
        key: KeyChoice,
    },
    /// Declined.
    Declined,
    /// Expired.
    Expired,
}

/// A device of the own account (C-3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Device.
    pub device_id: DeviceId,
    /// Label.
    pub label: String,
    /// OAuth client ID that enrolled it.
    pub client_id: String,
    /// Chain index that enrolled it.
    pub enrolled_at_n: u32,
    /// Account keys it holds (current generations).
    pub keys: Vec<KeyId>,
    /// Whether this is the calling device.
    pub this_device: bool,
    /// The device holds an app key whose recovery copy this primary holder
    /// could not open. Warn before removing a possible last copy.
    pub recovery_unavailable: bool,
}

impl DeviceInfo {
    /// The service signer for server-readable spaces cannot sign in as a device.
    pub fn is_enrollment_service(&self) -> bool {
        self.client_id == fsync_proto::chain::PLAINTEXT_ISSUER
    }
}

/// An enrollment request seen by an existing device (C-3.3).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnrollmentRequest {
    /// Enrollment ID.
    pub enrollment_id: String,
    /// Server-chosen code.
    pub code: String,
    /// Fingerprint computed locally from the listed keys (C-6.5).
    pub fingerprint: String,
    /// What the device asked for.
    pub requested_key: KeyChoice,
    /// Preselection (spec 4.2, C-18.2 step 6).
    pub preselect: KeyChoice,
    /// Label.
    pub device_label: Option<String>,
    /// OAuth client ID.
    pub client_id: String,
    /// Namespace of the requesting app.
    pub namespace: String,
}

/// Result of a device revocation (C-3.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevokeOutcome {
    /// Keys affected by this removal that this device could not rotate.
    pub unrotated: Vec<KeyId>,
    /// Subset of unrotated keys with no remaining direct holder.
    pub without_holder: Vec<KeyId>,
    /// App keys with no usable recovery copy. A direct holder may still repair them.
    pub unrecoverable: Vec<KeyId>,
    /// Spaces that failed to update. The next sync retries these changes.
    pub incomplete_spaces: Vec<fsync_proto::ids::SpaceId>,
}

/// The other devices found by a recovery (C-3.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    /// Devices other than the recovering one.
    pub other_devices: Vec<DeviceInfo>,
    /// App keys that the master key could not recover. Keep their devices.
    pub unrecoverable: Vec<KeyId>,
}

// ------------------------------------------------------------------ C-6.5 pairing

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// The 40 bits of `b[0..5]`, most significant first, in 5-bit Crockford symbols.
pub(crate) fn crockford40(b: &[u8; 5]) -> String {
    let mut v: u64 = 0;
    for &x in b {
        v = (v << 8) | u64::from(x);
    }
    let mut s = String::with_capacity(8);
    for i in (0..8).rev() {
        s.push(char::from(CROCKFORD[((v >> (i * 5)) & 0x1f) as usize]));
    }
    s
}

/// C-6.5: `fp = H(PAIRING_CODE; device_id, lp(dkem_public), lp(dsig_public))`, displayed as
/// `crockford32(fp[0..5])` in two groups `XXXX-XXXX`.
pub fn pairing_fingerprint(
    device_id: &DeviceId,
    dkem_public: &[u8],
    dsig_public: &[u8],
) -> ([u8; 32], String) {
    let lk = (dkem_public.len() as u32).to_be_bytes();
    let ls = (dsig_public.len() as u32).to_be_bytes();
    let fp = hash::hash(
        ctx::PAIRING_CODE,
        &[&device_id.0, &lk, dkem_public, &ls, dsig_public],
    );
    let mut first = [0u8; 5];
    first.copy_from_slice(&fp[..5]);
    let s = crockford40(&first);
    (fp, format!("{}-{}", &s[..4], &s[4..]))
}

/// C-6.6: the 60-digit safety number of two accounts (crypto.md C-22).
pub fn safety_number(a: &AccountId, b: &AccountId) -> String {
    fsync_crypto::ids::safety_number(&a.0, &b.0)
}

// ------------------------------------------------------------------ C-6.8 ceremony

/// Splits an FSMK1 text into its 15 groups (without the `FSMK1` prefix).
pub(crate) fn master_groups(text: &str) -> Vec<&str> {
    text.split('-').skip(1).collect()
}

/// C-6.8 normalisation of an entered group: uppercase, `O → 0`, `I`/`L → 1`, strip spaces
/// and `-`.
pub(crate) fn normalise_group(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            u => u,
        })
        .collect()
}

/// Two distinct uniformly random group indices in `1..=15` (C-6.8).
pub(crate) fn pick_groups() -> Result<[u8; 2], Error> {
    let a = (uniform(15)? + 1) as u8;
    loop {
        let b = (uniform(15)? + 1) as u8;
        if b != a {
            return Ok([a, b]);
        }
    }
}

/// Uniform in `0..n` by rejection sampling over `rng::u32`.
pub(crate) fn uniform(n: u32) -> Result<u32, Error> {
    let zone = u32::MAX - (u32::MAX % n);
    loop {
        let r = rng::u32()?;
        if r < zone {
            return Ok(r % n);
        }
    }
}

/// The ceremony for a master key text asking for `ask_groups` (C-6.8).
pub(crate) fn ceremony(text: &str, ask_groups: [u8; 2]) -> Result<MasterKeyCeremony, Error> {
    let mk = fsync_crypto::secret::MasterKey::parse(text)?;
    Ok(MasterKeyCeremony {
        text: text.to_string(),
        qr_payload: mk.payload().to_vec(),
        ask_groups,
    })
}

/// C-6.8 / spec 4.6: the answers must be exactly the two groups the ceremony asked for
/// (`asked`, drawn at random), each matching after normalisation.
pub(crate) fn check_answers(
    text: &str,
    asked: &[u8; 2],
    answers: &[(u8, String)],
) -> Result<(), Error> {
    let groups = master_groups(text);
    let mut seen = Vec::new();
    for (i, a) in answers {
        let idx = usize::from(*i);
        if idx == 0 || idx > groups.len() {
            return Err(Error::InvalidArgument(format!("no group {i}")));
        }
        if !asked.contains(i) {
            return Err(Error::InvalidArgument(format!(
                "group {i} was not asked for"
            )));
        }
        if normalise_group(a) != groups[idx - 1] {
            return Err(Error::InvalidArgument(format!("group {i} does not match")));
        }
        if !seen.contains(i) {
            seen.push(*i);
        }
    }
    if asked.iter().any(|g| !seen.contains(g)) {
        return Err(Error::InvalidArgument(
            "re-enter both groups asked for".into(),
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------ identity

/// Device keys from stored seeds; the ID is recomputed (C-6.1).
pub(crate) fn device_from_seeds(s: &DeviceSeeds) -> DeviceKeys {
    DeviceKeys::from_seeds(&KeySeed::from_bytes(s.kem), &KeySeed::from_bytes(s.sig))
}

pub(crate) fn seeds_of(d: &DeviceKeys) -> DeviceSeeds {
    DeviceSeeds {
        kem: *d.kem.seed().expose_secret(),
        sig: *d.sig.seed().expose_secret(),
    }
}

fn corrupt(m: impl Into<String>) -> Error {
    Error::Store(StoreError::Corrupt(m.into()))
}

/// Loads identity, holdings and the pending ceremony at open (C-3.1).
pub(crate) async fn load_identity(inner: &Inner) -> Result<(), Error> {
    let rec: Option<IdentityRecord> = inner.db.get_rec(table::META, meta_key::IDENTITY).await?;
    let enrollment: Option<EnrollmentRecord> =
        inner.db.get_rec(table::META, meta_key::ENROLLMENT).await?;
    // Older versions kept the request of a device that was recovered instead. Only a device
    // without an account, or one waiting for the primary key, can still have one.
    let settled = rec
        .as_ref()
        .is_some_and(|r| matches!(r.state, IdentityState::Ready | IdentityState::Unconfirmed));
    *inner.enrollment.borrow_mut() = enrollment.filter(|_| !settled);
    let Some(rec) = rec else {
        return Ok(());
    };
    let seeds = inner
        .db
        .secret(secret_key::DEVICE)
        .await?
        .ok_or_else(|| corrupt("identity without device keys"))?;
    let seeds: DeviceSeeds =
        from_slice(&seeds.data).map_err(|e| corrupt(format!("device keys: {e}")))?;
    let keys = device_from_seeds(&seeds);
    if DeviceId(keys.device_id()) != rec.device_id {
        return Err(corrupt("device keys do not match the device ID"));
    }
    let mut akeys = BTreeMap::new();
    for (k, v) in inner
        .db
        .scan_prefix(table::SECRETS, secret_key::AKEY_PREFIX)
        .await?
    {
        let p = secret_key::AKEY_PREFIX.len();
        if k.len() != p + 36 {
            return Err(corrupt("bad akey name"));
        }
        let key_id = KeyId::from_bytes(&k[p..p + 32]).ok_or_else(|| corrupt("bad akey name"))?;
        let g = u32::from_be_bytes(
            k[p + 32..]
                .try_into()
                .map_err(|_| corrupt("bad akey name"))?,
        );
        let rec: crate::store::SecretRecord =
            from_slice(&v).map_err(|e| corrupt(format!("akey: {e}")))?;
        let seed = KeySeed::from_slice(&rec.data).map_err(|_| corrupt("akey seed length"))?;
        akeys.insert((key_id, g), Rc::new(KemKeyPair::from_seed(&seed)));
    }
    if let Some(m) = inner.db.secret(secret_key::MASTER_PENDING).await? {
        let s = String::from_utf8(m.data.0.clone()).map_err(|_| corrupt("master-pending"))?;
        *inner.master_pending.borrow_mut() = Some(Zeroizing::new(s));
    }
    install_identity(inner, rec, keys, akeys);
    Ok(())
}

/// Makes an identity current in memory (sessions included).
pub(crate) fn install_identity(
    inner: &Inner,
    rec: IdentityRecord,
    keys: DeviceKeys,
    akeys: BTreeMap<(KeyId, u32), Rc<KemKeyPair>>,
) {
    let creds = Rc::new(Creds {
        account_id: rec.account_id,
        device_id: rec.device_id,
        keys,
    });
    inner.api.sessions.set_creds(if rec.account_id.is_zero() {
        None
    } else {
        Some(creds.clone())
    });
    *inner.identity.borrow_mut() = Some(Rc::new(Identity {
        creds,
        akeys: core::cell::RefCell::new(akeys),
    }));
    *inner.identity_rec.borrow_mut() = Some(rec);
}

/// Deletes the account keys and session of a device whose enrollment never finished.
/// Nothing was encrypted to them yet.
pub(crate) async fn drop_unfinished_keys(inner: &Inner, b: &mut WriteBatch) -> Result<(), Error> {
    for (k, _) in inner
        .db
        .scan_prefix(table::SECRETS, secret_key::AKEY_PREFIX)
        .await?
    {
        b.delete(table::SECRETS, k);
    }
    b.delete(table::SECRETS, secret_key::SESSION);
    Ok(())
}

/// Clears the identity (removed device, reset): wipes secrets and identity rows.
pub(crate) async fn wipe_identity(inner: &Inner) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    b.delete(table::META, meta_key::IDENTITY);
    b.put(table::META, meta_key::REMOVED, true.to_cbor());
    b.delete(table::META, meta_key::ENROLLMENT);
    for (k, _) in inner.db.scan(table::SECRETS, b"", None, usize::MAX).await? {
        b.delete(table::SECRETS, k);
    }
    inner.db.commit(b).await?;
    *inner.identity.borrow_mut() = None;
    *inner.identity_rec.borrow_mut() = None;
    *inner.enrollment.borrow_mut() = None;
    *inner.master_pending.borrow_mut() = None;
    *inner.reset_at_ms.borrow_mut() = None;
    inner.api.sessions.set_creds(None);
    inner.emit(crate::Event::DeviceRemoved);
    Ok(())
}

/// Recover just one current app key. An unusable copy must not prevent
/// recovery or rotation of unrelated keys. Never accept an unverified seed.
pub(crate) fn app_key(
    chain: &AccountState,
    key: &KeyInfo,
    primary: &KemKeyPair,
) -> Option<KemKeyPair> {
    if key.primary || !key.recoverable {
        return None;
    }
    let generation = key.current();
    let (wrap, primary_generation) = generation.wrapped_to_primary.as_ref()?;
    let current = chain.current_generation(&chain.primary_key_id())?;
    if *primary_generation != current.generation || primary.public_key() != &current.public {
        return None;
    }
    let seed = kem_unwrap(
        primary,
        wrap,
        &KemWrapAd::AccountKeyToPrimary {
            account_id: chain.account_id().0,
            key_id: key.key_id.0,
            generation: generation.generation,
            primary_generation: *primary_generation,
        },
    )
    .ok()?;
    let kp = KemKeyPair::from_seed(&KeySeed::from_slice(&seed[..]).ok()?);
    (kp.public_key() == &generation.public).then_some(kp)
}

/// C-6.3: unwraps every grant addressed to this device that it does not hold yet, checks
/// the unwrapped seed against the chain's public key, and stores it.
pub(crate) async fn refresh_holdings(
    inner: &Inner,
    id: &Identity,
    chain: &AccountState,
) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    let mut added = Vec::new();
    for (key_id, generation, wrapped, ad) in chain.grants_to(&id.device_id()) {
        if id.akey(&key_id, generation).is_some() {
            continue;
        }
        let seed = kem_unwrap(&id.creds.keys.kem, wrapped, &ad)
            .map_err(|_| Error::Protocol("a key grant to this device does not unwrap".into()))?;
        let kp = KemKeyPair::from_seed(&KeySeed::from_slice(&seed[..])?);
        let expect = chain
            .key(&key_id)
            .and_then(|k| k.generation(generation))
            .ok_or_else(|| Error::Protocol("grant of an unknown key generation".into()))?;
        if kp.public_key() != &expect.public {
            return Err(Error::Protocol(
                "granted key seed does not match the chain's public key".into(),
            ));
        }
        put_secret(
            &mut b,
            &akey_name(&key_id, generation),
            "account-key",
            seed.to_vec(),
        );
        added.push(((key_id, generation), Rc::new(kp)));
    }
    // A master recovery or a fresh enrollment can have the primary key
    // in this same batch. Reuse it without making an extra storage commit.
    let primary_id = chain.primary_key_id();
    if chain.is_primary_holder(&id.device_id())
        && let Some(current) = chain.current_generation(&primary_id)
        && let Some(primary) = id.akey(&primary_id, current.generation).or_else(|| {
            added
                .iter()
                .find(|(k, _)| *k == (primary_id, current.generation))
                .map(|(_, p)| p.clone())
        })
    {
        for key in chain
            .keys()
            .filter(|k| chain.reads_via_primary(&id.device_id(), &k.key_id))
        {
            let generation = key.current().generation;
            if id.akey(&key.key_id, generation).is_some() {
                continue;
            }
            if let Some(kp) = app_key(chain, key, &primary) {
                put_akey(&mut b, &key.key_id, generation, &kp);
                added.push(((key.key_id, generation), Rc::new(kp)));
            }
        }
    }
    if added.is_empty() {
        return Ok(());
    }
    inner.db.commit(b).await?;
    let mut ak = id.akeys.borrow_mut();
    for (k, v) in added {
        ak.insert(k, v);
    }
    Ok(())
}

/// Stores an account key private half this device created (own key, primary).
pub(crate) fn put_akey(b: &mut WriteBatch, key_id: &KeyId, generation: u32, kp: &KemKeyPair) {
    put_secret(
        b,
        &akey_name(key_id, generation),
        "account-key",
        kp.seed().expose_secret().to_vec(),
    );
}

/// Writes the identity record.
pub(crate) fn put_identity(b: &mut WriteBatch, rec: &IdentityRecord) {
    b.put(table::META, meta_key::IDENTITY, rec.to_cbor());
    b.delete(table::META, meta_key::REMOVED);
}

/// Writes the device seeds. A stored session belongs to the keys it was opened with.
pub(crate) fn put_device(b: &mut WriteBatch, d: &DeviceKeys) {
    b.delete(table::SECRETS, secret_key::SESSION);
    put_secret(b, secret_key::DEVICE, "device", seeds_of(d).to_cbor());
}

/// The account status derived from the in-memory identity (C-3.1).
pub(crate) fn status(inner: &Inner) -> AccountStatus {
    if let Some(at) = *inner.reset_at_ms.borrow() {
        return AccountStatus::Reset {
            effective_at_ms: at,
        };
    }
    let rec = inner.identity_rec.borrow();
    let Some(rec) = rec.as_ref() else {
        return AccountStatus::NoAccount;
    };
    match rec.state {
        IdentityState::Unconfirmed => AccountStatus::MasterKeyUnconfirmed {
            account_id: rec.account_id,
        },
        IdentityState::Plaintext | IdentityState::Ready => AccountStatus::Ready {
            account_id: rec.account_id,
            device_id: rec.device_id,
        },
        IdentityState::PendingEnrollment => {
            let en = inner.enrollment.borrow();
            let fp = inner
                .identity
                .borrow()
                .as_ref()
                .map(|i| {
                    pairing_fingerprint(
                        &i.device_id(),
                        i.creds.keys.kem.public_key().as_bytes(),
                        i.creds.keys.sig.public_key().as_bytes(),
                    )
                    .1
                })
                .unwrap_or_default();
            match en.as_ref() {
                Some(e) => AccountStatus::PendingEnrollment {
                    enrollment_id: e.enrollment_id.clone(),
                    code: e.code.clone(),
                    fingerprint: fp,
                },
                None => AccountStatus::NoAccount,
            }
        }
    }
}

/// The devices of a chain, for [`crate::Devices::list`] and recovery.
pub(crate) fn devices_of(chain: &AccountState, this: &Identity) -> Vec<DeviceInfo> {
    chain
        .devices()
        .filter(|d| d.removed_n.is_none())
        .map(|d| DeviceInfo {
            device_id: d.device_id,
            label: d.label.clone(),
            client_id: d.client_id.clone().unwrap_or_default(),
            enrolled_at_n: d.enrolled_n,
            keys: chain
                .keys()
                .filter(|k| k.current().holders.contains_key(&d.device_id))
                .map(|k| k.key_id)
                .collect(),
            this_device: this.device_id() == d.device_id,
            recovery_unavailable: chain.keys().any(|k| {
                k.current().holders.contains_key(&d.device_id)
                    && chain.reads_via_primary(&this.device_id(), &k.key_id)
                    && this.akey(&k.key_id, k.current().generation).is_none()
            }),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// client.md C-6.5: Crockford base32 of 40 bits, MSB first.
    #[test]
    fn crockford_encoding() {
        assert_eq!(crockford40(&[0; 5]), "00000000");
        assert_eq!(crockford40(&[0xff; 5]), "ZZZZZZZZ");
        // 0x0842108421 = 00001 00001 00001 ... (each symbol 1).
        assert_eq!(crockford40(&[0x08, 0x42, 0x10, 0x84, 0x21]), "11111111");
    }

    /// client.md C-6.5: the display is two groups of four, and every input byte matters.
    #[test]
    fn fingerprint_binds_keys() {
        let d = DeviceId([1; 16]);
        let (fp, s) = pairing_fingerprint(&d, &[2; 10], &[3; 10]);
        assert_eq!(s.len(), 9);
        assert_eq!(&s[4..5], "-");
        let (fp2, _) = pairing_fingerprint(&d, &[2; 10], &[3; 11]);
        assert_ne!(fp, fp2);
        // lp() framing: moving a byte between the keys changes the fingerprint.
        let (fp3, _) = pairing_fingerprint(&d, &[2; 11], &[3; 9]);
        assert_ne!(fp, fp3);
        let (fp4, _) = pairing_fingerprint(&DeviceId([9; 16]), &[2; 10], &[3; 10]);
        assert_ne!(fp, fp4);
    }

    /// client.md C-6.8: answers are normalised (`O → 0`, `I`/`L → 1`, case, spaces, `-`).
    #[test]
    fn ceremony_answers() {
        let mk = fsync_crypto::secret::MasterKey::from_bytes(core::array::from_fn(|i| i as u8));
        let text = mk.to_display_string().to_string();
        let groups: Vec<String> = master_groups(&text).iter().map(|s| s.to_string()).collect();
        assert_eq!(groups.len(), 15);
        let c = ceremony(&text, pick_groups().unwrap()).unwrap();
        assert_ne!(c.ask_groups[0], c.ask_groups[1]);
        assert!((1..=15).contains(&c.ask_groups[0]));
        assert_eq!(c.qr_payload.len(), 37);
        let asked = [1u8, 2];
        let a = (1u8, groups[0].to_lowercase().replace('0', "o"));
        let b = (2u8, format!(" {}-", groups[1]));
        check_answers(&text, &asked, &[a.clone(), b.clone()]).unwrap();
        // One group only: rejected.
        assert!(check_answers(&text, &asked, &[a.clone(), a.clone()]).is_err());
        // Wrong group.
        assert!(check_answers(&text, &asked, &[a.clone(), (2, groups[0].clone())]).is_err());
        assert!(check_answers(&text, &asked, &[a.clone(), (16, "X".into())]).is_err());
        // spec 4.6 / C-6.8: correct groups that were not asked for are rejected.
        let c3 = (3u8, groups[2].clone());
        assert!(check_answers(&text, &[1, 3], &[a.clone(), b.clone()]).is_err());
        assert!(check_answers(&text, &asked, &[a.clone(), b.clone(), c3.clone()]).is_err());
        check_answers(&text, &[1, 3], &[c3, a]).unwrap();
        assert_eq!(normalise_group("il o"), "110");
    }

    #[test]
    fn pick_groups_distinct() {
        for _ in 0..100 {
            let g = pick_groups().unwrap();
            assert_ne!(g[0], g[1]);
            assert!(g.iter().all(|x| (1..=15).contains(x)));
        }
    }

    /// client.md C-6.6: symmetric 60-digit safety number.
    #[test]
    fn safety_number_symmetric() {
        let a = AccountId([1; 32]);
        let b = AccountId([2; 32]);
        let s = safety_number(&a, &b);
        assert_eq!(s, safety_number(&b, &a));
        assert_eq!(s.chars().filter(|c| c.is_ascii_digit()).count(), 60);
    }
}
