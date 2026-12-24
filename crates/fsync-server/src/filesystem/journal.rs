//! One write-ahead intent spans a local SQLite commit and a filesystem move.
//! A completed rename is recognized by the physical identity of the staged
//! file. Never replay a write over whatever a second application put there.
use std::fs::File;

use fsync_proto::filesystem::{Entry, Kind, Target};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::catalog::Catalog;
use super::error::{Fault, Result, token, valid_token};
use super::paths::{self, Stamp};

#[derive(Serialize, Deserialize, Debug)]
pub(super) enum Place {
    Live(u64, String),
    Work(String),
    Trash(String),
}
impl Place {
    fn open<'a>(&'a self, db: &Catalog) -> Result<(File, &'a str)> {
        match self {
            Self::Live(parent, name) => {
                paths::name(name)?;
                let dir = db.directory(*parent).map_err(|e| match e {
                    // A new nested mount at the recorded parent is a
                    // concurrent tree change, just like a second rename.
                    Fault::Bad(_) => Fault::Conflict,
                    other => other,
                })?;
                Ok((dir, name))
            }
            Self::Work(key) if valid_token(key) => Ok((db.dirs.work.try_clone()?, key)),
            Self::Trash(key) if valid_token(key) => Ok((db.dirs.trash.try_clone()?, key)),
            _ => Err(Fault::State("invalid private name in intent")),
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub(super) struct ProtectedTrash {
    pub stamp: Stamp,
    pub snapshot: Option<String>,
    pub new_version: bool,
}

#[derive(Serialize, Deserialize, Debug)]
pub(super) struct Intent {
    pub source: Place,
    pub destination: Place,
    pub stamp: Stamp,
    pub old: Option<Target>,
    // When there is no EXCHANGE support the incumbent is moved to a
    // separate private name before the exclusive install.
    pub replace: Option<(Stamp, String)>,
    pub object: Option<String>,
    pub upload: Option<String>,
    #[serde(default)]
    pub revised: bool,
    #[serde(default)]
    pub protected: Option<ProtectedTrash>,
    #[serde(default)]
    pub ticket: Option<super::receipts::Ticket>,
}

pub(super) fn at(dir: &File, name: &str) -> Result<Option<Stamp>> {
    match paths::current(dir, name) {
        Err(Fault::Missing) => Ok(None),
        other => other,
    }
}

impl Intent {
    pub fn new(source: Place, destination: Place, stamp: Stamp, old: Option<Target>) -> Self {
        Self {
            source,
            destination,
            stamp,
            old,
            replace: None,
            object: None,
            upload: None,
            revised: false,
            protected: None,
            ticket: None,
        }
    }
    pub fn replacing(&mut self, stamp: Stamp) -> Result<()> {
        self.replace = Some((stamp, token()?));
        Ok(())
    }
    pub fn prepare(&self, db: &Catalog) -> Result<()> {
        let body =
            serde_json::to_string(self).map_err(|_| Fault::State("could not serialize move"))?;
        db.atomic(|| {
            db.db.execute("INSERT INTO pending VALUES(1,?)", [body])?;
            if let (Place::Work(key), Some(old), Kind::Folder) =
                (&self.source, self.old, self.stamp.kind)
            {
                db.stage_children(old.node, &paths::dir(&db.dirs.work, key)?, 0)?;
            }
            Ok(())
        })
    }
    pub fn perform(&self, db: &Catalog, portable: bool) -> Result<()> {
        let (a, src) = self.source.open(db)?;
        let (b, dst) = self.destination.open(db)?;
        if at(&a, src)?.as_ref() != Some(&self.stamp) {
            return Err(Fault::Conflict);
        }
        if let Some((prior, retired)) = &self.replace {
            if at(&b, dst)?.as_ref() != Some(prior) {
                return Err(Fault::Conflict);
            }
            if !portable && paths::exchange(&a, src, &b, dst)? {
                return Ok(());
            }
            paths::park(&b, dst, &db.dirs.work, retired)?;
            db.dirs.work.sync_all()?;
            b.sync_all()?;
            if !at(&db.dirs.work, retired)?.is_some_and(|got| prior.same_after_rename(&got)) {
                return Err(Fault::Conflict);
            }
        }
        if matches!(self.destination, Place::Trash(_)) {
            paths::park(&a, src, &b, dst)
        } else if portable {
            paths::portable_move(&a, src, &b, dst, &self.stamp)
        } else {
            paths::move_exclusive(&a, src, &b, dst, &self.stamp)
        }
    }

    pub fn commit(mut self, db: &Catalog) -> Result<Entry> {
        self.ticket = db.ticket.take();
        self.prepare(db)?;
        let result = self.perform(db, false);
        if let Some(entry) = self.resolve(db)? {
            return Ok(entry);
        }
        // Nothing committed. A restore may have a permitted copy path
        // after the server refused a portable hard link.
        db.ticket.set(self.ticket.take());
        result?;
        Err(Fault::Conflict)
    }

    fn abandon(&self, db: &Catalog) -> Result<Option<Entry>> {
        self.abandon_with(db, None)
    }
    fn abandon_with(&self, db: &Catalog, parked: Option<(&str, &Stamp)>) -> Result<Option<Entry>> {
        db.atomic(|| {
            if let Some((key, actual)) = parked {
                let target = self.old.ok_or(Fault::State("missing replacement target"))?;
                db.watch_displaced(key, &db.item(target.node)?.entry, Some(actual), false)?;
            }
            if let Some(key) = &self.object {
                db.discard("object", key)?;
            }
            if let Place::Work(key) = &self.source
                && self.upload.is_none()
            {
                db.discard("work", key)?;
            }
            db.db.execute("DELETE FROM pending", [])?;
            Ok(None)
        })
    }

    pub(super) fn resolve(&self, db: &Catalog) -> Result<Option<Entry>> {
        match self.settle(db) {
            Err(Fault::Missing | Fault::Conflict) => self.salvage(db),
            // A denied operation on a public name cannot be retried by
            // holding the whole library's journal open indefinitely.
            Err(e) if e.permission() || e.cannot_link() => self.salvage(db),
            other => other,
        }
    }

    fn settle(&self, db: &Catalog) -> Result<Option<Entry>> {
        db.mounted()?;
        let (a, src) = self.source.open(db)?;
        let (b, dst) = self.destination.open(db)?;
        if let Some((prior, retired)) = &self.replace {
            paths::finish_link(&b, dst, &db.dirs.work, retired, prior)?;
        }
        paths::finish_link(&a, src, &b, dst, &self.stamp)?;
        let (observed, draining) = paths::published(&a, src, &b, dst, &self.stamp)?;
        let swapped = observed
            .as_ref()
            .is_some_and(|s| self.stamp.matches_identity(s));
        let mut drop_old = None;
        if let Some((prior, retired)) = &self.replace {
            let parked = at(&db.dirs.work, retired)?;
            if swapped {
                let (old, key) = if let Some(file) = parked {
                    (Some(file), retired.as_str())
                } else {
                    (at(&a, src)?, src)
                };
                // Even a symlink or special entry may have been exchanged
                // with the upload after our last check. Never open it.
                if !old.as_ref().is_some_and(|old| prior.same_after_rename(old)) {
                    // A concurrent writer changed the incumbent during the
                    // exchange. Put those bytes back, retaining the upload.
                    if key == src
                        && paths::private_exists(&a, src)?
                        && observed
                            .as_ref()
                            .is_some_and(|s| self.stamp.same_after_rename(s))
                        && at(&b, dst)? == observed
                        && paths::exchange(&a, src, &b, dst)?
                    {
                        a.sync_all()?;
                        b.sync_all()?;
                        // A second external save can win just before the
                        // reverse exchange. Never let expiry destroy it.
                        if !at(&a, src)?.is_some_and(|s| self.stamp.same_after_rename(&s)) {
                            return Err(Fault::Conflict);
                        }
                        return self.abandon(db);
                    }
                    return Err(Fault::Conflict);
                }
                drop_old = Some((key, old.ok_or(Fault::Conflict)?));
            } else if let Some(old) = parked {
                // Revert a half-finished two-step replace on network storage.
                // If someone has already used the name, retain the displaced
                // file in Trash. Do not overwrite the outside edit.
                if !at(&a, src)?.is_some_and(|s| self.stamp.matches_identity(&s)) {
                    // The new file was published, then renamed or replaced.
                    return Err(Fault::Conflict);
                }
                match paths::move_exclusive(&db.dirs.work, retired, &b, dst, &old) {
                    Ok(()) => {}
                    Err(e) if old.kind == Kind::File && e.cannot_link() => {
                        // Keep any copies racing the rollback. If republishing
                        // is impossible (quota, ownership, unsupported link)
                        // salvage still records the private bytes for recovery.
                        match db.copy_back(&db.dirs.work, retired, &old, &b, dst) {
                            Ok(()) => return self.abandon_with(db, Some((retired, &old))),
                            Err(Fault::Db(e)) => return Err(Fault::Db(e)),
                            Err(_) => return Err(Fault::Conflict),
                        }
                    }
                    Err(Fault::Io(_) | Fault::Full) => return Err(Fault::Conflict),
                    Err(e) => return Err(e),
                }
                db.dirs.work.sync_all()?;
                b.sync_all()?;
            } else if paths::private_exists(&db.dirs.work, retired)? {
                // A portable replace parked an unsupported entry. Undo the
                // move without replacing anything an external writer added.
                paths::put_back(&db.dirs.work, retired, &b, dst)?;
            } else if let Some(old) = at(&a, src)?
                && !self.stamp.matches_identity(&old)
            {
                // The new file was moved away after an exchange. The old one
                // must never be treated as an unfinished upload.
                return Err(Fault::Conflict);
            }
        }

        a.sync_all()?;
        b.sync_all()?;
        if !swapped {
            // A different inode may have replaced the public name in the
            // gap between validation and moving it into private Trash.
            if matches!(self.destination, Place::Trash(_)) {
                return Err(Fault::Conflict);
            }
            if !matches!(self.source, Place::Live(..))
                && !at(&a, src)?.is_some_and(|s| self.stamp.matches_identity(&s))
            {
                return Err(Fault::Conflict);
            }
            return self.abandon(db);
        }
        let actual = observed.ok_or(Fault::State("publication lost"))?;
        let old = self.old.map(|t| db.matching(t)).transpose()?;
        let changed = !self.stamp.same_after_rename(&actual);
        if changed && let Some(key) = &self.object {
            // The destination was edited before we could commit. Archive
            // the exact bytes from the staged object, then let a scan see
            // the subsequent external modification.
            db.dirs.object(key)?;
        }
        db.atomic(|| {
            if let Some((key, stamp)) = drop_old {
                let prior = &old
                    .as_ref()
                    .ok_or(Fault::State("missing displaced target"))?
                    .entry;
                db.watch_displaced(key, prior, Some(&stamp), false)?;
            }
            let entry = match &self.destination {
                Place::Work(_) => return Err(Fault::State("invalid move destination")),
                Place::Trash(key) => {
                    let item = old.as_ref().ok_or(Fault::State("missing trash target"))?;
                    db.removed(item, Some(key))?;
                    db.item(item.entry.node)?.entry
                }
                Place::Live(parent, name) => {
                    let rebuilt = matches!(self.source, Place::Work(_));
                    let new_version = actual.kind == Kind::File
                        && (rebuilt || self.revised || self.object.is_some());
                    let reported = if changed && actual.kind == Kind::File {
                        &self.stamp
                    } else {
                        &actual
                    };
                    // Restoring a historical version must not implicitly
                    // purge the only copy of the latest deleted contents.
                    if let Some(saved) = &self.protected {
                        let previous = &old
                            .as_ref()
                            .ok_or(Fault::State("missing restore target"))?
                            .entry;
                        if let Some(key) = &saved.snapshot {
                            let version = if saved.new_version {
                                db.change(previous.node, None, None, false)?
                            } else {
                                previous.version
                            };
                            db.record(previous.node, version, key, &saved.stamp)?;
                        }
                    }
                    let item = db.observed(
                        *parent,
                        name,
                        reported,
                        old.as_ref(),
                        new_version,
                        self.object.as_deref(),
                    )?;
                    if let Some(old) = &old
                        && rebuilt
                    {
                        if let Some(trash) = &old.trash {
                            let saved = self
                                .protected
                                .as_ref()
                                .ok_or(Fault::State("unprotected trash restore"))?;
                            db.watch_displaced(trash, &old.entry, Some(&saved.stamp), true)?;
                        }
                        if actual.kind == Kind::Folder {
                            db.remap_children(old.entry.node, 0)?;
                        }
                    }
                    item.entry
                }
            };
            if draining {
                db.db.execute(
                    "INSERT OR REPLACE INTO draining(node) VALUES(?)",
                    [entry.node],
                )?;
            }
            if let Some(key) = &self.upload {
                let receipt = serde_json::to_string(&entry)
                    .map_err(|_| Fault::State("invalid upload receipt"))?;
                if db.db.execute(
                    "UPDATE uploads SET receipt=? WHERE handle=?",
                    params![receipt, key],
                )? != 1
                {
                    return Err(Fault::State("upload intent missing"));
                }
            }
            if let Some(ticket) = &self.ticket {
                ticket.entry(db, &entry)?;
            }
            db.db.execute("DELETE FROM pending", [])?;
            Ok(Some(entry))
        })
    }
}

impl Catalog {
    pub fn recover(&self) -> Result<()> {
        let row: Option<String> = self
            .db
            .prepare_cached("SELECT intent FROM pending WHERE slot=1")?
            .query_row([], |r| r.get(0))
            .optional()?;
        if let Some(text) = row {
            let op: Intent =
                serde_json::from_str(&text).map_err(|_| Fault::State("unreadable pending move"))?;
            op.resolve(self)?;
        }
        Ok(())
    }

    pub fn discard(&self, kind: &str, key: &str) -> Result<()> {
        if !valid_token(key) {
            return Err(Fault::State("invalid cleanup key"));
        }
        self.db
            .prepare_cached("INSERT OR IGNORE INTO reclaim(kind,key) VALUES(?,?)")?
            .execute(params![kind, key])?;
        Ok(())
    }
}
