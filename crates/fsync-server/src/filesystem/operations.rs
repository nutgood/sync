use std::fs::File;

use fsync_proto::filesystem::{Entry, History, Kind, MAX_SIZE, PART, Read, Target};

use super::catalog::{Catalog, Item};
use super::error::{self, Fault, Result, token};
use super::journal::{Intent, Place, ProtectedTrash};
use super::paths::{self, Stamp};

pub(super) struct Range {
    file: File,
    stamp: Stamp,
    offset: u64,
    length: u32,
    pub(super) capture: Option<Target>,
}
impl Range {
    /// The catalog lock is released after opening the verified inode.
    /// Concurrent in-place writes cause the whole range to be rejected.
    pub fn read(self) -> Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        let mut bytes = vec![0; self.length as usize];
        self.file
            .read_exact_at(&mut bytes, self.offset)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    Fault::Conflict
                } else {
                    e.into()
                }
            })?;
        if Stamp::require(&self.file)? != self.stamp {
            return Err(Fault::Conflict);
        }
        Ok(bytes)
    }
}

impl Catalog {
    pub fn open_range(&self, read: Read) -> Result<Range> {
        if read.offset > MAX_SIZE || read.length > PART {
            return Err(Fault::Bad("Invalid read range."));
        }
        // An immutable version is addressed by node and version. Moving
        // or renaming it must not invalidate the next range of a download.
        let item = if read.version.is_some() {
            self.item(read.target.node)?
        } else {
            self.matching(read.target)?
        };
        let e = &item.entry;
        if e.kind != Kind::File {
            return Err(Fault::Bad("Expected a file."));
        }
        let file = if let Some(version) = read.version {
            self.retained(e.node, version)?.0
        } else if e.deleted.is_some() {
            match self.retained(e.node, e.version) {
                Ok((file, _)) => file,
                Err(Fault::Missing) if item.trash.is_some() => paths::regular(
                    &self.dirs.trash,
                    item.trash.as_deref().ok_or(Fault::Missing)?,
                    &item.stamp,
                )?,
                Err(e) => return Err(e),
            }
        } else {
            let (item, dir) = self.live(read.target)?;
            paths::regular(&dir, &e.name, &item.stamp)?
        };
        let stamp = Stamp::require(&file)?;
        if read.offset + read.length as u64 > stamp.size {
            return Err(Fault::Bad("Read exceeds the file size."));
        }
        // A directory listing can expose a file before the bounded
        // foreground pass or background scanner has saved this version.
        // Only a complete small live read should bring that work forward.
        let capture = (self.info.history == History::Full
            && !e.recoverable
            && e.deleted.is_none()
            && read.version.is_none()
            && read.offset == 0
            && u64::from(read.length) == stamp.size
            && stamp.size <= super::capture::INTERACTIVE_LIMIT)
            .then_some(read.target);
        Ok(Range {
            file,
            stamp,
            offset: read.offset,
            length: read.length,
            capture,
        })
    }

    pub fn destination(&self, parent: u64, name: &str) -> Result<File> {
        paths::name(name)?;
        if self.info.ignored(name) {
            return Err(Fault::Bad(error::IGNORED));
        }
        self.check_destination(parent, name, 0)?;
        let dir = self.directory(parent)?;
        paths::absent(&dir, name)?;
        Ok(dir)
    }

    pub fn mkdir(&self, parent: u64, name: String) -> Result<Entry> {
        let dest = self.destination(parent, &name)?;
        let key = self.allocate("work")?;
        let dir = paths::create_dir(&self.dirs.work, &key)?;
        super::attributes::inherit(&self.info, &dir, &dest, None)?;
        let stamp = Stamp::require(&dir)?;
        Intent::new(Place::Work(key), Place::Live(parent, name), stamp, None).commit(self)
    }

    pub fn relocate(&self, target: Target, parent: u64, name: String) -> Result<Entry> {
        let (item, _) = self.live(target)?;
        if item.entry.parent == parent && item.entry.name == name {
            return Ok(item.entry);
        }
        self.exclude_descendant(parent, target.node)?;
        if self.same_entry(&item, parent, &name)? {
            return self.respell(item, name);
        }
        self.destination(parent, &name)?;
        Intent::new(
            Place::Live(item.entry.parent, item.entry.name),
            Place::Live(parent, name),
            item.stamp,
            Some(target),
        )
        .commit(self)
    }

    /// On storage which ignores case, a new spelling of a name already
    /// resolves to the item itself.
    fn same_entry(&self, item: &Item, parent: u64, name: &str) -> Result<bool> {
        if item.entry.parent != parent || self.info.ignored(name) {
            return Ok(false);
        }
        paths::name(name)?;
        self.check_destination(parent, name, item.entry.node)?;
        let dir = self.directory(parent)?;
        if self.smb_aliases
            && item.entry.kind == Kind::Folder
            && name.eq_ignore_ascii_case(&item.entry.name)
        {
            // Use the actual name, not an unlisted SMB directory alias. The
            // journal will check the source again before moving it.
            let (names, _) = paths::list(&dir)?;
            return Ok(names.binary_search(&item.entry.name).is_ok()
                && !names
                    .iter()
                    .any(|n| n != &item.entry.name && n.eq_ignore_ascii_case(name)));
        }
        Ok(super::journal::at(&dir, name)?
            .is_some_and(|found| found.identity == item.stamp.identity))
    }

    /// Linux does nothing when both names of a rename resolve to one file.
    /// Go through a visible temporary name in the same folder, so that an
    /// interruption between these two journaled moves cannot hide the file.
    fn respell(&self, item: Item, name: String) -> Result<Entry> {
        let parent = item.entry.parent;
        let between = format!("renaming-{}", token()?);
        self.destination(parent, &between)?;
        // Only the second move completes the request.
        let ticket = self.ticket.take();
        let step = |from: String, to: String, stamp, target| {
            Intent::new(
                Place::Live(parent, from),
                Place::Live(parent, to),
                stamp,
                Some(target),
            )
            .commit(self)
        };
        let parked = step(
            item.entry.name.clone(),
            between.clone(),
            item.stamp.clone(),
            item.entry.target(),
        )?;
        let stamp = self.item(parked.node)?.stamp;
        self.ticket.set(ticket);
        step(between.clone(), name, stamp.clone(), parked.target()).inspect_err(|_| {
            self.ticket.take();
            if let Err(error) = step(between, item.entry.name, stamp, parked.target()) {
                tracing::warn!(space=%self.info.id,%error,"interrupted rename keeps a temporary name");
            }
        })
    }

    /// Check a complete, stable view before moving a subtree to Trash.
    /// Special files are not managed and may never be discarded by Sync.
    /// The physical Trash entry keeps every byte, so this never copies.
    /// Nor does it compare large files, as the caller holds the library.
    fn protect_tree(&self, item: &Item, depth: usize) -> Result<()> {
        if depth > 256 {
            return Err(Fault::Bad(error::TOO_DEEP));
        }
        let node = item.entry.node;
        let mut checks = super::checks::Batch::default();
        let (skipped, _) = self.reconcile_with(node, &mut checks)?;
        let unverified = checks.unverified();
        if skipped > unverified {
            return Err(Fault::Bad(error::UNSUPPORTED));
        }
        if unverified > 0 {
            return Err(Fault::Unverified);
        }
        let dir = self.directory(node)?;
        let before = Stamp::require(&dir)?;
        for child in self.children(node)? {
            if child.entry.kind == Kind::Folder {
                self.protect_tree(&child, depth + 1)?;
            }
        }
        if before != Stamp::require(&dir)? {
            return Err(Fault::Conflict);
        }
        Ok(())
    }

    pub(super) fn require_restorable(&self, item: &Item, dir: &File) -> Result<()> {
        if let Some(uid) = self.link_uid()?
            && self.info.preserve_owner
            && !paths::may_link(dir, &item.entry.name, uid)?
        {
            return Err(Fault::Bad(error::RESTORE_OWNER));
        }
        Ok(())
    }
    pub fn delete(&self, target: Target) -> Result<Entry> {
        let (item, dir) = self.live(target)?;
        if item.entry.kind == Kind::Folder {
            self.protect_tree(&item, 0)?;
        } else {
            self.require_restorable(&item, &dir)?;
            // A separate snapshot also survives a writer which still has
            // the file open. It is optional, as Trash holds the original.
            if self.info.history == History::Full
                && item.stamp.size <= super::capture::INTERACTIVE_LIMIT
            {
                match self.capture(&item, &dir) {
                    Err(e) if e.full() => {}
                    result => result?,
                }
            }
        }
        let key = token()?;
        Intent::new(
            Place::Live(item.entry.parent, item.entry.name),
            Place::Trash(key),
            item.stamp,
            Some(target),
        )
        .commit(self)
    }

    pub fn purge(&self, target: Option<Target>, revision: Option<u64>) -> Result<()> {
        self.atomic(|| {
            if let Some(c) = revision {
                // The revision of a deleted item is that of its deletion.
                // Anything newer was not in the listing the owner confirmed.
                let unseen: bool = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM items WHERE deleted IS NOT NULL AND revision>?)",
                    [c],
                    |r| r.get(0),
                )?;
                if unseen || c > self.cursor()? {
                    return Err(Fault::Conflict);
                }
            }
            let ids = if let Some(t) = target {
                if self.matching(t)?.entry.deleted.is_none() {
                    return Err(Fault::Conflict);
                }
                vec![t.node]
            } else {
                let mut stmt = self
                    .db
                    .prepare("SELECT id FROM items WHERE deleted IS NOT NULL")?;
                stmt.query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<u64>>>()?
            };
            for node in ids {
                // Other directly deleted items, even below this folder,
                // remain independently recoverable.
                self.db.execute(
                    "WITH RECURSIVE tree(id) AS (VALUES(?1) UNION ALL
                    SELECT i.id FROM items i JOIN tree t ON i.parent=t.id WHERE i.deleted IS NULL)
                    DELETE FROM items WHERE id IN (SELECT id FROM tree)",
                    [node],
                )?;
                self.change(node, None, None, true)?;
            }
            self.remember(&fsync_proto::filesystem::Reply::Done)
        })
    }

    /// A folder deleted by an external tool has no physical Trash entry.
    /// Rebuild a complete retained tree privately before exposing it.
    pub(super) fn materialize(&self, node: u64, dir: &File, depth: usize) -> Result<()> {
        if depth > 256 {
            return Err(Fault::State("invalid snapshot depth"));
        }
        for child in self.children(node)? {
            let e = child.entry;
            if e.kind == Kind::Folder {
                let out = paths::create_dir(dir, &e.name)?;
                super::attributes::inherit(&self.info, &out, dir, None)?;
                self.materialize(e.node, &out, depth + 1)?;
                super::attributes::modified(&out, child.stamp.modified)?;
                out.sync_all()?;
            } else {
                let (file, size) = self.retained(e.node, e.version)?;
                self.require_free(size)?;
                let out = paths::exclusive(dir, &e.name)?;
                paths::copy_exact(&file, &out, size)?;
                super::attributes::inherit(&self.info, &out, dir, None)?;
                super::attributes::modified(&out, child.stamp.modified)?;
                out.sync_all()?;
            }
        }
        dir.sync_all()?;
        Ok(())
    }
    // Record the identities of the rebuilt files while the tree is
    // private. Another application may write, remove, or replace any
    // child immediately after the root becomes visible on disk.
    pub(super) fn stage_children(&self, node: u64, dir: &File, depth: usize) -> Result<()> {
        if depth > 256 {
            return Err(Fault::State("invalid snapshot depth"));
        }
        for item in self.children(node)? {
            let e = item.entry;
            let stamp = paths::current(dir, &e.name)?.ok_or(Fault::Conflict)?;
            if stamp.kind != e.kind || stamp.size != e.size {
                return Err(Fault::Conflict);
            }
            let body =
                serde_json::to_string(&stamp).map_err(|_| Fault::State("invalid rebuilt entry"))?;
            self.db
                .prepare_cached("INSERT INTO pending_children(node,stamp) VALUES(?,?)")?
                .execute(rusqlite::params![e.node, body])?;
            if e.kind == Kind::Folder {
                self.stage_children(e.node, &paths::dir(dir, &e.name)?, depth + 1)?;
            }
        }
        Ok(())
    }
    // Do not inspect public children in the commit or replay path. Only
    // restored bytes are associated with the retained version. Any edits
    // made since publication are detected by live() and the next rescan.
    pub(super) fn remap_children(&self, node: u64, depth: usize) -> Result<()> {
        use rusqlite::OptionalExtension;
        if depth > 256 {
            return Err(Fault::State("invalid snapshot depth"));
        }
        for item in self.children(node)? {
            let e = &item.entry;
            let recorded: Option<String> = self
                .db
                .prepare_cached("SELECT stamp FROM pending_children WHERE node=?")?
                .query_row([e.node], |r| r.get(0))
                .optional()?;
            // A journal from an older process has no prepared stamps.
            // Leave the old identities for reconciliation instead of
            // treating unknown public content as a verified snapshot.
            let Some(recorded) = recorded else {
                continue;
            };
            let stamp: Stamp = serde_json::from_str(&recorded)
                .map_err(|_| Fault::State("invalid rebuilt metadata"))?;
            self.observed(node, &e.name, &stamp, Some(&item), false, None)?;
            if e.kind == Kind::Folder {
                self.remap_children(e.node, depth + 1)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn restore(
        &self,
        target: Target,
        version: Option<u64>,
        parent: Option<u64>,
        name: Option<String>,
    ) -> Result<Entry> {
        self.restore_prepared(
            target,
            version,
            parent,
            name,
            super::transfer::Ready::default(),
        )
    }
    pub fn restore_prepared(
        &self,
        target: Target,
        version: Option<u64>,
        parent: Option<u64>,
        name: Option<String>,
        ready: super::transfer::Ready,
    ) -> Result<Entry> {
        let item = self.matching(target)?;
        let e = &item.entry;
        if e.deleted.is_none() {
            if parent.is_some() || name.is_some() || version.is_none() || e.kind != Kind::File {
                return Err(Fault::Bad("Choose a retained file version to restore."));
            }
            self.live(target)?;
        }
        let parent = parent.unwrap_or(e.parent);
        let name = name.unwrap_or_else(|| e.name.clone());
        if e.deleted.is_some() {
            self.exclude_descendant(parent, e.node)?;
            self.destination(parent, &name)?;
            if let Some(key) = &item.trash
                && version.is_none()
            {
                let stamp = paths::current(&self.dirs.trash, key)?.ok_or(Fault::Conflict)?;
                if !item.stamp.matches_identity(&stamp) {
                    return Err(Fault::Conflict);
                }
                let mut intent = Intent::new(
                    Place::Trash(key.clone()),
                    Place::Live(parent, name.clone()),
                    stamp,
                    Some(target),
                );
                if e.kind == Kind::File {
                    // An outside writer can retain a descriptor across the
                    // move to Trash. Do not reuse a version for new bytes.
                    let source = paths::regular(&self.dirs.trash, key, &intent.stamp)?;
                    match self.retained(e.node, e.version) {
                        Ok((before, size)) => {
                            if size != intent.stamp.size
                                || !paths::same_bytes(&source, &before, &intent.stamp)?
                            {
                                intent.revised = true;
                                if self.info.history == History::Full {
                                    intent.object = self.spare_backup(&source, &intent.stamp, 0)?;
                                }
                            }
                        }
                        // Managed Trash already holds the file. No extra
                        // copy or free disk space is required to restore it.
                        Err(Fault::Missing) => intent.revised = intent.stamp != item.stamp,
                        Err(e) => return Err(e),
                    }
                }
                return match intent.commit(self) {
                    Err(e) if item.entry.kind == Kind::File && e.cannot_link() => {
                        self.restore_copy(target, key, parent, name)
                    }
                    other => other,
                };
            }
        }

        let key = match &ready.restored {
            Some((work, _)) => work.clone(),
            None => self.allocate("work")?,
        };
        let created = (|| {
            if e.kind == Kind::Folder {
                if version.is_some() || !e.recoverable || !self.tree_complete(e.node)? {
                    return Err(Fault::Bad(error::INCOMPLETE));
                }
                let folder = paths::create_dir(&self.dirs.work, &key)?;
                super::attributes::inherit(&self.info, &folder, &self.directory(parent)?, None)?;
                self.materialize(e.node, &folder, 0)?;
                super::attributes::modified(&folder, item.stamp.modified)?;
                folder.sync_all()?;
                return Ok(());
            }
            let (source, size) = self.retained(e.node, version.unwrap_or(e.version))?;
            let output = if let Some((_, expected)) = &ready.restored {
                if Stamp::require(&source)? != *expected {
                    return Err(Fault::Conflict);
                }
                let output = paths::staged(&self.dirs.work, &key, true)?;
                if output.metadata()?.len() != size {
                    return Err(Fault::Conflict);
                }
                output
            } else {
                self.require_free(size)?;
                let output = paths::exclusive(&self.dirs.work, &key)?;
                paths::copy_exact(&source, &output, size)?;
                output
            };
            let modified: i64 = self.db.query_row(
                "SELECT modified FROM versions WHERE node=? AND version=?",
                rusqlite::params![e.node, version.unwrap_or(e.version)],
                |r| r.get(0),
            )?;
            super::attributes::modified(&output, modified)?;
            output.sync_all()?;
            Ok(())
        })();
        if let Err(err) = created {
            let _ = paths::remove_tree(&self.dirs.work, &key);
            return Err(err);
        }
        self.publish(
            key,
            parent,
            name,
            Some(target),
            false,
            ready.incoming.map(|(_, key)| key),
        )
    }

    // On mounts without rename-over-absent the fallback uses a hard link.
    // Linux may forbid linking a readable file owned by a different UID.
    // Keep the original in private Trash until a verified, permission-
    // preserving copy is fully published and the index commit succeeds.
    fn restore_copy(
        &self,
        target: Target,
        trash: &str,
        parent: u64,
        name: String,
    ) -> Result<Entry> {
        let prior = self.matching(target)?;
        let dir = self.destination(parent, &name)?;
        let stamp = paths::current(&self.dirs.trash, trash)?.ok_or(Fault::Missing)?;
        if prior.trash.as_deref() != Some(trash) || !prior.stamp.matches_identity(&stamp) {
            return Err(Fault::Conflict);
        }
        let source = paths::regular(&self.dirs.trash, trash, &stamp)?;
        let (key, ready) = self.private_copy(&source, &stamp, &dir)?;
        let mut intent = Intent::new(
            Place::Work(key),
            Place::Live(parent, name),
            ready,
            Some(target),
        );
        if self.info.history == History::Full {
            // The scanner saves this version later if there is no room now.
            intent.object = match self.backup(&source, &stamp) {
                Err(e) if e.full() => None,
                result => Some(result?),
            };
        }
        intent.protected = Some(ProtectedTrash {
            stamp,
            snapshot: None,
            new_version: false,
        });
        intent.commit(self)
    }

    fn private_copy(&self, source: &File, stamp: &Stamp, dir: &File) -> Result<(String, Stamp)> {
        self.require_free(stamp.size)?;
        let key = self.allocate("work")?;
        let file = paths::exclusive(&self.dirs.work, &key)?;
        paths::copy_exact(source, &file, stamp.size)?;
        file.set_modified(source.metadata()?.modified()?)?;
        super::attributes::inherit(&self.info, &file, dir, Some(source))?;
        if Stamp::require(source)? != *stamp {
            return Err(Fault::Conflict);
        }
        let ready = Stamp::require(&file)?;
        drop(file);
        self.dirs.work.sync_all()?;
        Ok((key, ready))
    }

    // An interruption may leave another UID's incumbent parked in
    // private storage. Do not abandon its public path on a denied link.
    pub(super) fn copy_back(
        &self,
        private: &File,
        retired: &str,
        stamp: &Stamp,
        dir: &File,
        name: &str,
    ) -> Result<()> {
        paths::absent(dir, name)?;
        let source = paths::regular(private, retired, stamp)?;
        let (key, ready) = self.private_copy(&source, stamp, dir)?;
        paths::move_exclusive(&self.dirs.work, &key, dir, name, &ready)?;
        self.dirs.work.sync_all()?;
        dir.sync_all()?;
        Ok(())
    }

    /// Restored bytes are already retained. Save the new version now if it
    /// is small and there is room, or else leave it to the scanner. `held`
    /// counts an uncommitted copy which the index does not charge for yet.
    fn spare_backup(&self, source: &File, stamp: &Stamp, held: u64) -> Result<Option<String>> {
        if stamp.size > super::capture::INTERACTIVE_LIMIT {
            return Ok(None);
        }
        match self
            .reserve_copy(held.saturating_add(stamp.size))
            .and_then(|()| self.backup(source, stamp))
        {
            Err(e) if e.full() => Ok(None),
            result => result.map(Some),
        }
    }

    fn protect_trash(&self, item: &Item, key: &str) -> Result<ProtectedTrash> {
        let stamp = paths::current(&self.dirs.trash, key)?.ok_or(Fault::Conflict)?;
        if !item.stamp.matches_identity(&stamp) || stamp.kind != Kind::File {
            return Err(Fault::Conflict);
        }
        let file = paths::regular(&self.dirs.trash, key, &stamp)?;
        let e = &item.entry;
        let new_version = match self.retained(e.node, e.version) {
            Ok((before, size)) => {
                if size == stamp.size && paths::same_bytes(&file, &before, &stamp)? {
                    return Ok(ProtectedTrash {
                        stamp,
                        snapshot: None,
                        new_version: false,
                    });
                }
                true
            }
            Err(Fault::Missing) => stamp != item.stamp,
            Err(e) => return Err(e),
        };
        let snapshot = Some(self.backup(&file, &stamp)?);
        Ok(ProtectedTrash {
            stamp,
            snapshot,
            new_version,
        })
    }

    pub fn publish(
        &self,
        key: String,
        parent: u64,
        name: String,
        target: Option<Target>,
        upload: bool,
        copied: Option<String>,
    ) -> Result<Entry> {
        let prior = if let Some(old) = target {
            let item = self.matching(old)?;
            if item.entry.deleted.is_none() {
                if item.entry.parent != parent
                    || item.entry.name != name
                    || item.entry.kind != Kind::File
                {
                    return Err(Fault::Conflict);
                }
                let (item, dir) = self.live(old)?;
                self.capture(&item, &dir)?;
                Some(item.stamp)
            } else if upload {
                return Err(Fault::Conflict);
            } else {
                self.destination(parent, &name)?;
                None
            }
        } else {
            self.destination(parent, &name)?;
            None
        };
        if paths::inspect(&self.dirs.work, &key)?.is_some_and(|s| s.kind == Kind::File) {
            let dir = self.directory(parent)?;
            let existing = prior
                .as_ref()
                .map(|s| paths::regular(&dir, &name, s))
                .transpose()?;
            let file = paths::staged(&self.dirs.work, &key, false)?;
            super::attributes::inherit(&self.info, &file, &dir, existing.as_ref())?;
        }
        // chmod can leave a local ctime in the SMB client's cache. Use
        // the same server metadata that snapshot and the journal verify.
        let stamp = paths::current(&self.dirs.work, &key)?.ok_or(Fault::Conflict)?;
        self.dirs.work.sync_all()?;
        let mut held = 0;
        let mut intent = Intent::new(
            Place::Work(key.clone()),
            Place::Live(parent, name),
            stamp,
            target,
        );
        if let Some(old) = prior {
            intent.replacing(old)?;
        } else if let Some(t) = target {
            let item = self.matching(t)?;
            if let Some(trash) = item.trash.as_ref() {
                let saved = self.protect_trash(&item, trash)?;
                if saved.snapshot.is_some() {
                    held = saved.stamp.size;
                }
                intent.protected = Some(saved);
            }
        }
        if upload {
            intent.upload = Some(key.clone());
        }
        if let Some(object) = copied {
            intent.object = Some(object);
        } else if intent.stamp.kind == Kind::File && self.info.history == History::Full {
            let source = paths::staged(&self.dirs.work, &key, false)?;
            intent.object = if upload {
                Some(self.backup(&source, &intent.stamp)?)
            } else {
                self.spare_backup(&source, &intent.stamp, held)?
            };
        }
        intent.commit(self)
    }
}
