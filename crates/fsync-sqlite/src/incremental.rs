//! Avoid decoding the whole database to change one record. Use a disposable
//! SQLite copy with local temporary triggers that report typed primary keys.
//! The SQL callback runs once. Swapping the connection after durable enqueue
//! leaves cancellation and failures with the complete previous projection.
//! For a complex schema or a large mutation, take the full validation path.
use crate::replacement::{Journal, Trace};
use crate::{
    Database, Error, Result, Transaction,
    model::{Atom, Key, Rows},
    schema::{Layout, ident},
    sql::Engine,
};
use rusqlite::params_from_iter;
use std::collections::BTreeSet;

const MIN_ROWS: usize = 128;
const MAX_KEYS: usize = 1024;
const MAX_BYTES: usize = 1024 * 1024;

fn too_large(trace: &Trace) -> bool {
    trace.touched.len() > MAX_KEYS
        || trace
            .touched
            .iter()
            .flat_map(|k| &k.values)
            .map(|v| match v {
                Atom::Text(s) => s.len(),
                Atom::Blob(b) => b.len(),
                _ => 8,
            })
            .sum::<usize>()
            > MAX_BYTES
}

fn fork(source: &mut Engine) -> Result<Engine> {
    let image = source.conn.serialize("main")?;
    let mut db = Engine::new("")?;
    db.conn
        .deserialize_read_exact("main", &*image, image.len(), false)?;
    db.restrict_growth()?;
    Ok(db)
}

fn run<T>(
    layout: &Layout,
    db: &Engine,
    job: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<(T, Trace)> {
    // can_track excludes user triggers. Include implicit removals from
    // REPLACE on other UNIQUE columns in the subset we re-read. This makes
    // SQLite lock the updated table during each removal, so can_track also
    // excludes foreign key actions that could write to that table again.
    db.conn.pragma_update(None, "recursive_triggers", true)?;
    let tx = db.conn.unchecked_transaction()?;
    let journal = Journal::begin(&tx, layout)?;
    let value = job(&Transaction { db })?;
    if tx.is_autocommit() {
        return Err(Error::Constraint("Transaction was rolled back".into()));
    }
    db.validate_foreign_keys()?;
    let trace = journal.finish(&tx, layout)?;
    tx.commit()?;
    db.conn.pragma_update(None, "recursive_triggers", false)?;
    Ok((value, trace))
}

/// Also tell whether the working copy differs from what a replay stores.
fn read_keys(layout: &Layout, db: &Engine, keys: &BTreeSet<Key>) -> Result<(Rows, bool)> {
    let mut result = Rows::new();
    let mut altered = false;
    for key in keys {
        let t = layout.tables.get(key.table).ok_or(Error::InvalidChange)?;
        let sql = format!(
            "SELECT {} FROM {} WHERE {}",
            t.names(),
            ident(&t.name),
            t.predicate()
        );
        let mut stmt = db.conn.prepare_cached(&sql)?;
        let mut cursor = stmt.query(params_from_iter(&key.values))?;
        if let Some(row) = cursor.next()? {
            let (atoms, changed) = t.read(row)?;
            altered |= changed;
            result.insert(t.key(key.table, &atoms)?, atoms);
            if cursor.next()?.is_some() {
                return Err(Error::InvalidChange);
            }
        }
    }
    Ok((result, altered))
}

impl Database {
    pub(crate) fn can_track(&self) -> Result<bool> {
        if self.view.visible.len() < MIN_ROWS
            || !self.view.conflicts.is_empty()
            || self.layout.cyclic
            || self.layout.tables.len() > 16
            || self
                .layout
                .tables
                .iter()
                .any(|t| t.implicit || t.autoincrement || t.key_indices().len() > 64)
        {
            return Ok(false);
        }
        // A user-defined trigger can stop later triggers with RAISE(IGNORE).
        // Never depend on trigger ordering in a schema containing one.
        Ok(self.view.db.conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get(0),
        )?)
    }

    pub(crate) async fn tracked<T>(
        &mut self,
        job: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let author = self.log.device_id()?;
        let db = fork(&mut self.view.db)?;
        let (value, capture) = run(&self.layout, &db, job)?;
        if too_large(&capture) {
            let rows = db.read_all(&self.layout)?;
            if let Some(delta) =
                self.model
                    .diff_traced(&self.layout, author, &self.view.visible, &rows, &capture)?
            {
                self.commit(delta).await?;
            }
            return Ok(value);
        }
        let mut before = Rows::new();
        let (after, altered) = read_keys(&self.layout, &db, &capture.touched)?;
        for key in capture.touched.iter().chain(after.keys()) {
            if let Some(row) = self.view.visible.get(key) {
                before.insert(key.clone(), row.clone());
            }
        }
        let Some(delta) =
            self.model
                .diff_traced(&self.layout, author, &before, &after, &capture)?
        else {
            return Ok(value);
        };
        if self.needs_publication() {
            return Err(Error::NewMembers);
        }
        let mut delta = delta;
        delta.basis = Some(crate::basis::Basis::capture(self));
        let bytes = delta.encode()?;
        let patch = self.model.prepare_local(&self.layout, author, &bytes)?;
        if altered || !patch.matches(&after) {
            // In particular, sets and negative zeros need normalization.
            self.commit(delta).await?;
            return Ok(value);
        }
        self.enqueue(&bytes).await?;
        patch.install(&mut self.model);
        self.model.release_retired(None, 0);
        for key in before.keys() {
            self.view.visible.remove(key);
        }
        self.view.visible.extend(after);
        self.view.db = db;
        self.generation = self.current;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Merge, Schema, Value, model::Model};
    use fsync_client::DeviceId;
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn touched_keys_match_full_replay_for_cascades_replace_and_composite_updates() {
        let schema=Schema::new("CREATE TABLE places(id INTEGER PRIMARY KEY,label TEXT UNIQUE,visits INT);
            CREATE TABLE events(place INT REFERENCES places ON DELETE CASCADE ON UPDATE CASCADE, note TEXT COLLATE NOCASE,PRIMARY KEY(place,note)) WITHOUT ROWID;
            CREATE TABLE tags(t TEXT PRIMARY KEY, valueset TEXT);").column("tags","valueset",Merge::Set);
        let layout = Layout::compile(&schema).unwrap();
        let mut original = Engine::new(&schema.ddl).unwrap();
        original
            .batch(
                "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<180)
            INSERT INTO places SELECT n,'stop-'||n,0 FROM r;
            INSERT INTO events SELECT id,'bird' FROM places;
            INSERT INTO tags VALUES('one','[]');",
            )
            .unwrap();
        let start = original.read_all(&layout).unwrap();
        let mut model = Model::default();
        let actor = DeviceId([2; 16]);
        let delta = model
            .diff(&layout, actor, &Rows::new(), &start)
            .unwrap()
            .unwrap();
        model
            .apply(&layout, actor, &delta.encode().unwrap())
            .unwrap();
        for sql in [
            "UPDATE places SET visits=visits+1 WHERE id=17",
            "UPDATE places SET id=500 WHERE id=39",
            "UPDATE events SET note='BIRD' WHERE place=20",
            "INSERT OR REPLACE INTO places VALUES(999,'stop-32',7)",
            "DELETE FROM places WHERE id=23; INSERT INTO places VALUES(23,'different',8)",
            "DELETE FROM places WHERE id=3",
            "INSERT INTO events VALUES(4,'crane'); DELETE FROM events WHERE place=4 AND note='crane'",
            "UPDATE tags SET valueset='[\"z\",\"a\"]'",
        ] {
            let db = fork(&mut original).unwrap();
            let (_, keys) = run(&layout, &db, |tx| tx.batch(sql)).unwrap();
            assert!(!too_large(&keys));
            assert!(!keys.touched.is_empty());
            let mut rows = start.clone();
            for k in &keys.touched {
                rows.remove(k);
            }
            let (changes, altered) = read_keys(&layout, &db, &keys.touched).unwrap();
            assert!(!altered);
            rows.extend(changes.clone());
            assert_eq!(rows, db.read_all(&layout).unwrap());
            if sql.starts_with("DELETE FROM places WHERE id=23") {
                assert_eq!(keys.touched.len(), 2);
            }
            if let Some(delta) = model
                .diff_traced(&layout, actor, &start, &rows, &keys)
                .unwrap()
            {
                let patch = model
                    .prepare_local(&layout, actor, &delta.encode().unwrap())
                    .unwrap();
                assert_eq!(patch.matches(&changes), !sql.starts_with("UPDATE tags"));
            }
            assert_eq!(
                db.one("SELECT count(*) FROM sqlite_temp_schema", [], true)
                    .unwrap()
                    .rows[0][0],
                Value::Integer(0)
            );
            assert_eq!(original.read_all(&layout).unwrap(), start);
        }
        let db = fork(&mut original).unwrap();
        let (_,capture)=run(&layout,&db,|tx|tx.batch("WITH RECURSIVE r(n) AS (VALUES(2000) UNION ALL SELECT n+1 FROM r WHERE n<3200) INSERT INTO places SELECT n,'v-'||n,0 FROM r")).unwrap();
        assert!(too_large(&capture));
        assert_eq!(db.read_all(&layout).unwrap().len(), start.len() + 1201);
    }
}
