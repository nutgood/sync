//! Placement is operator metadata, separate from the signed confidentiality
//! profile. Existing spaces never consult defaults. Each object generation and
//! cleanup intent carries its own immutable destination, even during a move.
#[cfg(not(target_arch = "wasm32"))]
mod attach;
#[cfg(not(target_arch = "wasm32"))]
mod config;
#[cfg(not(target_arch = "wasm32"))]
mod control;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod moves;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use control::{Change, ControlError, OperatorPage, OperatorSpace};
#[cfg(not(target_arch = "wasm32"))]
pub use moves::{Progress, Stage};
#[cfg(not(target_arch = "wasm32"))]
pub use native::restore::{RestoreReview, verify_native_restore};
#[cfg(target_os = "linux")]
mod disk;
#[cfg(target_os = "linux")]
mod roots;
#[cfg(target_os = "linux")]
pub use crate::filesystem::native::prepare_native_source;
#[cfg(target_os = "linux")]
pub(crate) use config::Mount;
#[cfg(target_os = "linux")]
pub(crate) use disk::mount_kind;
#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(not(target_arch = "wasm32"))]
use crate::blob::s3::S3BlobStore;
use crate::store::tables::{decode_row, encode_row};
use crate::{
    ApiError, ApiResult, BlobError, BlobStore, Config, MetaStore, ReadTx, StorageOpenError,
    StoreError, Table, WriteTx,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::{Dir, KeyRange, run_read, run_write};
use fsync_proto::{Confidentiality, api::SpacePolicy};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

type Space = [u8; 16];
type Account = [u8; 32];
type PoolId = [u8; 16];
#[cfg(not(target_arch = "wasm32"))]
const REGISTRY: &[u8] = b"storage/pool/1/";
const BINDING: &[u8] = b"storage/space/1/";
const USER: &[u8] = b"storage/user/1/";

#[cfg(not(target_arch = "wasm32"))]
fn invalid(detail: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(format!("storage pools: {detail}"))
}

fn pool_id(name: &str) -> PoolId {
    blake3::hash(name.as_bytes()).as_bytes()[..16]
        .try_into()
        .unwrap()
}

fn get<T: serde::de::DeserializeOwned>(
    tx: &mut (impl ReadTx + ?Sized),
    prefix: &[u8],
    id: &[u8],
) -> Result<Option<T>, StoreError> {
    tx.get(Table::Host, &[prefix, id].concat())?
        .map(|v| decode_row(Table::Host, &v))
        .transpose()
}

fn put<T: Serialize>(
    tx: &mut (impl WriteTx + ?Sized),
    prefix: &[u8],
    id: &[u8],
    v: &T,
) -> Result<(), StoreError> {
    tx.put(
        Table::Host,
        &[prefix, id].concat(),
        &encode_row(Table::Host, v)?,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Target {
    #[serde(with = "serde_bytes")]
    pool: PoolId,
    #[serde(with = "serde_bytes")]
    space: Space,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub pool: String,
    #[serde(default)]
    pub layout: Layout,
}

pub use fsync_proto::native::Layout;

impl Assignment {
    fn target(&self, space: Space) -> Target {
        Target {
            pool: pool_id(&self.pool),
            space,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    pub home: Option<Confidentiality>,
    pub e2ee: Option<Assignment>,
    pub plaintext: Option<Assignment>,
}

impl Defaults {
    fn overlay(&mut self, other: &Defaults) {
        if let Some(profile) = other.home {
            self.home = Some(profile);
        }
        if other.e2ee.is_some() {
            self.e2ee.clone_from(&other.e2ee);
        }
        if other.plaintext.is_some() {
            self.plaintext.clone_from(&other.plaintext);
        }
    }

    fn for_profile(self, mode: Confidentiality) -> Option<Assignment> {
        match mode {
            Confidentiality::Plaintext => self.plaintext,
            Confidentiality::E2ee => self.e2ee,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[cfg(not(target_arch = "wasm32"))]
struct Record {
    #[serde(with = "serde_bytes")]
    location: [u8; 32],
    #[serde(with = "serde_bytes")]
    identity: [u8; 32],
    active: bool,
}

#[cfg(not(target_arch = "wasm32"))]
enum Backend {
    #[cfg(target_os = "linux")]
    Disk(disk::Disk),
    S3(S3BlobStore),
}

#[cfg(not(target_arch = "wasm32"))]
impl Backend {
    fn store(&self, space: &Space) -> Arc<dyn BlobStore> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(disk) => disk.for_space(space),
            Self::S3(s3) => Arc::new(s3.for_space(space)),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct PoolInfo {
    pub name: String,
    pub medium: &'static str,
    /// Whether this API process can currently use the pool.
    pub available: bool,
}

#[derive(Default)]
pub struct Pools {
    #[cfg(not(target_arch = "wasm32"))]
    backends: BTreeMap<PoolId, Arc<attach::Slot>>,
    names: BTreeMap<String, PoolInfo>,
    defaults: Defaults,
    configured: BTreeMap<Account, Defaults>,
    #[cfg(not(target_arch = "wasm32"))]
    imports: native::sources::Catalog,
    #[cfg(not(target_arch = "wasm32"))]
    passes: native::Passes,
    /// One check for a return to the installation volume, even if a hard
    /// mount stops responding after the operator's request times out.
    #[cfg(not(target_arch = "wasm32"))]
    volume_probe: Arc<tokio::sync::Mutex<()>>,
    /// Directory rows loaded by native passes, to test how work scales.
    #[cfg(feature = "testing")]
    pub view_rows: std::sync::atomic::AtomicU64,
    #[cfg(feature = "testing")]
    pub import_checks: std::sync::atomic::AtomicU64,
    #[cfg(feature = "testing")]
    pub export_reads: std::sync::atomic::AtomicU64,
}

impl Pools {
    #[cfg(not(target_arch = "wasm32"))]
    fn validate(&self, policy: SpacePolicy, defaults: &Defaults) -> Result<(), StoreError> {
        if defaults.home.is_some_and(|mode| !policy.allows(mode)) {
            return Err(invalid(
                "home default is disabled by the server space policy",
            ));
        }
        for assignment in [&defaults.e2ee, &defaults.plaintext].into_iter().flatten() {
            if !self.names.contains_key(&assignment.pool) {
                return Err(invalid("assignment refers to an unknown storage pool"));
            }
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn from_settings(cfg: &Config, settings: &config::Settings) -> Result<Self, StoreError> {
        let mut pools = Self {
            defaults: settings.defaults.clone(),
            imports: native::sources::Catalog::new(settings)?,
            passes: native::Passes::new(settings.native.idle_ms()?),
            ..Self::default()
        };
        for (name, driver) in &settings.pools {
            pools.names.insert(
                name.clone(),
                PoolInfo {
                    name: name.clone(),
                    medium: driver.medium(),
                    available: false,
                },
            );
        }
        pools.validate(cfg.spaces, &pools.defaults)?;
        for (name, tenant) in &settings.tenants {
            if !config::valid_name(name) || tenant.accounts.is_empty() {
                return Err(invalid(
                    "a tenant needs a valid name and at least one Sync account",
                ));
            }
            pools.validate(cfg.spaces, &tenant.defaults)?;
            for value in &tenant.accounts {
                if pools
                    .configured
                    .insert(config::account(value)?, tenant.defaults.clone())
                    .is_some()
                {
                    return Err(invalid("assign each account to only one tenant"));
                }
            }
        }
        for (value, defaults) in &settings.users {
            pools.validate(cfg.spaces, defaults)?;
            pools
                .configured
                .entry(config::account(value)?)
                .or_default()
                .overlay(defaults);
        }
        Ok(pools)
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) async fn open(_: &Config, _: Arc<dyn MetaStore>) -> Result<Self, StorageOpenError> {
        // Embedded hosts only use the BlobStore passed to Server::new.
        Ok(Self::default())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn open(
        cfg: &Config,
        db: Arc<dyn MetaStore>,
    ) -> Result<Self, StorageOpenError> {
        let settings = config::Settings::load(cfg)?;
        let mut pools = Self::from_settings(cfg, &settings)?;
        native::check_imports(db.clone(), &pools.imports).await?;
        // Removing a configured pool could strand live or retired generations.
        // Do this check even when the operator accidentally omitted the file.
        let pinned = run_read(db.clone(), |tx| {
            tx.scan(
                Table::Host,
                KeyRange::prefix(REGISTRY, &mut Vec::new()),
                65,
                Dir::Asc,
            )
        })
        .await?;
        for (k, v) in pinned {
            let name = std::str::from_utf8(&k[REGISTRY.len()..])
                .map_err(|_| invalid("invalid pool record"))?;
            let record: Record = decode_row(Table::Host, &v)?;
            if !record.active && !settings.pools.contains_key(name) {
                // An interrupted first attach cannot have accepted a space.
                continue;
            }
            let driver = settings
                .pools
                .get(name)
                .ok_or_else(|| invalid(format!("restore the configuration of pool {name}")))?;
            if record.active && record.location != driver.fingerprint()? {
                return Err(invalid(format!(
                    "pool {name} changed location; create a new pool and migrate the space"
                ))
                .into());
            }
        }
        let mut attached = Vec::new();
        for (name, driver) in settings.pools {
            let id = pool_id(&name);
            let location = driver.fingerprint()?;
            let identity = crate::ids::random_bytes::<32>()
                .map_err(|_| invalid("pool identity unavailable"))?;
            let key = name.clone();
            let record = run_write(db.clone(), move |tx| {
                if let Some(r) = get::<Record>(tx, REGISTRY, key.as_bytes())? {
                    if r.location == location {
                        return Ok(r);
                    }
                    if r.active {
                        return Err(invalid("pool location changed concurrently"));
                    }
                    // The first attach never finished, so the pool is still
                    // empty and the operator may correct its location. A new
                    // identity fences a server using the previous settings.
                    tx.delete(Table::Host, &attach::volume_key(&id))?;
                }
                let pending = Record {
                    location,
                    identity,
                    active: false,
                };
                put(tx, REGISTRY, key.as_bytes(), &pending)?;
                Ok(pending)
            })
            .await?;
            let slot = Arc::new(attach::Slot::new(
                name.clone(),
                driver,
                record.identity,
                db.clone(),
            ));
            if record.active {
                attached.push(slot.clone());
            } else {
                slot.enroll().await?;
                run_write(db.clone(), move |tx| {
                    let mut r: Record = get(tx, REGISTRY, name.as_bytes())?
                        .ok_or_else(|| invalid("lost pool record"))?;
                    if r.identity != record.identity || r.location != location {
                        return Err(invalid("pool changed during attachment"));
                    }
                    r.active = true;
                    put(tx, REGISTRY, name.as_bytes(), &r)
                })
                .await?;
            }
            if pools.backends.insert(id, slot).is_some() {
                return Err(invalid("duplicate storage pool ID").into());
            }
        }
        // A pool that has held data may be offline. Its spaces fail until it
        // returns. Every other space must stay reachable after a restart.
        let probes = attached.iter().map(|slot| slot.probe());
        for result in futures_util::future::join_all(probes).await {
            if let Err(e @ StorageOpenError::Store(_)) = result {
                return Err(e);
            }
        }
        Ok(pools)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn list(&self) -> impl Iterator<Item = PoolInfo> {
        self.names.values().map(|pool| PoolInfo {
            available: self
                .backends
                .get(&pool_id(&pool.name))
                .is_some_and(|slot| slot.available()),
            ..pool.clone()
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn has_imports(&self) -> bool {
        !self.imports.is_empty()
    }

    pub(crate) fn enabled(&self) -> bool {
        !self.names.is_empty()
    }

    /// Check every pool now and attach those that came back.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn check(&self) -> Result<(), StorageOpenError> {
        let probes = self.backends.values().map(|slot| slot.probe());
        futures_util::future::join_all(probes)
            .await
            .into_iter()
            .collect()
    }

    /// Pools this process can and cannot use, as of the last check.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn health(&self) -> (usize, usize) {
        let up = self.backends.values().filter(|s| s.available()).count();
        (up, self.backends.len() - up)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn watch(&self) {
        futures_util::future::join_all(self.backends.values().map(|slot| slot.watch())).await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn backend(&self, pool: &PoolId) -> Result<Arc<Backend>, BlobError> {
        self.backends
            .get(pool)
            .ok_or(BlobError::Config("unknown storage pool"))?
            .backend()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn resolve(&self, target: Target) -> Result<Arc<dyn BlobStore>, BlobError> {
        Ok(self.backend(&target.pool)?.store(&target.space))
    }

    #[cfg(target_arch = "wasm32")]
    pub fn resolve(&self, _: Target) -> Result<Arc<dyn BlobStore>, BlobError> {
        Err(BlobError::Config("unknown storage pool"))
    }

    fn effective(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        owner: Option<&Account>,
    ) -> Result<Defaults, StoreError> {
        let mut result = self.defaults.clone();
        if let Some(owner) = owner {
            if let Some(defaults) = self.configured.get(owner) {
                result.overlay(defaults);
            }
            if self.enabled()
                && let Some(defaults) = get::<Defaults>(tx, USER, owner)?
            {
                result.overlay(&defaults);
            }
        }
        Ok(result)
    }

    pub(crate) fn policy(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        mut base: SpacePolicy,
        owner: Option<&Account>,
    ) -> ApiResult<SpacePolicy> {
        if let Some(home) = self.effective(tx, owner)?.home {
            if !base.allows(home) {
                return Err(ApiError::invalid("assigned home profile is disabled"));
            }
            base.home = home;
        }
        Ok(base)
    }

    pub(crate) fn bind_new(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        space: Space,
        owner: Account,
        parent: Option<Space>,
        mode: Confidentiality,
    ) -> ApiResult<()> {
        if !self.enabled() {
            return Ok(());
        }
        let assignment = if let Some(parent) = parent {
            // Enforce this in the genesis transaction, including for older
            // clients and while the first publication is still in progress.
            #[cfg(not(target_arch = "wasm32"))]
            if native::imported(tx, &parent)? {
                return Err(ApiError::invalid(
                    "Share the whole imported space or make a copy outside it before sharing.",
                ));
            }
            // Folder grants stay with the parent, including legacy storage.
            get::<Assignment>(tx, BINDING, &parent)?
        } else {
            self.effective(tx, Some(&owner))?.for_profile(mode)
        };
        if let Some(assignment) = assignment {
            if !self.names.contains_key(&assignment.pool) {
                return Err(ApiError::unavailable());
            }
            put(tx, BINDING, &space, &assignment)?;
        }
        Ok(())
    }

    pub(crate) fn target(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        space: Space,
    ) -> ApiResult<Option<Target>> {
        if !self.enabled() {
            return Ok(None);
        }
        get::<Assignment>(tx, BINDING, &space)?
            .map(|assignment| {
                if !self.names.contains_key(&assignment.pool) {
                    return Err(ApiError::unavailable());
                }
                Ok(assignment.target(space))
            })
            .transpose()
    }
}
