//! Session-scoped enrollment for an operator-enabled plaintext home.
//!
//! The server is a separate, visible, sessionless signer on this account's
//! existing chain. Its only standing authority is a fresh non-primary key
//! reserved for plaintext spaces. It never receives a user's device seed,
//! master blob plaintext or encrypted-space credentials. There is no change
//! to the holder, signature, removal or membership rules on the wire.

use fsync_crypto::device::DeviceKeys;
use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::KeySeed;
use fsync_crypto::sig::SigKeyPair;
use fsync_crypto::wrap::{KemWrapAd, kem_wrap};
use fsync_proto::api::PlaintextAccess;
use fsync_proto::chain::{
    AddKeyBody, ChainBody, ChainEntry, DeviceKeys as ChainDevice, EnrollDeviceBody, GrantKeyBody,
    HolderGrant, PLAINTEXT_ISSUER, Signer, state::AccountState,
};
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{self, DeviceId, Hash32, KeyId};
use zeroize::Zeroizing;

use crate::auth::{
    SessionCtx,
    session::{device_blocked, lookup_session_tx},
};
use crate::error::{ApiError, ApiResult};
use crate::hub::KillSelector;
use crate::state::{AppState, Effect};
use crate::store::{
    Table, WriteTx,
    tables::{self, AccountKind},
};

const PREFIX: &[u8] = b"plaintext/enrollment/1/";
const NAME: &str = "Plaintext enrollment (server)";

fn unavailable() -> ApiError {
    ApiError::internal(
        "plaintext enrollment unavailable, check the paired account and database backup",
    )
}

fn disabled() -> ApiError {
    ApiError::invalid("Plaintext enrollment is disabled or the enrollment signer was removed")
}

/// External requests cannot use the issuer as a general-purpose signer, add
/// keys with the reserved role or give the server access to other keys.
pub(super) fn check_external_entry(chain: &AccountState, entry: &ChainEntry) -> ApiResult<()> {
    let issuer = |d: &DeviceId| chain.plaintext_issuer(d);
    let reserved = |id: &KeyId| chain.key(id).is_some_and(|k| k.plaintext_only());
    if matches!(entry.signer,Signer::Device(d) if issuer(&d))
        || match &entry.body {
            ChainBody::EnrollDevice(e) => {
                e.client_id == PLAINTEXT_ISSUER || e.grants.iter().any(|g| reserved(&g.key_id))
            }
            ChainBody::AddKey(e) => {
                e.label == PLAINTEXT_ISSUER || e.grants.iter().any(|g| issuer(&g.device_id))
            }
            ChainBody::GrantKey(e) => reserved(&e.key_id) || issuer(&e.device_id),
            ChainBody::RotateKey(e) => {
                reserved(&e.key_id) || e.grants.iter().any(|g| issuer(&g.device_id))
            }
            _ => false,
        }
    {
        return Err(ApiError::invalid("Reserved plaintext enrollment role"));
    }
    Ok(())
}

struct Authority {
    id: DeviceId,
    signing: SigKeyPair,
    key: KemKeyPair,
}

impl Authority {
    fn key_id(&self) -> KeyId {
        ids::key_id(self.key.public_key().as_bytes())
    }

    fn append(
        &self,
        tx: &mut dyn WriteTx,
        chain: &mut AccountState,
        body: ChainBody,
    ) -> ApiResult<()> {
        let mut entry = ChainEntry {
            n: chain.len(),
            sig: Bytes::default(),
            body,
            prev: Hash32(chain.head_hash().0),
            suite: 1,
            signer: Signer::Device(self.id),
            account_id: chain.account_id(),
        };
        entry.sign(&self.signing).map_err(|_| unavailable())?;
        let bytes = entry.to_cbor();
        chain.apply(&bytes).map_err(|_| unavailable())?;
        tables::chain::T.put(
            tx,
            &tables::chain::key(&entry.account_id.0, entry.n),
            &bytes,
        )?;
        Ok(())
    }

    fn wrapped(&self, chain: &AccountState, device: DeviceId) -> ApiResult<Bytes> {
        let target = chain.device(&device).ok_or_else(ApiError::unauthorized)?;
        let ad = KemWrapAd::AccountKeyToDevice {
            account_id: chain.account_id().0,
            key_id: self.key_id().0,
            generation: 0,
            device_id: device.0,
        };
        kem_wrap(&target.dkem_public, self.key.seed().expose_secret(), &ad)
            .map(Bytes)
            .map_err(|_| unavailable())
    }

    fn provision(
        tx: &mut dyn WriteTx,
        chain: &mut AccountState,
        row: &[u8],
        device: DeviceId,
    ) -> ApiResult<Self> {
        // Never replace a missing or revoked authority with a new empty key.
        if chain.keys().any(|k| k.plaintext_only())
            || chain
                .devices()
                .any(|d| chain.plaintext_issuer(&d.device_id))
        {
            return Err(unavailable());
        }
        let (id, keys) = DeviceKeys::generate().map_err(|_| unavailable())?;
        let public = keys.kem.public_key().as_bytes().to_vec();
        // The signer's login KEM private key is discarded. It cannot log
        // into Sync, even after restoring the authority from a backup.
        let authority = Self {
            id: DeviceId(id),
            signing: keys.sig,
            key: KemKeyPair::generate().map_err(|_| unavailable())?,
        };
        authority.append(
            tx,
            chain,
            ChainBody::EnrollDevice(EnrollDeviceBody {
                device: ChainDevice {
                    label: NAME.into(),
                    device_id: authority.id,
                    dkem_public: Bytes(public),
                    dsig_public: Bytes(authority.signing.public_key().as_bytes().to_vec()),
                },
                grants: vec![],
                client_id: PLAINTEXT_ISSUER.into(),
            }),
        )?;
        let mut grants = Vec::new();
        for recipient in [authority.id, device] {
            grants.push(HolderGrant {
                device_id: recipient,
                wrapped_private: authority.wrapped(chain, recipient)?,
            });
        }
        grants.sort_by_key(|g| g.device_id);
        authority.append(
            tx,
            chain,
            ChainBody::AddKey(AddKeyBody {
                label: PLAINTEXT_ISSUER.into(),
                grants,
                key_id: authority.key_id(),
                public: Bytes(authority.key.public_key().as_bytes().to_vec()),
                recoverable: false,
                wrapped_to_primary: None,
            }),
        )?;
        let mut record = Zeroizing::new(Vec::with_capacity(80));
        record.extend_from_slice(&id);
        record.extend_from_slice(authority.signing.seed().expose_secret());
        record.extend_from_slice(authority.key.seed().expose_secret());
        tx.put(Table::Host, row, &record)?;
        Ok(authority)
    }

    fn restore(chain: &AccountState, bytes: &[u8]) -> ApiResult<Self> {
        if bytes.len() != 80 {
            return Err(unavailable());
        }
        let seed = |b: &[u8]| KeySeed::from_slice(b).map_err(|_| unavailable());
        let issuer = Self {
            id: DeviceId(bytes[..16].try_into().unwrap()),
            signing: SigKeyPair::from_seed(&seed(&bytes[16..48])?),
            key: KemKeyPair::from_seed(&seed(&bytes[48..])?),
        };
        if !chain.plaintext_issuer(&issuer.id)
            || !chain
                .device(&issuer.id)
                .is_some_and(|d| d.dsig_public == *issuer.signing.public_key())
            || !chain
                .key(&issuer.key_id())
                .is_some_and(|k| k.plaintext_only() && k.current().generation == 0)
        {
            return Err(unavailable());
        }
        if !chain.device_current(&issuer.id) || !chain.holds_key(&issuer.id, &issuer.key_id()) {
            return Err(disabled());
        }
        Ok(issuer)
    }
}

pub async fn enroll(state: &AppState, ctx: &SessionCtx) -> ApiResult<PlaintextAccess> {
    if !state.cfg.spaces.plaintext_login || !state.cfg.spaces.allow_plaintext {
        return Err(disabled());
    }
    if ctx.kind != AccountKind::Person {
        return Err(ApiError::unauthorized());
    }
    let st = state.clone();
    let ctx = ctx.clone();
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            let session = lookup_session_tx(&st.chains, tx, &ctx.token_hash, st.now_ms())?.ctx;
            let account = session.account_id;
            let device = DeviceId(session.device_id);
            let verified = st
                .chains
                .load(tx, &account)?
                .ok_or_else(ApiError::unauthorized)?;
            if account != ctx.account_id
                || device.0 != ctx.device_id
                || verified.machine_owner().is_some()
                || !verified.device_current(&device)
                || verified.plaintext_issuer(&device)
            {
                return Err(ApiError::unauthorized());
            }
            let mut chain = (*verified).clone();
            let row = [PREFIX, &account].concat();
            let issuer = if let Some(raw) = tx.get(Table::Host, &row)? {
                let authority = Authority::restore(&chain, &Zeroizing::new(raw))?;
                if device_blocked(tx, &account, &authority.id.0)? {
                    return Err(disabled());
                }
                if !chain.holds_key(&device, &authority.key_id()) {
                    let grant = GrantKeyBody {
                        key_id: authority.key_id(),
                        device_id: device,
                        generation: 0,
                        wrapped_private: authority.wrapped(&chain, device)?,
                    };
                    authority.append(tx, &mut chain, ChainBody::GrantKey(grant))?;
                }
                authority
            } else {
                Authority::provision(tx, &mut chain, &row, device)?
            };
            let mut effects = Vec::new();
            if chain.len() != verified.len() {
                st.chains.store(tx, &chain)?;
                effects.push(Effect::Reauth(KillSelector::Account(account)));
            }
            let result = PlaintextAccess {
                account_id: chain.account_id(),
                device_id: device,
                key_id: issuer.key_id(),
                issuer: issuer.id,
            };
            receipt.json(tx, &result)?;
            Ok((result, effects))
        })
        .await
}
