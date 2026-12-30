//! Machine accounts and delegation (spec 4.2 and 7.9).
//!
//! A service uses its **own** host, store and key pairs, without an ID token source.
//! Call [`Sync::prepare_machine`] there. Deliver the signed public [`MachineRegistration`]
//! to the owner's app, compare its account ID, then [register](Machines::register) it.
//! Registration alone provides no access. Grant a space, a [subtree](crate::Node::delegate_machine)
//! or the configured [namespace](Machines::delegate_namespace) separately.
//!
//! The machine opens its own store with [`Sync::open`] like any other client, then calls
//! [`Sync::flush`] or [`Sync::run`] to discover its grants. It never needs an owner key,
//! device enrollment, recovery secret or the owner's session.

mod grants;
mod namespace;

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use fsync_crypto::device::DeviceKeys;
use fsync_crypto::kem::KemKeyPair;
use fsync_proto::api::{AccountCreateRequest, MachineTag};
use fsync_proto::chain::state::AccountState;
use fsync_proto::chain::{
    ChainBody, ChainEntry, CreateBody, PrimaryKey, RegisterMachineBody, RevokeMachineBody, Signer,
};
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{self, AccountId, DeviceId, Hash32};
use fsync_proto::json::B64;

use crate::account::build::{EntrySigner, append_entry, chain_device};
use crate::account::chain::{fetch_chain, load_chain};
use crate::account::{install_identity, put_akey, put_device, put_identity};
use crate::api::Auth;
use crate::inner::Inner;
use crate::store::{
    ChainPinRecord, IdentityRecord, IdentityState, chain_key, put_rec, secret_key, table,
};
use crate::{Error, Sync, TamperCheck, TamperReport, WriteBatch};

pub use grants::{MachineGrant, MachineMember};
pub(crate) use namespace::maintain;
pub use namespace::{Maintenance, NamespaceAccess, NamespaceRoot};

/// Verified, self-signed first chain entry. The serialized bytes contain only public data.
/// Authenticate the requested account ID out of band before granting it access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineRegistration {
    entry: Vec<u8>,
    owner: AccountId,
    account: AccountId,
    device: DeviceId,
    label: String,
}

/// Public transport envelope for file-based registration. The origin and
/// namespace prevent a mix-up between deployments. Only the entry itself
/// is signed. Always compare the derived account ID with the operator.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistrationFile {
    format: String,
    origin: String,
    namespace: String,
    entry: B64,
}

impl MachineRegistration {
    /// A shareable JSON document containing no private keys or bearer tokens.
    pub fn request_json(&self, origin: &str, namespace: &str) -> Result<String, Error> {
        serde_json::to_string_pretty(&RegistrationFile {
            format: "fsync-service-v1".into(),
            origin: origin.into(),
            namespace: namespace.into(),
            entry: B64(self.entry.clone()),
        })
        .map_err(|_| invalid("could not encode the service request"))
    }

    /// Check the public envelope, the signed entry, and its intended owner.
    /// This never performs a network request to a URL supplied in the file.
    pub fn from_request_json(
        json: &str,
        origin: &str,
        namespace: &str,
        owner: AccountId,
    ) -> Result<Self, Error> {
        if json.len() > 64 * 1024 {
            return Err(invalid("service request exceeds 64 KiB"));
        }
        let file: RegistrationFile = serde_json::from_str(json)
            .map_err(|_| invalid("choose a service request created by fsync-service"))?;
        if file.format != "fsync-service-v1" {
            return Err(invalid("unsupported service request version"));
        }
        if file.origin != origin || file.namespace != namespace {
            return Err(invalid(
                "service request belongs to a different server or namespace",
            ));
        }
        let request = Self::from_bytes(&file.entry.0)?;
        if request.owner() != owner {
            return Err(invalid("service request belongs to a different owner"));
        }
        Ok(request)
    }

    /// Decode the public transport bytes from [`Self::as_bytes`], checking the signature,
    /// suite, device ID, primary key and owner. A human account is never a service.
    pub fn from_bytes(entry: &[u8]) -> Result<Self, Error> {
        let (registration, _) = Self::parse(entry)?;
        Ok(registration)
    }

    fn parse(entry: &[u8]) -> Result<(Self, AccountState), Error> {
        // Suite 1's fixed public keys, signature and bounded device label fit in 16 KiB.
        if entry.len() > 16 * 1024 {
            return Err(invalid("machine registration too large"));
        }
        let (chain, _) = AccountState::genesis(entry)
            .map_err(|_| invalid("invalid machine registration signature or keys"))?;
        let owner = chain
            .machine_owner()
            .filter(|id| !id.is_zero())
            .ok_or_else(|| invalid("expected a machine account with an owner"))?;
        let first = chain
            .devices()
            .next()
            .ok_or_else(|| invalid("missing service device"))?;
        let request = Self {
            entry: entry.to_vec(),
            owner,
            account: chain.account_id(),
            device: first.device_id,
            label: first.label.clone(),
        };
        Ok((request, chain))
    }

    /// Canonical signed registration for transfer to the owner.
    pub fn as_bytes(&self) -> &[u8] {
        &self.entry
    }

    /// The machine's account ID, derived from the complete signed entry.
    pub fn account_id(&self) -> AccountId {
        self.account
    }

    /// The account that may register the machine.
    pub fn owner(&self) -> AccountId {
        self.owner
    }

    /// The machine's initial device ID, independent of the owner's devices.
    pub fn device_id(&self) -> DeviceId {
        self.device
    }

    /// The machine's self-reported device label. The owner chooses their own label.
    pub fn device_label(&self) -> &str {
        &self.label
    }
}

/// The owner's signed record of a service. Revoked records remain for attribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineInfo {
    /// Distinct machine account.
    pub account_id: AccountId,
    /// Label chosen by the registering owner.
    pub label: String,
    /// Whether the registration has been revoked.
    pub revoked: bool,
}

/// Registration and delegation on the owner's client.
#[derive(Clone)]
pub struct Machines {
    inner: Rc<Inner>,
}

impl Sync {
    /// The owner-side API. A primary-key holder registers and revokes services.
    pub fn machines(&self) -> Machines {
        Machines {
            inner: self.inner.clone(),
        }
    }

    /// On the machine, create and durably commit a new identity **before** returning
    /// the public registration. Repeating the call returns the same registration, even
    /// after a restart. Requires a separate store and no ID token source.
    ///
    /// `Ready` means the local keys exist. The owner must [register](Machines::register)
    /// this public request before the server will accept a machine session.
    pub async fn prepare_machine(&self, owner: AccountId) -> Result<MachineRegistration, Error> {
        let inner = &self.inner;
        let _lock = inner.account_lock.lock().await;
        if owner.is_zero() || inner.host.id_tokens.is_some() {
            return Err(invalid(
                "use a separate machine host without an ID token source and name its owner",
            ));
        }
        let identity = inner.identity_rec.borrow().clone();
        if let Some(identity) = identity {
            let bytes = inner
                .db
                .get(table::CHAIN, &chain_key(&identity.account_id, 0))
                .await?
                .ok_or_else(|| invalid("this replica already has a different identity"))?;
            let request = MachineRegistration::from_bytes(&bytes)?;
            if request.owner != owner
                || request.account != identity.account_id
                || request.device != identity.device_id
            {
                return Err(invalid(
                    "this replica belongs to a different machine or owner",
                ));
            }
            return Ok(request);
        }
        if inner.db.secret(secret_key::PENDING_SIGNUP).await?.is_some()
            || inner.enrollment.borrow().is_some()
            || self.devices().removed().await?
        {
            return Err(invalid("use a fresh store for a machine account"));
        }

        let (_, device) = DeviceKeys::generate()?;
        let primary = KemKeyPair::generate()?;
        let key_id = ids::key_id(primary.public_key().as_bytes());
        let device_id = DeviceId(device.device_id());
        let mut entry = ChainEntry {
            n: 0,
            sig: Bytes::default(),
            body: ChainBody::Create(CreateBody {
                device: chain_device(&device, &inner.config.device_label),
                primary: PrimaryKey {
                    key_id,
                    public: Bytes(primary.public_key().as_bytes().to_vec()),
                },
                machine_owner: Some(owner),
                master_public: None,
                master_kem_public: None,
            }),
            prev: Hash32::default(),
            suite: 1,
            signer: Signer::Device(device_id),
            account_id: AccountId::default(),
        };
        entry.sign(&device.sig)?;
        let (request, chain) = MachineRegistration::parse(&entry.to_cbor())?;
        let account_id = request.account;
        let identity = IdentityRecord {
            account_id,
            device_id,
            state: IdentityState::Ready,
            email: None,
        };
        let mut batch = WriteBatch::default();
        put_identity(&mut batch, &identity);
        put_device(&mut batch, &device);
        put_akey(&mut batch, &key_id, 0, &primary);
        batch.put(
            table::CHAIN,
            chain_key(&account_id, 0),
            request.entry.clone(),
        );
        put_rec(
            &mut batch,
            table::CHAIN_PIN,
            account_id.0,
            &ChainPinRecord {
                n: 0,
                hash: chain.head_hash(),
            },
        );
        inner.db.commit(batch).await?;
        inner
            .chains
            .borrow_mut()
            .insert(account_id, Arc::new(chain));
        let keys = BTreeMap::from([((key_id, 0), Rc::new(primary))]);
        install_identity(inner, identity, device, keys);
        Ok(request)
    }
}

fn invalid(message: &str) -> Error {
    Error::InvalidArgument(message.to_owned())
}

fn require_owner(chain: &AccountState, device: &DeviceId) -> Result<(), Error> {
    if chain.machine_owner().is_some() || !chain.is_primary_holder(device) {
        return Err(invalid(
            "registration requires a primary-key device of the owner",
        ));
    }
    Ok(())
}

impl Machines {
    /// Resolve a version author's machine label using only verified local
    /// chains. An unknown author has no attribution. A known machine without
    /// a registration label falls back to its original signed device label.
    pub async fn attribution(&self, author: AccountId) -> Result<Option<String>, Error> {
        self.inner.ready_identity()?;
        if author.is_zero() {
            return Ok(None);
        }
        let Some(chain) = load_chain(&self.inner, &author).await? else {
            return Ok(None);
        };
        let Some(owner) = chain.machine_owner() else {
            return Ok(None);
        };
        if let Some(c) = load_chain(&self.inner, &owner).await?
            && let Some((_, m)) = c.machines().find(|(a, _)| **a == author)
        {
            return Ok(Some(m.label.clone()));
        }
        Ok(chain
            .devices()
            .find(|d| d.enrolled_n == 0)
            .map(|d| d.label.clone()))
    }

    /// Record the service in the owner's chain, then create its account via the owner's
    /// session. Repeat with identical bytes and label if either reply is lost. An old
    /// registration can never silently reactivate a revoked service.
    pub async fn register(
        &self,
        request: &MachineRegistration,
        label: &str,
    ) -> Result<AccountId, Error> {
        let inner = &self.inner;
        let _lock = inner.account_lock.lock().await;
        let id = inner.ready_identity()?;
        let owner = id.account_id();
        if request.owner != owner {
            return Err(invalid("registration belongs to a different owner"));
        }
        let label = label.trim();
        if label.is_empty()
            || label.len() > fsync_proto::chain::MAX_LABEL
            || label.chars().any(char::is_control)
        {
            return Err(invalid(
                "use a service label of 1 to 128 bytes without controls",
            ));
        }
        let account_id = request.account;
        let chain = fetch_chain(inner, &owner, Auth::Session).await?;
        require_owner(&chain, &id.device_id())?;
        if chain.device(&request.device).is_some() {
            return Err(invalid("the machine must use its own device keys"));
        }
        if let Some((_, info)) = chain.machines().find(|(a, _)| **a == account_id) {
            if info.revoked_n.is_some() || info.label != label {
                return Err(invalid("registration was revoked or the label changed"));
            }
        } else {
            let signer = EntrySigner::Device(id.device_id(), &id.creds.keys.sig);
            append_entry(inner, &owner, Auth::Session, &signer, |current| {
                require_owner(current, &id.device_id())?;
                if current.machines().any(|(a, _)| *a == account_id)
                    || current.device(&request.device).is_some()
                {
                    return Err(invalid("machine or device already registered"));
                }
                Ok(ChainBody::RegisterMachine(RegisterMachineBody {
                    account_id,
                    label: label.to_string(),
                }))
            })
            .await?;
        }
        let body = AccountCreateRequest::Machine {
            kind: MachineTag::Machine,
            entry: B64(request.entry.clone()),
        };
        // The fixed entry is content-idempotent on the server. New retries use
        // a new transport key, so a stale response cannot bypass a revocation.
        let created = inner
            .api
            .account_create(&body, &crate::retry::idempotency_key()?)
            .await?;
        if created.account_id != account_id {
            return Err(Error::tamper(TamperReport::account(
                account_id,
                TamperCheck::ServerResponse,
                "POST /v1/accounts returned another machine ID",
            )));
        }
        Ok(account_id)
    }

    /// List the owner's services using the verified account chain. Revoked services
    /// remain in the list so old writes can still be attributed to them.
    pub async fn list(&self) -> Result<Vec<MachineInfo>, Error> {
        let id = self.inner.ready_identity()?;
        let chain = crate::account::onboard::own_chain(&self.inner).await?;
        if chain.account_id() != id.account_id() {
            return Err(Error::NoAccount);
        }
        Ok(chain
            .machines()
            .map(|(account_id, m)| MachineInfo {
                account_id: *account_id,
                label: m.label.clone(),
                revoked: m.revoked_n.is_some(),
            })
            .collect())
    }

    /// End this service's sessions across the instance, then remove direct grants in
    /// spaces this client administers. Each removal rotates the affected subtree.
    /// Repeating the call resumes cleanup, including after a lost reply.
    ///
    /// Use [`crate::Space::remove_member`] instead to withdraw just one direct grant.
    pub async fn revoke(&self, account_id: AccountId) -> Result<Maintenance, Error> {
        let inner = &self.inner;
        {
            let _lock = inner.account_lock.lock().await;
            let id = inner.ready_identity()?;
            let owner = id.account_id();
            let chain = fetch_chain(inner, &owner, Auth::Session).await?;
            require_owner(&chain, &id.device_id())?;
            if !chain.machines().any(|(a, _)| *a == account_id) {
                return Err(Error::NotFound);
            }
            if chain.machine_registered(&account_id) {
                let signer = EntrySigner::Device(id.device_id(), &id.creds.keys.sig);
                append_entry(inner, &owner, Auth::Session, &signer, |current| {
                    require_owner(current, &id.device_id())?;
                    if !current.machine_registered(&account_id) {
                        return Err(Error::NotFound);
                    }
                    Ok(ChainBody::RevokeMachine(RevokeMachineBody { account_id }))
                })
                .await?;
            }
        }
        self.maintain().await
    }
}
