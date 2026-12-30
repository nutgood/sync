//! Remember what the last Finder save from each base became. File Provider
//! sends a request again when its reply got lost, always from the original
//! base version and with whatever the file contains by then. The first save
//! already moved the file on, so the next one looks like a conflict.
use super::*;
use rusqlite::{Connection, OptionalExtension, params};

const KEEP: i64 = 512;

#[derive(Clone, Copy, Serialize)]
pub(super) enum Request<'a> {
    /// A node and the version the edit started from.
    Write(NodeId, VersionId),
    /// A parent, name and whether this is a folder.
    Create(NodeId, &'a str, bool),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) enum Saved {
    /// A document save was started. Its outcome is unknown after a crash.
    Started,
    Document(Frontier),
    File(VersionId),
    Created(NodeId, Option<VersionId>),
}

/// The last save for a request and the content it sent.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Entry {
    pub content: [u8; 32],
    pub saved: Saved,
    /// The revision a started document save is based on.
    pub from: Option<Frontier>,
    /// Which local file a create came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<[u8; 32]>,
}

impl Entry {
    pub fn new(content: [u8; 32], saved: Saved) -> Self {
        Self {
            content,
            saved,
            from: None,
            source: None,
        }
    }
}

pub(super) struct Saves(Connection);

impl Saves {
    pub fn open(data: &Path) -> Result<Self> {
        let db = Connection::open(data.join("Finder.sqlite3"))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS saves(seq INTEGER PRIMARY KEY AUTOINCREMENT,
                key BLOB NOT NULL UNIQUE, outcome BLOB NOT NULL);",
        )?;
        // The item of a create until Finder is known to have its ID. Creates
        // by earlier builds can't be told apart, so none of them is open.
        let open = "SELECT 1 FROM pragma_table_info('saves') WHERE name='open'";
        if !db.prepare(open)?.exists([])? {
            db.execute_batch("ALTER TABLE saves ADD COLUMN open BLOB")?;
        }
        Ok(Self(db))
    }

    fn key(request: &impl Serialize) -> Result<[u8; 32]> {
        Ok(blake3::hash(&serde_json::to_vec(request)?).into())
    }

    fn read<T: serde::de::DeserializeOwned>(&self, key: [u8; 32]) -> Result<Option<T>> {
        let row: Option<Vec<u8>> = self
            .0
            .prepare_cached("SELECT outcome FROM saves WHERE key=?")?
            .query_row([key], |r| r.get(0))
            .optional()?;
        Ok(row.map(|v| serde_json::from_slice(&v)).transpose()?)
    }

    /// The last save for this request, whatever it contained.
    pub fn last(&self, request: Request<'_>) -> Result<Option<Entry>> {
        self.read(Self::key(&request)?)
    }

    /// As [`Self::last`]. Earlier builds kept one record per content, which
    /// only a request with the same content can find.
    pub fn find(&self, request: Request<'_>, content: &[u8; 32]) -> Result<Option<Entry>> {
        if let Some(entry) = self.last(request)? {
            return Ok(Some(entry));
        }
        let saved = self.read(Self::key(&(request, content))?)?;
        Ok(saved.map(|saved| Entry::new(*content, saved)))
    }

    pub fn record(&self, request: Request<'_>, entry: &Entry) -> Result<()> {
        let open = match entry.saved {
            Saved::Created(id, _) if entry.source.is_some() => Some(id.as_bytes().to_vec()),
            _ => None,
        };
        self.0
            .prepare_cached("INSERT OR REPLACE INTO saves(key,outcome,open) VALUES(?,?,?)")?
            .execute(params![
                Self::key(&request)?,
                serde_json::to_vec(entry)?,
                open
            ])?;
        self.0
            .prepare_cached("DELETE FROM saves WHERE seq<=(SELECT max(seq) FROM saves)-?")?
            .execute([KEEP])?;
        Ok(())
    }

    /// Whether the reply to the create of this item may still be missing.
    pub fn open_create(&self, id: NodeId) -> Result<bool> {
        Ok(self
            .0
            .prepare_cached("SELECT 1 FROM saves WHERE open=?")?
            .exists([id.as_bytes()])?)
    }

    /// Finder knows this item. A create in its place is another file.
    pub fn close_create(&self, id: NodeId) -> Result<()> {
        self.0
            .prepare_cached("UPDATE saves SET open=NULL WHERE open=?")?
            .execute([id.as_bytes()])?;
        Ok(())
    }

    pub fn forget(&self, request: Request<'_>) -> Result<()> {
        self.0
            .prepare_cached("DELETE FROM saves WHERE key=?")?
            .execute([Self::key(&request)?])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(content: u8, version: u8) -> Entry {
        Entry::new([content; 32], Saved::File(VersionId([version; 32])))
    }

    #[test]
    fn each_base_keeps_its_last_outcome_and_records_stay_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let node = NodeId::from_bytes(&[7; 16]).unwrap();
        let write = Request::Write(node, VersionId([1; 32]));
        let db = Saves::open(dir.path()).unwrap();
        db.record(write, &file(2, 3)).unwrap();
        db.record(write, &file(4, 5)).unwrap();
        drop(db);
        let db = Saves::open(dir.path()).unwrap();
        assert_eq!(db.last(write).unwrap(), Some(file(4, 5)));
        assert_eq!(db.find(write, &[2; 32]).unwrap(), Some(file(4, 5)));
        let other = Request::Write(node, VersionId([9; 32]));
        assert_eq!(db.find(other, &[4; 32]).unwrap(), None);
        let started = Entry::new([0; 32], Saved::Started);
        for n in 0..KEEP {
            let name = format!("File {n}");
            db.record(Request::Create(node, &name, false), &started)
                .unwrap();
        }
        assert_eq!(db.last(write).unwrap(), None);
        let last = Request::Create(node, "File 511", false);
        assert_eq!(db.last(last).unwrap(), Some(started));
        db.forget(last).unwrap();
        assert_eq!(db.last(last).unwrap(), None);
    }

    #[test]
    fn records_of_earlier_builds_match_only_their_own_content() {
        let dir = tempfile::tempdir().unwrap();
        let write = Request::Write(NodeId::from_bytes(&[7; 16]).unwrap(), VersionId([1; 32]));
        let db = Saves::open(dir.path()).unwrap();
        db.0.execute(
            "INSERT INTO saves(key,outcome) VALUES(?,?)",
            params![
                Saves::key(&(write, [2u8; 32])).unwrap(),
                serde_json::to_vec(&Saved::File(VersionId([3; 32]))).unwrap()
            ],
        )
        .unwrap();
        assert_eq!(db.find(write, &[2; 32]).unwrap(), Some(file(2, 3)));
        assert_eq!(db.find(write, &[4; 32]).unwrap(), None);
        assert_eq!(db.last(write).unwrap(), None);
        db.record(write, &file(4, 5)).unwrap();
        assert_eq!(db.find(write, &[2; 32]).unwrap(), Some(file(4, 5)));
    }

    #[test]
    fn creates_of_earlier_builds_are_kept_but_never_open() {
        let dir = tempfile::tempdir().unwrap();
        let old = Connection::open(dir.path().join("Finder.sqlite3")).unwrap();
        old.execute_batch(
            "CREATE TABLE saves(seq INTEGER PRIMARY KEY AUTOINCREMENT,
                key BLOB NOT NULL UNIQUE, outcome BLOB NOT NULL);",
        )
        .unwrap();
        let node = NodeId::from_bytes(&[7; 16]).unwrap();
        let create = Request::Create(ROOT, "New.md", false);
        let entry = Entry::new([2; 32], Saved::Created(node, Some(VersionId([3; 32]))));
        let mut row = serde_json::to_value(&entry).unwrap();
        assert!(row.as_object_mut().unwrap().remove("source").is_none());
        old.execute(
            "INSERT INTO saves(key,outcome) VALUES(?,?)",
            params![
                Saves::key(&create).unwrap(),
                serde_json::to_vec(&row).unwrap()
            ],
        )
        .unwrap();
        drop(old);
        let db = Saves::open(dir.path()).unwrap();
        assert_eq!(db.last(create).unwrap(), Some(entry));
        assert!(!db.open_create(node).unwrap());
        let newer = Entry {
            source: Some([9; 32]),
            ..Entry::new([2; 32], Saved::Created(node, None))
        };
        let other = Request::Create(ROOT, "Other.md", false);
        db.record(other, &newer).unwrap();
        drop(db);
        let db = Saves::open(dir.path()).unwrap();
        assert!(db.open_create(node).unwrap());
        db.close_create(node).unwrap();
        assert!(!db.open_create(node).unwrap());
        assert_eq!(db.last(other).unwrap(), Some(newer));
    }
}
