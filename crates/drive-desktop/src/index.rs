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
    collections::{BTreeMap, BTreeSet},
    path::Path,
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
    pub selection: Selection,
    pub paused: bool,
    pub has_primary: bool,
    pub ask_before_delete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Base {
    pub id: NodeId,
    pub path: String,
    pub stamp: Stamp,
    pub version: Option<VersionId>,
    pub hash: Option<[u8; 32]>,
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

pub struct Index(Connection);
impl Index {
    pub fn open(data: &Path) -> Result<Self> {
        let c = Connection::open(data.join("Drive.sqlite3"))?;
        c.execute_batch("PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS profile(id INTEGER PRIMARY KEY CHECK(id=1), json BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS files(id BLOB PRIMARY KEY, json BLOB NOT NULL) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS activity(id INTEGER PRIMARY KEY AUTOINCREMENT,time INTEGER NOT NULL, kind TEXT NOT NULL,path TEXT NOT NULL,bytes INTEGER NOT NULL,detail TEXT NOT NULL);")?;
        Ok(Self(c))
    }
    pub fn profile(&self) -> Result<Option<Profile>> {
        let json: Option<Vec<u8>> = self
            .0
            .query_row("SELECT json FROM profile WHERE id=1", [], |r| r.get(0))
            .optional()?;
        json.map(|bytes| serde_json::from_slice(&bytes).map_err(Error::from))
            .transpose()
    }
    pub fn configure(&self, profile: &Profile) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO profile VALUES(1,?)",
            [serde_json::to_vec(profile)?],
        )?;
        Ok(())
    }
    pub fn bases(&self) -> Result<BTreeMap<NodeId, Base>> {
        let mut rows = self.0.prepare("SELECT json FROM files")?;
        let mut out = BTreeMap::new();
        for row in rows.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
            let base: Base = serde_json::from_slice(&row?)?;
            out.insert(base.id, base);
        }
        Ok(out)
    }
    fn set(c: &Connection, row: &Base) -> Result<()> {
        c.prepare_cached("INSERT OR REPLACE INTO files VALUES(?,?)")?
            .execute(params![row.id.as_bytes(), serde_json::to_vec(row)?])?;
        Ok(())
    }
    pub fn record(&self, base: &Base, action: &str) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        Self::set(&tx, base)?;
        if !action.is_empty() {
            Self::log(
                &tx,
                action,
                &base.path,
                if base.stamp.folder { 0 } else { base.stamp.len },
                "",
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
        for base in bases.values().filter(|b| under(&b.path, old)) {
            let moved = Base {
                path: format!("{new}{}", &base.path[old.len()..]),
                ..base.clone()
            };
            Self::set(&tx, &moved)?;
        }
        Self::log(&tx, action, new, 0, old)?;
        tx.commit()?;
        Ok(())
    }
    pub fn remove(&self, ids: &[NodeId], action: &str, path: &str, detail: &str) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM files WHERE id=?")?;
            for id in ids {
                stmt.execute([id.as_bytes()])?;
            }
        }
        if !action.is_empty() {
            Self::log(&tx, action, path, 0, detail)?
        }
        tx.commit()?;
        Ok(())
    }
    fn log(c: &Connection, kind: &str, path: &str, bytes: u64, detail: &str) -> Result<()> {
        c.execute(
            "INSERT INTO activity(time,kind,path,bytes,detail) VALUES(?,?,?,?,?)",
            params![now_ms() as i64, kind, path, bytes as i64, detail],
        )?;
        c.execute(
            "DELETE FROM activity WHERE id <= (SELECT max(id)-100 FROM activity)",
            [],
        )?;
        Ok(())
    }
    pub fn activity(&self) -> Result<Vec<Activity>> {
        let mut s = self.0.prepare_cached(
            "SELECT id,time,kind,path,bytes,detail FROM activity ORDER BY id DESC LIMIT 100",
        )?;
        Ok(s.query_map([], |r| {
            Ok(Activity {
                id: r.get(0)?,
                time: r.get(1)?,
                kind: r.get(2)?,
                path: r.get(3)?,
                bytes: r.get(4)?,
                detail: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
    }
    pub fn clear_activity(&self) -> Result<()> {
        self.0.execute("DELETE FROM activity", [])?;
        Ok(())
    }
    pub fn imported(&self, path: &str, bytes: u64) -> Result<()> {
        Self::log(&self.0, "upload", path, bytes, "")
    }
    /// This mirror has one space and does not discard staged writes. Wait
    /// for an empty verified outbox, including after an offline restart,
    /// before reporting that Finder uploads have reached Drive.
    pub fn uploads_confirmed(&self) -> Result<()> {
        self.0.execute(
            "UPDATE activity SET kind='uploaded' WHERE kind='upload'",
            [],
        )?;
        Ok(())
    }
}
