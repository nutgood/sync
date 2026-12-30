//! Durable identity, history, change cursors and upload reservations. A separate
//! local SQLite file per library keeps private records out of the exported tree.
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use fsync_proto::filesystem::{Change, Entry, Kind, MAX_SIZE, Reply, Target, Version};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};

use super::config::{self, Mapping};
use super::error::{Fault, Result, token};
use super::paths::{self, Dirs, Stamp};
use crate::clock::Clock;

const PAGE: usize = 256;
const WINDOW: u64 = 50_000;
/// Listing scope of the library Trash, next to the folder node numbers.
const TRASH: i64 = -1;
pub(super) const FIELDS: &str = "id,parent,name,folder,identity,stamp,mode,size,modified,revision,version,deleted,trash, \
  backed OR EXISTS(SELECT 1 FROM versions v WHERE v.node=items.id AND v.version=items.version)";

pub(super) struct Catalog {
    pub db: Connection,
    pub dirs: Dirs,
    pub smb_aliases: bool,
    pub info: Arc<Mapping>,
    pub clock: Arc<dyn Clock>,
    pub ticket: std::cell::Cell<Option<super::receipts::Ticket>>,
    link_uid: std::cell::OnceCell<Option<u32>>,
    pub(super) upload_rate: super::uploads::WriteRate,
    _index_lock: paths::FileLock,
}

#[derive(Debug, Clone)]
pub(super) struct Item {
    pub entry: Entry,
    pub stamp: Stamp,
    pub trash: Option<String>,
}
impl Item {
    pub fn row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let kind = if row.get::<_, bool>(3)? {
            Kind::Folder
        } else {
            Kind::File
        };
        let trash: Option<String> = row.get(12)?;
        let stamp = Stamp {
            kind,
            identity: row.get(4)?,
            change: row.get(5)?,
            mode: row.get(6)?,
            size: row.get(7)?,
            modified: row.get(8)?,
        };
        let entry = Entry {
            node: row.get(0)?,
            parent: row.get(1)?,
            name: row.get(2)?,
            kind,
            revision: row.get(9)?,
            version: row.get(10)?,
            size: stamp.size,
            modified: stamp.modified,
            deleted: row.get(11)?,
            recoverable: trash.is_some() || row.get(13)?,
        };
        Ok(Self {
            entry,
            stamp,
            trash,
        })
    }
}

/// Only accept the artifacts of a partial first open. A lost local index
/// must never cause the private bytes of an existing space to be adopted.
fn empty_setup(state: &Path, paired: bool) -> Result<()> {
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        let md = fs::symlink_metadata(entry.path())?;
        let ok = match entry.file_name().to_str() {
            Some("objects" | "trash" | "work") if md.is_dir() => {
                fs::read_dir(entry.path())?.next().is_none()
            }
            Some("writer.lock") => md.is_file() && md.nlink() == 1 && md.len() == 0,
            Some("space.id") => paired && md.is_file() && md.nlink() == 1,
            _ => false,
        };
        if !ok {
            return Err(Fault::State(
                "expected an empty private directory for a new index",
            ));
        }
    }
    Ok(())
}

impl Catalog {
    pub fn open(index: &Path, info: Arc<Mapping>, clock: Arc<dyn Clock>) -> Result<Self> {
        info.verify_paths().map_err(|_| Fault::Offline)?;
        let db_path = index.join(format!("{}.sqlite3", info.id));
        let guard = paths::lock(&index.join(format!("{}.lock", info.id)))?;
        let known = db_path.try_exists()?;
        if known && !info.state.is_dir() {
            return Err(Fault::Offline);
        }
        config::private(&info.state)
            .map_err(|_| Fault::Bad("expected private state storage with mode 0700"))?;
        if known {
            let md = fs::symlink_metadata(&db_path)?;
            if !md.is_file() || md.nlink() != 1 {
                return Err(Fault::State("invalid filesystem index"));
            }
        } else {
            empty_setup(&info.state, false)?;
        }
        let db = Connection::open_with_flags(
            &db_path,
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            PRAGMA secure_delete=FAST; PRAGMA trusted_schema=OFF;",
        )?;
        let format: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let initializing = match format {
            0 if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                r.get::<_, bool>(0)
            })? =>
            {
                empty_setup(&info.state, false)?;
                true
            }
            1 => {
                let unfinished = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='initializing')",
                    [],
                    |r| r.get::<_, bool>(0),
                )?;
                if unfinished {
                    empty_setup(&info.state, true)?;
                }
                for sub in ["objects", "trash", "work"] {
                    if !info.state.join(sub).is_dir() {
                        return Err(Fault::State("missing state subdirectory"));
                    }
                }
                unfinished
            }
            _ => return Err(Fault::State("unsupported filesystem index version")),
        };
        let dirs = Dirs::open(&info.root, &info.state)?;
        // Device numbers can change after a remount. Pair the index to the
        // exact private marker and exported directory instead.
        let root = Stamp::require(&dirs.root)?;
        let binding = format!(
            "sync-files-v1\n{}\n{}\n{}\n",
            info.id,
            info.owner.to_ascii_lowercase(),
            root.identity
        );
        // Store the random binding in the local database before publishing
        // it to the mount. A power loss is retryable at either commit point.
        if format == 0 {
            // Another local index may have initialized this mount while
            // we waited for its exclusive writer lock.
            empty_setup(&info.state, false)?;
            let marker = format!("{binding}{}\n", token()?);
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.execute("INSERT INTO volume VALUES (?)", [&marker])?;
            tx.execute("CREATE TABLE initializing (unused INTEGER)", [])?;
            tx.commit()?;
            File::open(index)?.sync_all()?;
        }
        let local: String = db.query_row("SELECT binding FROM volume", [], |r| r.get(0))?;
        let unknown = format!(
            "sync-files-v1\n{}\n{}\n{}\n",
            info.id,
            info.owner.to_ascii_lowercase(),
            root.without_birth()
        );
        if !local.starts_with(&binding) && !local.starts_with(&unknown) {
            return Err(Fault::State(
                "index, owner and export must match the original library",
            ));
        }
        if initializing {
            empty_setup(&info.state, true)?;
            match paths::read_marker(&dirs.state) {
                Ok(value) if value == local => {}
                Ok(value) if local.starts_with(&value) => {
                    // The first write stopped mid-marker. There are no
                    // private files and no committed operations yet.
                    paths::unlink(&dirs.state, "space.id")?;
                    paths::write_marker(&dirs.state, &local)?;
                }
                Err(Fault::Missing) => paths::write_marker(&dirs.state, &local)?,
                _ => {
                    return Err(Fault::State(
                        "mismatched state during library initialization",
                    ));
                }
            }
            dirs.state.sync_all()?;
            db.execute("DROP TABLE initializing", [])?;
        }
        if paths::read_marker(&dirs.state)? != local {
            return Err(Fault::State(
                "the index must be paired with its original state directory",
            ));
        }
        // Keep the original on-disk pairing token unchanged. If the NAS
        // starts reporting birth time, pin it locally from now on. Losing
        // a known time or reusing a root inode must still fail closed.
        if local.starts_with(&unknown) {
            db.execute("CREATE TABLE IF NOT EXISTS learned_root(slot INTEGER PRIMARY KEY CHECK(slot=1),identity TEXT NOT NULL)",[])?;
            if binding != unknown {
                db.execute(
                    "INSERT OR IGNORE INTO learned_root VALUES(1,?)",
                    [&root.identity],
                )?;
            }
            let learned: Option<String> = db
                .query_row("SELECT identity FROM learned_root WHERE slot=1", [], |r| {
                    r.get(0)
                })
                .optional()?;
            if learned.as_ref().is_some_and(|id| *id != root.identity) {
                return Err(Fault::State(
                    "the export root no longer matches the original library",
                ));
            }
        }
        db.execute_batch(
            "-- A concurrent save can race a move with an unsupported directory entry.
            -- If the public path is occupied, keep it for operator recovery, never GC.
            CREATE TABLE IF NOT EXISTS quarantine (
              key TEXT PRIMARY KEY, kind TEXT NOT NULL, parent INTEGER NOT NULL,
              name TEXT NOT NULL, noticed INTEGER NOT NULL
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS draining(node INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE);
            CREATE TABLE IF NOT EXISTS upload_streams(
              handle TEXT PRIMARY KEY REFERENCES uploads(handle) ON DELETE CASCADE,
              start INTEGER NOT NULL, attempt TEXT NOT NULL
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS pending_children (
              node INTEGER PRIMARY KEY, stamp TEXT NOT NULL,
              slot INTEGER NOT NULL DEFAULT 1 REFERENCES pending(slot) ON DELETE CASCADE
            );
            -- The last change to each listing. Unlike the change log it is never
            -- pruned, and it does not move when an unrelated folder changes.
            CREATE TABLE IF NOT EXISTS scopes(listing INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
            CREATE TRIGGER IF NOT EXISTS drop_scope AFTER DELETE ON items WHEN old.folder BEGIN
              DELETE FROM scopes WHERE listing=old.id;
            END;
            CREATE TEMP TABLE transferring(key TEXT PRIMARY KEY,history INTEGER NOT NULL,size INTEGER NOT NULL) WITHOUT ROWID;
            CREATE TEMP TABLE capturing(node INTEGER NOT NULL, version INTEGER NOT NULL,
            key TEXT NOT NULL UNIQUE, size INTEGER NOT NULL, PRIMARY KEY(node,version)) WITHOUT ROWID;",
        )?;
        let smb_aliases = crate::pools::mount_kind(&dirs.root)? == crate::pools::Mount::Smb
            && paths::ascii_aliases(&dirs.state, "space.id")?;
        if smb_aliases {
            db.execute(
                "CREATE INDEX IF NOT EXISTS smb_names ON items(parent, name COLLATE NOCASE)
                 WHERE deleted IS NULL",
                [],
            )?;
        }
        Ok(Self {
            db,
            info,
            dirs,
            smb_aliases,
            clock,
            ticket: std::cell::Cell::new(None),
            link_uid: std::cell::OnceCell::new(),
            upload_rate: Default::default(),
            _index_lock: guard,
        })
    }

    // Probe once per attachment, on the first operation requiring it.
    // Opening a full volume for recovery or cleanup must not need a new inode.
    pub(super) fn link_uid(&self) -> Result<Option<u32>> {
        if let Some(uid) = self.link_uid.get() {
            return Ok(*uid);
        }
        let source = self.allocate("work")?;
        let target = self.allocate("work")?;
        let uid = paths::probe_move(&self.dirs.work, &source, &target)?;
        self.db.execute(
            "DELETE FROM reclaim WHERE kind='work' AND key IN (?,?)",
            [source, target],
        )?;
        Ok(*self.link_uid.get_or_init(|| uid))
    }

    pub fn atomic<T>(&self, mutate: impl FnOnce() -> Result<T>) -> Result<T> {
        let tx = self.db.unchecked_transaction()?;
        let result = mutate()?;
        tx.commit()?;
        Ok(result)
    }

    pub fn item(&self, node: u64) -> Result<Item> {
        if node == 0 || node > MAX_SIZE {
            return Err(Fault::Missing);
        }
        let mut stmt = self
            .db
            .prepare_cached(&format!("SELECT {FIELDS} FROM items WHERE id=?"))?;
        stmt.query_row([node], Item::row)
            .optional()?
            .ok_or(Fault::Missing)
    }

    pub fn named(&self, parent: u64, name: &str) -> Result<Option<Item>> {
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT {FIELDS} FROM items WHERE parent=? AND name=? AND deleted IS NULL"
        ))?;
        Ok(stmt
            .query_row(params![parent, name], Item::row)
            .optional()?)
    }

    /// Check the catalog before looking up a proposed name on disk. A
    /// second spelling of an SMB folder can disable server inode numbers
    /// for this entire mount. SQLite NOCASE folds ASCII, like the scanner.
    /// The caller must still check for unindexed entries on the volume.
    pub fn check_destination(&self, parent: u64, name: &str, moving: u64) -> Result<()> {
        let query = if self.smb_aliases {
            "SELECT 1 FROM items WHERE parent=? AND name=? COLLATE NOCASE AND id<>? AND deleted IS NULL"
        } else {
            "SELECT 1 FROM items WHERE parent=? AND name=? AND id<>? AND deleted IS NULL"
        };
        if self
            .db
            .prepare_cached(query)?
            .exists(params![parent, name, moving])?
        {
            return Err(Fault::Conflict);
        }
        Ok(())
    }

    pub fn matching(&self, target: Target) -> Result<Item> {
        let item = self.item(target.node)?;
        if target.revision != item.entry.revision {
            return Err(Fault::Conflict);
        }
        Ok(item)
    }

    pub fn change(
        &self,
        node: u64,
        from: Option<u64>,
        to: Option<u64>,
        purged: bool,
    ) -> Result<u64> {
        let revision = self
            .db
            .prepare_cached("INSERT INTO changes(node,src,dst,purged) VALUES(?,?,?,?)")?
            .insert(params![node, from, to, purged])? as u64;
        if revision > MAX_SIZE {
            return Err(Fault::State("space cursor exhausted"));
        }
        for listing in [from, to].into_iter().flatten() {
            self.touch(listing as i64, revision)?;
        }
        if to.is_none() {
            self.touch(TRASH, revision)?;
        }
        if revision > WINDOW && revision.is_multiple_of(256) {
            self.db
                .execute("DELETE FROM changes WHERE revision<=?", [revision - WINDOW])?;
        }
        Ok(revision)
    }
    fn touch(&self, listing: i64, revision: u64) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO scopes(listing,revision) VALUES(?1,?2)
                ON CONFLICT(listing) DO UPDATE SET revision=?2",
            )?
            .execute(params![listing, revision])?;
        Ok(())
    }
    /// An item left Trash without a deletion or a purge.
    pub fn untrashed(&self, revision: u64) -> Result<()> {
        self.touch(TRASH, revision)
    }
    fn scope(&self, listing: i64) -> Result<u64> {
        Ok(self
            .db
            .prepare_cached("SELECT revision FROM scopes WHERE listing=?")?
            .query_row([listing], |r| r.get(0))
            .optional()?
            .unwrap_or(0))
    }
    pub fn cursor(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT coalesce(max(revision),0) FROM changes", [], |r| {
                r.get(0)
            })?)
    }
    pub fn changes(&self, after: u64) -> Result<Reply> {
        let end = self.cursor()?;
        let start: u64 =
            self.db
                .query_row("SELECT coalesce(min(revision),0) FROM changes", [], |r| {
                    r.get(0)
                })?;
        let reset = after > end || after < start.saturating_sub(1);
        let changes = if reset {
            vec![]
        } else {
            let mut stmt=self.db.prepare_cached("SELECT revision,node,src,dst,purged FROM changes WHERE revision>? ORDER BY revision LIMIT ?")?;
            stmt.query_map(params![after, PAGE], |r| {
                Ok(Change {
                    revision: r.get(0)?,
                    node: r.get(1)?,
                    from: r.get(2)?,
                    to: r.get(3)?,
                    purged: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let revision = changes.last().map_or(end, |c| c.revision);
        Ok(Reply::Changes {
            changes,
            revision,
            reset,
            more: revision < end,
        })
    }
    pub fn page(
        &self,
        parent: u64,
        trash: bool,
        after: u64,
        (skipped, notices): (u64, Vec<fsync_proto::filesystem::Skipped>),
    ) -> Result<Reply> {
        if after > MAX_SIZE || parent > MAX_SIZE {
            return Err(Fault::Bad("Invalid folder or cursor."));
        }
        let predicate = if trash {
            "deleted IS NOT NULL"
        } else {
            "parent=?3 AND deleted IS NULL AND unsupported=0"
        };
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT {FIELDS} FROM items WHERE id>?1 AND {predicate} ORDER BY id LIMIT ?2"
        ))?;
        let mut args = vec![after, PAGE as u64 + 1];
        if !trash {
            args.push(parent);
        }
        let mut entries = stmt
            .query_map(
                rusqlite::params_from_iter(args),
                |r| Ok(Item::row(r)?.entry),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next = if entries.len() > PAGE {
            entries.pop();
            entries.last().map(|e| e.node)
        } else {
            None
        };
        Ok(Reply::Page {
            revision: self.cursor()?,
            scope: Some(self.scope(if trash { TRASH } else { parent as i64 })?),
            entries,
            next,
            skipped,
            notices,
        })
    }
    pub fn versions(&self, target: Target) -> Result<Reply> {
        let item = self.matching(target)?;
        if item.entry.kind != Kind::File {
            return Err(Fault::Bad("Only files have content versions."));
        }
        let mut stmt = self.db.prepare_cached(
            "SELECT version,size,modified FROM versions WHERE node=? ORDER BY version DESC",
        )?;
        let versions = stmt
            .query_map([target.node], |r| {
                Ok(Version {
                    version: r.get(0)?,
                    size: r.get(1)?,
                    modified: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Reply::Versions { versions })
    }
    pub fn retained(&self, node: u64, version: u64) -> Result<(File, u64)> {
        if version > MAX_SIZE {
            return Err(Fault::Missing);
        }
        let (key, size): (String, u64) = self
            .db
            .prepare_cached("SELECT object,size FROM versions WHERE node=? AND version=?")?
            .query_row(params![node, version], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .ok_or(Fault::Missing)?;
        let file = self.dirs.object(&key)?;
        if file.metadata()?.len() != size {
            return Err(Fault::State("incomplete history object"));
        }
        Ok((file, size))
    }
    pub fn record(&self, node: u64, version: u64, object: &str, stamp: &Stamp) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO versions(node,version,object,size,modified) VALUES(?,?,?,?,?)",
            )?
            .execute(params![node, version, object, stamp.size, stamp.modified])?;
        Ok(())
    }
    pub fn trim(&self, node: u64, current: u64) -> Result<()> {
        self.db.prepare_cached("DELETE FROM versions WHERE node=?1 AND version IN
            (SELECT version FROM versions WHERE node=?1 AND version<>?2 ORDER BY version DESC LIMIT -1 OFFSET ?3)")?
            .execute(params![node,current,self.info.keep])?;
        Ok(())
    }
}
