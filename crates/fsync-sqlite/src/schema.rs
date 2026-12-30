//! Local DDL, introspection and identifier quoting. Identifiers used in SQL
//! always come from SQLite's own catalogue, never directly from an event.
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{
    Connection,
    config::DbConfig,
    types::{Value, ValueRef},
};
use serde::{Deserialize, Serialize};

use crate::{
    Error, Result,
    model::{Atom, Key},
    sql::Engine,
};

/// Merge policy for a non-key column. Keys always identify a row.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Merge {
    /// Multi-value register. Keep concurrent alternatives until resolved.
    #[default]
    Register,
    /// Add the difference to the observed integer. Concurrent deltas sum.
    Counter,
    /// Observed-remove set. SQL sees a sorted JSON array of unique strings.
    Set,
    /// An independent Loro text document. SQL sees ordinary TEXT.
    Text,
}

/// One exception to the default per-column register policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Exact table name.
    pub table: String,
    /// Exact non-key column name.
    pub column: String,
    /// Reconciliation policy.
    pub merge: Merge,
}

/// An application-supplied, versioned SQLite schema. Supply the same schema
/// locally on every device. Space members cannot install SQL on your behalf.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    /// Independent schema generation, starting at 1.
    pub version: u32,
    /// Local CREATE TABLE, INDEX, VIEW and TRIGGER statements.
    pub ddl: String,
    /// Overrides of the default register policy.
    #[serde(default)]
    pub rules: Vec<Rule>,
}

impl Schema {
    /// First generation of a database.
    pub fn new(ddl: impl Into<String>) -> Self {
        Self {
            version: 1,
            ddl: ddl.into(),
            rules: vec![],
        }
    }
    /// A new generation has its own event stream. Previous versions remain readable.
    pub fn version(mut self, version: u32) -> Self {
        self.version = version;
        self
    }
    /// Select a non-default column policy.
    pub fn column(mut self, table: &str, column: &str, merge: Merge) -> Self {
        self.rules.push(Rule {
            table: table.into(),
            column: column.into(),
            merge,
        });
        self
    }
    /// Stable fingerprint of the local contract. Whitespace surrounding the
    /// script and the order of merge rules do not affect the fingerprint.
    pub fn fingerprint(&self) -> [u8; 32] {
        let mut schema = self.clone();
        schema.ddl = schema.ddl.trim().to_owned();
        schema
            .rules
            .sort_by(|a, b| (&a.table, &a.column).cmp(&(&b.table, &b.column)));
        let bytes = serde_json::to_vec(&schema).expect("schema is JSON-serializable");
        blake3::derive_key("org.fsync/sqlite/schema/v1", &bytes)
    }
    /// Compile in a private in-memory SQLite database, validate merge policies
    /// and enumerate the replicated tables. This never opens a remote schema.
    ///
    /// Use this before creating a database. It also returns an error if
    /// [Self::problem] finds one. To review the schema of an existing
    /// database, use [Self::tables] and show the problem as a warning.
    pub fn inspect(&self) -> Result<Vec<Table>> {
        let tables = self.tables()?;
        match self.problem()? {
            Some(problem) => Err(Error::Schema(problem)),
            None => Ok(tables),
        }
    }
    /// Validate the schema and enumerate the replicated tables, with the same
    /// checks as [crate::Database::open]. A trigger may still fail to run.
    pub fn tables(&self) -> Result<Vec<Table>> {
        Ok(Layout::compile(self)?.tables)
    }
    /// Describe the first INSERT, UPDATE or DELETE that a trigger prevents.
    /// Such a schema cannot start a new database or version, but an existing
    /// database remains available for reading, other edits and migration.
    pub fn problem(&self) -> Result<Option<String>> {
        let tables = self.tables()?;
        let db = Engine::new(&self.ddl)?;
        // Attribute a trigger to its own table rather than to a parent.
        db.conn
            .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
        for table in &tables {
            let name = ident(&table.name);
            let columns = table
                .columns
                .iter()
                .map(|c| format!("{}=?", ident(&c.name)))
                .collect::<Vec<_>>()
                .join(",");
            for (action, sql) in [
                ("INSERT", table.insert_sql()),
                // Setting every column compiles each UPDATE OF trigger. An
                // update of other columns can still work.
                ("UPDATE", format!("UPDATE {name} SET {columns}")),
                ("DELETE", format!("DELETE FROM {name}")),
            ] {
                if let Err(e) = db.compile(&sql) {
                    let scope = if action == "UPDATE" { "Some" } else { "All" };
                    return Ok(Some(format!(
                        "{scope} {action} statements on {} would fail. Check its triggers. {e}",
                        table.name
                    )));
                }
            }
        }
        Ok(None)
    }
}

/// A persisted, writable SQLite column. Generated columns are recomputed locally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Column {
    /// Name, in SQLite declaration order.
    pub name: String,
    /// Type as declared, possibly empty.
    pub datatype: String,
    /// One-based position in the primary key, or 0 for other columns.
    pub key: usize,
    /// Declared NOT NULL or part of a sync key.
    pub required: bool,
    /// Effective merge policy.
    pub merge: Merge,
    /// How SQLite converts a value that it stores in this column.
    #[serde(skip)]
    pub(crate) affinity: Affinity,
}

/// A synchronized base table. Views are queried normally through SQLite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Table {
    /// SQLite table name.
    pub name: String,
    /// Replicated columns, including a leading rowid for a keyless table.
    pub columns: Vec<Column>,
    /// True for tables whose logical identity is their SQLite rowid.
    pub implicit: bool,
    /// A single INTEGER PRIMARY KEY that aliases SQLite's rowid.
    pub integer_key: bool,
    /// SQLite allocates this table's integer key using sqlite_sequence.
    pub autoincrement: bool,
}

pub(crate) fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

impl Table {
    pub(crate) fn key_indices(&self) -> Vec<usize> {
        let mut indices = self
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.key > 0)
            .map(|(i, c)| (c.key, i))
            .collect::<Vec<_>>();
        indices.sort_unstable();
        indices.into_iter().map(|(_, i)| i).collect()
    }
    pub(crate) fn canonical(&self, column: usize, value: Atom) -> Atom {
        match self.columns.get(column).map(|c| c.affinity) {
            // SQLite converts a REAL to the integer it equals.
            Some(Affinity::Integer | Affinity::Numeric) => value.integral(),
            _ => value,
        }
    }
    /// The stored form of a value that does not pass through a statement on
    /// this table. For example, 10 becomes 10.0 in a REAL column. Ask SQLite,
    /// which also decides what text is a number and how to write one.
    pub(crate) fn convert(&self, column: usize, value: &Value) -> Result<Atom> {
        let affinity = self.columns[column].affinity.name();
        let db = Connection::open_in_memory()?;
        db.execute_batch(&format!("CREATE TABLE cell(value {affinity})"))?;
        db.execute("INSERT INTO cell VALUES(?)", [value])?;
        let stored = db.query_row("SELECT value FROM cell", [], |r| {
            Ok(Atom::read(r.get_ref(0)?))
        })??;
        Ok(self.canonical(column, stored))
    }
    /// Read the replicated columns. The flag tells whether SQLite holds a
    /// value that no replica could load again, such as a negative zero.
    pub(crate) fn read(&self, row: &rusqlite::Row<'_>) -> Result<(Vec<Atom>, bool)> {
        let mut altered = false;
        let mut cells = Vec::with_capacity(self.columns.len());
        for i in 0..self.columns.len() {
            let raw = row.get_ref(i)?;
            let cell = self.canonical(i, Atom::read(raw)?);
            if let ValueRef::Real(x) = raw {
                altered |= cell != Atom::Real(x.to_bits());
            }
            cells.push(cell);
        }
        Ok((cells, altered))
    }
    pub(crate) fn key(&self, index: usize, row: &[Atom]) -> Result<Key> {
        if self.columns.len() != row.len() {
            return Err(Error::InvalidChange);
        }
        let values = self
            .key_indices()
            .into_iter()
            .map(|i| row[i].clone())
            .collect::<Vec<_>>();
        if values.contains(&Atom::Null) {
            return Err(Error::Key(format!(
                "Every key column of {} must be non-null",
                self.name
            )));
        }
        Ok(Key {
            table: index,
            values,
        })
    }
    pub(crate) fn names(&self) -> String {
        self.columns
            .iter()
            .map(|c| ident(&c.name))
            .collect::<Vec<_>>()
            .join(",")
    }
    pub(crate) fn insert_sql(&self) -> String {
        let values = vec!["?"; self.columns.len()].join(",");
        format!(
            "INSERT OR ABORT INTO {} ({}) VALUES ({values})",
            ident(&self.name),
            self.names()
        )
    }
    pub(crate) fn predicate(&self) -> String {
        self.key_indices()
            .into_iter()
            .map(|i| format!("{} IS ?", ident(&self.columns[i].name)))
            .collect::<Vec<_>>()
            .join(" AND ")
    }
}

pub(crate) struct Layout {
    pub schema: Schema,
    pub hash: [u8; 32],
    pub tables: Vec<Table>,
    /// Tables whose UPDATE can run a foreign key action before it returns.
    pub cascading: BTreeSet<usize>,
    /// Foreign key actions can lead from a table back to itself.
    pub cyclic: bool,
}

impl Layout {
    pub(crate) fn compile(schema: &Schema) -> Result<Self> {
        if schema.ddl.len() > 256 * 1024
            || schema.version == 0
            || schema.ddl.contains('\0')
            || schema.rules.len() > 4096
        {
            return Err(Error::Schema(
                "Invalid schema version, length or rule count".into(),
            ));
        }
        let db = Engine::new(&schema.ddl)?;
        let tables = inspect(&db.conn, schema)?;
        let (cascading, cyclic) = actions(&db.conn, &tables)?;
        Ok(Self {
            cascading,
            cyclic,
            schema: schema.clone(),
            hash: schema.fingerprint(),
            tables,
        })
    }
    pub(crate) fn table(&self, name: &str) -> Result<(usize, &Table)> {
        self.tables
            .iter()
            .enumerate()
            .find(|(_, t)| t.name == name)
            .ok_or_else(|| Error::Key(format!("Unknown table {name}")))
    }
}

fn inspect(conn: &Connection, schema: &Schema) -> Result<Vec<Table>> {
    let mut rules = BTreeMap::new();
    for rule in &schema.rules {
        if rules
            .insert((rule.table.clone(), rule.column.clone()), rule.merge)
            .is_some()
        {
            return Err(Error::Schema(format!(
                "Duplicate merge rule for {}.{}",
                rule.table, rule.column
            )));
        }
    }
    let mut stmt=conn.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' ORDER BY name COLLATE BINARY")?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if names.is_empty() || names.len() > 256 {
        return Err(Error::Schema(
            "Define between one and 256 base tables".into(),
        ));
    }
    let mut tables = Vec::new();
    for name in names {
        if crate::references::reserved(&name) {
            return Err(Error::Schema(
                "A shared reference projection cannot also be replicated as a space-wide database"
                    .into(),
            ));
        }
        let mut info = conn.prepare(
            "SELECT name,type,\"notnull\",pk,hidden FROM pragma_table_xinfo(?) ORDER BY cid",
        )?;
        let strict: bool = conn.query_row(
            "SELECT strict FROM pragma_table_list WHERE schema='main' AND name=?",
            [&name],
            |r| r.get(0),
        )?;
        let mut columns = Vec::new();
        let mut used = BTreeSet::new();
        let mut rows = info.query([&name])?;
        while let Some(row) = rows.next()? {
            let field: String = row.get(0)?;
            used.insert(field.to_ascii_lowercase());
            let hidden: i64 = row.get(4)?;
            if hidden != 0 {
                continue;
            }
            let key = row.get::<_, u32>(3)? as usize;
            let merge = rules
                .remove(&(name.clone(), field.clone()))
                .unwrap_or_default();
            if key != 0 && merge != Merge::Register {
                return Err(Error::Schema(format!(
                    "A primary key cannot have a merge rule ({name}.{field})"
                )));
            }
            let datatype: String = row.get(1)?;
            let affinity = affinity(&datatype);
            validate_affinity(&name, &field, affinity, merge)?;
            columns.push(Column {
                // A STRICT table stores any value in an ANY column as it is.
                affinity: if strict && datatype.eq_ignore_ascii_case("ANY") {
                    Affinity::Blob
                } else {
                    affinity
                },
                name: field,
                datatype,
                key,
                required: key != 0 || row.get(2)?,
                merge,
            });
        }
        let implicit = !columns.iter().any(|c| c.key != 0);
        if implicit {
            let alias = ["rowid", "_rowid_", "oid"]
                .into_iter()
                .find(|a| !used.contains(*a))
                .ok_or_else(|| {
                    Error::Schema(format!(
                        "{name} needs a primary key because it shadows every rowid alias"
                    ))
                })?;
            columns.insert(
                0,
                Column {
                    name: alias.into(),
                    datatype: "INTEGER".into(),
                    key: 1,
                    required: true,
                    merge: Merge::Register,
                    affinity: Affinity::Integer,
                },
            );
        }
        let key = columns.iter().filter(|c| c.key != 0).collect::<Vec<_>>();
        let integer_key = !implicit
            && key.len() == 1
            && key[0].datatype.eq_ignore_ascii_case("INTEGER")
            && !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?) WHERE origin='pk')",
                [&name],
                |r| r.get::<_, bool>(0),
            )?;
        let autoincrement = integer_key
            && conn
                .column_metadata(Some("main"), name.as_str(), key[0].name.as_str())?
                .4;
        let table = Table {
            name,
            columns,
            implicit,
            integer_key,
            autoincrement,
        };
        let nonempty: bool = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {})", ident(&table.name)),
            [],
            |r| r.get(0),
        )?;
        if nonempty {
            return Err(Error::Schema(
                "Seed data belongs in a transaction after creation".into(),
            ));
        }
        conn.prepare(&table.insert_sql())?;
        tables.push(table);
    }
    if let Some(((table, column), _)) = rules.first_key_value() {
        return Err(Error::Schema(format!(
            "Unknown or generated column {table}.{column}"
        )));
    }
    conn.prepare("PRAGMA foreign_key_check")?
        .query([])?
        .next()?;
    Ok(tables)
}

/// Summarize the foreign key actions that write to a referencing table.
fn actions(conn: &Connection, tables: &[Table]) -> Result<(BTreeSet<usize>, bool)> {
    let writes = |action: &str| {
        ["CASCADE", "SET NULL", "SET DEFAULT"]
            .iter()
            .any(|a| a.eq_ignore_ascii_case(action))
    };
    let mut cascading = BTreeSet::new();
    let mut edges = BTreeSet::new();
    let mut stmt =
        conn.prepare("SELECT \"table\",on_update,on_delete FROM pragma_foreign_key_list(?)")?;
    for (child, table) in tables.iter().enumerate() {
        let mut rows = stmt.query([&table.name])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            let Some(parent) = tables
                .iter()
                .position(|t| t.name.eq_ignore_ascii_case(&name))
            else {
                continue;
            };
            let update = writes(&row.get::<_, String>(1)?);
            if update {
                cascading.insert(parent);
            }
            if update || writes(&row.get::<_, String>(2)?) {
                edges.insert((parent, child));
            }
        }
    }
    // Retire tables that nothing can reach. Only cycles, and whatever
    // hangs below one, are left with an incoming edge.
    loop {
        let targets: BTreeSet<_> = edges.iter().map(|e| e.1).collect();
        let before = edges.len();
        edges.retain(|(parent, _)| targets.contains(parent));
        if edges.len() == before {
            return Ok((cascading, !edges.is_empty()));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Affinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

impl Affinity {
    /// A declared type with this affinity.
    fn name(self) -> &'static str {
        match self {
            Self::Integer => "INTEGER",
            Self::Text => "TEXT",
            Self::Blob => "BLOB",
            Self::Real => "REAL",
            Self::Numeric => "NUMERIC",
        }
    }
}

/// SQLite looks for these parts of a declared type in the same order.
fn affinity(datatype: &str) -> Affinity {
    let ty = datatype.to_ascii_uppercase();
    let has = |parts: &[&str]| parts.iter().any(|s| ty.contains(s));
    if has(&["INT"]) {
        Affinity::Integer
    } else if has(&["CHAR", "CLOB", "TEXT"]) {
        Affinity::Text
    } else if ty.is_empty() || has(&["BLOB"]) {
        Affinity::Blob
    } else if has(&["REAL", "FLOA", "DOUB"]) {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

/// A merge can change the shape of text ("a1" + "1b" -> "1"). Do not let
/// SQLite's numeric coercion turn a valid collaborative value into another type.
fn validate_affinity(table: &str, field: &str, affinity: Affinity, merge: Merge) -> Result<()> {
    let required = match (merge, affinity) {
        (Merge::Text | Merge::Set, Affinity::Text | Affinity::Blob) => return Ok(()),
        (Merge::Text | Merge::Set, _) => "TEXT",
        (Merge::Counter, Affinity::Text | Affinity::Real) => "INTEGER",
        _ => return Ok(()),
    };
    Err(Error::Schema(format!(
        "Use {required} for {table}.{field}. Its declared type may coerce merged values."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn declared_types_convert_whole_reals_like_sqlite() {
        let types = [
            "",
            "INTEGER",
            "BIGINT",
            "NUMERIC",
            "DECIMAL(9,2)",
            "DATE",
            "BOOLEAN",
            "ANY",
            "STRING",
            "BLOB",
            "TEXT",
            "VARCHAR(9)",
            "CLOB",
            "REAL",
            "DOUBLE",
            "FLOAT",
            "CHARINT",
            "FLOATING POINT",
            "BLOBREAL",
            "REALTEXT",
            "REALBLOB",
        ];
        let strict = ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"];
        for (ty, options) in types
            .map(|ty| (ty, ""))
            .into_iter()
            .chain(strict.map(|ty| (ty, "STRICT")))
        {
            let schema = Schema::new(format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, x {ty}) {options}"
            ));
            let tables = schema.inspect().unwrap();
            let db = Engine::new(&schema.ddl).unwrap();
            // A STRICT table refuses a REAL in a BLOB column.
            let stored = db
                .one(
                    "INSERT INTO t(x) VALUES(5.0) RETURNING typeof(x)",
                    [],
                    false,
                )
                .is_ok_and(|q| q.rows == [[rusqlite::types::Value::Text("integer".into())]]);
            let integral = matches!(
                tables[0].columns[1].affinity,
                Affinity::Integer | Affinity::Numeric
            );
            assert_eq!(integral, stored, "{ty} {options}");
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn inspection_reports_a_trigger_that_cannot_run_and_open_does_not() {
        let tables = "CREATE TABLE a(id INTEGER PRIMARY KEY, v, s TEXT);
             CREATE TABLE child(id INTEGER PRIMARY KEY, a REFERENCES a
                 ON DELETE CASCADE ON UPDATE CASCADE, s TEXT, n AS (id+1));";
        for (trigger, table, action, detail) in [
            // Older schemas can use double quotes for a string.
            (
                r#"AFTER UPDATE OF v ON a BEGIN UPDATE a SET s="done"; END"#,
                "a",
                "UPDATE",
                "done",
            ),
            (
                r#"AFTER DELETE ON child BEGIN UPDATE a SET s="gone"; END"#,
                "child",
                "DELETE",
                "gone",
            ),
            (
                r#"BEFORE UPDATE OF a ON child WHEN NEW.s="x" BEGIN SELECT 1; END"#,
                "child",
                "UPDATE",
                "x",
            ),
            (
                "AFTER DELETE ON a BEGIN SELECT load_extension('x'); END",
                "a",
                "DELETE",
                "load_extension",
            ),
            (
                "AFTER UPDATE ON a BEGIN INSERT INTO missing VALUES(1); END",
                "a",
                "UPDATE",
                "missing",
            ),
        ] {
            let schema = Schema::new(format!("{tables} CREATE TRIGGER t {trigger};"));
            let error = schema.inspect().unwrap_err().to_string();
            assert!(
                error.contains(&format!(" {action} statements on {table} would fail"))
                    && error.contains(detail),
                "{trigger}: {error}"
            );
            assert!(error.contains(&schema.problem().unwrap().unwrap()));
            assert_eq!(schema.tables().unwrap().len(), 2);
        }
        let valid = "CREATE TRIGGER t AFTER UPDATE OF v ON a BEGIN UPDATE a SET s='done'; END;
             CREATE TRIGGER u AFTER DELETE ON child BEGIN DELETE FROM a WHERE id=OLD.a; END;
             CREATE TABLE log(\"it's\", s TEXT);
             CREATE TABLE plain(k TEXT, v, PRIMARY KEY(k,v)) WITHOUT ROWID;";
        let tables = Schema::new(format!("{tables}{valid}")).inspect().unwrap();
        assert_eq!(tables.len(), 4);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn only_foreign_key_actions_that_return_to_a_table_are_cyclic() {
        for (ddl, cyclic) in [
            (
                "CREATE TABLE a(id INTEGER PRIMARY KEY, up REFERENCES a)",
                false,
            ),
            (
                "CREATE TABLE a(id INTEGER PRIMARY KEY, up REFERENCES A ON DELETE SET NULL)",
                true,
            ),
            (
                "CREATE TABLE a(id INTEGER PRIMARY KEY);
                 CREATE TABLE b(id INTEGER PRIMARY KEY REFERENCES a ON DELETE CASCADE);
                 CREATE TABLE c(id INTEGER PRIMARY KEY REFERENCES b ON UPDATE CASCADE)",
                false,
            ),
            (
                "CREATE TABLE a(id INTEGER PRIMARY KEY, c REFERENCES c ON UPDATE SET DEFAULT);
                 CREATE TABLE b(id INTEGER PRIMARY KEY REFERENCES a ON DELETE CASCADE);
                 CREATE TABLE c(id INTEGER PRIMARY KEY REFERENCES b ON UPDATE CASCADE)",
                true,
            ),
        ] {
            let layout = Layout::compile(&Schema::new(ddl)).unwrap();
            assert_eq!(layout.cyclic, cyclic, "{ddl}");
        }
    }
}
