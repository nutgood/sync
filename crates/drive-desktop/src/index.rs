//! Durable three-way merge base, independent of the encrypted SDK outbox.
//! A row is only advanced after a verified local publish or a durable SDK
//! commit. An interrupted import is reconciled by ID and content on restart.
use crate::{
    Error, Result,
    auth::Site,
    disk::{Binding, Stamp, now_ms, under},
};
use fsync_client::{NodeId, SpaceId, VersionId};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    rc::Rc,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Selection {
    // In all mode, IDs are exclusions. Otherwise they are top-level pins.
    pub all: bool,
    pub exceptions: BTreeSet<NodeId>,
}
impl Default for Selection {
    fn default() -> Self {
        Self {
            all: true,
            exceptions: BTreeSet::new(),
        }
    }
}
impl Selection {
    pub fn includes(&self, id: NodeId) -> bool {
        self.all != self.exceptions.contains(&id)
    }
    pub fn include(&mut self, id: NodeId) {
        self.set_included(id, true);
    }
    pub fn set_included(&mut self, id: NodeId, on: bool) {
        if self.all == on {
            self.exceptions.remove(&id);
        } else {
            self.exceptions.insert(id);
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub site: Site,
    pub identity: String,
    pub name: String,
    pub unverified: bool,
    pub label: String,
    pub space: Option<SpaceId>,
    pub binding: Option<Binding>,
    #[serde(default)]
    pub locations: Vec<Location>,
    pub selection: Selection,
    pub paused: bool,
    pub has_primary: bool,
    /// Set only on explicit consent to a readable home. Upgrades of older
    /// profiles must never opt a user into sending plaintext to the host.
    #[serde(default)]
    pub readable_home: bool,
    pub ask_before_delete: bool,
}

/// One top-level Drive item paired to its original local file or folder.
/// The local binding never changes in response to a remote rename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub id: NodeId,
    pub name: String,
    pub binding: Binding,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Base {
    pub id: NodeId,
    pub path: String,
    pub stamp: Stamp,
    pub version: Option<VersionId>,
    pub hash: Option<[u8; 32]>,
    /// The causal basis of the text on disk, including offline changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontier: Option<fsync_client::document::Frontier>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Activity {
    pub id: i64,
    pub time: i64,
    pub kind: String,
    pub path: String,
    pub bytes: i64,
    pub detail: String,
}

/// All scopes publish to one history. The dirty flag coalesces changes
/// during a long scan without polling SQLite or waiting for it to finish.
pub struct Index(Rc<Connection>, Option<Location>, Rc<Cell<bool>>);
impl Index {
    pub fn open(data: &Path) -> Result<Self> {
        let c = Connection::open(data.join("Drive.sqlite3"))?;
        c.execute_batch("PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS profile(id INTEGER PRIMARY KEY CHECK(id=1), json BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS files(id BLOB PRIMARY KEY, json BLOB NOT NULL) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS location_files(scope BLOB, id BLOB, json BLOB NOT NULL, PRIMARY KEY(scope,id)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS kept(intent INTEGER PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS activity(id INTEGER PRIMARY KEY AUTOINCREMENT,time INTEGER NOT NULL, kind TEXT NOT NULL,path TEXT NOT NULL,bytes INTEGER NOT NULL,detail TEXT NOT NULL);")?;
        // The item an entry is about. Older versions ignore this column.
        let known = c
            .prepare("SELECT 1 FROM pragma_table_info('activity') WHERE name='node'")?
            .exists([])?;
        if !known {
            c.execute_batch("ALTER TABLE activity ADD COLUMN node BLOB")?;
        }
        Ok(Self(Rc::new(c), None, Rc::default()))
    }
    pub fn scoped(&self, location: &Location) -> Rc<Self> {
        Rc::new(Self(self.0.clone(), Some(location.clone()), self.2.clone()))
    }
    pub fn location(&self) -> Option<&Location> {
        self.1.as_ref()
    }
    pub fn profile(&self) -> Result<Option<Profile>> {
        let json: Option<Vec<u8>> = self
            .0
            .query_row("SELECT json FROM profile WHERE id=1", [], |r| r.get(0))
            .optional()?;
        let Some(bytes) = json else { return Ok(None) };
        let mut p: Profile = serde_json::from_slice(&bytes)?;
        if let Some(loc) = &self.1 {
            if !p.locations.contains(loc) || loc.paused {
                return Err(Error::Detached);
            }
            p.binding = Some(loc.binding.clone());
            p.ask_before_delete = true;
            p.selection = Selection::default();
        } else {
            for loc in &p.locations {
                p.selection.set_included(loc.id, false);
            }
        }
        Ok(Some(p))
    }
    pub fn configure(&self, profile: &Profile) -> Result<()> {
        if self.1.is_some() {
            return Err(Error::Detached);
        }
        self.0.execute(
            "INSERT OR REPLACE INTO profile VALUES(1,?)",
            [serde_json::to_vec(profile)?],
        )?;
        Ok(())
    }
    pub fn add_location(&self, loc: Location, initial: Option<&Base>) -> Result<()> {
        let mut p = self.profile()?.ok_or(Error::Detached)?;
        p.selection.set_included(loc.id, false);
        let tx = self.0.unchecked_transaction()?;
        if let Some(row) = initial {
            self.scoped(&loc).set(&tx, row)?;
        }
        p.locations.push(loc);
        self.configure(&p)?;
        tx.commit()?;
        Ok(())
    }
    pub fn stop_location(&self, id: NodeId) -> Result<()> {
        let mut p = self.profile()?.ok_or(Error::Detached)?;
        let pos = p
            .locations
            .iter()
            .position(|loc| loc.id == id)
            .ok_or(Error::Changed)?;
        p.locations.remove(pos);
        let tx = self.0.unchecked_transaction()?;
        self.configure(&p)?;
        tx.execute("DELETE FROM location_files WHERE scope=?", [id.as_bytes()])?;
        tx.commit()?;
        Ok(())
    }
    pub fn bases(&self) -> Result<BTreeMap<NodeId, Base>> {
        let mut stmt;
        let mut rows = if let Some(loc) = &self.1 {
            stmt = self
                .0
                .prepare("SELECT json FROM location_files WHERE scope=?")?;
            stmt.query([loc.id.as_bytes()])?
        } else {
            stmt = self.0.prepare("SELECT json FROM files")?;
            stmt.query([])?
        };
        let mut out = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let base: Base = serde_json::from_slice(&row.get::<_, Vec<u8>>(0)?)?;
            out.insert(base.id, base);
        }
        Ok(out)
    }
    fn set(&self, c: &Connection, row: &Base) -> Result<()> {
        let json = serde_json::to_vec(row)?;
        if let Some(loc) = &self.1 {
            c.prepare_cached("INSERT OR REPLACE INTO location_files VALUES(?,?,?)")?
                .execute(params![loc.id.as_bytes(), row.id.as_bytes(), json])?;
        } else {
            c.prepare_cached("INSERT OR REPLACE INTO files VALUES(?,?)")?
                .execute(params![row.id.as_bytes(), json])?;
        }
        Ok(())
    }
    pub fn record(&self, base: &Base, action: &str) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        self.set(&tx, base)?;
        if !action.is_empty() {
            self.log(
                &tx,
                action,
                &base.path,
                if base.stamp.folder { 0 } else { base.stamp.len },
                "",
                Some(&base.id),
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn rebase(
        &self,
        bases: &BTreeMap<NodeId, Base>,
        old: &str,
        new: &str,
        action: &str,
    ) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        let mut paths = BTreeSet::new();
        for base in bases.values().filter(|b| under(&b.path, old)) {
            let moved = Base {
                path: format!("{new}{}", &base.path[old.len()..]),
                ..base.clone()
            };
            self.set(&tx, &moved)?;
            paths.insert(moved.path);
        }
        // Two records with one path would stop every later pass. An item
        // without a record is safely compared by content again.
        for base in bases.values() {
            if !under(&base.path, old) && paths.contains(&base.path) {
                self.delete(&tx, &base.id)?;
            }
        }
        if !action.is_empty() {
            self.log(&tx, action, new, 0, old, None)?;
        }
        tx.commit()?;
        Ok(())
    }
    /// Record moves that are already done on both sides. Apply all of them at
    /// once, since items can have traded paths.
    pub fn settle(
        &self,
        bases: &BTreeMap<NodeId, Base>,
        rows: &[(NodeId, String)],
        moved: &BTreeSet<NodeId>,
    ) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        for (id, path) in rows {
            let base = &bases[id];
            self.set(
                &tx,
                &Base {
                    path: path.clone(),
                    ..base.clone()
                },
            )?;
            // Items inside a moved folder follow it without an entry each.
            if moved.contains(id) {
                self.log(&tx, "moved", path, 0, &base.path, Some(id))?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    fn delete(&self, c: &Connection, id: &NodeId) -> Result<()> {
        if let Some(loc) = &self.1 {
            c.prepare_cached("DELETE FROM location_files WHERE scope=? AND id=?")?
                .execute(params![loc.id.as_bytes(), id.as_bytes()])?;
        } else {
            c.prepare_cached("DELETE FROM files WHERE id=?")?
                .execute([id.as_bytes()])?;
        }
        Ok(())
    }
    pub fn remove(&self, ids: &[NodeId], action: &str, path: &str, detail: &str) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        for id in ids {
            self.delete(&tx, id)?;
        }
        if !action.is_empty() {
            self.log(&tx, action, path, 0, detail, None)?
        }
        tx.commit()?;
        Ok(())
    }
    fn log(
        &self,
        c: &Connection,
        kind: &str,
        path: &str,
        bytes: u64,
        detail: &str,
        node: Option<&NodeId>,
    ) -> Result<()> {
        c.execute(
            "INSERT INTO activity(time,kind,path,bytes,detail,node) VALUES(?,?,?,?,?,?)",
            params![
                now_ms() as i64,
                kind,
                path,
                bytes as i64,
                detail,
                node.map(|id| id.as_bytes().as_slice())
            ],
        )?;
        c.execute(
            "DELETE FROM activity WHERE id <= (SELECT max(id)-100 FROM activity)",
            [],
        )?;
        self.2.set(true);
        Ok(())
    }
    pub fn activity_changed(&self) -> bool {
        self.2.get()
    }
    pub fn activity(&self) -> Result<Vec<Activity>> {
        let mut s = self.0.prepare_cached(
            "SELECT id,time,kind,path,bytes,detail FROM activity ORDER BY id DESC LIMIT 100",
        )?;
        let rows = s
            .query_map([], |r| {
                Ok(Activity {
                    id: r.get(0)?,
                    time: r.get(1)?,
                    kind: r.get(2)?,
                    path: r.get(3)?,
                    bytes: r.get(4)?,
                    detail: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        self.2.set(false);
        Ok(rows)
    }
    pub fn clear_activity(&self) -> Result<()> {
        self.0.execute("DELETE FROM activity", [])?;
        Ok(())
    }
    pub fn events(&self, entries: &[(&str, &str, u64, &str)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let tx = self.0.unchecked_transaction()?;
        for &(kind, path, bytes, detail) in entries {
            self.log(&tx, kind, path, bytes, detail, None)?;
        }
        tx.commit()?;
        Ok(())
    }
    /// One completed change of a known item.
    pub fn event(
        &self,
        kind: &str,
        path: &str,
        bytes: u64,
        detail: &str,
        node: Option<&NodeId>,
    ) -> Result<()> {
        self.log(&self.0, kind, path, bytes, detail, node)
    }
    /// A write saved at `since` was discarded, so that change and later ones
    /// to the item never reach Drive. Returns whether any entry said so.
    pub fn upload_cancelled(&self, node: &NodeId, since: u64) -> Result<bool> {
        let changed = self.0.execute(
            "UPDATE activity SET kind='cancelled'
             WHERE kind IN ('upload','created') AND node=? AND time>=?",
            params![node.as_bytes().as_slice(), since as i64],
        )? > 0;
        if changed {
            self.2.set(true);
        }
        Ok(changed)
    }
    /// Queued writes whose content was already copied to Recovered Files
    /// because this device may never send them. The SDK never reuses an ID.
    pub fn kept(&self) -> Result<BTreeSet<u64>> {
        let mut stmt = self.0.prepare("SELECT intent FROM kept")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let ids: rusqlite::Result<_> = rows.map(|id| Ok(id? as u64)).collect();
        Ok(ids?)
    }
    pub fn keep(&self, intent: u64) -> Result<()> {
        self.0
            .execute("INSERT OR IGNORE INTO kept VALUES(?)", [intent as i64])?;
        Ok(())
    }
    /// Wait for an empty verified outbox, including after an offline restart,
    /// before reporting that uploads have reached Drive. Entries of discarded
    /// writes were marked by `upload_cancelled` and stay that way.
    pub fn uploads_confirmed(&self) -> Result<()> {
        if self.0.execute(
            "UPDATE activity SET kind='uploaded' WHERE kind='upload'",
            [],
        )? > 0
        {
            self.2.set(true);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_write_is_never_listed_as_uploaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Drive.sqlite3");
        // The history of an older version has no item for its entries.
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE activity(id INTEGER PRIMARY KEY AUTOINCREMENT,time INTEGER NOT NULL,
                kind TEXT NOT NULL,path TEXT NOT NULL,bytes INTEGER NOT NULL,detail TEXT NOT NULL);
            INSERT INTO activity(time,kind,path,bytes,detail) VALUES(1,'uploaded','old',2,'');",
        )
        .unwrap();
        drop(old);
        let [a, b] = [1, 2].map(|n| NodeId::from_bytes(&[n; 16]).unwrap());
        let db = Index::open(dir.path()).unwrap();
        db.event("upload", "first a", 1, "Finder", Some(&a))
            .unwrap();
        db.event("upload", "b", 1, "Finder", Some(&b)).unwrap();
        db.0.execute("UPDATE activity SET time=100 WHERE kind='upload'", [])
            .unwrap();
        let since = now_ms();
        db.event("upload", "second a", 1, "Finder", Some(&a))
            .unwrap();
        assert!(db.upload_cancelled(&a, since).unwrap());
        assert!(!db.upload_cancelled(&b, since).unwrap());
        drop(db);
        // Opening again keeps the column. The rest of the queue was sent.
        let db = Index::open(dir.path()).unwrap();
        db.uploads_confirmed().unwrap();
        let rows = db.activity().unwrap();
        let kinds: Vec<_> = rows.iter().map(|a| (&*a.path, &*a.kind)).collect();
        assert_eq!(
            kinds,
            [
                ("second a", "cancelled"),
                ("b", "uploaded"),
                ("first a", "uploaded"),
                ("old", "uploaded")
            ]
        );
        // An older version can still add entries.
        let old = Connection::open(&path).unwrap();
        old.execute(
            "INSERT INTO activity(time,kind,path,bytes,detail) VALUES(?,?,?,?,?)",
            params![1, "upload", "older", 0, ""],
        )
        .unwrap();
    }
}
