//! Building and signing chain entries of every kind (client.md C-6.4), and submitting them
//! with the `chain_conflict` retry.

use std::sync::Arc;

use fsync_crypto::kem::{KemKeyPair, KemPublicKey};
use fsync_crypto::sig::SigKeyPair;
use fsync_crypto::wrap::{KemWrapAd, kem_wrap};
use fsync_proto::ErrorCode;
use fsync_proto::chain::state::AccountState;
use fsync_proto::chain::{
    AddKeyBody, ChainBody, ChainEntry, CreateBody, DeviceKeys as ChainDeviceKeys, EnrollDeviceBody,
    GrantKeyBody, HolderGrant, KeyGrant, MasterKeyBody, PrimaryKey, RemoveDeviceBody, Signer,
};
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{self, AccountId, DeviceId, Hash32, KeyId};

use crate::account::chain::{fetch_chain, load_chain};
use crate::api::Auth;
use crate::config::CHAIN_CONFLICT_RETRIES;
use crate::error::{Error, TamperCheck, TamperReport};
use crate::inner::Inner;

/// Who signs an entry (C-6.4: this device or `"master"`).
pub(crate) enum EntrySigner<'a> {
    /// A device's DSig.
    Device(DeviceId, &'a SigKeyPair),
    /// The master signing pair.
    Master(&'a SigKeyPair),
}

/// C-6.4: `n = pin.n + 1`, `prev = pin.hash`, `suite = 1`, signed with
/// `key.sign(ChainEntry::SIG_CTX, [signed_body])` (proto's `ChainEntry::sign`).
pub(crate) fn build_entry(
    chain: &AccountState,
    body: ChainBody,
    signer: &EntrySigner<'_>,
) -> Result<ChainEntry, Error> {
    let (signer_field, key) = match signer {
        EntrySigner::Device(d, k) => (Signer::Device(*d), *k),
        EntrySigner::Master(k) => (Signer::Master, *k),
    };
    let mut e = ChainEntry {
        n: chain.len(),
        sig: Bytes::default(),
        body,
        prev: Hash32(chain.head_hash().0),
        suite: 1,
        signer: signer_field,
        account_id: chain.account_id(),
    };
    e.sign(key)?;
    Ok(e)
}

/// Entry 0 `create` (C-18.1 step 4), signed by the device it creates.
pub(crate) fn build_create(
    device: &fsync_crypto::device::DeviceKeys,
    device_label: &str,
    primary: &KemKeyPair,
    master_public: &[u8],
    master_kem_public: &[u8],
) -> Result<ChainEntry, Error> {
    let device_id = DeviceId(device.device_id());
    let body = CreateBody {
        device: chain_device(device, device_label),
        primary: PrimaryKey {
            key_id: ids::key_id(primary.public_key().as_bytes()),
            public: Bytes(primary.public_key().as_bytes().to_vec()),
        },
        machine_owner: None,
        master_public: Some(Bytes(master_public.to_vec())),
        master_kem_public: Some(Bytes(master_kem_public.to_vec())),
    };
    let mut e = ChainEntry {
        n: 0,
        sig: Bytes::default(),
        body: ChainBody::Create(body),
        prev: Hash32::default(),
        suite: 1,
        signer: Signer::Device(device_id),
        account_id: AccountId::default(),
    };
    e.sign(&device.sig)?;
    Ok(e)
}

/// The public half of a device for a chain body.
pub(crate) fn chain_device(
    device: &fsync_crypto::device::DeviceKeys,
    label: &str,
) -> ChainDeviceKeys {
    ChainDeviceKeys {
        label: label.to_string(),
        device_id: DeviceId(device.device_id()),
        dkem_public: Bytes(device.kem.public_key().as_bytes().to_vec()),
        dsig_public: Bytes(device.sig.public_key().as_bytes().to_vec()),
    }
}

/// `KeyGrant` of `(key_id, generation)` to a device (C-6.4: `AccountKeyToDevice`).
pub(crate) fn key_grant(
    account: &AccountId,
    key_id: &KeyId,
    generation: u32,
    seed: &[u8; 32],
    device: &DeviceId,
    dkem: &KemPublicKey,
) -> Result<KeyGrant, Error> {
    let ad = KemWrapAd::AccountKeyToDevice {
        account_id: account.0,
        key_id: key_id.0,
        generation,
        device_id: device.0,
    };
    Ok(KeyGrant {
        key_id: *key_id,
        generation,
        wrapped_private: Bytes(kem_wrap(dkem, seed, &ad)?),
    })
}

/// `enroll-device` (C-18.2 step 7, C-18.3 step 3, C-18.4 step 5).
pub(crate) fn enroll_body(
    device: ChainDeviceKeys,
    mut grants: Vec<KeyGrant>,
    client_id: &str,
) -> ChainBody {
    grants.sort_by_key(|g| g.key_id);
    ChainBody::EnrollDevice(EnrollDeviceBody {
        device,
        grants,
        client_id: client_id.to_string(),
    })
}

/// `add-key` of a recoverable own key held by `holder` (C-18.2 step 9, C-18.3 step 4):
/// `wrapped_to_primary` to the primary's current generation.
pub(crate) fn add_own_key_body(
    chain: &AccountState,
    key: &KemKeyPair,
    label: &str,
    holder: &DeviceId,
    holder_dkem: &KemPublicKey,
) -> Result<ChainBody, Error> {
    let account = chain.account_id();
    let key_id = ids::key_id(key.public_key().as_bytes());
    let seed = key.seed().expose_secret();
    let primary_id = chain.primary_key_id();
    let primary = chain
        .current_generation(&primary_id)
        .ok_or_else(|| Error::Protocol("chain without a primary key".into()))?;
    let to_primary = kem_wrap(
        &primary.public,
        seed,
        &KemWrapAd::AccountKeyToPrimary {
            account_id: account.0,
            key_id: key_id.0,
            generation: 0,
            primary_generation: primary.generation,
        },
    )?;
    let grant = HolderGrant {
        device_id: *holder,
        wrapped_private: Bytes(kem_wrap(
            holder_dkem,
            seed,
            &KemWrapAd::AccountKeyToDevice {
                account_id: account.0,
                key_id: key_id.0,
                generation: 0,
                device_id: holder.0,
            },
        )?),
    };
    let label: String = label.chars().take(64).collect();
    Ok(ChainBody::AddKey(AddKeyBody {
        label,
        grants: vec![grant],
        key_id,
        public: Bytes(key.public_key().as_bytes().to_vec()),
        recoverable: true,
        wrapped_to_primary: Some(Bytes(to_primary)),
    }))
}

/// `grant-key` of the current generation of `key_id` to `device`.
#[allow(dead_code)]
pub(crate) fn grant_key_body(
    chain: &AccountState,
    key_id: &KeyId,
    seed: &[u8; 32],
    device: &DeviceId,
    dkem: &KemPublicKey,
) -> Result<ChainBody, Error> {
    let g = chain
        .current_generation(key_id)
        .ok_or_else(|| Error::InvalidArgument("unknown account key".into()))?;
    let kg = key_grant(
        &chain.account_id(),
        key_id,
        g.generation,
        seed,
        device,
        dkem,
    )?;
    Ok(ChainBody::GrantKey(GrantKeyBody {
        key_id: *key_id,
        device_id: *device,
        generation: g.generation,
        wrapped_private: kg.wrapped_private,
    }))
}

/// `remove-device` (C-14.4 step 1).
#[allow(dead_code)]
pub(crate) fn remove_device_body(device: &DeviceId) -> ChainBody {
    ChainBody::RemoveDevice(RemoveDeviceBody { device_id: *device })
}

/// `master-key` (C-3.4 `replace_master_key`, C-18.4 step 7).
pub(crate) fn master_key_body(master_public: &[u8], master_kem_public: &[u8]) -> ChainBody {
    ChainBody::MasterKey(MasterKeyBody {
        master_public: Bytes(master_public.to_vec()),
        master_kem_public: Some(Bytes(master_kem_public.to_vec())),
    })
}

/// Builds against the pinned head, submits with `POST /v1/accounts/{A}/chain`, and on
/// `chain_conflict` refetches and rebuilds (at most 5 times, C-6.4). On success the chain
/// is fetched and the new entry verified like any other.
pub(crate) async fn append_entry(
    inner: &Inner,
    account: &AccountId,
    auth: Auth,
    signer: &EntrySigner<'_>,
    mut make_body: impl FnMut(&AccountState) -> Result<ChainBody, Error>,
) -> Result<Arc<AccountState>, Error> {
    let mut chain = match load_chain(inner, account).await? {
        Some(c) => c,
        None => fetch_chain(inner, account, auth.clone()).await?,
    };
    let mut attempts = 0;
    loop {
        let body = make_body(&chain)?;
        let entry = build_entry(&chain, body, signer)?;
        let n = entry.n;
        match inner
            .api
            .chain_append(account, entry.to_cbor(), auth.clone())
            .await
        {
            Ok(_) => {
                let c = fetch_chain(inner, account, auth.clone()).await?;
                // The server acknowledged this entry at `n`: the chain must hold exactly it.
                if c.hash_at(n) != Some(entry.hash()) {
                    return Err(Error::tamper(TamperReport::account(
                        *account,
                        TamperCheck::ServerResponse,
                        format!("chain append acknowledged, but entry {n} is not the one sent"),
                    )));
                }
                return Ok(c);
            }
            Err(Error::Server { code, .. })
                if code == ErrorCode::ChainConflict && attempts < CHAIN_CONFLICT_RETRIES =>
            {
                attempts += 1;
                chain = fetch_chain(inner, account, auth.clone()).await?;
            }
            Err(e) if e.outcome_unknown() && attempts < CHAIN_CONFLICT_RETRIES => {
                // C-17.1: the entry may have committed; re-read the chain.
                attempts += 1;
                let c = fetch_chain(inner, account, auth.clone()).await?;
                if c.len() > n && c.hash_at(n) == Some(entry.hash()) {
                    return Ok(c);
                }
                chain = c;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixtures::AccountFixture;
    use fsync_proto::chain::state::AccountState;

    /// client.md C-6.4: built entries chain from the pin, verify with proto's
    /// `AccountState::apply`, and sign over `signed_body` only.
    #[test]
    fn built_entries_verify() {
        let f = AccountFixture::new("dev");
        let (mut st, _) = AccountState::genesis(&f.entries[0]).unwrap();
        // add-key of an own key held by the device.
        let own = KemKeyPair::generate().unwrap();
        let body =
            add_own_key_body(&st, &own, "app", &f.device_id, f.device.kem.public_key()).unwrap();
        let e = build_entry(&st, body, &EntrySigner::Device(f.device_id, &f.device.sig)).unwrap();
        assert_eq!(e.n, 1);
        assert_eq!(e.prev.0, st.head_hash().0);
        st.apply(&e.to_cbor()).unwrap();
        // The signature is over signed_body with the context prepended by crypto.
        let sig = e.signature().unwrap();
        f.device
            .sig
            .public_key()
            .verify(ChainEntry::SIG_CTX, &[&e.signed_body()], &sig)
            .unwrap();
        // master-key signed by the master.
        let body = master_key_body(
            f.master.signing_key_pair().public_key().as_bytes(),
            f.master.kem_key_pair().public_key().as_bytes(),
        );
        let e = build_entry(
            &st,
            body,
            &EntrySigner::Master(&f.master.signing_key_pair()),
        )
        .unwrap();
        st.apply(&e.to_cbor()).unwrap();
        // A stale entry (built against an old state) is rejected.
        let (old, _) = AccountState::genesis(&f.entries[0]).unwrap();
        let body = master_key_body(
            f.master.signing_key_pair().public_key().as_bytes(),
            f.master.kem_key_pair().public_key().as_bytes(),
        );
        let e = build_entry(
            &old,
            body,
            &EntrySigner::Master(&f.master.signing_key_pair()),
        )
        .unwrap();
        assert!(st.apply(&e.to_cbor()).is_err());
    }

    /// C-18.2 step 7: an enroll-device entry with a primary grant verifies, and the grant
    /// unwraps with the new device's DKem to the primary seed.
    #[test]
    fn enroll_with_grant() {
        let f = AccountFixture::new("dev");
        let (mut st, _) = AccountState::genesis(&f.entries[0]).unwrap();
        let (nid, new) = fsync_crypto::device::DeviceKeys::generate().unwrap();
        let nid = DeviceId(nid);
        let pk = st.primary_key_id();
        let g = key_grant(
            &f.account_id,
            &pk,
            0,
            f.primary.seed().expose_secret(),
            &nid,
            new.kem.public_key(),
        )
        .unwrap();
        let body = enroll_body(chain_device(&new, "new"), vec![g], "client");
        let e = build_entry(&st, body, &EntrySigner::Device(f.device_id, &f.device.sig)).unwrap();
        st.apply(&e.to_cbor()).unwrap();
        let (k, gen_, w, ad) = st.grants_to(&nid).next().unwrap();
        assert_eq!((k, gen_), (pk, 0));
        let seed = fsync_crypto::wrap::kem_unwrap(&new.kem, w, &ad).unwrap();
        assert_eq!(&*seed, f.primary.seed().expose_secret());
    }
}
