//! History I/O is independent of directory reconciliation. A private file
//! starts on the durable cleanup list and is taken off by a SQL trigger in
//! the same commit which makes it reachable. An interrupted copy cannot
//! leak storage. A temporary table protects the background worker's current
//! reservation while it releases the catalog to copy a large file.
use std::fs::File;
use std::sync::{Arc, Weak};

use fsync_proto::filesystem::{History, Kind};
use rusqlite::params;
use tokio::sync::Mutex;

use super::Slot;
use super::catalog::{Catalog, Item};
use super::error::{Fault, Result, token};
use super::paths::{self, Stamp};

pub(super) const INTERACTIVE_LIMIT: u64 = 1024 * 1024;

pub(super) struct Capture {
    file: File,
    objects: File,
    key: String,
    node: u64,
    version: u64,
    stamp: Stamp,
}
impl Capture {
    pub fn copy(&self) -> Result<()> {
        paths::snapshot(&self.objects, &self.key, &self.file, &self.stamp)
    }
    pub fn finish(self, db: &Catalog, copied: Result<()>) -> Result<()> {
        if db
            .db
            .execute("DELETE FROM capturing WHERE key=?", [&self.key])?
            != 1
        {
            return Err(Fault::Conflict);
        }
        copied?;
        db.mounted()?;
        let current = db.item(self.node)?;
        // An interactive replace or deletion may have already protected
        // this version while the worker was copying it.
        if current.entry.version != self.version
            || current.entry.recoverable
            || current.stamp != self.stamp
        {
            return Ok(());
        }
        db.record(self.node, self.version, &self.key, &self.stamp)
    }
}

/// Admission for one background pass. A full library has the same answer
/// for every remaining file, so do not lock the catalog and log for each.
/// Skip only the files which exceed the room that is left. The disk can
/// also refuse a file that should fit, for example under a quota. Halve
/// the size then, to try no more than a few dozen of them.
#[derive(Default)]
pub(super) struct Pass {
    limit: Option<u64>,
    pub refused: u64,
    pub deferred: u64,
}
impl Pass {
    pub fn admits(&mut self, size: u64) -> bool {
        let fits = self.limit.is_none_or(|limit| size <= limit);
        self.deferred += u64::from(!fits);
        fits
    }
    /// `room` is the space for history after a refusal.
    pub fn settle(&mut self, id: &str, node: u64, size: u64, room: u64, result: Result<()>) {
        match result {
            Err(e) if e.full() => {
                self.limit = Some(if room < size { room } else { size / 2 });
                self.refused += 1;
                self.deferred += 1;
            }
            other => report(id, node, other),
        }
    }
    /// Save the given files in turn. Returns false once the library is gone.
    pub async fn run(
        &mut self,
        library: &Weak<Mutex<Slot>>,
        id: &str,
        files: Vec<(u64, u64)>,
    ) -> bool {
        for (node, size) in files {
            if !self.admits(size) {
                continue;
            }
            let Some(catalog) = library.upgrade() else {
                return false;
            };
            let result = super::capture_version(catalog.clone(), node, None).await;
            let room = if result.as_ref().is_err_and(Fault::full) {
                room(catalog).await.unwrap_or(size)
            } else {
                0
            };
            self.settle(id, node, size, room, result);
        }
        true
    }
    pub fn finish(self, id: &str) {
        if self.deferred > 0 {
            tracing::warn!(
                space = id,
                files = self.deferred,
                "no room for new file versions, retrying on the next scan"
            );
        }
    }
}

async fn room(catalog: Arc<Mutex<Slot>>) -> Result<u64> {
    let mut slot = catalog.lock_owned().await;
    tokio::task::spawn_blocking(move || slot.get()?.history_room())
        .await
        .map_err(|_| Fault::Offline)?
}

impl Catalog {
    pub fn allocate(&self, kind: &str) -> Result<String> {
        if !self.db.is_autocommit() {
            return Err(Fault::State("private allocation inside a transaction"));
        }
        let key = token()?;
        self.discard(kind, &key)?;
        Ok(key)
    }

    pub fn backup(&self, source: &File, stamp: &Stamp) -> Result<String> {
        self.reserve_copy(stamp.size)?;
        let key = self.allocate("object")?;
        paths::snapshot(&self.dirs.objects, &key, source, stamp)?;
        Ok(key)
    }

    // Interactive writes must protect the exact bytes about to be replaced,
    // even when a previous background capture is still in progress.
    pub fn capture(&self, item: &Item, parent: &File) -> Result<()> {
        let e = &item.entry;
        if e.kind == Kind::Folder || e.recoverable {
            return Ok(());
        }
        let file = paths::regular(parent, &e.name, &item.stamp)?;
        let key = self.backup(&file, &item.stamp)?;
        self.record(e.node, e.version, &key, &item.stamp)
    }

    pub fn prepare_capture(&self, node: u64) -> Result<Option<Capture>> {
        let item = self.item(node)?;
        let e = item.entry;
        if e.deleted.is_some()
            || e.kind == Kind::Folder
            || e.recoverable
            || self.info.history != History::Full
        {
            return Ok(None);
        }
        let active: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM capturing WHERE node=? AND version=?)",
            params![node, e.version],
            |r| r.get(0),
        )?;
        if active {
            return Ok(None);
        }
        self.reserve_copy(e.size)?;
        let dir = self.directory(e.parent)?;
        let file = paths::regular(&dir, &e.name, &item.stamp)?;
        let objects = self.dirs.objects.try_clone()?;
        let key = self.allocate("object")?;
        self.db.execute(
            "INSERT INTO capturing VALUES(?,?,?,?)",
            params![node, e.version, key, e.size],
        )?;
        Ok(Some(Capture {
            file,
            objects,
            key,
            node,
            version: e.version,
            stamp: item.stamp,
        }))
    }

    pub fn capture_queue(&self, parent: u64, interactive: bool) -> Result<Vec<(u64, u64)>> {
        if self.info.history != History::Full {
            return Ok(vec![]);
        }
        let mut stmt = self.db.prepare_cached(
            "SELECT id,size FROM items WHERE parent=? AND NOT folder
            AND deleted IS NULL AND NOT unsupported AND size<=? AND NOT EXISTS
            (SELECT 1 FROM versions WHERE node=items.id AND version=items.version)
            ORDER BY id LIMIT ?",
        )?;
        let (limit, n) = if interactive {
            (INTERACTIVE_LIMIT as i64, 8)
        } else {
            (i64::MAX, -1)
        };
        Ok(stmt
            .query_map(params![parent, limit, n], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn capture_small(&self, parent: u64) -> Result<()> {
        let started = std::time::Instant::now();
        for (node, _) in self.capture_queue(parent, true)? {
            let result = self.prepare_capture(node).and_then(|job| {
                if let Some(job) = job {
                    let copied = job.copy();
                    job.finish(self, copied)?;
                }
                Ok(())
            });
            let full = result.as_ref().is_err_and(Fault::full);
            report(&self.info.id, node, result);
            if full || started.elapsed() > std::time::Duration::from_millis(40) {
                break;
            }
        }
        Ok(())
    }
}

pub(super) fn report(id: &str, node: u64, result: Result<()>) {
    if let Err(e) = result {
        match e {
            Fault::Conflict | Fault::Missing => tracing::debug!(
                space = id,
                node,
                "busy file, retrying capture on a later scan"
            ),
            // The background pass logs one summary for the whole library.
            e if e.full() => tracing::debug!(space = id, node, "no room for this file version"),
            e => tracing::warn!(space=id,node,error=%e,"filesystem version capture deferred"),
        }
    }
}
