//! A chmod or a rename can change ctime without changing a single byte.
//! Verify ambiguous large files without holding a SQLite write transaction
//! or the library mutex. Only reuse the answer for that exact version and
//! observed inode. A concurrent writer triggers another observation.
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::sync::Arc;

use fsync_proto::filesystem::{ROOT, Reply};
use tokio::sync::Mutex;

use super::catalog::Item;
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

impl Mount {
    pub(super) async fn fresh_page(
        &self,
        state: &AppState,
        session: &SessionCtx,
        parent: u64,
    ) -> ApiResult<Reply> {
        let mut batch = Batch::default();
        loop {
            let (page, next) = self
                .run(state, session, move |db| {
                    let scan = db.reconcile_with(parent, &mut batch)?;
                    if batch.pending() {
                        return Ok((None, batch));
                    }
                    db.capture_small(parent)?;
                    Ok((Some(db.page(parent, false, 0, scan)?), batch))
                })
                .await?;
            if let Some(reply) = page {
                return Ok(reply);
            }
            batch = next.compare().await?;
            crate::auth::session::lookup_session(state, session.token_hash).await?;
        }
    }
}

pub(super) async fn background_folder(
    catalog: Arc<Mutex<Slot>>,
    parent: u64,
) -> Result<(Vec<u64>, Vec<u64>)> {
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
