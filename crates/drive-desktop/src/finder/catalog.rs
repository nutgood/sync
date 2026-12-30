//! Restart-safe File Provider pages and changes. Finder's working set and
//! folder enumerators consume the same journal, with independent anchors.
use super::*;
use crate::disk::{fold, leaf, usable};
use fsync_client::{Directory, NodeKind};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const BATCH: usize = 256;
const WINDOW: i64 = 32_768;

pub(super) struct Catalog {
    db: Connection,
    epoch: String,
    listing: Option<Directory>,
    mounts: crate::mounts::Mounts,
    can_patch_files: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    pub id: NodeId,
    pub parent: NodeId,
    pub name: String,
    pub folder: bool,
    pub size: u64,
    pub modified: Option<i64>,
    pub version: Option<VersionId>,
    pub metadata: String,
    pub pinned: bool,
    pub read_only: bool,
    #[serde(default)]
    pub share_root: bool,
    #[serde(default)]
    pub document: bool,
}

impl Record {
    fn finish(&mut self, digest: &mut blake3::Hasher) -> Result<blake3::Hash> {
        self.metadata.clear();
        serde_json::to_writer(&mut *digest, &*self)?;
        let hash = digest.finalize();
        self.metadata = hash.to_hex().to_string();
        Ok(hash)
    }

    pub fn root() -> Self {
        Self {
            id: ROOT,
            parent: ROOT,
            name: "Drive".into(),
            folder: true,
            size: 0,
            modified: None,
            version: None,
            metadata: "root".into(),
            pinned: false,
            read_only: false,
            share_root: false,
            document: false,
        }
    }
}

fn names(items: &[crate::cloud::Item]) -> BTreeMap<NodeId, String> {
    // Keep two concurrent files with the same display name reachable. Only
    // the projection changes, never the encrypted names in the shared tree.
    let mut taken = BTreeSet::new();
    let mut out = BTreeMap::new();
    for item in items
        .iter()
        .filter(|i| i.folder() || ((i.file() || i.document()) && i.version.is_some()))
    {
        let name = leaf(&item.path);
        if usable(name) && taken.insert((item.parent, fold(name))) {
            out.insert(item.id, name.into());
        } else {
            let base = if usable(name) {
                name
            } else if item.folder() {
                "Folder"
            } else {
                "File"
            };
            let short: String = base.chars().take(50).collect();
            for n in 1.. {
                let alias = format!("{short} ({}-{n})", &hex::encode(item.id.as_bytes())[..10]);
                if taken.insert((item.parent, fold(&alias))) {
                    out.insert(item.id, alias);
                    break;
                }
            }
        }
    }
    out
}

impl Catalog {
    pub fn open(data: &Path) -> Result<Self> {
        let db = Connection::open(data.join("Finder.sqlite3"))?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS generation(token TEXT NOT NULL);
            INSERT INTO generation SELECT lower(hex(randomblob(16))) WHERE NOT EXISTS (SELECT 1 FROM generation);
            CREATE TABLE IF NOT EXISTS items(id BLOB PRIMARY KEY, parent BLOB NOT NULL, body BLOB NOT NULL) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS children ON items(parent,id);
            CREATE TABLE IF NOT EXISTS changes(seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id BLOB NOT NULL, old_parent BLOB, parent BLOB, body BLOB);
            CREATE INDEX IF NOT EXISTS changes_old ON changes(old_parent,seq);
            CREATE INDEX IF NOT EXISTS changes_new ON changes(parent,seq);
            CREATE TABLE IF NOT EXISTS pins(id BLOB PRIMARY KEY) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS doc_bases(
                seq INTEGER PRIMARY KEY, id BLOB NOT NULL, version BLOB NOT NULL,
                frontier BLOB NOT NULL, UNIQUE(id,version));
            CREATE TABLE IF NOT EXISTS outdated(id BLOB PRIMARY KEY, version BLOB NOT NULL) WITHOUT ROWID;")?;
        let epoch = db.query_row("SELECT token FROM generation", [], |r| r.get(0))?;
        Ok(Self {
            db,
            epoch,
            listing: None,
            can_patch_files: false,
            mounts: Default::default(),
        })
    }

    pub async fn refresh(&mut self, sync: &Sync, space: &Space) -> Result<()> {
        cloud::require_ready(space)?;
        if let Some(previous) = &self.listing {
            let current = space.directory().await?;
            if previous.same_state(&current).await? {
                if self.mounts.current(sync, space).await? {
                    return Ok(());
                }
            } else if self.can_patch_files
                && self.mounts.current(sync, space).await?
                && let Some(patch) = self.file_patch(previous, &current).await?
            {
                cloud::require_ready(space)?;
                Self::commit(self.db.transaction()?, patch, Vec::new())?;
                self.listing = Some(current);
                return Ok(());
            }
        }
        let tree = cloud::Cloud::read(sync, space, &Default::default(), &BTreeMap::new()).await?;
        let mut items: Vec<_> = tree.items.into_values().collect();
        let mounts = crate::mounts::Mounts::expand(sync, space, &mut items).await?;
        let mut pins = BTreeSet::new();
        {
            let mut stmt = self.db.prepare("SELECT id FROM pins")?;
            for id in stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
                pins.insert(NodeId::from_bytes(&id?).ok_or(Error::Changed)?);
            }
        }
        let mut records = BTreeMap::new();
        let mut names = names(&items);
        // Every child must have a catalog record in the home tree's
        // node ID order. Expanded mounts use path order. A projected name
        // elsewhere in the tree need not prevent updating this folder.
        let can_patch_files = mounts.is_empty()
            && names.len() == items.len()
            && items.iter().all(|item| item.mount.is_none());
        let mut order: Vec<_> = items.iter().collect();
        order.sort_by_key(|i| i.path.matches('/').count());
        // Inherit a pinned directory's policy, including files added later.
        for item in &order {
            let Some(name) = names.remove(&item.id) else {
                continue;
            };
            if pins.contains(&item.parent) {
                pins.insert(item.id);
            }
            let r = Record {
                id: item.id,
                parent: item.parent,
                name,
                folder: item.folder(),
                size: item.size,
                modified: item.modified,
                version: item.version,
                pinned: pins.contains(&item.id),
                read_only: item.conflict || !item.available || item.read_only,
                share_root: item.share == Some(item.id),
                document: item.document(),
                metadata: String::new(),
            };
            records.insert(item.id, r);
        }
        // Fold descendants into folder versions. A deletion based on an old
        // Finder selection cannot silently discard new children.
        let mut children = BTreeMap::<NodeId, blake3::Hasher>::new();
        for item in order.into_iter().rev() {
            let mut digest = children.remove(&item.id).unwrap_or_default();
            let hash = if let Some(record) = records.get_mut(&item.id) {
                record.finish(&mut digest)?
            } else {
                serde_json::to_writer(&mut digest, item)?;
                digest.finalize()
            };
            children
                .entry(item.parent)
                .or_default()
                .update(hash.as_bytes());
        }
        self.publish(records)?;
        self.listing = Some(tree.listing);
        self.mounts = mounts;
        self.can_patch_files = can_patch_files;
        Ok(())
    }

    // A transfer usually changes ordinary files in one folder. Reuse all
    // other records and rebuild the folder hashes up to the root. Changing
    // the layout, deleting anything, or introducing a name collision goes
    // through the full projection so Finder sees the same aliases and pins.
    async fn file_patch(
        &self,
        previous: &Directory,
        current: &Directory,
    ) -> Result<Option<BTreeMap<NodeId, Record>>> {
        let Some(ids) = current.changed_node_ids(previous, BATCH) else {
            return Ok(None);
        };
        let mut patch = BTreeMap::new();
        let mut additions = BTreeSet::new();
        let mut folder = None;
        let mut longest = 0;
        for id in ids {
            let Ok(node) = current.entry(id).await else {
                return Ok(None);
            };
            let Some(parent) = node.parent else {
                return Ok(None);
            };
            if node.kind != NodeKind::File
                || node.deleted
                || node.moved_out
                || node.mount.is_some()
                || node.version.is_none()
                || !usable(&node.name)
                || folder.is_some_and(|p| p != parent)
            {
                return Ok(None);
            }
            folder = Some(parent);
            let old = self.entry(id)?;
            let pinned = if let Some(old) = &old {
                if old.folder
                    || old.document
                    || old.read_only
                    || old.parent != parent
                    || old.name != node.name
                {
                    return Ok(None);
                }
                old.pinned
            } else {
                if !matches!(previous.entry(id).await, Err(fsync_client::Error::NotFound))
                    || !additions.insert(fold(&node.name))
                {
                    return Ok(None);
                }
                let Some(dir) = self.entry(parent)? else {
                    return Ok(None);
                };
                if !dir.folder || dir.read_only {
                    return Ok(None);
                }
                dir.pinned
            };
            longest = longest.max(node.name.len());
            let mut record = Record {
                id,
                parent,
                name: node.name,
                folder: false,
                size: node.size.unwrap_or(0),
                modified: node.mtime_ms,
                version: node.version,
                pinned,
                read_only: node.conflict,
                share_root: false,
                document: false,
                metadata: String::new(),
            };
            record.finish(&mut blake3::Hasher::new())?;
            if old.as_ref() != Some(&record) {
                patch.insert(id, record);
            }
        }
        if !patch.is_empty()
            && let Some(parent) = folder
            && !self.rehash_parents(&mut patch, parent, additions, longest)?
        {
            return Ok(None);
        }
        Ok(Some(patch))
    }

    // Rebuild the same bottom-up hashes as the full walk. Only a new name
    // requires a check at the root, which has no Finder metadata version.
    fn rehash_parents(
        &self,
        patch: &mut BTreeMap<NodeId, Record>,
        mut parent: NodeId,
        mut additions: BTreeSet<String>,
        mut longest: usize,
    ) -> Result<bool> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT body FROM items WHERE parent=?")?;
        while parent != ROOT || !additions.is_empty() {
            let mut children = BTreeMap::new();
            let mut rows = stmt.query([parent.as_bytes()])?;
            while let Some(row) = rows.next()? {
                let child: Record = serde_json::from_slice(&row.get::<_, Vec<u8>>(0)?)?;
                // A read-only sibling can have an alias. A document
                // might have to choose a different .txt name.
                if !additions.is_empty()
                    && (child.read_only || child.document || additions.contains(&fold(&child.name)))
                {
                    return Ok(false);
                }
                if parent != ROOT {
                    let Ok(hash) = blake3::Hash::from_hex(&child.metadata) else {
                        return Ok(false);
                    };
                    children.insert(child.id, hash);
                }
            }
            if parent == ROOT {
                break;
            }
            additions.clear();
            for item in patch.values().filter(|item| item.parent == parent) {
                children.insert(
                    item.id,
                    blake3::Hash::from_hex(&item.metadata).map_err(|_| Error::Changed)?,
                );
            }
            let Some(mut dir) = self.entry(parent)? else {
                return Ok(false);
            };
            if !dir.folder || patch.contains_key(&parent) {
                return Ok(false);
            }
            longest += 1 + dir.name.len();
            if longest > disk::MAX_PATH_BYTES {
                return Ok(false);
            }
            let mut digest = blake3::Hasher::new();
            for hash in children.values().rev() {
                digest.update(hash.as_bytes());
            }
            dir.finish(&mut digest)?;
            parent = dir.parent;
            patch.insert(dir.id, dir);
        }
        Ok(true)
    }

    fn publish(&mut self, mut next: BTreeMap<NodeId, Record>) -> Result<()> {
        let tx = self.db.transaction()?;
        let mut removed = vec![];
        {
            let mut stmt = tx.prepare("SELECT body FROM items")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let old: Record =
                    serde_json::from_slice(row.get_ref(0)?.as_blob().map_err(|_| Error::Changed)?)?;
                match next.get(&old.id) {
                    None => removed.push((old.id, old.parent)),
                    Some(current) if *current == old => {
                        next.remove(&old.id);
                    }
                    _ => {}
                }
            }
        }
        Self::commit(tx, next, removed)
    }

    fn commit(
        tx: rusqlite::Transaction<'_>,
        next: BTreeMap<NodeId, Record>,
        removed: Vec<(NodeId, NodeId)>,
    ) -> Result<()> {
        if next.is_empty() && removed.is_empty() {
            return Ok(());
        }
        for (id, parent) in removed {
            tx.prepare_cached("INSERT INTO changes(id,old_parent) VALUES (?,?)")?
                .execute(params![id.as_bytes(), parent.as_bytes()])?;
            tx.prepare_cached("DELETE FROM items WHERE id=?")?
                .execute([id.as_bytes()])?;
            tx.prepare_cached("DELETE FROM doc_bases WHERE id=?")?
                .execute([id.as_bytes()])?;
            tx.prepare_cached("DELETE FROM outdated WHERE id=?")?
                .execute([id.as_bytes()])?;
            tx.prepare_cached("DELETE FROM pins WHERE id=?")?
                .execute([id.as_bytes()])?;
        }
        for (id, entry) in next {
            let body = serde_json::to_vec(&entry)?;
            let p = params![id.as_bytes(), entry.parent.as_bytes(), body];
            tx.prepare_cached("INSERT INTO changes(id,parent,body,old_parent) VALUES(?1,?2,?3,(SELECT parent FROM items WHERE id=?1))")?.execute(p)?;
            tx.prepare_cached("INSERT OR REPLACE INTO items VALUES(?,?,?)")?
                .execute(p)?;
        }
        tx.execute(
            "DELETE FROM changes WHERE seq<=(SELECT max(seq) FROM changes)-?",
            [WINDOW],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The visible item with this name in a folder.
    pub fn named(&self, parent: NodeId, name: &str) -> Result<Option<Record>> {
        self.find(parent, name, None)
    }
    pub fn collision(&self, parent: NodeId, name: &str, except: Option<NodeId>) -> Result<bool> {
        Ok(self.find(parent, name, except)?.is_some())
    }
    fn find(&self, parent: NodeId, name: &str, except: Option<NodeId>) -> Result<Option<Record>> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT body FROM items WHERE parent=?")?;
        let mut rows = stmt.query([parent.as_bytes()])?;
        let key = fold(name);
        while let Some(row) = rows.next()? {
            let item: Record = serde_json::from_slice(&row.get::<_, Vec<u8>>(0)?)?;
            if Some(item.id) != except && fold(&item.name) == key {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }
    pub fn entry(&self, id: NodeId) -> Result<Option<Record>> {
        if id == ROOT {
            return Ok(Some(Record::root()));
        }
        let data: Option<Vec<u8>> = self
            .db
            .prepare_cached("SELECT body FROM items WHERE id=?")?
            .query_row([id.as_bytes()], |r| r.get(0))
            .optional()?;
        Ok(data.map(|d| serde_json::from_slice(&d)).transpose()?)
    }

    pub fn target(&self, space: &Space, id: NodeId, write: bool) -> Result<crate::mounts::Target> {
        self.mounts.target(space, id, write)
    }

    pub fn snapshot(&self, id: NodeId) -> Result<Directory> {
        Ok(self
            .mounts
            .snapshot(id, self.listing.as_ref().ok_or(Error::Changed)?)
            .clone())
    }

    // The base belongs to this replica, never to the user-visible file.
    // Remember several materialized revisions for delayed, offline saves.
    pub fn remember(
        &mut self,
        id: NodeId,
        version: VersionId,
        base: &fsync_client::document::Frontier,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO doc_bases(id,version,frontier) VALUES (?,?,?)",
            params![id.as_bytes(), version.as_bytes(), serde_json::to_vec(base)?],
        )?;
        tx.execute(
            "DELETE FROM doc_bases WHERE id=?1 AND seq NOT IN
            (SELECT seq FROM doc_bases WHERE id=?1 ORDER BY seq DESC LIMIT 16)",
            [id.as_bytes()],
        )?;
        // Its text is known, so a save from this version can be merged.
        tx.execute(
            "DELETE FROM outdated WHERE id=? AND version=?",
            params![id.as_bytes(), version.as_bytes()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Finder is about to get this version of a document. Whether it does can
    /// remain unknown. If it held another text, a save could then start from
    /// either one, so refuse saves until the answer arrives.
    pub fn deliver(
        &mut self,
        id: NodeId,
        version: VersionId,
        base: &fsync_client::document::Frontier,
    ) -> Result<()> {
        let outdated = self.outdated(id, version)?;
        match self.base(id, version)? {
            Some(held) if held == *base && !outdated => return Ok(()),
            None if !outdated => return self.remember(id, version, base),
            _ => {}
        }
        self.db
            .prepare_cached("DELETE FROM doc_bases WHERE id=? AND version=?")?
            .execute(params![id.as_bytes(), version.as_bytes()])?;
        // Without a base, a save from a version that isn't current is refused
        // anyway. Keep what is noted about the current one.
        if self
            .entry(id)?
            .is_some_and(|item| item.version == Some(version))
        {
            self.outdate(id, version)?;
        }
        Ok(())
    }

    /// Finder was told about this version, but still shows older contents
    /// until it downloads them. A save from it would drop what it never saw.
    pub fn outdate(&self, id: NodeId, version: VersionId) -> Result<()> {
        self.db
            .prepare_cached("INSERT OR REPLACE INTO outdated VALUES(?,?)")?
            .execute(params![id.as_bytes(), version.as_bytes()])?;
        Ok(())
    }
    pub fn outdated(&self, id: NodeId, version: VersionId) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM outdated WHERE id=? AND version=?")?
            .exists(params![id.as_bytes(), version.as_bytes()])?)
    }
    pub fn downloaded(&self, id: NodeId, version: VersionId) -> Result<()> {
        self.db
            .prepare_cached("DELETE FROM outdated WHERE id=? AND version=?")?
            .execute(params![id.as_bytes(), version.as_bytes()])?;
        Ok(())
    }

    pub fn base(
        &self,
        id: NodeId,
        version: VersionId,
    ) -> Result<Option<fsync_client::document::Frontier>> {
        let data: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT frontier FROM doc_bases WHERE id=? AND version=?",
                params![id.as_bytes(), version.as_bytes()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(data
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()?)
    }

    pub fn pin(&mut self, ids: &[NodeId], keep: bool) -> Result<()> {
        let tx = self.db.transaction()?;
        for id in ids {
            let sql = if keep {
                "INSERT OR IGNORE INTO pins SELECT id FROM items WHERE id=?"
            } else {
                "DELETE FROM pins WHERE id=?"
            };
            tx.prepare_cached(sql)?.execute([id.as_bytes()])?;
        }
        tx.commit()?;
        self.listing = None;
        Ok(())
    }

    fn head(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT coalesce(max(seq),0) FROM changes", [], |r| r.get(0))?)
    }
    fn anchor(&self, seq: i64) -> String {
        format!("{}-{seq}", self.epoch)
    }
    fn sequence(&self, token: &str) -> Option<i64> {
        let (epoch, seq) = token.split_once('-')?;
        if epoch != self.epoch {
            return None;
        }
        seq.parse().ok()
    }
    pub fn current(&self) -> Result<Value> {
        Ok(json!({"anchor":self.anchor(self.head()?)}))
    }
    pub fn list(&self, parent: Option<NodeId>, cursor: Option<&str>) -> Result<Value> {
        let head = self.head()?;
        if let Some(id) = parent
            && !self.entry(id)?.is_some_and(|i| i.folder)
        {
            return Ok(fault("missing"));
        }
        let mut after = vec![];
        if let Some(token) = cursor {
            let Some((anchor, id)) = token.split_once(':') else {
                return Ok(fault("page"));
            };
            if self.sequence(anchor) != Some(head) {
                return Ok(fault("page"));
            }
            let Ok(bytes) = hex::decode(id) else {
                return Ok(fault("page"));
            };
            after = bytes;
        }
        let mut stmt;
        let mut rows = if let Some(id) = parent {
            stmt = self.db.prepare_cached(
                "SELECT body FROM items WHERE parent=? AND id>? ORDER BY id LIMIT ?",
            )?;
            stmt.query(params![id.as_bytes(), after, (BATCH + 1) as i64])?
        } else {
            stmt = self
                .db
                .prepare_cached("SELECT body FROM items WHERE id>? ORDER BY id LIMIT ?")?;
            stmt.query(params![after, (BATCH + 1) as i64])?
        };
        let mut items = vec![];
        let mut next = None;
        while let Some(row) = rows.next()? {
            if items.len() == BATCH {
                let last: &Record = &items[BATCH - 1];
                next = Some(format!(
                    "{}:{}",
                    self.anchor(head),
                    hex::encode(last.id.as_bytes())
                ));
                break;
            }
            items.push(serde_json::from_slice::<Record>(
                &row.get::<_, Vec<u8>>(0)?,
            )?);
        }
        Ok(json!({"items":items, "cursor":next,"anchor":self.anchor(head)}))
    }

    pub fn changes(&self, parent: Option<NodeId>, anchor: &str) -> Result<Value> {
        let head = self.head()?;
        let Some(mut seq) = self
            .sequence(anchor)
            .filter(|s| *s >= (head - WINDOW).max(0) && *s <= head)
        else {
            return Ok(fault("anchor"));
        };
        let mut stmt;
        let mut rows = if let Some(id) = parent {
            stmt=self.db.prepare_cached("SELECT seq,id,parent,body FROM changes WHERE seq>? AND (old_parent=?2 OR parent=?2) ORDER BY seq LIMIT ?3")?;
            stmt.query(params![seq, id.as_bytes(), (BATCH + 1) as i64])?
        } else {
            stmt = self.db.prepare_cached(
                "SELECT seq,id,parent,body FROM changes WHERE seq>? ORDER BY seq LIMIT ?",
            )?;
            stmt.query(params![seq, (BATCH + 1) as i64])?
        };
        let mut by_id = BTreeMap::new();
        let mut more = false;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            if count == BATCH {
                more = true;
                break;
            }
            count += 1;
            seq = row.get(0)?;
            let id = NodeId::from_bytes(&row.get::<_, Vec<u8>>(1)?).ok_or(Error::Changed)?;
            let to = row.get::<_, Option<Vec<u8>>>(2)?;
            let item = if to.is_some() && parent.is_none_or(|p| to.as_deref() == Some(p.as_bytes()))
            {
                Some(serde_json::from_slice::<Record>(
                    &row.get::<_, Vec<u8>>(3)?,
                )?)
            } else {
                None
            };
            by_id.insert(id, item);
        }
        let removed: Vec<_> = by_id
            .iter()
            .filter_map(|(id, item)| item.is_none().then_some(*id))
            .collect();
        let items: Vec<_> = by_id.into_values().flatten().collect();
        Ok(
            json!({"items":items,"removed":removed,"anchor":self.anchor(if more {seq}else{head}),"more":more}),
        )
    }
}

#[cfg(test)]
mod patch_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn make(i: u128) -> Record {
        Record {
            id: NodeId::from_bytes(&i.to_be_bytes()).unwrap(),
            parent: ROOT,
            name: format!("File {i}"),
            folder: false,
            version: None,
            modified: None,
            size: 0,
            metadata: i.to_string(),
            pinned: false,
            read_only: false,
            share_root: false,
            document: false,
        }
    }

    #[test]
    fn pages_and_journal_cover_exactly_the_visible_ids_even_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Catalog::open(dir.path()).unwrap();
        let start = db.anchor(0);
        let mut all: BTreeMap<_, _> = (1..=700).map(make).map(|i| (i.id, i)).collect();
        db.publish(all.clone()).unwrap();
        let mut ids = BTreeSet::new();
        let mut page = db.list(Some(ROOT), None).unwrap();
        let first = page["cursor"].as_str().unwrap().to_string();
        loop {
            for row in page["items"].as_array().unwrap() {
                assert!(ids.insert(row["id"].clone().as_str().unwrap().to_string()))
            }
            if page["cursor"].is_null() {
                break;
            }
            page = db.list(Some(ROOT), page["cursor"].as_str()).unwrap();
        }
        assert_eq!(ids.len(), 700);
        drop(db);
        let mut db = Catalog::open(dir.path()).unwrap();
        let mut anchor = start.clone();
        let mut seen = BTreeSet::new();
        loop {
            let batch = db.changes(None, &anchor).unwrap();
            for row in batch["items"].as_array().unwrap() {
                assert!(seen.insert(row["id"].as_str().unwrap().to_string()))
            }
            anchor = batch["anchor"].as_str().unwrap().to_string();
            if batch["more"] != true {
                break;
            }
        }
        assert_eq!(ids, seen);
        let id = make(104).id;
        let parent = make(120).id;
        all.get_mut(&id).unwrap().parent = parent;
        db.publish(all.clone()).unwrap();
        assert_eq!(db.list(Some(ROOT), Some(&first)).unwrap()["fault"], "page");
        assert_eq!(
            db.changes(Some(ROOT), &anchor).unwrap()["removed"],
            json!([id])
        );
        assert_eq!(
            db.changes(Some(parent), &anchor).unwrap()["items"][0]["id"],
            json!(id)
        );
        all.remove(&id);
        db.publish(all).unwrap();
        let combined = db.changes(None, &anchor).unwrap();
        assert_eq!(combined["removed"], json!([id]));
        assert_eq!(combined["items"], json!([]));
        assert_eq!(db.changes(None, "other-0").unwrap()["fault"], "anchor");
        assert_eq!(
            db.changes(None, &db.anchor(WINDOW)).unwrap()["fault"],
            "anchor"
        );
        db.db
            .execute("UPDATE changes SET seq=seq+?", [WINDOW])
            .unwrap();
        assert_eq!(db.changes(None, &start).unwrap()["fault"], "anchor");
    }
}
