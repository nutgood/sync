//! A chmod or a rename can change ctime without changing a single byte.
//! Verify ambiguous large files without holding a SQLite write transaction
//! or the library mutex. Only reuse the answer for that exact version and
//! observed inode. A concurrent writer triggers another observation.
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::sync::Arc;

use fsync_proto::filesystem::{ROOT, Reply};
use tokio::sync::Mutex;

use super::catalog::{Catalog, Item};
use super::error::{Fault, Result};
use super::paths::{self, Stamp};
use super::{Mount, Slot};
use crate::auth::SessionCtx;
use crate::error::ApiResult;
use crate::state::AppState;

struct Check {
    node: u64,
    version: u64,
    stamp: Stamp,
    file: File,
    previous: File,
}
struct Verified {
    version: u64,
    stamp: Stamp,
    equal: Result<bool>,
}

#[derive(Default)]
pub(super) struct Batch {
    pending: Vec<Check>,
    verifying: HashSet<u64>,
    done: HashMap<u64, Verified>,
    passes: u8,
    inline: bool,
}
impl Batch {
    pub fn inline() -> Self {
        Self {
            inline: true,
            ..Self::default()
        }
    }
    pub fn equal(&mut self, old: &Item, file: File, previous: File, stamp: &Stamp) -> Result<bool> {
        if self.inline || stamp.size < 1024 * 1024 {
            return paths::same_bytes(&file, &previous, stamp);
        }
        let node = old.entry.node;
        let version = old.entry.version;
        if let Some(hit) = self.done.remove(&node)
            && hit.version == version
            && hit.stamp == *stamp
        {
            return hit.equal;
        }
        // Bound descriptors and rescan passes even in a directory with
        // constant external activity. A skipped row keeps its previous
        // identity and will be checked by the next refresh.
        self.verifying.insert(node);
        if self.pending.len() < 16 && self.passes < 8 {
            self.pending.push(Check {
                node,
                version,
                stamp: stamp.clone(),
                file,
                previous,
            });
        }
        Err(Fault::Conflict)
    }
    pub fn verifying(&self, node: u64) -> bool {
        self.verifying.contains(&node)
    }
    pub fn pending(&self) -> bool {
        !self.pending.is_empty()
    }
    pub async fn compare(mut self) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            self.passes += 1;
            self.verifying.clear();
            for job in self.pending.drain(..) {
                let equal = paths::same_bytes(&job.file, &job.previous, &job.stamp);
                self.done.insert(
                    job.node,
                    Verified {
                        version: job.version,
                        stamp: job.stamp,
                        equal,
                    },
                );
            }
            self
        })
        .await
        .map_err(|_| Fault::Offline)
    }
}

impl Catalog {
    pub(super) fn first_page(&self, parent: u64) -> Result<(Reply, Batch)> {
        let mut batch = Batch::default();
        let scan = self.reconcile_with(parent, &mut batch)?;
        self.capture_small(parent)?;
        Ok((self.page(parent, false, 0, scan)?, batch))
    }
}

impl Mount {
    pub(super) async fn fresh_page(
        &self,
        state: &AppState,
        session: &SessionCtx,
        parent: u64,
    ) -> ApiResult<Reply> {
        // Keep the last indexed rows while ambiguous files are busy. Never
        // make a listing wait for a byte-by-byte check of an entire movie.
        let (page, batch) = self
            .run(state, session, move |db| db.first_page(parent))
            .await?;
        if batch.pending()
            && let Ok(guard) = self.verifier.clone().try_lock_owned()
        {
            // At most one expedited verification per library. The periodic
            // scanner handles any work left over after a burst of requests.
            let catalog = Arc::downgrade(&self.catalog);
            let info = self.info.clone();
            tokio::spawn(async move {
                let _guard = guard;
                if let Err(e) = verify_folder(catalog, parent, batch).await {
                    tracing::debug!(space=%info.id,parent,error=%e,"folder verification deferred");
                }
            });
        }
        Ok(page)
    }
}

pub(super) async fn verify_folder(
    catalog: std::sync::Weak<Mutex<Slot>>,
    parent: u64,
    mut batch: Batch,
) -> Result<()> {
    while batch.pending() {
        batch = batch.compare().await?;
        let Some(db) = catalog.upgrade() else {
            return Ok(());
        };
        let mut slot = db.lock_owned().await;
        batch = tokio::task::spawn_blocking(move || -> Result<_> {
            slot.get()?.reconcile_with(parent, &mut batch)?;
            Ok(batch)
        })
        .await
        .map_err(|_| Fault::Offline)??;
    }
    Ok(())
}

pub(super) async fn background_folder(
    catalog: Arc<Mutex<Slot>>,
    parent: u64,
) -> Result<(Vec<u64>, Vec<(u64, u64)>)> {
    let mut batch = Batch::default();
    loop {
        let mut slot = catalog.clone().lock_owned().await;
        let (finished, next) = tokio::task::spawn_blocking(move || -> Result<_> {
            let db = slot.get()?;
            if parent == ROOT {
                db.expire()?;
            }
            db.reconcile_with(parent, &mut batch)?;
            if batch.pending() {
                return Ok((None, batch));
            }
            Ok((
                Some((
                    db.indexed_folders(parent)?,
                    db.capture_queue(parent, false)?,
                )),
                batch,
            ))
        })
        .await
        .map_err(|_| Fault::Offline)??;
        if let Some(ready) = finished {
            return Ok(ready);
        }
        batch = next.compare().await?;
    }
}
