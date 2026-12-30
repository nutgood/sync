//! Reconcile ordinary directory entries with stable Sync IDs. A readdir miss
//! alone never deletes an entry. Confirm each removal relative to the same
//! still-mounted directory. I/O errors leave the previous view intact.
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fs::File;

use fsync_proto::filesystem::{Kind, ROOT, SkipReason, Skipped, Target};
use rusqlite::params;

use super::catalog::{Catalog, FIELDS, Item};
use super::error::{self, Fault, Result};
use super::paths::{self, Stamp};

const MAX_DEPTH: usize = 256;

impl Stamp {
    pub fn same_after_rename(&self, other: &Stamp) -> bool {
        self.matches_identity(other)
            && self.size == other.size
            && self.mode == other.mode
            && self.change.rsplitn(3, ':').last() == other.change.rsplitn(3, ':').last()
    }
    fn reliable_inode(&self) -> bool {
        !self.identity.ends_with(":0:0")
    }
}

/// The names in a directory, and the rows which lead to one of its entries
/// under another spelling, by the identity of that entry.
struct Listing {
    names: Vec<String>,
    respelled: OnceCell<HashMap<String, u64>>,
    smb_names: OnceCell<HashMap<String, Option<usize>>>,
}
impl Listing {
    /// Use the exact on-disk spelling on a case-insensitive SMB mount.
    /// Looking up an alternate spelling can invalidate file IDs. Avoid a
    /// directory walk per rename and refuse ambiguous aliases.
    fn inspect(&self, dir: &File, name: &str, smb: bool) -> Result<Option<Stamp>> {
        if smb && !self.contains(name) {
            let spellings = self.smb_names.get_or_init(|| {
                let mut index = HashMap::new();
                for (i, n) in self.names.iter().enumerate() {
                    index
                        .entry(n.to_ascii_lowercase())
                        .and_modify(|v| *v = None)
                        .or_insert(Some(i));
                }
                index
            });
            match spellings.get(&name.to_ascii_lowercase()) {
                Some(Some(i)) => return paths::inspect(dir, &self.names[*i]),
                Some(None) => return Err(Fault::Conflict),
                None => {}
            }
        }
        paths::inspect(dir, name)
    }

    fn contains(&self, name: &str) -> bool {
        self.names
            .binary_search_by(|n| n.as_str().cmp(name))
            .is_ok()
    }
}

/// Read a directory a second time, at most once per scan.
fn relisted<'a>(
    latest: &'a mut Option<HashSet<String>>,
    dir: &File,
) -> Result<&'a HashSet<String>> {
    if latest.is_none() {
        *latest = Some(paths::list(dir)?.0.into_iter().collect());
    }
    latest.as_ref().ok_or(Fault::State("missing listing"))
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
                return Err(Fault::Bad(error::TOO_DEEP));
            }
            let current = self.item(id)?;
            if current.entry.deleted.is_some() || current.entry.kind != Kind::Folder {
                return Err(Fault::Missing);
            }
            id = current.entry.parent;
            chain.push(current);
        }
        let mut parent = self.dirs.root.try_clone()?;
        Stamp::require(&parent)?;
        for folder in chain.into_iter().rev() {
            parent = paths::dir(&parent, &folder.entry.name)?;
            if !folder.stamp.matches_identity(&Stamp::require(&parent)?) {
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
                return Err(Fault::Bad(error::INTO_ITSELF));
            }
            parent = self.item(parent)?.entry.parent;
        }
        Err(Fault::Bad(error::TOO_DEEP))
    }

    pub fn live(&self, target: Target) -> Result<(Item, File)> {
        let mut item = self.matching(target)?;
        if item.entry.deleted.is_some() {
            return Err(Fault::Conflict);
        }
        let dir = self.directory(item.entry.parent)?;
        let current = match paths::current(&dir, &item.entry.name) {
            Ok(got) => got,
            Err(Fault::Missing) => None,
            Err(e) => return Err(e),
        };
        if let Some(observed) = current.as_ref()
            && observed.kind == Kind::Folder
            && item.stamp.kind == Kind::Folder
            && item.stamp.matches_identity(observed)
        {
            item.stamp = observed.clone();
        }
        if current.is_none() && self.draining(&item, &dir)? {
            return Err(Fault::Busy);
        }
        if current.as_ref() != Some(&item.stamp) {
            // Removal of a hidden NFS alias updates ctime. Keep the
            // conditional handle only if we can verify the actual bytes.
            // Large files use the unlocked verification in reconcile_with.
            let actual = current.ok_or(Fault::Conflict)?;
            if actual.size >= 1024 * 1024
                || !item.entry.recoverable
                || !item.stamp.same_after_rename(&actual)
                || !self.was_draining(item.entry.node)?
            {
                return Err(Fault::Conflict);
            }
            let file = paths::regular(&dir, &item.entry.name, &actual)?;
            let (before, _) = self.retained(item.entry.node, item.entry.version)?;
            if !paths::same_bytes(&file, &before, &actual)? {
                return Err(Fault::Conflict);
            }
            self.alias_closed(item.entry.node, &actual)?;
            item.stamp = actual;
        }
        Ok((item, dir))
    }

    fn alias_closed(&self, node: u64, stamp: &Stamp) -> Result<()> {
        self.db.execute(
            "UPDATE items SET identity=?,stamp=? WHERE id=?",
            params![stamp.identity, stamp.change, node],
        )?;
        self.db
            .execute("DELETE FROM draining WHERE node=?", [node])?;
        Ok(())
    }

    fn was_draining(&self, node: u64) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM draining WHERE node=?)")?
            .query_row([node], |r| r.get(0))?)
    }
    fn draining(&self, item: &Item, dir: &File) -> Result<bool> {
        Ok(self.was_draining(item.entry.node)?
            && paths::draining(dir, &item.entry.name, &item.stamp)?.is_some())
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
            i.unsupported OR (i.folder AND NOT i.scanned) OR (NOT i.folder AND NOT EXISTS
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
        if let Some(key) = key
            && e.kind == Kind::File
            && !e.recoverable
        {
            // The physical Trash name is the only copy in managed mode.
            // Record post-rename ctime so a later write through an open
            // descriptor cannot be mistaken for the same version.
            let at = paths::inspect(&self.dirs.trash, key)?.ok_or(Fault::Conflict)?;
            if !item.stamp.matches_identity(&at) {
                return Err(Fault::Conflict);
            }
            self.db.execute(
                "UPDATE items SET stamp=?,mode=?,size=?,modified=?,version=? WHERE id=?",
                params![
                    at.change,
                    at.mode,
                    at.size,
                    at.modified,
                    if item.stamp.same_after_rename(&at) {
                        e.version
                    } else {
                        revision
                    },
                    e.node
                ],
            )?;
        }
        Ok(())
    }

    /// File IDs survive renames, even when the old directory was observed
    /// first. Without a birth time accept a very recent deletion only when
    /// inode, kind, size, mtime and mode all match the vacated item.
    /// A live row is more certain than a deleted one, and the last row to
    /// change is more certain than one which held the inode before it.
    fn relocated(&self, stamp: &Stamp, parent: u64) -> Result<Option<Item>> {
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT {FIELDS} FROM items WHERE identity IN (?1,?2) AND trash IS NULL
            ORDER BY deleted IS NULL DESC,identity=?1 DESC,revision DESC LIMIT 16"
        ))?;
        let candidates = stmt
            .query_map(params![stamp.identity, stamp.without_birth()], Item::row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for found in candidates {
            let e = &found.entry;
            let stale = e.deleted.is_some_and(|t| {
                self.clock.now_ms().saturating_sub(t)
                    > (self.info.scan_seconds as i64 * 2000).max(30_000)
            });
            if e.kind != stamp.kind
                || (!found.stamp.reliable_inode()
                    && (stale || !found.stamp.same_after_rename(stamp)))
            {
                continue;
            }
            if e.deleted.is_none() {
                // A missing previous parent is normal when an application
                // moves a file and removes the now-empty directory.
                match self.directory(e.parent) {
                    Ok(old) => match paths::inspect(&old, &e.name) {
                        Err(Fault::Missing) => {}
                        // The file is still under its old name.
                        Ok(Some(other)) if other.identity == stamp.identity => return Ok(None),
                        // An application kept the previous file as a backup
                        // and saved a new one. The history belongs to the
                        // name in use, however the backup's name is sorted.
                        Ok(Some(other)) if e.kind == Kind::File && other.kind == Kind::File => {
                            continue;
                        }
                        Ok(Some(_)) => {}
                        // People leave a symlink behind for old paths.
                        Ok(None) if paths::vacated(&old, &e.name)? => {}
                        Ok(None) => continue,
                        Err(e) => return Err(e),
                    },
                    Err(Fault::Missing | Fault::Conflict | Fault::Bad(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            if e.kind == Kind::Folder {
                self.exclude_descendant(parent, e.node)?;
            }
            return Ok(Some(found));
        }
        Ok(None)
    }

    /// On storage that ignores case, a name missing from the listing can
    /// still lead to an entry with another spelling. As with an exact name,
    /// a file keeps its history when it was replaced as well, but a folder
    /// has to be the same one.
    fn respelled(
        &self,
        parent: u64,
        dir: &File,
        listing: &Listing,
    ) -> Result<HashMap<String, u64>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id,name FROM items WHERE parent=? AND deleted IS NULL ORDER BY revision DESC",
        )?;
        let mut unlisted = Vec::new();
        for row in stmt.query_map([parent], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (id, name): (u64, String) = row?;
            if !listing.contains(&name) {
                unlisted.push((id, name));
            }
        }
        let mut found = Vec::new();
        for (id, name) in unlisted {
            match listing.inspect(dir, &name, self.smb_aliases) {
                Ok(Some(stamp)) => found.push((id, name, stamp)),
                Ok(None) | Err(Fault::Missing | Fault::Conflict | Fault::Io(_)) => {}
                Err(e) => return Err(e),
            }
        }
        let mut rows = HashMap::new();
        if found.is_empty() {
            return Ok(rows);
        }
        // The old name may just have reappeared.
        let latest = paths::list(dir)?.0;
        for (id, name, stamp) in found {
            let old = self.item(id)?;
            if latest.binary_search(&name).is_ok() || old.stamp.kind != stamp.kind {
                continue;
            }
            // An older index can hold several spellings of one file.
            if old.stamp.matches_identity(&stamp) {
                rows.insert(stamp.identity, id);
            } else if stamp.kind == Kind::File {
                rows.entry(stamp.identity).or_insert(id);
            }
        }
        Ok(rows)
    }

    /// The item which this entry replaced or renamed by changing only the
    /// spelling. Look at every row once per scan, however many names are new.
    fn spelled_before(
        &self,
        parent: u64,
        dir: &File,
        stamp: &Stamp,
        listing: &Listing,
    ) -> Result<Option<Item>> {
        let rows = match listing.respelled.get() {
            Some(rows) => rows,
            None => {
                let rows = self.respelled(parent, dir, listing)?;
                listing.respelled.get_or_init(|| rows)
            }
        };
        let Some(id) = rows.get(&stamp.identity) else {
            return Ok(None);
        };
        // An earlier entry of this scan may have taken the row.
        let old = self.item(*id)?;
        let e = &old.entry;
        let same = e.deleted.is_none()
            && e.parent == parent
            && !listing.contains(&e.name)
            && listing
                .inspect(dir, &e.name, self.smb_aliases)?
                .is_some_and(|s| s.identity == stamp.identity);
        Ok(same.then_some(old))
    }

    /// An atomic save hands the temporary file's inode to the item it
    /// replaced. The temporary row must not claim that inode again on a
    /// later rename, or the original would lose its ID and history. A
    /// folder can only be ambiguous after deletion. Physical Trash still
    /// needs the identity to verify its own files.
    fn claim(&self, node: u64, stamp: &Stamp) -> Result<()> {
        self.db
            .prepare_cached(
                "UPDATE items SET identity='retired:'||id WHERE identity IN (?1,?2)
                AND id<>?3 AND trash IS NULL AND (deleted IS NOT NULL OR NOT folder)",
            )?
            .execute(params![stamp.identity, stamp.without_birth(), node])?;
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
        if previous.is_some() {
            self.db
                .prepare_cached("DELETE FROM draining WHERE node=?")?
                .execute([id])?;
        }
        let from = previous.filter(|e| e.deleted.is_none()).map(|e| e.parent);
        let revision = self.change(id, from, Some(parent), false)?;
        if previous.is_some_and(|e| e.deleted.is_some()) {
            self.untrashed(revision)?;
        }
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
            deleted=NULL,trash=NULL,backed=0,unsupported=0 WHERE id=?")?.execute(params![parent,name,stamp.identity,stamp.change,stamp.mode,
                stamp.size,stamp.modified,revision,version,id])?;
        self.claim(id, stamp)?;
        if let Some(key) = object {
            self.record(id, version, key, stamp)?;
        }
        if content_changed && stamp.kind == Kind::File {
            self.trim(id, version)?;
        }
        self.item(id)
    }

    fn visibility(&self, item: &Item, unsupported: bool) -> Result<()> {
        let e = &item.entry;
        if self
            .db
            .prepare_cached("UPDATE items SET unsupported=?1 WHERE id=?2 AND unsupported<>?1")?
            .execute(params![unsupported, e.node])?
            != 0
        {
            let revision = self.change(e.node, Some(e.parent), Some(e.parent), false)?;
            self.db.execute(
                "UPDATE items SET revision=? WHERE id=?",
                params![revision, e.node],
            )?;
        }
        Ok(())
    }

    fn observe_slot(
        &self,
        parent: u64,
        dir: &File,
        name: &str,
        stamp: &Stamp,
        listing: &Listing,
        checks: &mut super::checks::Batch,
    ) -> Result<u64> {
        let mut current = self.named(parent, name)?;
        if let Some(slot) = &current {
            self.visibility(slot, false)?;
            if slot.stamp == *stamp {
                return Ok(slot.entry.node);
            }
            if slot.stamp.matches_identity(stamp)
                && (stamp.kind == Kind::Folder
                    || (slot.stamp.change == stamp.change
                        && slot.stamp.size == stamp.size
                        && slot.stamp.mode == stamp.mode))
            {
                // Child activity and learning the creation time do not
                // create a new content version or invalidate the handle.
                self.db
                    .prepare_cached(
                        "UPDATE items SET identity=?,stamp=?,mode=?,modified=? WHERE id=?",
                    )?
                    .execute(params![
                        stamp.identity,
                        stamp.change,
                        stamp.mode,
                        stamp.modified,
                        slot.entry.node
                    ])?;
                return Ok(slot.entry.node);
            }
        }
        let mut moved = false;
        // Many editors save by renaming a temporary file over the open file.
        // Preserve the destination's identity and its version chain, even if
        // the temporary file has already been observed by a previous scan.
        if let Some(old) = &current
            && (old.stamp.kind != stamp.kind || stamp.kind == Kind::Folder)
        {
            self.removed(old, None)?;
            current = None;
        }
        if current.is_none() {
            current = match self.spelled_before(parent, dir, stamp, listing)? {
                Some(old) => Some(old),
                None => self.relocated(stamp, parent)?,
            };
            moved = current.is_some();
        }
        let mut changed = stamp.kind == Kind::File;
        if let Some(old) = &current
            && changed
            && old.stamp.size == stamp.size
            && old.stamp.change.rsplitn(3, ':').last() == stamp.change.rsplitn(3, ':').last()
        {
            if old.entry.recoverable {
                let retained = self.retained(old.entry.node, old.entry.version)?.0;
                let file = paths::regular(dir, name, stamp)?;
                changed = !checks.equal(old, file, retained, stamp)?;
                if !changed
                    && !moved
                    && old.stamp.same_after_rename(stamp)
                    && self.was_draining(old.entry.node)?
                {
                    self.alias_closed(old.entry.node, stamp)?;
                    return Ok(old.entry.node);
                }
            } else if moved && old.stamp.same_after_rename(stamp) {
                changed = false;
            }
        }
        let item = self.observed(parent, name, stamp, current.as_ref(), changed, None)?;
        Ok(item.entry.node)
    }

    // A name which is currently a hard link, a symlink, a special file or a
    // nested mount has not been deleted. Hide it and keep its identity and
    // existing history until it is an ordinary file again.
    fn skip(&self, parent: u64, name: &str, seen: &mut HashSet<u64>) -> Result<()> {
        if let Some(old) = self.named(parent, name)? {
            self.visibility(&old, true)?;
            seen.insert(old.entry.node);
        }
        Ok(())
    }

    /// Another live item in the same folder is this exact file. Inspected
    /// files have a single link, so it can only be the same directory entry.
    fn spelled_again(&self, old: &Item, found: &Stamp) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM items WHERE identity=? AND parent=? AND id<>?
                AND deleted IS NULL)",
            )?
            .query_row(
                params![found.identity, old.entry.parent, old.entry.node],
                |r| r.get(0),
            )?)
    }

    pub fn reconcile(&self, parent: u64) -> Result<(u64, Vec<Skipped>)> {
        self.reconcile_with(parent, &mut super::checks::Batch::inline())
    }
    pub fn reconcile_with(
        &self,
        parent: u64,
        checks: &mut super::checks::Batch,
    ) -> Result<(u64, Vec<Skipped>)> {
        let mut notices = Vec::new();
        let mut notice = |name: &str, reason: SkipReason| {
            if notices.len() < 32 {
                notices.push(Skipped {
                    name: name.to_owned(),
                    reason,
                });
            }
        };
        let dir = self.directory(parent)?;
        let (names, mut skipped) = paths::list(&dir)?;
        let mut seen = HashSet::with_capacity(names.len());
        let listing = Listing {
            names,
            respelled: OnceCell::new(),
            smb_names: OnceCell::new(),
        };
        self.atomic(|| {
            for name in &listing.names {
                if self.info.ignored(name) {
                    self.skip(parent, name, &mut seen)?;
                    notice(name, SkipReason::Ignored);
                    skipped += 1;
                    continue;
                }
                let observed = match paths::inspect(&dir, name) {
                    Ok(Some(stamp)) => {
                        self.observe_slot(parent, &dir, name, &stamp, &listing, checks)
                    }
                    Ok(None) => {
                        if let Some(item) = self.named(parent, name)?
                            && self.draining(&item, &dir)?
                        {
                            seen.insert(item.entry.node);
                            continue;
                        }
                        self.skip(parent, name, &mut seen)?;
                        notice(name, SkipReason::Unsupported);
                        skipped += 1;
                        continue;
                    }
                    Err(e) => Err(e),
                };
                match observed {
                    Ok(id) => {
                        seen.insert(id);
                    }
                    Err(Fault::Conflict | Fault::Missing | Fault::Io(_)) => {
                        notice(name, SkipReason::Unavailable);
                        // A changing or temporarily inaccessible entry
                        // should not stop discovery of its siblings.
                        if let Some(old) = self.named(parent, name)? {
                            seen.insert(old.entry.node);
                        }
                        skipped += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            let mut stmt = self
                .db
                .prepare_cached("SELECT id FROM items WHERE parent=? AND deleted IS NULL")?;
            let ids = stmt
                .query_map([parent], |r| r.get::<_, u64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut latest = None;
            for id in ids {
                // An external rename may be awaiting an unlocked byte
                // comparison. Do not report its old name as a deletion.
                if seen.contains(&id) || checks.verifying(id) {
                    continue;
                }
                let old = self.item(id)?;
                match listing.inspect(&dir, &old.entry.name, self.smb_aliases) {
                    Err(Fault::Missing) => self.removed(&old, None)?,
                    Ok(None) => {
                        self.visibility(&old, true)?;
                        notice(&old.entry.name, SkipReason::Unsupported);
                        skipped += 1;
                    }
                    // An index may hold both spellings of one file. Confirm
                    // that the old one did not just reappear, and keep its
                    // history in Trash.
                    Ok(Some(found))
                        if !listing.contains(&old.entry.name)
                            && self.spelled_again(&old, &found)?
                            && !relisted(&mut latest, &dir)?.contains(&old.entry.name) =>
                    {
                        self.removed(&old, None)?
                    }
                    Ok(Some(_)) | Err(Fault::Conflict | Fault::Io(_)) => {
                        notice(&old.entry.name, SkipReason::Unavailable);
                        skipped += 1
                    }
                    Err(e) => return Err(e),
                }
            }
            self.mounted()?;
            if parent != ROOT {
                self.directory(parent)?;
                self.db.execute(
                    "UPDATE items SET scanned=?1 WHERE id=?2 AND scanned<>?1",
                    params![skipped == 0, parent],
                )?;
            }
            Ok(())
        })?;
        Ok((skipped, notices))
    }

    #[cfg(test)]
    pub fn scan(&self, parent: u64) -> Result<u64> {
        let (skipped, _) = self.reconcile(parent)?;
        self.capture_small(parent)?;
        Ok(skipped)
    }

    #[cfg(test)]
    pub fn scan_children(&self, parent: u64) -> Result<Vec<u64>> {
        self.scan(parent)?;
        self.indexed_folders(parent)
    }
    pub fn indexed_folders(&self, parent: u64) -> Result<Vec<u64>> {
        let mut stmt=self.db.prepare_cached("SELECT id FROM items WHERE parent=? AND folder AND deleted IS NULL AND NOT unsupported")?;
        Ok(stmt
            .query_map([parent], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
}
