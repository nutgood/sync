//! Inspect only the selected application columns. Never hash or publish the
//! rest of the database. The random salt stays on the device.
use super::*;
use crate::schema::ident;
use std::collections::BTreeMap;

/// Local table names. The columns are the asset, album and association schema
/// documented in [SCHEMA]. Additional application columns stay on this device.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Tables {
    /// One row per canonical object.
    pub assets: String,
    /// One row per collection.
    pub albums: String,
    /// Many-to-many table with an album and asset key.
    pub links: String,
}

impl Default for Tables {
    fn default() -> Self {
        Self {
            assets: "assets".into(),
            albums: "albums".into(),
            links: "album_assets".into(),
        }
    }
}

/// Example local schema. Tables need not be empty on the initial publishing
/// device. A reader starts with empty tables in a dedicated local database.
pub const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE assets (
  id BLOB PRIMARY KEY NOT NULL, title TEXT, revision BLOB NOT NULL
);
CREATE TABLE albums (
  id BLOB PRIMARY KEY NOT NULL, name TEXT
);
CREATE TABLE album_assets (
  album_id BLOB NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
  asset_id BLOB NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
  position INTEGER, caption TEXT,
  PRIMARY KEY (album_id, asset_id)
);
CREATE INDEX album_assets_by_asset ON album_assets(asset_id, album_id);
";

/// Explicit per-album audience assignments, keyed by local album ID.
pub type Audiences = BTreeMap<Vec<u8>, SpaceId>;

/// Counts shown to the owner before binding any fields.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Inventory {
    /// Canonical descriptors (title and revision).
    pub assets: u64,
    /// Labels and audience bindings.
    pub albums: u64,
    /// Relationships and protected attributes.
    pub links: u64,
}

/// A checked snapshot of the exact rows and relations to migrate.
/// Revalidation inside the binding transaction prevents unintended backfill.
pub struct Plan {
    pub(super) tables: Tables,
    pub(super) access: Access,
    pub(super) audiences: Audiences,
    salt: RefId,
    digest: Hash32,
    counts: Inventory,
}

fn schema_error() -> Error {
    Error::Schema("Expected ordinary reference tables with stable BLOB primary keys and cascading album and asset foreign keys".into())
}

impl Tables {
    pub(super) fn names(&self) -> [String; 3] {
        [ident(&self.assets), ident(&self.albums), ident(&self.links)]
    }

    pub(super) fn validate(&self, db: &Connection) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        let specs: [&[(&str, &str, i64, bool)]; 3] = [
            &[
                ("id", "BLOB", 1, true),
                ("title", "TEXT", 0, false),
                ("revision", "BLOB", 0, true),
            ],
            &[("id", "BLOB", 1, true), ("name", "TEXT", 0, false)],
            &[
                ("album_id", "BLOB", 1, true),
                ("asset_id", "BLOB", 2, true),
                ("position", "INTEGER", 0, false),
                ("caption", "TEXT", 0, false),
            ],
        ];
        for (name, spec) in [&self.assets, &self.albums, &self.links]
            .into_iter()
            .zip(specs)
        {
            if name.is_empty()
                || name.contains('\0')
                || reserved(name)
                || name.to_ascii_lowercase().starts_with("sqlite_")
                || !seen.insert(name.to_ascii_lowercase())
                || !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_list
                    WHERE schema='main' AND name=?1 AND type='table') AND NOT EXISTS(
                    SELECT 1 FROM sqlite_temp_schema WHERE name=?1 COLLATE NOCASE)",
                    [name],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Err(schema_error());
            }
            let mut q = db.prepare(
                "SELECT lower(name), upper(type), pk, \"notnull\", hidden
                FROM pragma_table_xinfo(?1,'main')",
            )?;
            let mut rows = q.query([name])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                let key = row.get::<_, String>(0)?;
                let pk = row.get::<_, i64>(2)?;
                if let Some(&(_, ty, position, required)) = spec.iter().find(|s| s.0 == key) {
                    if row.get::<_, String>(1)? != ty
                        || position != pk
                        || (required && !row.get::<_, bool>(3)?)
                        || row.get::<_, i64>(4)? != 0
                    {
                        return Err(schema_error());
                    }
                    count += 1;
                } else if pk != 0 {
                    return Err(schema_error());
                }
            }
            if count != spec.len() {
                return Err(schema_error());
            }
        }
        for (field, parent) in [("album_id", &self.albums), ("asset_id", &self.assets)] {
            if !db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_list(?1,'main') k
                WHERE lower(k.\"from\")=?2 AND k.\"table\"=?3 COLLATE NOCASE
                AND lower(k.\"to\")='id' AND k.on_delete='CASCADE' AND k.seq=0
                AND NOT EXISTS (SELECT 1 FROM pragma_foreign_key_list(?1,'main') x WHERE x.id=k.id AND x.seq>0))",
                params![self.links, field,parent],|r|r.get::<_,bool>(0))? { return Err(schema_error()); }
        }
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check(?1,'main'))",
            [&self.links],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Constraint(
                "An association has a missing endpoint".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn empty(&self, db: &Connection) -> Result<()> {
        for table in self.names() {
            if db.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM main.{table})"),
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err(Error::AlreadyInitialized);
            }
        }
        Ok(())
    }
}

impl Plan {
    /// Check primary keys, foreign keys and all selected row values. One
    /// audience is required per album, including albums with no assets.
    pub fn inspect(
        db: &Connection,
        tables: Tables,
        access: Access,
        audiences: Audiences,
    ) -> Result<Self> {
        let mut plan = Self {
            tables,
            access,
            audiences,
            salt: random_id()?,
            digest: Hash32::default(),
            counts: Inventory::default(),
        };
        let tx = db.unchecked_transaction()?;
        (plan.digest, plan.counts) = plan.scan(&tx)?;
        tx.commit()?;
        Ok(plan)
    }

    /// Commit this opaque value in the owner's signed library approval.
    pub fn digest(&self) -> Hash32 {
        self.digest
    }
    /// Total selected rows per table.
    pub fn counts(&self) -> Inventory {
        self.counts
    }
    /// Whether the association conveys current access, including future members.
    pub fn access(&self) -> Access {
        self.access
    }
    /// Album IDs and the audience each will authorize.
    pub fn audiences(&self) -> &Audiences {
        &self.audiences
    }
    /// The three local tables from which the migration will publish rows.
    pub fn tables(&self) -> &Tables {
        &self.tables
    }

    pub(super) fn recheck(&self, db: &Connection) -> Result<()> {
        if (self.digest, self.counts) != self.scan(db)? {
            return Err(Error::Stale);
        }
        Ok(())
    }

    fn scan(&self, db: &Connection) -> Result<(Hash32, Inventory)> {
        unbound(db)?;
        self.tables.validate(db)?;
        let mut counts = Inventory::default();
        let mut digest = blake3::Hasher::new_derive_key("sync sqlite shared-refs/1 migration");
        digest.update(self.salt.as_ref());
        digest.update(&[self.access as u8]);
        let mut field = |value: &[u8]| {
            digest.update(&(value.len() as u64).to_be_bytes());
            digest.update(value);
        };
        let [assets, albums, links] = self.tables.names();
        for table in [&assets, &albums, &links] {
            field(table.as_bytes());
        }
        let mut q = db.prepare(&format!(
            "SELECT id,title,revision FROM main.{assets} ORDER BY id"
        ))?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, Vec<u8>>(0)?;
            checked_id(&id)?;
            field(b"asset");
            field(&id);
            field(&payload::asset(row.get(1)?, row.get(2)?)?);
            counts.assets += 1;
        }
        let mut q = db.prepare(&format!("SELECT id,name FROM main.{albums} ORDER BY id"))?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, Vec<u8>>(0)?;
            checked_id(&id)?;
            let audience = self
                .audiences
                .get(&id)
                .filter(|id| !id.is_zero())
                .ok_or(Error::Policy("Choose an audience for every album"))?;
            field(b"album");
            field(&id);
            field(audience.as_ref());
            field(&payload::album(row.get(1)?)?);
            counts.albums += 1;
        }
        if counts.albums != self.audiences.len() as u64 {
            return Err(Error::Stale);
        }
        let mut q = db.prepare(&format!(
            "SELECT album_id,asset_id,position,caption FROM main.{links} ORDER BY album_id,asset_id"
        ))?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            field(b"link");
            field(&row.get::<_, Vec<u8>>(0)?);
            field(&row.get::<_, Vec<u8>>(1)?);
            field(&payload::link(row.get(2)?, row.get(3)?)?);
            counts.links += 1;
        }
        Ok((Hash32(*digest.finalize().as_bytes()), counts))
    }
}
