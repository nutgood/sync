//! One attachment per configured pool. An outage only affects the spaces on
//! that pool. Attaching again repeats every startup check, so a directory left
//! behind by a missing mount never receives data.
use super::{config::Driver, *};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Semaphore;

/// A probe that takes longer keeps running and counts as a failure until it ends.
const LIMIT: Duration = Duration::from_secs(10);
const HEALTHY: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(5);
/// A single lost request must not refuse a whole pool.
const MISSES: u8 = 2;

#[derive(Default)]
struct Current {
    backend: Option<Arc<Backend>>,
    misses: u8,
    /// Refuse work early while this is false. A hung mount would otherwise
    /// collect requests that hold upload and download slots of other pools.
    available: bool,
}

pub(super) struct Slot {
    name: String,
    id: PoolId,
    driver: Driver,
    #[cfg(target_os = "linux")]
    identity: [u8; 32],
    db: Arc<dyn MetaStore>,
    current: Mutex<Current>,
    // Held by the probe itself. A mount can block a thread for hours.
    probing: Arc<Semaphore>,
}

impl Slot {
    pub fn new(name: String, driver: Driver, _identity: [u8; 32], db: Arc<dyn MetaStore>) -> Self {
        Self {
            id: pool_id(&name),
            name,
            driver,
            #[cfg(target_os = "linux")]
            identity: _identity,
            db,
            current: Mutex::default(),
            probing: Arc::new(Semaphore::new(1)),
        }
    }

    fn current(&self) -> MutexGuard<'_, Current> {
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_bucket(&self) -> bool {
        matches!(self.driver, Driver::S3 { .. })
    }

    pub fn available(&self) -> bool {
        self.current().available
    }

    pub fn backend(&self) -> Result<Arc<Backend>, BlobError> {
        let current = self.current();
        current
            .backend
            .clone()
            .filter(|_| current.available)
            .ok_or(BlobError::Unavailable("access to a storage pool"))
    }

    async fn open(&self, first: bool) -> Result<Backend, StorageOpenError> {
        match &self.driver {
            Driver::S3 { config } => Ok(Backend::S3(
                S3BlobStore::named(config, self.db.clone(), volume_key(&self.id), !first).await?,
            )),
            #[cfg(target_os = "linux")]
            Driver::Filesystem { root, mount } => {
                let (root, mount, identity) = (root.clone(), *mount, self.identity);
                let disk = tokio::task::spawn_blocking(move || {
                    // The path may have been missing when settings were read.
                    if root.canonicalize()? != root {
                        return Err(BlobError::Config("a pool path cannot contain symlinks"));
                    }
                    disk::Disk::open(root, mount, identity, first)
                })
                .await
                .map_err(|_| invalid("filesystem attach task failed"))??;
                Ok(Backend::Disk(disk))
            }
            #[cfg(not(target_os = "linux"))]
            Driver::Filesystem { .. } => Err(invalid("filesystem pools require Linux").into()),
        }
    }

    fn install(&self, fresh: Backend) {
        let mut current = self.current();
        #[cfg(target_os = "linux")]
        if let (Some(old), Backend::Disk(new)) = (&current.backend, &fresh)
            && matches!(&**old, Backend::Disk(old) if old.same_volume(new))
        {
            return;
        }
        // Operations that started on the previous mount keep its identity and
        // fail. Only new ones use the remounted volume.
        current.backend = Some(Arc::new(fresh));
    }

    fn passed(&self) {
        let mut current = self.current();
        let recovered = !current.available;
        current.misses = 0;
        current.available = true;
        drop(current);
        if recovered {
            tracing::info!(pool = self.name, "storage pool available");
        }
    }

    fn failed(&self, error: &dyn std::fmt::Display) {
        let mut current = self.current();
        let first = current.misses == 0;
        current.misses = current.misses.saturating_add(1);
        if current.misses >= MISSES || current.backend.is_none() {
            current.available = false;
        }
        drop(current);
        if first {
            tracing::warn!(pool = self.name, "storage pool check failed: {error}");
        }
    }

    /// Bind a new pool. Unlike an outage this is a decision about where data
    /// goes, so any problem is fatal.
    pub async fn enroll(&self) -> Result<(), StorageOpenError> {
        let backend = self
            .open(true)
            .await
            .map_err(|e| invalid(format!("could not attach pool {}: {e}", self.name)))?;
        self.install(backend);
        self.passed();
        Ok(())
    }

    async fn refresh(&self) -> Result<(), StorageOpenError> {
        let attached = self.current().backend.clone();
        let result = match attached.as_deref() {
            Some(Backend::S3(s3)) => s3.check().await.map_err(Into::into),
            // Opening is the check. It also picks up a remounted volume.
            _ => self.open(false).await.map(|fresh| self.install(fresh)),
        };
        match &result {
            Ok(()) => self.passed(),
            Err(e) => self.failed(e),
        }
        result
    }

    /// Check the pool and attach it again if necessary.
    pub async fn probe(self: &Arc<Self>) -> Result<(), StorageOpenError> {
        self.probe_within(LIMIT).await
    }

    async fn probe_within(self: &Arc<Self>, limit: Duration) -> Result<(), StorageOpenError> {
        let slot = self.clone();
        let check = async {
            let permit = slot
                .probing
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| BlobError::Unavailable("a storage pool check"))?;
            let slot = slot.clone();
            tokio::spawn(async move {
                let _permit = permit;
                slot.refresh().await
            })
            .await
            .map_err(|_| BlobError::Unavailable("a storage pool check"))?
        };
        match tokio::time::timeout(limit, check).await {
            Ok(result) => result,
            Err(_) => {
                let e = BlobError::Unavailable("a storage pool check, no response in time");
                self.failed(&e);
                Err(e.into())
            }
        }
    }

    pub async fn watch(self: &Arc<Self>) {
        loop {
            let healthy = self.current().misses == 0;
            tokio::time::sleep(if healthy { HEALTHY } else { RETRY }).await;
            let _ = self.probe().await;
        }
    }
}

pub(super) fn volume_key(pool: &PoolId) -> Vec<u8> {
    [b"storage/s3/1/".as_slice(), pool].concat()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::tests::{configure, fixture};
    use super::*;

    #[tokio::test]
    async fn a_hung_mount_refuses_new_work_until_its_probe_returns() {
        let (_dir, cfg, db) = fixture();
        configure(&cfg, "");
        let pools = Pools::open(&cfg, db).await.unwrap();
        let slot = pools.backends[&pool_id("a")].clone();
        // A blocked system call keeps this permit for as long as it hangs.
        let hung = slot.probing.clone().acquire_owned().await.unwrap();
        for available in [true, false] {
            assert!(slot.probe_within(Duration::from_millis(20)).await.is_err());
            assert_eq!(slot.available(), available);
        }
        assert!(matches!(slot.backend(), Err(BlobError::Unavailable(_))));
        assert_eq!(pools.health(), (1, 1));
        drop(hung);
        slot.probe().await.unwrap();
        assert_eq!(pools.health(), (2, 0));
        assert!(slot.backend().is_ok());
    }
}
