//! Opt-in, server-readable spaces backed by ordinary directories.
//! No dependency on the opaque encrypted object store.
mod attributes;
mod capacity;
mod capture;
mod catalog;
mod checks;
pub(crate) mod config;
mod error;
mod journal;
mod migration;
pub(crate) mod native;
mod operations;
mod paths;
mod receipts;
mod receive;
mod salvage;
mod scan;
mod transfer;
mod uploads;

#[cfg(test)]
mod tests;

mod routes;

pub(crate) use routes::routes;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use fsync_proto::ErrorCode;
use fsync_proto::filesystem::{Access, Action, ROOT, Reply, Space};
use tokio::sync::Mutex;

use crate::auth::SessionCtx;
use crate::clock::Clock;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::{Config, ConfigError};
use catalog::Catalog;
use config::{Acl, Mapping, Settings};
use error::Result;
use uploads::Principal;

#[derive(Default)]
pub(crate) struct Service {
    spaces: BTreeMap<String, Mount>,
}

// Open each NAS on its own blocking worker. Keep the configured ACL
// discoverable when the media goes away, but never reuse an old directory
// handle after an unmount, replacement or stale NFS handle.
struct Slot {
    index: std::path::PathBuf,
    info: Arc<Mapping>,
    clock: Arc<dyn Clock>,
    current: Option<Catalog>,
}
impl Slot {
    fn get(&mut self) -> Result<&Catalog> {
        if self
            .current
            .as_ref()
            .is_some_and(|db| db.mounted().is_err())
        {
            self.current = None;
        }
        if self.current.is_none() {
            let result = (|| {
                let mut db = Catalog::open(&self.index, self.info.clone(), self.clock.clone())?;
                db.start()?;
                Ok::<_, error::Fault>(db)
            })();
            match result {
                Ok(db) => self.current = Some(db),
                Err(e) => {
                    tracing::warn!(space=%self.info.id,error=%e,"filesystem library offline");
                    return Err(error::Fault::Offline);
                }
            }
        }
        let db = self.current.as_ref().ok_or(error::Fault::Offline)?;
        db.recover()?;
        Ok(db)
    }
}
#[derive(Clone)]
struct Mount {
    info: Arc<Mapping>,
    acl: Acl,
    catalog: Arc<Mutex<Slot>>,
    copies: Arc<tokio::sync::Semaphore>,
    finishes: Arc<transfer::Gates<Mutex<()>>>,
    progress: Arc<transfer::Gates<receive::Progress>>,
    inbound: Arc<receive::Slots<16>>,
    verifier: Arc<Mutex<()>>,
    reviews: Arc<migration::Reviews>,
}

impl Service {
    pub async fn open(
        cfg: &Config,
        clock: Arc<dyn Clock>,
    ) -> std::result::Result<Self, ConfigError> {
        let Some(file) = cfg.filesystem_spaces_file.clone() else {
            return Ok(Self::default());
        };
        let data = cfg.data_dir.clone();
        let service = tokio::task::spawn_blocking(move || -> std::result::Result<Self, String> {
            let settings = Settings::load(&file, &data)?;
            let mut spaces = BTreeMap::new();
            for mapping in settings.space {
                let info = Arc::new(mapping);
                let acl = info.access()?;
                let db = Slot {
                    index: settings.index_directory.clone(),
                    info: info.clone(),
                    clock: clock.clone(),
                    current: None,
                };
                spaces.insert(
                    info.id.clone(),
                    Mount {
                        info,
                        acl,
                        catalog: Arc::new(Mutex::new(db)),
                        copies: Arc::new(tokio::sync::Semaphore::new(4)),
                        finishes: Arc::default(),
                        progress: Arc::default(),
                        inbound: Arc::default(),
                        verifier: Arc::default(),
                        reviews: Arc::default(),
                    },
                );
            }
            Ok(Self { spaces })
        })
        .await
        .map_err(|_| ConfigError::Invalid("filesystem startup interrupted".into()))?
        .map_err(ConfigError::Invalid)?;
        for mount in service.spaces.values() {
            tokio::spawn(background(
                Arc::downgrade(&mount.catalog),
                mount.info.clone(),
            ));
        }
        Ok(service)
    }
    pub fn list(&self, account: &[u8; 32]) -> Vec<Space> {
        self.spaces
            .values()
            .filter_map(|mount| {
                mount
                    .acl
                    .get(account)
                    .map(|role| mount.info.description(*role))
            })
            .collect()
    }
    fn get(&self, id: &str, session: &SessionCtx) -> ApiResult<(&Mount, Access)> {
        let mount = self.spaces.get(id).ok_or_else(ApiError::not_found)?;
        let access = mount
            .acl
            .get(&session.account_id)
            .copied()
            .ok_or_else(ApiError::not_found)?;
        Ok((mount, access))
    }
}

impl Mount {
    /// Queue in the async runtime before using a blocking I/O worker. Slow
    /// operations on one mount cannot exhaust all threads or lock another.
    async fn run<T: Send + 'static>(
        &self,
        state: &AppState,
        session: &SessionCtx,
        f: impl FnOnce(&Catalog) -> Result<T> + Send + 'static,
    ) -> ApiResult<T> {
        self.with_slot(state, session, move |slot| f(slot.get()?))
            .await
    }

    async fn with_slot<T: Send + 'static>(
        &self,
        state: &AppState,
        session: &SessionCtx,
        f: impl FnOnce(&mut Slot) -> Result<T> + Send + 'static,
    ) -> ApiResult<T> {
        let queued = Instant::now();
        let mut slot =
            tokio::time::timeout(Duration::from_secs(5), self.catalog.clone().lock_owned())
                .await
                .map_err(|_| ApiError::unavailable().retry_after(2))?;
        if queued.elapsed() >= Duration::from_millis(100) || state.now_ms() >= session.expires_ms {
            crate::auth::session::lookup_session(state, session.token_hash).await?;
        }
        tokio::task::spawn_blocking(move || f(&mut slot))
            .await
            .map_err(ApiError::internal)?
            .map_err(Into::into)
    }
}

fn authorize(access: Access, action: &Action) -> ApiResult<()> {
    use Action::*;
    match action {
        List { .. } | Changes { .. } | Versions { .. } => Ok(()),
        ReviewMigration | Usage | Purge { .. } | EmptyTrash { .. } if access != Access::Owner => {
            Err(ApiError::new(ErrorCode::NotAdmin))
        }
        _ if access == Access::Reader => Err(ApiError::new(ErrorCode::NotWriter)),
        _ => Ok(()),
    }
}

impl Catalog {
    fn start(&mut self) -> Result<()> {
        self.mounted()?;
        self.recover()?;
        self.expire()
    }
    #[cfg(test)]
    fn action(&self, user: &Principal, action: Action) -> Result<Reply> {
        self.apply(user, action, transfer::Ready::default())
    }
    fn apply(&self, user: &Principal, action: Action, mut ready: transfer::Ready) -> Result<Reply> {
        if !matches!(action, Action::Finish { .. }) {
            ready.protect(self)?;
        }
        use Action::*;
        Ok(match action {
            ReviewMigration => return self.review_migration(),
            Usage => Reply::Usage {
                usage: self.usage()?,
            },
            Uploads => self.uploads(user)?,
            List {
                parent,
                trash,
                after,
            } => {
                let scan = if !trash && after == 0 {
                    let result = self.reconcile(parent)?;
                    self.capture_small(parent)?;
                    result
                } else {
                    if !trash {
                        self.directory(parent)?;
                    }
                    (0, vec![])
                };
                self.page(parent, trash, after, scan)?
            }
            Changes { after } => self.changes(after)?,
            Versions { target } => self.versions(target)?,
            Mkdir { parent, name } => Reply::Entry {
                entry: self.mkdir(parent, name)?,
            },
            Move {
                target,
                parent,
                name,
            } => Reply::Entry {
                entry: self.relocate(target, parent, name)?,
            },
            Delete { target } => Reply::Entry {
                entry: self.delete(target)?,
            },
            Restore {
                target,
                version,
                parent,
                name,
            } => Reply::Entry {
                entry: self.restore_prepared(target, version, parent, name, ready)?,
            },
            Purge { target } => {
                self.purge(Some(target), None)?;
                Reply::Done
            }
            EmptyTrash { revision } => {
                self.purge(None, Some(revision))?;
                Reply::Done
            }
            Begin {
                parent,
                name,
                size,
                replace,
                modified,
            } => self.begin(user, parent, name, size, replace, modified)?,
            UploadStatus { upload } => self.status(user, upload)?,
            UploadChecksums {
                upload,
                offset,
                through,
            } => self.prefix(user, &upload, offset, through)?.checksums()?,
            Finish { upload, copy_as } => Reply::Entry {
                entry: self.finish_prepared(user, upload, copy_as, ready)?,
            },
            Cancel { upload } => {
                self.cancel(user, &upload)?;
                Reply::Done
            }
        })
    }
}

/// Scan one folder at a time and give interactive requests priority between
/// folders. Dropping the last Service releases the private locks.
async fn background(weak: Weak<Mutex<Slot>>, info: Arc<Mapping>) {
    loop {
        let mut queue = VecDeque::from([ROOT]);
        let mut seen = HashSet::new();
        let mut pass = capture::Pass::default();
        while let Some(parent) = queue.pop_front() {
            if !seen.insert(parent) {
                continue;
            }
            let Some(db) = weak.upgrade() else { return };
            let res = checks::background_folder(db, parent).await;
            match res {
                Ok((children, files)) => {
                    queue.extend(children);
                    for (node, size) in files {
                        if !pass.admits(size) {
                            continue;
                        }
                        let Some(catalog) = weak.upgrade() else {
                            return;
                        };
                        let result = capture_version(catalog, node, None).await;
                        pass.settle(&info.id, node, size, result);
                    }
                }
                Err(error::Fault::Missing | error::Fault::Conflict) => {}
                Err(e) => tracing::warn!(space=%info.id,error=%e,"filesystem rescan deferred"),
            }
            tokio::task::yield_now().await;
        }
        pass.finish(&info.id);
        loop {
            let Some(db) = weak.upgrade() else { return };
            let mut slot = db.lock_owned().await;
            let res = tokio::task::spawn_blocking(move || -> Result<usize> {
                let db = slot.get()?;
                let expired = db.expire_trash(128)?;
                Ok(db.clean(128)?.max(expired))
            })
            .await;
            match res {
                Ok(Ok(128)) => {}
                Ok(Ok(_)) => break,
                _ => {
                    tracing::warn!(space=%info.id,"private filesystem cleanup deferred");
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(info.scan_seconds)).await;
    }
}

// The slow path owns only file descriptors, never the catalog lock.
async fn capture_version(
    catalog: Arc<Mutex<Slot>>,
    node: u64,
    revision: Option<u64>,
) -> Result<()> {
    let mut slot = catalog.clone().lock_owned().await;
    let job = tokio::task::spawn_blocking(move || {
        let db = slot.get()?;
        if let Some(revision) = revision {
            // A small read must never queue an intervening replacement.
            db.matching(fsync_proto::filesystem::Target { node, revision })?;
        }
        db.prepare_capture(node)
    })
    .await
    .map_err(|_| error::Fault::Offline)??;
    if let Some(job) = job {
        let (job, copied) = tokio::task::spawn_blocking(move || {
            let result = job.copy();
            (job, result)
        })
        .await
        .map_err(|_| error::Fault::Offline)?;
        let mut slot = catalog.lock_owned().await;
        tokio::task::spawn_blocking(move || job.finish(slot.get()?, copied))
            .await
            .map_err(|_| error::Fault::Offline)??;
    }
    Ok(())
}
