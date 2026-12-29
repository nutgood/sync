//! Deterministic projection. SQLite constraints still matter after independently
//! valid edits meet. Suppressed rows remain in the model with exact values,
//! and automatically return when their blocker disappears.
use rusqlite::{config::DbConfig, params_from_iter, types::Value};
use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Error, Result,
    model::{self, Atom, Cell, Key, Model, Revision, Rows},
    schema::{Layout, Table, ident},
    sql::{Engine, read_row},
};

/// A row addressed by table name and typed primary key in declared key order.
#[derive(Clone, Debug, PartialEq)]
pub struct RowId {
    /// SQLite table name.
    pub table: String,
    /// Values in key order, or the rowid for a table without a declared key.
    pub key: Vec<Value>,
}
impl RowId {
    /// Construct a logical row address.
    pub fn new(table: impl Into<String>, key: Vec<Value>) -> Self {
        Self {
            table: table.into(),
            key,
        }
    }
    pub(crate) fn internal(&self, layout: &Layout) -> Result<Key> {
        let (table, t) = layout.table(&self.table)?;
        if self.key.len() != t.key_indices().len() {
            return Err(Error::Key("Wrong number of key columns".into()));
        }
        Ok(Key {
            table,
            values: t
                .key_indices()
                .into_iter()
                .zip(&self.key)
                .map(|(i, v)| Ok(t.canonical(i, Atom::from_value(v)?)))
                .collect::<Result<_>>()?,
        })
    }
    fn from_key(layout: &Layout, key: &Key) -> Self {
        Self {
            table: layout.tables[key.table].name.clone(),
            key: key.values.iter().map(Atom::value).collect(),
        }
    }
}

/// Preserved alternatives for a concurrent change. Resolution is another
/// ordinary encrypted transaction, which can itself race with a future edit.
#[derive(Clone, Debug, PartialEq)]
pub enum Conflict {
    /// Several current values of one cell. The last entry is displayed in SQL.
    Cell {
        /// Row address.
        row: RowId,
        /// Column name.
        column: String,
        /// Revision and value pairs, sorted by stable revision.
        alternatives: Vec<(Revision, Value)>,
    },
    /// Independent inserts used the same primary key. The last one is displayed.
    Insert {
        /// Row address.
        row: RowId,
        /// Each alternative contains all writable columns in schema order.
        alternatives: Vec<(Revision, Vec<Value>)>,
    },
    /// The same row was moved to different keys concurrently. A composite
    /// key is a single alternative. The last address is displayed in SQL.
    Key {
        /// Current address of the row.
        row: RowId,
        /// Revision and typed key values in declared key order.
        alternatives: Vec<(Revision, Vec<Value>)>,
    },
    /// SQLite cannot store a merged row. It failed a constraint, an expression
    /// in the schema cannot evaluate it, it is too large or an integer sum
    /// overflowed. It remains in the CRDT and can be repaired or discarded.
    Constraint {
        /// Row address.
        row: RowId,
        /// Non-generated columns in schema order. A counter that is too
        /// large for SQLite is exposed as decimal text for recovery.
        values: Vec<Value>,
        /// Constraint diagnostic from the local engine.
        reason: String,
    },
}

pub(crate) struct Projection {
    pub db: Engine,
    pub visible: Rows,
    pub aliases: model::Aliases,
    pub conflicts: Vec<Conflict>,
}

fn export(row: &model::Row) -> Result<Vec<Value>> {
    row.iter()
        .map(|c| match c.value() {
            Ok(v) => Ok(v.value()),
            Err(Error::Overflow) if matches!(c, Cell::Counter(_)) => {
                let Cell::Counter(n) = c else { unreachable!() };
                Ok(Value::Text(n.to_string()))
            }
            Err(e) => Err(e),
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    /// Let the next rebuilds on this thread run out of memory.
    pub(crate) static NO_MEMORY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Replicated data already includes the effects of triggers and cascades.
/// Defer references until both sides of a possible cycle have been loaded.
fn scratch(layout: &Layout) -> Result<Engine> {
    let db = Engine::new(&layout.schema.ddl)?;
    db.allow_growth()?;
    db.conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    db.conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
    Ok(db)
}

fn finish(db: &Engine, layout: &Layout, visible: &Rows) -> Result<()> {
    db.validate_foreign_keys()?;
    db.restrict_growth()?;
    db.conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, true)?;
    db.conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
    if &db.read_all(layout)? != visible {
        return Err(Error::InvalidChange);
    }
    Ok(())
}

impl Projection {
    /// Never serialize the working database. Even a rolled-back write, a
    /// deleted orphan or a failed insertion can leave bytes in a free page.
    pub(crate) fn export_sqlite(&self, layout: &Layout) -> Result<Vec<u8>> {
        let mut clean = scratch(layout)?;
        let tx = clean.conn.unchecked_transaction()?;
        for (key, atoms) in &self.visible {
            let table = &layout.tables[key.table];
            if tx
                .prepare_cached(&table.insert_sql())?
                .execute(params_from_iter(atoms))?
                != 1
            {
                return Err(Error::InvalidChange);
            }
        }
        let mut sequences = crate::sequence::read(&self.db.conn, layout)?;
        // A suppressed row can reserve its private key while being projected.
        // Export those particular tables with their visible maximum only.
        for conflict in &self.conflicts {
            if let Conflict::Constraint { row, .. } = conflict {
                sequences.remove(&layout.table(&row.table)?.0);
            }
        }
        crate::sequence::restore(&tx, layout, &sequences)?;
        tx.commit()?;
        finish(&clean, layout, &self.visible)?;
        Ok(clean.conn.serialize("main")?.to_vec())
    }

    pub fn build(layout: &Layout, model: &Model) -> Result<Self> {
        #[cfg(test)]
        if NO_MEMORY.get() {
            use rusqlite::ffi::{Error as Code, SQLITE_NOMEM};
            return Err(rusqlite::Error::SqliteFailure(Code::new(SQLITE_NOMEM), None).into());
        }
        let db = scratch(layout)?;
        let tx = db.conn.unchecked_transaction()?;
        let mut loader = Loader::new(&db, layout);
        let aliases = model::Aliases::new(layout, model);
        let expanded = aliases.expand(model)?;
        for (key, versions) in expanded.iter() {
            let table = &layout.tables[key.table];
            let id = RowId::from_key(layout, key);
            let (birth, row) = model.displayed(key, versions).ok_or(Error::InvalidChange)?;
            if versions.len() > 1 {
                loader.conflicts.push(Conflict::Insert {
                    row: id.clone(),
                    alternatives: versions
                        .iter()
                        .filter(|(r, _)| *r != birth)
                        .chain(std::iter::once((birth, row)))
                        .map(|(r, v)| Ok((*r, export(v)?)))
                        .collect::<Result<_>>()?,
                });
            }
            if let Some(positions) = model.locations.get(birth)
                && let Some((_, chosen)) = positions.last_key_value()
                && positions.values().any(|k| k != chosen)
            {
                loader.conflicts.push(Conflict::Key {
                    row: id.clone(),
                    alternatives: positions
                        .iter()
                        .map(|(rev, k)| (*rev, k.values.iter().map(Atom::value).collect()))
                        .collect(),
                });
            }
            for (col, cell) in table.columns.iter().zip(row) {
                if let Cell::Register(alts) = cell
                    && alts.len() > 1
                    && alts
                        .values()
                        .any(|v| Some(v) != alts.last_key_value().map(|(_, v)| v))
                {
                    loader.conflicts.push(Conflict::Cell {
                        row: id.clone(),
                        column: col.name.clone(),
                        alternatives: alts.iter().map(|(r, a)| (*r, a.value())).collect(),
                    });
                }
            }
            match model::values(row) {
                Ok(atoms) => loader.add(key.clone(), atoms)?,
                Err(Error::Overflow) => loader.conflicts.push(Conflict::Constraint {
                    row: id,
                    values: export(row)?,
                    reason: "Counter exceeds the SQLite integer range".into(),
                }),
                Err(e) => return Err(e),
            }
        }
        loader.settle()?;
        let Loader {
            visible, conflicts, ..
        } = loader;
        crate::sequence::restore(&tx, layout, &model.sequences)?;
        tx.commit()?;
        finish(&db, layout, &visible)?;
        Ok(Self {
            db,
            aliases,
            visible,
            conflicts,
        })
    }
}

/// Whether a failed INSERT depends only on the values in that row and the
/// local schema. Merging valid edits can produce text that a JSON expression
/// rejects, an integer it cannot negate or a row above the length limit. Every
/// replica reaches the same verdict. Memory, storage and corruption errors
/// say nothing about the row and stay fatal.
fn row_failure(e: &rusqlite::Error) -> bool {
    use rusqlite::{ErrorCode, ffi};
    e.sqlite_error().is_some_and(|e| {
        matches!(
            e.code,
            ErrorCode::ConstraintViolation | ErrorCode::TypeMismatch | ErrorCode::TooBig
        )
            // SQL functions report a bad argument with the plain error code.
            || e.extended_code.get() == ffi::SQLITE_ERROR
    })
}

struct Waiting {
    key: Key,
    values: Vec<Atom>,
    reason: String,
}
type Blocked = BTreeMap<usize, Vec<Waiting>>;

struct Loader<'a> {
    db: &'a Engine,
    layout: &'a Layout,
    inserts: Vec<String>,
    visible: Rows,
    conflicts: Vec<Conflict>,
    blocked: Blocked,
}

impl<'a> Loader<'a> {
    fn new(db: &'a Engine, layout: &'a Layout) -> Self {
        Self {
            db,
            layout,
            inserts: layout
                .tables
                .iter()
                .map(|t| format!("{} RETURNING {}", t.insert_sql(), t.names()))
                .collect(),
            visible: Rows::new(),
            conflicts: Vec::new(),
            blocked: BTreeMap::new(),
        }
    }

    fn conflict(&mut self, key: &Key, values: &[Atom], reason: String) {
        self.conflicts.push(Conflict::Constraint {
            row: RowId::from_key(self.layout, key),
            values: values.iter().map(Atom::value).collect(),
            reason,
        });
    }

    fn remove(&self, key: &Key) -> Result<()> {
        let t = &self.layout.tables[key.table];
        let sql = format!("DELETE FROM {} WHERE {}", ident(&t.name), t.predicate());
        if self
            .db
            .conn
            .prepare_cached(&sql)?
            .execute(params_from_iter(&key.values))?
            != 1
        {
            return Err(Error::InvalidChange);
        }
        Ok(())
    }

    /// The stored row, or why SQLite cannot store this particular one.
    fn insert(
        &self,
        table: usize,
        values: &[Atom],
    ) -> Result<std::result::Result<Vec<Atom>, rusqlite::Error>> {
        // Failing to compile the statement is never the fault of a row.
        let mut stmt = self.db.conn.prepare_cached(&self.inserts[table])?;
        let mut run = || -> Result<Vec<Atom>> {
            let mut rows = stmt.query(params_from_iter(values))?;
            let (stored, _) =
                self.layout.tables[table].read(rows.next()?.ok_or(Error::InvalidChange)?)?;
            if rows.next()?.is_some() {
                return Err(Error::InvalidChange);
            }
            Ok(stored)
        };
        match run() {
            Ok(stored) => Ok(Ok(stored)),
            // OR ABORT undid the statement, even if only RETURNING failed.
            Err(Error::Sql(e)) if row_failure(&e) => Ok(Err(e)),
            Err(e) => Err(e),
        }
    }

    fn add(&mut self, key: Key, values: Vec<Atom>) -> Result<()> {
        use rusqlite::ffi;
        match self.insert(key.table, &values)? {
            Ok(stored) if stored == values => {
                self.visible.insert(key, values);
            }
            Ok(stored) => {
                // NUMERIC can turn two independently valid text edits into
                // a number. Remove by the *stored* key if it too was coerced.
                let actual = self.layout.tables[key.table].key(key.table, &stored)?;
                self.remove(&actual)?;
                self.conflict(
                    &key,
                    &values,
                    "SQLite affinity changed a replicated value".into(),
                );
            }
            Err(e)
                if matches!(
                    e.sqlite_extended_error_code(),
                    Some(
                        ffi::SQLITE_CONSTRAINT_UNIQUE
                            | ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                            | ffi::SQLITE_CONSTRAINT_ROWID
                    )
                ) =>
            {
                self.blocked.entry(key.table).or_default().push(Waiting {
                    key,
                    values,
                    reason: e.to_string(),
                });
            }
            Err(e) => self.conflict(&key, &values, e.to_string()),
        }
        Ok(())
    }

    fn settle(&mut self) -> Result<()> {
        let mut stable = 0;
        loop {
            let mut removed = Rows::new();
            let mut substituted = false;
            loop {
                let bad = orphans(self.db, self.layout, &self.blocked)?;
                if bad.is_empty() {
                    break;
                }
                let mut vacancies = BTreeSet::new();
                for key in bad {
                    self.remove(&key)?;
                    let values = self.visible.remove(&key).ok_or(Error::InvalidChange)?;
                    vacancies.insert(key.table);
                    removed.insert(key, values);
                }
                // Only UNIQUE-like failures in a table that just lost rows
                // can have become admissible. Retry in the original key order.
                for table in vacancies {
                    if let Some(waiting) = self.blocked.remove(&table) {
                        let before = self.visible.len();
                        for row in waiting {
                            self.add(row.key, row.values)?;
                        }
                        substituted |= self.visible.len() > before;
                    }
                }
            }

            // The surviving rows now satisfy every constraint. Adding more
            // rows cannot make them orphans, so their UNIQUE losers are final.
            for row in std::mem::take(&mut self.blocked).into_values().flatten() {
                self.conflict(&row.key, &row.values, row.reason);
            }
            if !substituted || self.visible.len() == stable {
                for (key, values) in removed {
                    self.conflict(&key, &values, "Missing referenced row".into());
                }
                return Ok(());
            }

            // A promoted parent may also restore a previously removed child
            // or a whole cycle. Each inner pass retires at least one candidate.
            // Another outer pass requires a strictly larger stable subset.
            stable = self.visible.len();
            for (key, values) in removed {
                self.add(key, values)?;
            }
        }
    }
}

type ForeignKeyParts = BTreeMap<(String, i64), Vec<(String, Option<String>)>>;

fn orphans(db: &Engine, layout: &Layout, blocked: &Blocked) -> Result<BTreeSet<Key>> {
    let mut uncertain = BTreeSet::new();
    let mut invalid = BTreeSet::new();
    let mut scan = db.conn.prepare("PRAGMA foreign_key_check")?;
    let failed = scan
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(3)?)))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    for (index, table) in layout.tables.iter().enumerate() {
        if !failed.iter().any(|(name, _)| *name == table.name) {
            continue;
        }
        let mut refs = ForeignKeyParts::new();
        let mut stmt = db.conn.prepare(
            "SELECT \"table\",id,\"from\",\"to\" FROM pragma_foreign_key_list(?) ORDER BY id,seq",
        )?;
        let mut cursor = stmt.query([&table.name])?;
        while let Some(r) = cursor.next()? {
            let id: i64 = r.get(1)?;
            if failed.contains(&(table.name.clone(), id)) {
                refs.entry((r.get(0)?, id))
                    .or_default()
                    .push((r.get(2)?, r.get(3)?));
            }
        }
        for ((parent, _), pairs) in refs {
            let (parent_index, target) = layout
                .tables
                .iter()
                .enumerate()
                .find(|(_, t)| t.name.eq_ignore_ascii_case(&parent))
                .ok_or_else(|| Error::Schema(format!("Unknown referenced table {parent}")))?;
            let sql = orphan_query(table, target, &pairs)?;
            let mut stmt = db.conn.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let output = if blocked.contains_key(&parent_index) {
                    &mut uncertain
                } else {
                    &mut invalid
                };
                output.insert(Key {
                    table: index,
                    values: read_row(row, table.key_indices().len())?,
                });
            }
        }
    }
    // First remove rows with a missing parent in a table that cannot
    // gain any new rows this round. Otherwise a child could be suppressed
    // just before its missing parent displaces a different orphan.
    if !invalid.is_empty() {
        return Ok(invalid);
    }
    // When blockers also depend on a waiting parent, free one slot at a
    // time. Prefer retaining the earliest key. A newly admitted parent can
    // satisfy another dependency, including a self-referential cycle.
    if let Some(key) = uncertain
        .iter()
        .rev()
        .find(|key| blocked.contains_key(&key.table))
    {
        return Ok(BTreeSet::from([key.clone()]));
    }
    Ok(uncertain)
}

fn orphan_query(
    table: &Table,
    parent: &Table,
    pairs: &[(String, Option<String>)],
) -> Result<String> {
    let ids = table
        .key_indices()
        .into_iter()
        .map(|i| format!("c.{}", ident(&table.columns[i].name)))
        .collect::<Vec<_>>()
        .join(",");
    let keys = parent.key_indices();
    let mut present = Vec::new();
    let mut matches = Vec::new();
    for (i, (from, to)) in pairs.iter().enumerate() {
        let name = match to {
            Some(s) => s.as_str(),
            None => &parent.columns[*keys.get(i).ok_or(Error::InvalidChange)?].name,
        };
        present.push(format!("c.{} IS NOT NULL", ident(from)));
        // Unary + strips child affinity. FK comparisons use the parent's
        // affinity and collation, just like SQLite's own foreign_key_check.
        matches.push(format!("p.{} = +c.{}", ident(name), ident(from)));
    }
    Ok(format!(
        "SELECT {ids} FROM {} AS c WHERE {} AND NOT EXISTS (SELECT 1 FROM {} AS p WHERE {})",
        ident(&table.name),
        present.join(" AND "),
        ident(&parent.name),
        matches.join(" AND ")
    ))
}

#[cfg(test)]
mod tests;
