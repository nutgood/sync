//! Reconcile ordinary directory entries with stable Sync IDs. A readdir miss
//! alone never deletes an entry. Confirm each removal relative to the same
//! still-mounted directory. I/O errors leave the previous view intact.
use std::collections::HashSet;
use std::fs::File;

use fsync_proto::filesystem::{History, Kind, ROOT, Target};
use rusqlite::{OptionalExtension, params};

use super::catalog::{Catalog, FIELDS, Item};
use super::error::{Fault, Result};
use super::paths::{self, Stamp};

const MAX_DEPTH: usize = 256;

impl Stamp {
    pub fn same_after_rename(&self, other: &Stamp) -> bool {
        self.identity == other.identity
            && self.kind == other.kind
            && self.size == other.size
            && self.mode == other.mode
            && self.change.rsplitn(3, ':').last() == other.change.rsplitn(3, ':').last()
    }
    fn reliable_inode(&self) -> bool {
        !self.identity.ends_with(":0:0")
    }
}

impl Catalog {
    pub fn mounted(&self) -> Result<()> {
        self.dirs.check(&self.info.root, &self.info.state)
    }

    /// Walk from the configured root on every open. A stored ID is never
    /// sufficient to resolve a component replaced by a different directory.
    pub fn directory(&self, node: u64) -> Result<File> {
        let mut chain = Vec::new();
        let mut id = node;
        while id != ROOT {
            if chain.len() >= MAX_DEPTH {
                return Err(Fault::Bad("Directory nesting exceeds 256 levels."));
            }
            let current = self.item(id)?;
            if current.entry.deleted.is_some() || current.entry.kind != Kind::Folder {
                return Err(Fault::Missing);
            }
            id = current.entry.parent;
            chain.push(current);
        }
        let mut parent = self.dirs.root.try_clone()?;
        for folder in chain.into_iter().rev() {
            parent = paths::dir(&parent, &folder.entry.name)?;
            if Stamp::require(&parent)?.identity != folder.stamp.identity {
                return Err(Fault::Conflict);
            }
        }
        Ok(parent)
    }

    pub fn exclude_descendant(&self, mut parent: u64, node: u64) -> Result<()> {
        for _ in 0..=MAX_DEPTH {
            if parent == ROOT {
                return Ok(());
            }
            if parent == node {
                return Err(Fault::Bad("Cannot move a folder into itself."));
            }
            parent = self.item(parent)?.entry.parent;
        }
        Err(Fault::Bad("Directory nesting exceeds 256 levels."))
    }

    pub fn live(&self, target: Target) -> Result<(Item, File)> {
        let item = self.matching(target)?;
        if item.entry.deleted.is_some() {
            return Err(Fault::Conflict);
        }
        let dir = self.directory(item.entry.parent)?;
        let current = match paths::inspect(&dir, &item.entry.name) {
            Ok(got) => got,
            Err(Fault::Missing) => None,
            Err(e) => return Err(e),
        };
        if current.as_ref() != Some(&item.stamp) {
            return Err(Fault::Conflict);
        }
        Ok((item, dir))
    }

    pub fn children(&self, parent: u64) -> Result<Vec<Item>> {
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT {FIELDS} FROM items WHERE parent=? AND deleted IS NULL ORDER BY id"
        ))?;
        Ok(stmt
            .query_map([parent], Item::row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn tree_complete(&self, node: u64) -> Result<bool> {
        Ok(self.db.query_row(
            "WITH RECURSIVE tree(id) AS (VALUES(?1) UNION ALL
            SELECT i.id FROM items i JOIN tree t ON i.parent=t.id WHERE i.deleted IS NULL)
            SELECT NOT EXISTS(SELECT 1 FROM items i JOIN tree t ON i.id=t.id WHERE
            (i.folder AND NOT i.scanned) OR (NOT i.folder AND NOT EXISTS
            (SELECT 1 FROM versions v WHERE v.node=i.id AND v.version=i.version)))",
            [node],
            |r| r.get(0),
        )?)
    }
    pub fn removed(&self, item: &Item, key: Option<&str>) -> Result<()> {
        let e = &item.entry;
        let complete = e.kind == Kind::Folder && self.tree_complete(e.node)?;
        let revision = self.change(e.node, Some(e.parent), None, false)?;
        self.db
            .prepare_cached("UPDATE items SET deleted=?,revision=?,trash=?,backed=? WHERE id=?")?
            .execute(params![
                self.clock.now_ms(),
                revision,
                key,
                complete,
                e.node
            ])?;
        Ok(())
    }

    /// File IDs survive renames, even when the old directory was observed
    /// first. On filesystems without birth times, don't revive tombstones
    /// from an inode number which the filesystem may have reused.
    fn relocated(&self, stamp: &Stamp, parent: u64) -> Result<Option<Item>> {
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT {FIELDS} FROM items WHERE identity=? AND trash IS NULL ORDER BY id DESC LIMIT 1"
        ))?;
        let Some(found) = stmt.query_row([&stamp.identity], Item::row).optional()? else {
            return Ok(None);
        };
        let e = &found.entry;
        if e.kind != stamp.kind
            || (!stamp.reliable_inode()
                && (e.deleted.is_some() || !stamp.same_after_rename(&found.stamp)))
        {
            return Ok(None);
        }
        if e.deleted.is_none() {
            // Do not transfer a still-live path or infer a move out of
            // private trash from a newly arrived inode.
            let old = match self.directory(e.parent) {
                Ok(d) => d,
                Err(Fault::Missing | Fault::Conflict) => return Ok(None),
                Err(e) => return Err(e),
            };
            match paths::inspect(&old, &e.name) {
                Err(Fault::Missing) => {}
                Ok(Some(other)) if other.identity != stamp.identity => {}
                Ok(_) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        if e.kind == Kind::Folder {
            self.exclude_descendant(parent, e.node)?;
        }
        Ok(Some(found))
    }

    pub fn capture(&self, item: &Item, parent: &File) -> Result<()> {
        let e = &item.entry;
        if e.kind == Kind::Folder || e.recoverable {
            return Ok(());
        }
        let file = paths::regular(parent, &e.name, &item.stamp)?;
        let key = self.dirs.snapshot(&file, &item.stamp)?;
        self.record(e.node, e.version, &key, &item.stamp)?;
        Ok(())
    }

    /// Record an observed create, content replacement, rename, or restoration.
    /// A prepared history object avoids copying the same upload twice.
    pub fn observed(
        &self,
        parent: u64,
        name: &str,
        stamp: &Stamp,
        old: Option<&Item>,
        content_changed: bool,
        object: Option<&str>,
    ) -> Result<Item> {
        let previous = old.map(|old| &old.entry);
        let id = if let Some(e) = previous {
            e.node
        } else {
            let node = self
                .db
                .prepare_cached(
                    "INSERT INTO items
                (parent,name,folder,identity,stamp,mode,size,modified,revision,version)
                VALUES(?,?,?,?,?,?,?,?,0,0)",
                )?
                .insert(params![
                    parent,
                    name,
                    stamp.kind == Kind::Folder,
                    stamp.identity,
                    stamp.change,
                    stamp.mode,
                    stamp.size,
                    stamp.modified
                ])? as u64;
            if node > fsync_proto::filesystem::MAX_SIZE {
                return Err(Fault::State("node ID exhausted"));
            }
            node
        };
        let from = previous.filter(|e| e.deleted.is_none()).map(|e| e.parent);
        let revision = self.change(id, from, Some(parent), false)?;
        let version = if stamp.kind == Kind::Folder {
            0
        } else if content_changed {
            revision
        } else {
            previous
                .ok_or(Fault::State("missing content version"))?
                .version
        };
        self.db.prepare_cached("UPDATE items SET parent=?,name=?,identity=?,stamp=?,mode=?,size=?,modified=?,revision=?,version=?,
            deleted=NULL,trash=NULL,backed=0 WHERE id=?")?.execute(params![parent,name,stamp.identity,stamp.change,stamp.mode,
                stamp.size,stamp.modified,revision,version,id])?;
        if let Some(key) = object {
            self.record(id, version, key, stamp)?;
        }
        if content_changed && stamp.kind == Kind::File {
            self.trim(id, version)?;
        }
        self.item(id)
    }

    fn observe_slot(&self, parent: u64, dir: &File, name: &str, stamp: &Stamp) -> Result<u64> {
        let mut current = self.named(parent, name)?;
        if let Some(slot) = &current
            && slot.stamp == *stamp
        {
            if self.info.history == History::Full {
                self.capture(slot, dir)?;
            }
            return Ok(slot.entry.node);
        }
        let mut moved = false;
        if current
            .as_ref()
            .is_none_or(|old| old.stamp.identity != stamp.identity)
        {
            let other = self.relocated(stamp, parent)?;
            if let Some(old) = &current
                && (other.is_some() || old.stamp.kind != stamp.kind || stamp.kind == Kind::Folder)
            {
                self.removed(old, None)?;
                current = None;
            }
            if other.is_some() {
                moved = true;
                current = other;
            }
        }
        let changed = stamp.kind == Kind::File
            && !(moved
                && current
                    .as_ref()
                    .is_some_and(|old| old.stamp.same_after_rename(stamp)));
        let item = self.observed(parent, name, stamp, current.as_ref(), changed, None)?;
        if self.info.history == History::Full {
            self.capture(&item, dir)?;
        }
        Ok(item.entry.node)
    }

    pub fn scan(&self, parent: u64) -> Result<u64> {
        let dir = self.directory(parent)?;
        let (names, mut skipped) = paths::list(&dir)?;
        let mut seen = HashSet::with_capacity(names.len());
        self.atomic(|| {
            for name in names {
                match paths::inspect(&dir, &name) {
                    Ok(Some(stamp)) => {
                        seen.insert(self.observe_slot(parent, &dir, &name, &stamp)?);
                    }
                    Ok(None) => skipped += 1,
                    Err(Fault::Missing) => {}
                    Err(e) => return Err(e),
                }
            }
            let mut stmt = self
                .db
                .prepare_cached("SELECT id FROM items WHERE parent=? AND deleted IS NULL")?;
            let ids = stmt
                .query_map([parent], |r| r.get::<_, u64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for id in ids {
                if seen.contains(&id) {
                    continue;
                }
                let old = self.item(id)?;
                match paths::inspect(&dir, &old.entry.name) {
                    Err(Fault::Missing) | Ok(None) => self.removed(&old, None)?,
                    Ok(Some(_)) => return Err(Fault::Conflict),
                    Err(e) => return Err(e),
                }
            }
            self.mounted()?;
            if parent != ROOT {
                self.directory(parent)?;
                self.db.execute(
                    "UPDATE items SET scanned=? WHERE id=? AND scanned<>?",
                    params![skipped == 0, parent, skipped == 0],
                )?;
            }
            Ok(skipped)
        })
    }

    /// Recursive scans release the catalog between directories.
    pub fn scan_children(&self, parent: u64) -> Result<Vec<u64>> {
        self.scan(parent)?;
        let mut stmt = self
            .db
            .prepare_cached("SELECT id FROM items WHERE parent=? AND folder AND deleted IS NULL")?;
        Ok(stmt
            .query_map([parent], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
}
