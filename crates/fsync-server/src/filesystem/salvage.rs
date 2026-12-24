//! A rename can succeed and then be superseded before we can commit the
//! corresponding index update. Never overwrite a public name during
//! recovery. An unavailable mount or database is retryable.
use fsync_proto::filesystem::{Entry, Kind, MAX_SIZE};
use rusqlite::params;

use super::catalog::Catalog;
use super::error::{Fault, Result, valid_token};
use super::journal::{Intent, Place, at};
use super::paths::{self, Stamp};

const GRACE_MS: i64 = 60_000;

impl Intent {
    pub(super) fn salvage(&self, db: &Catalog) -> Result<Option<Entry>> {
        db.mounted()?;
        for place in [&self.source, &self.destination] {
            match place {
                Place::Live(..) => {}
                Place::Work(key) => paths::release_link(&db.dirs.work, key, &self.stamp)?,
                Place::Trash(key) => paths::release_link(&db.dirs.trash, key, &self.stamp)?,
            }
        }
        if let Some((prior, key)) = &self.replace {
            paths::release_link(&db.dirs.work, key, prior)?;
        }
        let inspect = |place: &Place| match place {
            Place::Live(..) => Ok(None),
            Place::Work(k) if valid_token(k) => at(&db.dirs.work, k),
            Place::Trash(k) if valid_token(k) => at(&db.dirs.trash, k),
            _ => Err(Fault::State("invalid private key in recovery")),
        };
        let source = inspect(&self.source)?;
        let destination = inspect(&self.destination)?;
        let staged = source
            .as_ref()
            .is_some_and(|s| self.stamp.matches_identity(s));
        let old = self.old.map(|target| db.item(target.node)).transpose()?;
        let mut rescued = false;
        if let Place::Trash(key) = &self.destination
            && !destination
                .as_ref()
                .is_some_and(|s| self.stamp.matches_identity(s))
            && paths::private_exists(&db.dirs.trash, key)?
        {
            let item = old
                .as_ref()
                .ok_or(Fault::State("missing deletion target"))?;
            let result = db.directory(item.entry.parent).and_then(|dir| {
                let name = &item.entry.name;
                let restored = paths::put_back(&db.dirs.trash, key, &dir, name);
                if let Err(e) = &restored
                    && e.cannot_link()
                    && let Some(stamp) = destination.as_ref()
                    && stamp.kind == Kind::File
                {
                    // An external replacement owned by a different user
                    // raced the delete. Keep its inode in Trash as well,
                    // in case another writer still has it open.
                    if let Err(Fault::Db(e)) = db.copy_back(&db.dirs.trash, key, stamp, &dir, name)
                    {
                        return Err(Fault::Db(e));
                    }
                }
                restored
            });
            match result {
                Ok(()) => {}
                Err(Fault::Conflict | Fault::Missing | Fault::Bad(_) | Fault::Full) => {
                    rescued = true
                }
                Err(e) if e.permission() || e.cannot_link() => rescued = true,
                Err(e) => return Err(e),
            }
        }
        let retired = if let Some((_, key)) = &self.replace {
            if paths::private_exists(&db.dirs.work, key)? {
                Some((key, inspect(&Place::Work(key.clone()))?))
            } else {
                None
            }
        } else {
            None
        };
        db.dirs.work.sync_all()?;
        db.dirs.trash.sync_all()?;
        let entry = db.atomic(|| {
            let mut committed = None;
            match &self.destination {
                Place::Trash(key) => {
                    // The original parent might no longer exist even though
                    // we successfully moved the entire subtree to Trash.
                    let item = old
                        .as_ref()
                        .ok_or(Fault::State("missing deletion target"))?;
                    if destination
                        .as_ref()
                        .is_some_and(|s| self.stamp.matches_identity(s))
                    {
                        db.removed(item, Some(key))?;
                        committed = Some(db.item(item.entry.node)?.entry);
                    } else if rescued {
                        db.track_raced_trash(&item.entry, key, destination.as_ref())?;
                    }
                }
                Place::Live(parent, name) => {
                    // A displaced file must no longer be usable as an
                    // unfinished upload. Preserve it independently of the
                    // prepared history copy of the published bytes.
                    if let Some((key, aside)) = retired {
                        let prior = old
                            .as_ref()
                            .ok_or(Fault::State("missing displaced target"))?;
                        db.track_displaced(key, &prior.entry, aside.as_ref())?;
                    }
                    if !staged {
                        if let Some(key) = &self.object {
                            db.save_recovery(*parent, name, &self.stamp, key)?;
                        }
                        if let Some(key) = &self.upload {
                            db.db.execute("DELETE FROM uploads WHERE handle=?", [key])?;
                        }
                        match &self.source {
                            Place::Work(key) => {
                                if paths::private_exists(&db.dirs.work, key)? {
                                    let prior = old
                                        .as_ref()
                                        .ok_or(Fault::State("missing displaced target"))?;
                                    db.track_displaced(key, &prior.entry, source.as_ref())?;
                                }
                                db.discard("work", key)?;
                            }
                            Place::Trash(_) => {
                                let item =
                                    old.as_ref().ok_or(Fault::State("missing restore target"))?;
                                db.removed(item, None)?;
                            }
                            Place::Live(..) => {}
                        }
                    } else if self.upload.is_none()
                        && let Place::Work(key) = &self.source
                    {
                        db.discard("work", key)?;
                    }
                }
                Place::Work(_) => return Err(Fault::State("invalid move destination")),
            }
            // A prepared but unused object was allocated on the reclaim
            // queue. Only save_recovery adopts it, in this same transaction.
            if let (Some(ticket), Some(entry)) = (&self.ticket, &committed) {
                ticket.entry(db, entry)?;
            }
            db.db.execute("DELETE FROM pending", [])?;
            Ok(committed)
        })?;
        db.harvest(2)?;
        Ok(entry)
    }
}

struct Displaced {
    trash: bool,
    key: String,
    parent: u64,
    name: String,
    before: Option<String>,
}

impl Catalog {
    /// Called inside the transaction that retires an intent. A NULL stamp
    /// indicates an ambiguous outcome, so always save a separate copy.
    pub(super) fn watch_displaced(
        &self,
        key: &str,
        prior: &Entry,
        stamp: Option<&Stamp>,
        trash: bool,
    ) -> Result<()> {
        let due = if stamp.is_some() {
            self.clock.now_ms().saturating_add(GRACE_MS)
        } else {
            0
        };
        let before = stamp
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| Fault::State("invalid displaced metadata"))?;
        self.db.execute(
            "INSERT INTO displaced(key,node,parent,name,stamp,due,trash) VALUES (?,?,?,?,?,?,?)",
            params![
                key,
                prior.node,
                prior.parent,
                prior.name,
                before,
                due,
                trash
            ],
        )?;
        self.discard(if trash { "trash" } else { "work" }, key)
    }

    fn track_displaced(&self, key: &str, prior: &Entry, stamp: Option<&Stamp>) -> Result<()> {
        if stamp.is_some_and(|s| s.kind == Kind::File) {
            self.watch_displaced(key, prior, None, false)
        } else {
            self.quarantine(prior, "work", key)
        }
    }

    /// An external save won the race and its old pathname is already occupied.
    /// Give the saved file its own restore target, separate from the old node.
    fn track_raced_trash(&self, prior: &Entry, key: &str, stamp: Option<&Stamp>) -> Result<()> {
        let Some(stamp) = stamp else {
            return self.quarantine(prior, "trash", key);
        };
        let node=self.db.prepare_cached("INSERT INTO items(parent,name,folder,identity,stamp,mode,size,modified,revision,version,deleted,trash)
            VALUES(?,?,?,?,?,?,?,?,0,0,?,?)")?.insert(params![prior.parent,prior.name,stamp.kind==Kind::Folder,stamp.identity,stamp.change,
            stamp.mode,stamp.size,stamp.modified,self.clock.now_ms(),key])? as u64;
        if node > MAX_SIZE {
            return Err(Fault::State("node ID exhausted"));
        }
        let revision = self.change(node, Some(prior.parent), None, false)?;
        self.db.execute(
            "UPDATE items SET revision=?1,version=CASE WHEN folder THEN 0 ELSE ?1 END WHERE id=?2",
            params![revision, node],
        )?;
        Ok(())
    }

    /// Never follow an unsupported entry, present it as readable, or
    /// garbage-collect data we could not safely return to the application.
    fn quarantine(&self, prior: &Entry, kind: &str, key: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO quarantine(key,kind,parent,name,noticed) VALUES(?,?,?,?,?)",
            params![key, kind, prior.parent, prior.name, self.clock.now_ms()],
        )?;
        tracing::warn!(space=%self.info.id,"external entry retained in private storage for operator recovery");
        Ok(())
    }

    /// The identity must never be matched to a subsequently observed inode.
    fn save_recovery(&self, parent: u64, name: &str, stamp: &Stamp, object: &str) -> Result<()> {
        self.dirs.object(object)?;
        let node = self.db.prepare_cached("INSERT INTO items(parent,name,folder,identity,stamp,mode,size,modified,revision,version,deleted)
            VALUES(?,?,0,?,?,?,?,?,0,0,?)")?.insert(params![parent,name,format!("recovery:{object}"),stamp.change,
            stamp.mode,stamp.size,stamp.modified,self.clock.now_ms()])? as u64;
        if node > MAX_SIZE {
            return Err(Fault::State("node ID exhausted"));
        }
        let revision = self.change(node, Some(parent), None, false)?;
        self.db.execute(
            "UPDATE items SET revision=?1,version=?1 WHERE id=?2",
            params![revision, node],
        )?;
        self.record(node, revision, object, stamp)
    }

    fn harvest_one(&self, row: &Displaced) -> Result<()> {
        let dir = if row.trash {
            &self.dirs.trash
        } else {
            &self.dirs.work
        };
        let stamp = at(dir, &row.key)?.ok_or(Fault::Conflict)?;
        let before: Option<Stamp> = row
            .before
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| Fault::State("invalid displaced metadata"))?;
        if stamp.kind != Kind::File || before.as_ref().is_some_and(|s| !s.matches_identity(&stamp))
        {
            return Err(Fault::State("unexpected displaced file"));
        }
        let backup = if before.as_ref() != Some(&stamp) {
            let file = paths::regular(dir, &row.key, &stamp)?;
            Some(self.backup(&file, &stamp)?)
        } else {
            None
        };
        self.atomic(|| {
            if let Some(object) = backup {
                self.save_recovery(row.parent, &row.name, &stamp, &object)?;
                // A changed inode (or a displaced file of uncertain origin)
                // may still have a live writer. Observe a whole quiet
                // interval before releasing it, even after a parent purge.
                let saved = serde_json::to_string(&stamp)
                    .map_err(|_| Fault::State("invalid displaced metadata"))?;
                let due = self.clock.now_ms().saturating_add(GRACE_MS);
                self.db.execute(
                    "UPDATE displaced SET stamp=?1,due=?2,retry=?2 WHERE key=?3",
                    params![saved, due, row.key],
                )?;
            } else {
                self.db
                    .execute("DELETE FROM displaced WHERE key=?", [&row.key])?;
            }
            Ok(())
        })
    }

    /// Do not let a busy writer, unreadable file or full disk hold up
    /// unrelated work. Keep the private inode for a later pass.
    pub(super) fn harvest(&self, limit: usize) -> Result<()> {
        let now = self.clock.now_ms();
        let mut stmt = self.db.prepare_cached(
            "SELECT key,parent,name,stamp,trash FROM displaced
            WHERE retry<=?1 AND (due<=?1 OR NOT EXISTS(SELECT 1 FROM items WHERE id=displaced.node))
            AND NOT EXISTS(SELECT 1 FROM pending) ORDER BY due LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![now, limit], |r| {
                Ok(Displaced {
                    key: r.get(0)?,
                    parent: r.get(1)?,
                    name: r.get(2)?,
                    before: r.get(3)?,
                    trash: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for row in rows {
            if let Err(e) = self.harvest_one(&row) {
                tracing::warn!(space=%self.info.id,error=%e,"displaced file recovery deferred");
                self.db.execute(
                    "UPDATE displaced SET retry=? WHERE key=?",
                    params![now.saturating_add(GRACE_MS), row.key],
                )?;
            }
        }
        Ok(())
    }
}
