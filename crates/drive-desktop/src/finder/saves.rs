//! Remember what each Finder save became. File Provider sends a request
//! again when its reply got lost, always from the original base version. The
//! first save already moved the file on, so a repeat looks like a conflict.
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
        Ok(Self(db))
    }

    fn key(request: Request<'_>, content: &[u8; 32]) -> Result<[u8; 32]> {
        Ok(blake3::hash(&serde_json::to_vec(&(request, content))?).into())
    }

    pub fn find(&self, request: Request<'_>, content: &[u8; 32]) -> Result<Option<Saved>> {
        let row: Option<Vec<u8>> = self
            .0
            .prepare_cached("SELECT outcome FROM saves WHERE key=?")?
            .query_row([Self::key(request, content)?], |r| r.get(0))
            .optional()?;
        Ok(row.map(|v| serde_json::from_slice(&v)).transpose()?)
    }

    pub fn record(&self, request: Request<'_>, content: &[u8; 32], outcome: &Saved) -> Result<()> {
        self.0
            .prepare_cached("INSERT OR REPLACE INTO saves(key,outcome) VALUES(?,?)")?
            .execute(params![
                Self::key(request, content)?,
                serde_json::to_vec(outcome)?
            ])?;
        self.0
            .prepare_cached("DELETE FROM saves WHERE seq<=(SELECT max(seq) FROM saves)-?")?
            .execute([KEEP])?;
        Ok(())
    }

    pub fn forget(&self, request: Request<'_>, content: &[u8; 32]) -> Result<()> {
        self.0
            .prepare_cached("DELETE FROM saves WHERE key=?")?
            .execute([Self::key(request, content)?])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_belong_to_one_base_and_content_and_stay_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let node = NodeId::from_bytes(&[7; 16]).unwrap();
        let base = VersionId([1; 32]);
        let write = Request::Write(node, base);
        let db = Saves::open(dir.path()).unwrap();
        db.record(write, &[2; 32], &Saved::File(VersionId([3; 32])))
            .unwrap();
        drop(db);
        let db = Saves::open(dir.path()).unwrap();
        assert_eq!(
            db.find(write, &[2; 32]).unwrap(),
            Some(Saved::File(VersionId([3; 32])))
        );
        assert_eq!(db.find(write, &[4; 32]).unwrap(), None);
        let other = Request::Write(node, VersionId([9; 32]));
        assert_eq!(db.find(other, &[2; 32]).unwrap(), None);
        for n in 0..KEEP {
            let name = format!("File {n}");
            db.record(
                Request::Create(node, &name, false),
                &[0; 32],
                &Saved::Started,
            )
            .unwrap();
        }
        assert_eq!(db.find(write, &[2; 32]).unwrap(), None);
        let last = Request::Create(node, "File 511", false);
        assert_eq!(db.find(last, &[0; 32]).unwrap(), Some(Saved::Started));
        db.forget(last, &[0; 32]).unwrap();
        assert_eq!(db.find(last, &[0; 32]).unwrap(), None);
    }
}
