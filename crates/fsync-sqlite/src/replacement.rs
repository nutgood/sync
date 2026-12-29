//! Trace each row's path through the local transaction. The two snapshots
//! alone can't distinguish an UPDATE from REPLACE, a key swap or reuse of
//! a rowid. Temporary SQL tables roll back with the originating statement
//! and receive the effects of triggers and foreign key actions too.
//!
//! SQLite runs foreign key actions after it changes a parent row but before
//! the AFTER triggers of that change. A cascade can therefore refill a key
//! before this journal hears that the previous row has left it.
use crate::{
    Error, Result,
    model::{Atom, Key},
    schema::{Layout, ident},
};
use rusqlite::{Connection, limits::Limit};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const PREFIX: &str = "_fsync_keys_";

/// Disposable, transaction-local hooks. Their destination tables have no
/// affinities, so storage classes and key order survive intact.
pub(crate) struct Journal(Vec<Log>);

struct Log {
    table: usize,
    name: String,
    /// Columns of the key, in key order.
    keys: Vec<usize>,
    /// A trigger of the application may write before an update takes place.
    triggers: bool,
}

const INSERTED: i64 = 1;
const DELETED: i64 = 2;
// The old and the new key of an update. Always adjacent.
const LEFT: i64 = 3;
const ARRIVED: i64 = 4;
const LEAVING: i64 = 5;

#[derive(Default)]
pub(crate) struct Trace {
    pub touched: BTreeSet<Key>,
    // Destination -> original key. None denotes a fresh INSERT.
    paths: BTreeMap<Key, Option<Key>>,
}
impl Trace {
    pub fn origin<'a>(&'a self, to: &'a Key) -> Option<&'a Key> {
        self.paths.get(to).map_or(Some(to), Option::as_ref)
    }
    fn update(&mut self, from: Key, to: Key) {
        if from != to {
            let origin = self.paths.remove(&from).unwrap_or(Some(from));
            self.paths.insert(to, origin);
        }
    }

    /// Follow each row to the key it occupies in the end. The last arrival
    /// at a key decides who that is. A deletion needs no action: the key is
    /// either vacant from then on or has a later arrival. Its log entry can
    /// come after that arrival and must not erase it.
    fn follow(&mut self, log: Vec<(i64, Key)>, triggers: bool) -> Result<()> {
        // Triggers nest. Each finished update belongs to the innermost
        // announcement of the same key. SQLite can skip an announced update,
        // for example with OR IGNORE, so others may remain unmatched.
        let mut open = Vec::new();
        let mut ends = BTreeMap::new();
        for (i, (op, key)) in log.iter().enumerate() {
            match *op {
                LEAVING => open.push(i),
                LEFT => {
                    if let Some(n) = open.iter().rposition(|&start| log[start].1 == *key) {
                        ends.insert(open[n], i);
                        open.truncate(n);
                    }
                }
                _ => {}
            }
        }
        let mut done = BTreeSet::new();
        // Updates to apply once the entry at this index has been followed.
        let mut waiting = BTreeMap::<usize, Vec<usize>>::new();
        for (i, (op, key)) in log.iter().enumerate() {
            match *op {
                INSERTED => {
                    self.paths.insert(key.clone(), None);
                }
                LEAVING => {
                    let Some(&end) = ends.get(&i) else { continue };
                    let to = destination(&log, end)?;
                    // Anything nested in here normally follows the update,
                    // as part of its foreign key actions. The exception is
                    // a BEFORE trigger which makes room at the new key.
                    done.insert(end);
                    match vacated(&log[i + 1..end], key, to).filter(|_| triggers) {
                        Some(n) => waiting.entry(i + 1 + n).or_default().push(end),
                        None => self.update(key.clone(), to.clone()),
                    }
                }
                LEFT if !done.contains(&i) => {
                    self.update(key.clone(), destination(&log, i)?.clone());
                }
                LEFT | ARRIVED | DELETED => {}
                _ => return Err(Error::InvalidChange),
            }
            // The innermost update was announced last and happens first.
            for end in waiting.remove(&i).into_iter().flatten().rev() {
                self.update(log[end].1.clone(), destination(&log, end)?.clone());
            }
        }
        Ok(())
    }
}

fn destination(log: &[(i64, Key)], left: usize) -> Result<&Key> {
    match log.get(left + 1) {
        Some((ARRIVED, to)) => Ok(to),
        _ => Err(Error::InvalidChange),
    }
}

/// Where another row moved out of `to` while `from` was still occupied.
/// If the cascade of that very move refills `to`, the log looks the same as
/// when `from` moved first, which is what this then assumes.
fn vacated(nested: &[(i64, Key)], from: &Key, to: &Key) -> Option<usize> {
    let first = nested.iter().position(|(op, key)| match *op {
        INSERTED | ARRIVED => key == from || key == to,
        LEFT => key == to,
        _ => false,
    })?;
    (nested[first].0 == LEFT).then_some(first)
}

pub(crate) fn is_hook(table: &str, trigger: Option<&str>) -> bool {
    table.starts_with(PREFIX)
        && trigger.is_some_and(|s| {
            matches!(
                s.strip_prefix(table),
                Some("_insert" | "_update" | "_delete" | "_before")
            )
        })
}

impl Journal {
    pub fn begin(db: &Connection, layout: &Layout) -> Result<Self> {
        debug_assert!(!db.is_autocommit());
        let nonce = crate::new_id()?;
        let mut logs = Vec::new();
        for (index, table) in layout.tables.iter().enumerate() {
            let name = format!("{PREFIX}{nonce:x}_{index}");
            let keys = table.key_indices();
            // Allow the private operation tag even for a 512-column key.
            if keys.len() == 512 {
                db.set_limit(Limit::SQLITE_LIMIT_COLUMN, 513)?;
            }
            let columns = (0..keys.len())
                .map(|i| format!("k{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let values = |side: &str| {
                keys.iter()
                    .map(|&i| format!("{side}.{}", ident(&table.columns[i].name)))
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let old = values("OLD");
            let new = values("NEW");
            // SQLite only reports REPLACE's implicit DELETE to triggers
            // with recursion on. The INSERT still starts a new row when
            // recursion is off, including in a schema with a touch trigger.
            db.execute_batch(&format!(
                "CREATE TEMP TABLE {name}(op,{columns});
                 CREATE TEMP TRIGGER {name}_insert AFTER INSERT ON main.{table}
                 BEGIN INSERT INTO {name} VALUES({INSERTED},{new}); END;
                 CREATE TEMP TRIGGER {name}_delete AFTER DELETE ON main.{table}
                 BEGIN INSERT INTO {name} VALUES({DELETED},{old}); END;
                 CREATE TEMP TRIGGER {name}_update AFTER UPDATE ON main.{table}
                 BEGIN INSERT INTO {name} VALUES({LEFT},{old}),({ARRIVED},{new}); END;",
                table = ident(&table.name)
            ))?;
            let mut triggers = false;
            if layout.cascading.contains(&index) {
                db.execute_batch(&format!(
                    "CREATE TEMP TRIGGER {name}_before BEFORE UPDATE ON main.{table}
                     BEGIN INSERT INTO {name} VALUES({LEAVING},{old}); END;",
                    table = ident(&table.name)
                ))?;
                triggers = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                     WHERE type='trigger' AND tbl_name=? COLLATE NOCASE)",
                    [&table.name],
                    |r| r.get(0),
                )?;
            }
            logs.push(Log {
                table: index,
                name,
                keys,
                triggers,
            });
        }
        Ok(Self(logs))
    }
    pub fn finish(self, db: &Connection, layout: &Layout) -> Result<Trace> {
        let mut trace = Trace::default();
        for Log {
            table,
            name,
            keys,
            triggers,
        } in self.0
        {
            let columns = &layout.tables[table];
            let mut log = Vec::new();
            {
                let mut stmt = db.prepare(&format!("SELECT * FROM temp.{name} ORDER BY rowid"))?;
                let mut cursor = stmt.query([])?;
                while let Some(row) = cursor.next()? {
                    let values = keys
                        .iter()
                        .enumerate()
                        .map(|(i, &k)| Ok(columns.canonical(k, Atom::read(row.get_ref(i + 1)?)?)))
                        .collect::<Result<Vec<_>>>()?;
                    let key = Key { table, values };
                    trace.touched.insert(key.clone());
                    log.push((row.get(0)?, key));
                }
            }
            trace.follow(log, triggers)?;
            // Dropping the log doesn't drop triggers attached to main.
            db.execute_batch(&format!(
                "DROP TRIGGER temp.{name}_insert; DROP TRIGGER temp.{name}_delete;
                 DROP TRIGGER temp.{name}_update; DROP TRIGGER IF EXISTS temp.{name}_before;
                 DROP TABLE temp.{name}"
            ))?;
        }
        Ok(trace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Schema, sql::Engine};

    /// Every inserted row has a unique tag that no statement changes. The
    /// journal must agree with it on which rows were moved or replaced.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn random_transactions_follow_each_physical_row() {
        let slots = "CREATE TABLE a(k INTEGER PRIMARY KEY, tag INT DEFAULT (fsync_id()));
             CREATE TABLE b(id INTEGER PRIMARY KEY, k INT REFERENCES a
                 ON UPDATE CASCADE ON DELETE CASCADE);";
        // Rows that `room` moves away are not refilled. See `vacated`.
        let refill = "CREATE TRIGGER moved AFTER UPDATE OF k ON b WHEN NEW.k<10
                 BEGIN INSERT OR IGNORE INTO a(k) VALUES(OLD.k); END;
             CREATE TRIGGER removed AFTER DELETE ON b
                 BEGIN INSERT OR IGNORE INTO a(k) VALUES(OLD.k); END;";
        let room = "CREATE TRIGGER room BEFORE UPDATE OF k ON a WHEN OLD.k<>NEW.k
                 BEGIN UPDATE a SET k=k+10 WHERE k=NEW.k; END;";
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut pick = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let (mut moved, mut replaced) = (0, 0);
        for round in 0..1200 {
            let extra = [
                String::new(),
                refill.into(),
                room.into(),
                format!("{refill}{room}"),
            ];
            let ddl = format!("{slots}{}", extra[round % 4]);
            let layout = Layout::compile(&Schema::new(ddl)).unwrap();
            let db = Engine::new(&layout.schema.ddl).unwrap();
            // The two write paths differ in this setting. Only the full one
            // runs triggers of the application.
            let recursive = round % 4 == 0 && pick(2) == 0;
            db.conn
                .pragma_update(None, "recursive_triggers", recursive)
                .unwrap();
            db.batch(
                "INSERT INTO a(k) VALUES(0),(1),(2),(3); INSERT INTO b VALUES(1,0),(2,1),(3,1)",
            )
            .unwrap();
            let tags = |db: &Engine| {
                db.read_all(&layout)
                    .unwrap()
                    .into_iter()
                    .filter(|(key, _)| key.table == 0)
                    .map(|(key, row)| (key, row[1].clone()))
                    .collect::<BTreeMap<_, _>>()
            };
            let before = tags(&db);
            let tx = db.conn.unchecked_transaction().unwrap();
            let journal = Journal::begin(&tx, &layout).unwrap();
            let mut script = Vec::new();
            for _ in 0..1 + pick(5) {
                let conflict = ["ABORT", "IGNORE", "REPLACE", "FAIL"][pick(4) as usize];
                let (from, to) = (pick(5), pick(5));
                let sql = match pick(6) {
                    0 => format!("DELETE FROM a WHERE k={from}"),
                    1 => format!("INSERT OR {conflict} INTO a(k) VALUES({to})"),
                    2 => format!("UPDATE OR {conflict} a SET k=k+1 WHERE k>={from}"),
                    _ => format!("UPDATE OR {conflict} a SET k={to} WHERE k={from}"),
                };
                // Constraint failures are part of the exercise.
                let ok = db.one(&sql, [], false).is_ok();
                script.push((sql, ok));
            }
            let trace = journal.finish(&tx, &layout).unwrap();
            for (key, tag) in tags(&db) {
                let actual = trace.origin(&key).filter(|k| before.contains_key(*k));
                let expected = before.iter().find(|(_, t)| **t == tag).map(|(k, _)| k);
                assert_eq!(actual, expected, "round {round}: {key:?} after {script:?}");
                moved += usize::from(expected.is_some_and(|k| *k != key));
                replaced += usize::from(expected.is_none() && before.contains_key(&key));
            }
        }
        assert!(moved > 100 && replaced > 100, "{moved} {replaced}");
    }
}
