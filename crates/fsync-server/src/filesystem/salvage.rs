//! A rename can succeed and then be superseded before we can commit the
//! corresponding index update. Resolve that intent without ever writing to
//! the public tree again. An unavailable mount or database is retryable.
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
            .is_some_and(|s| s.identity == self.stamp.identity);
        let old = self.old.map(|target| db.item(target.node)).transpose()?;
        let retired = if let Some((_, key)) = &self.replace {
            inspect(&Place::Work(key.clone()))?.map(|_| key)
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
                    if destination.is_some_and(|s| s.identity == self.stamp.identity) {
                        let item = old
                            .as_ref()
                            .ok_or(Fault::State("missing deletion target"))?;
                        db.removed(item, Some(key))?;
                        committed = Some(db.item(item.entry.node)?.entry);
                    }
                }
                Place::Live(parent, name) => {
                    // A displaced file must no longer be usable as an
                    // unfinished upload. Preserve it independently of the
                    // prepared history copy of the published bytes.
                    if let Some(key) = retired {
                        let prior = old
                            .as_ref()
                            .ok_or(Fault::State("missing displaced target"))?;
                        db.watch_displaced(key, &prior.entry, None, false)?;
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
                                if source.is_some() {
                                    let prior = old
                                        .as_ref()
                                        .ok_or(Fault::State("missing displaced target"))?;
                                    db.watch_displaced(key, &prior.entry, None, false)?;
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
        if stamp.kind != Kind::File
            || before
                .as_ref()
                .is_some_and(|s| s.identity != stamp.identity)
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
            }
            self.db
                .execute("DELETE FROM displaced WHERE key=?", [&row.key])?;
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
