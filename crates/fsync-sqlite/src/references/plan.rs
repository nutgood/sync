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

// Private recovery material for an approval made before SQLite installation.
// The server sees the salted digest, never these local identifiers.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPlan {
    version: u8,
    tables: Tables,
    current_access: bool,
    audiences: Vec<(Vec<u8>, [u8; 16])>,
    salt: [u8; 16],
    digest: [u8; 32],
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
            // Projection writes rows from independent replicas. Additional
            // uniqueness rules, checks, foreign keys or side effects could
            // make a valid remote row impossible to apply here.
            if db.query_row("SELECT
                EXISTS(SELECT 1 FROM pragma_index_list(?1,'main') WHERE \"unique\" AND origin!='pk')
                OR EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE)
                OR EXISTS(SELECT 1 FROM sqlite_temp_schema WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE)
                OR (SELECT count(*) FROM pragma_foreign_key_list(?1,'main'))!=?2",
                params![name,if name==&self.links {2}else{0}],|r|r.get::<_,bool>(0))? {
                return Err(schema_error());
            }
            let ddl = db.query_row(
                "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?1",
                [name],
                |r| r.get::<_, String>(0),
            )?;
            if has_check(&ddl) {
                return Err(schema_error());
            }
            let mut q = db.prepare(
                "SELECT lower(name), upper(type), pk, \"notnull\", hidden, dflt_value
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
                        || required != row.get::<_, bool>(3)?
                        || row.get::<_, i64>(4)? != 0
                    {
                        return Err(schema_error());
                    }
                    count += 1;
                } else if pk != 0
                    || row.get::<_, i64>(4)? != 0
                    || (row.get::<_, bool>(3)?
                        && row
                            .get::<_, Option<String>>(5)?
                            .as_deref()
                            .is_none_or(|d| !non_null_default(d)))
                {
                    return Err(schema_error());
                }
            }
            if count != spec.len() {
                return Err(schema_error());
            }
        }
        // An unrelated table could prevent revocation (RESTRICT) or lose
        // private data on a remote delete (CASCADE). Only the two validated
        // outbound keys on the join table may point at a bound table.
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_list t
                JOIN pragma_foreign_key_list(t.name,'main') k
                WHERE t.schema='main' AND t.type='table' AND t.name != ?3 COLLATE NOCASE
                AND k.\"table\" COLLATE NOCASE IN (?1,?2,?3))",
            params![self.assets, self.albums, self.links],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Schema(
                "Keep private tables independent of shared rows that can be withdrawn".into(),
            ));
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

    /// Save this approval before enrollment. Store these private bytes on the
    /// approving device until installation succeeds. Only the digest is public.
    pub fn save(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(&SavedPlan {
            version: 1,
            tables: self.tables.clone(),
            current_access: self.access == Access::ReadCurrent,
            audiences: self
                .audiences
                .iter()
                .map(|(key, space)| (key.clone(), space.0))
                .collect(),
            salt: self.salt.0,
            digest: self.digest.0,
        })
        .map_err(|_| Error::InvalidChange)
    }

    /// Restore an interrupted migration. Recompute the approved selection and
    /// reject changes to its tables, access, audience assignments or values.
    /// [Binding::publisher] also compares the owner's signed enrollment.
    pub fn restore(db: &Connection, bytes: &[u8]) -> Result<Self> {
        let saved: SavedPlan = serde_json::from_slice(bytes).map_err(|_| Error::InvalidChange)?;
        if saved.version != 1 || saved.salt == [0; 16] {
            return Err(Error::InvalidChange);
        }
        let count = saved.audiences.len();
        let mut plan = Self {
            tables: saved.tables,
            access: if saved.current_access {
                Access::ReadCurrent
            } else {
                Access::Index
            },
            audiences: saved
                .audiences
                .into_iter()
                .map(|(key, id)| (key, SpaceId(id)))
                .collect(),
            salt: RefId(saved.salt),
            digest: Hash32(saved.digest),
            counts: Inventory::default(),
        };
        if plan.audiences.len() != count {
            return Err(Error::InvalidChange);
        }
        let tx = db.unchecked_transaction()?;
        let (actual, counts) = plan.scan(&tx)?;
        if plan.digest != actual {
            return Err(Error::Stale);
        }
        plan.counts = counts;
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

// SQLite does not expose CHECK clauses through a schema pragma. Ignore
// quoted names, literals and comments when looking for the keyword.
fn has_check(ddl: &str) -> bool {
    let mut b = ddl.as_bytes();
    while let Some((&first, rest)) = b.split_first() {
        b = rest;
        match first {
            b'-' if b.starts_with(b"-") => {
                b = &b[b.iter().position(|c| *c == b'\n').unwrap_or(b.len())..]
            }
            b'/' if b.starts_with(b"*") => {
                b = &b[b
                    .windows(2)
                    .position(|p| p == b"*/")
                    .map_or(b.len(), |p| p + 2)..]
            }
            b'\'' | b'"' | b'[' | b'\x60' => {
                let end = if first == b'[' { b']' } else { first };
                // Escaped quotes are paired and start the next skipped span.
                b = &b[b.iter().position(|&c| c == end).map_or(b.len(), |p| p + 1)..];
            }
            c if ident_byte(c) => {
                let n = b.iter().take_while(|&&c| ident_byte(c)).count();
                if c.eq_ignore_ascii_case(&b'c') && b[..n].eq_ignore_ascii_case(b"heck") {
                    return true;
                }
                b = &b[n..];
            }
            _ => (),
        }
    }
    false
}

fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | 128..=255)
}

fn non_null_default(value: &str) -> bool {
    let v = value.trim();
    (v.len() >= 2
        && v.starts_with('\'')
        && v.ends_with('\'')
        && !v[1..v.len() - 1].replace("''", "").contains('\''))
        || v.parse::<f64>().is_ok_and(f64::is_finite)
        || [
            "TRUE",
            "FALSE",
            "CURRENT_TIMESTAMP",
            "CURRENT_TIME",
            "CURRENT_DATE",
        ]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(v))
        || (v.len() >= 3
            && v.as_bytes()[..2].eq_ignore_ascii_case(b"x'")
            && v.ends_with('\'')
            && v.as_bytes()[2..v.len() - 1]
                .iter()
                .all(u8::is_ascii_hexdigit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(schema: &str) -> Result<Plan> {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(schema).unwrap();
        Plan::inspect(&db, Tables::default(), Access::Index, Audiences::new())
    }

    #[test]
    fn cannot_install_tables_that_reject_valid_remote_values() {
        for ddl in [
            "ALTER TABLE assets ADD COLUMN hidden TEXT NOT NULL;",
            "ALTER TABLE albums ADD COLUMN note TEXT NOT NULL DEFAULT NULL;",
            "CREATE UNIQUE INDEX unique_position ON album_assets(position);",
            "CREATE TRIGGER change AFTER INSERT ON albums BEGIN UPDATE assets SET title='unsent'; END;",
            "CREATE TEMP TRIGGER side_effect AFTER UPDATE ON main.assets BEGIN DELETE FROM albums; END;",
            "ALTER TABLE albums ADD COLUMN destination BLOB REFERENCES assets(id);",
            "CREATE TABLE viewed(asset BLOB REFERENCES AsSeTs(id));",
            "CREATE TABLE notes(album BLOB REFERENCES albums(id) ON DELETE CASCADE);",
            "CREATE TABLE links(a BLOB, b BLOB, FOREIGN KEY(a,b) REFERENCES album_assets(album_id,asset_id));",
        ] {
            assert!(
                matches!(checked(&format!("{SCHEMA}{ddl}")), Err(Error::Schema(_))),
                "{ddl}"
            );
        }
        for col in [
            "title TEXT NOT NULL",
            "title TEXT CHECK/* only */(title IS NOT NULL)",
            "title TEXT UNIQUE",
        ] {
            assert!(
                matches!(
                    checked(&SCHEMA.replace("title TEXT", col)),
                    Err(Error::Schema(_))
                ),
                "{col}"
            );
        }
        checked(&format!(
            "{SCHEMA}ALTER TABLE assets ADD COLUMN private TEXT NOT NULL DEFAULT 'check';"
        ))
        .unwrap();
    }

    #[test]
    fn recover_approval_without_changing_scope_or_claiming_local_columns() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "ALTER TABLE albums ADD COLUMN note TEXT;
            INSERT INTO albums VALUES(x'01','Vacation','Local');",
        )
        .unwrap();
        let plan = Plan::inspect(
            &db,
            Tables::default(),
            Access::ReadCurrent,
            [(vec![1], SpaceId([9; 16]))].into(),
        )
        .unwrap();
        let digest = plan.digest();
        let saved = plan.save().unwrap();
        drop(plan);
        let raw = std::str::from_utf8(&saved).unwrap();
        assert!(!raw.contains("Local") && !raw.contains("Vacation"));
        db.execute("UPDATE albums SET note='Other'", []).unwrap();
        let restored = Plan::restore(&db, &saved).unwrap();
        assert_eq!(restored.digest(), digest);
        assert_eq!(restored.counts().albums, 1);
        assert_eq!(restored.access(), Access::ReadCurrent);
        assert!(matches!(
            Plan::restore(&db, raw.replace("true", "false").as_bytes()),
            Err(Error::Stale)
        ));
        db.execute("UPDATE albums SET name='Family'", []).unwrap();
        assert!(matches!(Plan::restore(&db, &saved), Err(Error::Stale)));
    }
}
