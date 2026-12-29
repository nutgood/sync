//! Trace each row's path through the local transaction. The two snapshots
//! alone can't distinguish an UPDATE from REPLACE, a key swap or reuse of
//! a rowid. Temporary SQL tables roll back with the originating statement
//! and receive the effects of triggers and foreign key actions too.
//!
//! SQLite runs foreign key actions after it changes a parent row but before
//! the AFTER triggers of that change. A cascade can therefore refill a key
//! before this journal hears that the previous row has left it. In turn, a
//! BEFORE trigger or the removal of a row by REPLACE can do the same just
//! before the change. Only the presence of the moving row tells them apart.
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
}

const INSERTED: i64 = 1;
const DELETED: i64 = 2;
// The old and the new key of an update. Always adjacent.
const LEFT: i64 = 3;
const ARRIVED: i64 = 4;
const LEAVING: i64 = 5;
/// The new key of the update just announced. Always follows [LEAVING].
const TOWARD: i64 = 6;
/// The same after that update has finished.
const REACHED: i64 = 7;
/// The row of an announced update still has this old key, while the entry
/// that comes next affects its new key.
const PRESENT: i64 = 8;
/// An update that left its key alone. Never written by a trigger.
const STILL: i64 = 9;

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
    fn follow(&mut self, mut log: Vec<(i64, Key)>) -> Result<()> {
        // Triggers nest. Each finished update belongs to the innermost
        // announcement of the same key. SQLite can skip an announced update,
        // for example with OR IGNORE, so others may remain unmatched.
        let mut open = Vec::new();
        let mut ends = BTreeMap::new();
        for i in 0..log.len() {
            match log[i].0 {
                LEAVING => open.push(i),
                LEFT => {
                    // For example, a cascade that updates another column of
                    // a self-referencing table says nothing about its key.
                    let moved = destination(&log, i)? != &log[i].1;
                    if let Some(n) = open.iter().rposition(|&start| log[start].1 == log[i].1) {
                        if moved {
                            ends.insert(open[n], i);
                        }
                        open.truncate(n);
                    }
                    if !moved {
                        log[i].0 = STILL;
                        log[i + 1].0 = STILL;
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
                    done.insert(end);
                    match earlier(&log, &ends, i, end)? {
                        Some(n) => waiting.entry(n).or_default().push(end),
                        None => self.update(key.clone(), destination(&log, end)?.clone()),
                    }
                }
                LEFT if !done.contains(&i) => {
                    self.update(key.clone(), destination(&log, i)?.clone());
                }
                LEFT | ARRIVED | DELETED | TOWARD | REACHED | PRESENT | STILL => {}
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

/// The last nested entry about the new key which precedes the update itself.
/// Anything after that follows it, as part of its foreign key actions.
fn earlier(
    log: &[(i64, Key)],
    ends: &BTreeMap<usize, usize>,
    start: usize,
    end: usize,
) -> Result<Option<usize>> {
    let (from, to) = (&log[start].1, destination(log, end)?);
    let mut present = false;
    let mut last = None;
    for (i, (op, key)) in log.iter().enumerate().take(end).skip(start + 1) {
        match *op {
            PRESENT => {
                present |= key == from;
                continue;
            }
            // From here on, a different row is present at the old key.
            INSERTED if key == from => break,
            LEAVING => {
                if let Some(&end) = ends.get(&i)
                    && destination(log, end)? == from
                {
                    break;
                }
            }
            INSERTED | DELETED | LEFT | ARRIVED if key == to => {
                if !present {
                    break;
                }
                // Never separate the two halves of an update.
                last = Some(i + usize::from(*op == LEFT));
            }
            _ => {}
        }
        present &= *op == LEFT;
    }
    Ok(last)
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
        let triggers: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get(0),
        )?;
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
            let column = |i: usize| ident(&table.columns[keys[i]].name);
            let values = |side: &str| {
                (0..keys.len())
                    .map(|i| format!("{side}.{}", column(i)))
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let old = values("OLD");
            let new = values("NEW");
            let table = ident(&table.name);
            let same = |left: &str, right: &str| {
                (0..keys.len())
                    .map(|i| format!("{left}.k{i} IS +{right}.{}", column(i)))
                    .collect::<Vec<_>>()
                    .join(" AND ")
            };
            // Without a trigger of the application, nothing can write to a
            // key between the announcement and the update.
            let announced = triggers && layout.cascading.contains(&index);
            let present = |side: &str| {
                if !announced {
                    return String::new();
                }
                // Search with the collation of the table, then compare exactly.
                let here = (0..keys.len())
                    .map(|i| format!("t.{} IS f.k{i}", column(i)))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let from = (0..keys.len())
                    .map(|i| format!("f.k{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(
                    "INSERT INTO {name} SELECT {PRESENT},{from}
                     FROM {name} AS n INDEXED BY {name}_open
                     CROSS JOIN {name} AS f ON f.rowid=n.rowid-1
                     WHERE n.op={TOWARD} AND ({})
                     AND EXISTS(SELECT 1 FROM main.{table} AS t WHERE ({here}) AND ({}));",
                    same("n", side),
                    same("f", "t")
                )
            };
            // SQLite only reports REPLACE's implicit DELETE to triggers
            // with recursion on. The INSERT still starts a new row when
            // recursion is off, including in a schema with a touch trigger.
            db.execute_batch(&format!("CREATE TEMP TABLE {name}(op,{columns})"))?;
            let mut finished = String::new();
            if announced {
                // Updates that finish leave this index. Those that SQLite
                // skipped stay in it, so cover enough of the key to tell
                // them apart. Unary + keeps the affinity of the table away.
                let prefix = (0..keys.len().min(16))
                    .map(|i| format!("k{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                db.execute_batch(&format!(
                    "CREATE INDEX temp.{name}_open ON {name}({prefix}) WHERE op={TOWARD}"
                ))?;
                finished = format!(
                    "UPDATE {name} SET op={REACHED} WHERE rowid=(
                         SELECT n.rowid FROM {name} AS n INDEXED BY {name}_open
                         CROSS JOIN {name} AS f ON f.rowid=n.rowid-1
                         WHERE n.op={TOWARD} AND ({}) AND ({})
                         ORDER BY n.rowid DESC LIMIT 1);",
                    same("n", "NEW"),
                    same("f", "OLD")
                );
            }
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER {name}_insert AFTER INSERT ON main.{table}
                 BEGIN {} INSERT INTO {name} VALUES({INSERTED},{new}); END;
                 CREATE TEMP TRIGGER {name}_delete AFTER DELETE ON main.{table}
                 BEGIN {} INSERT INTO {name} VALUES({DELETED},{old}); END;
                 CREATE TEMP TRIGGER {name}_update AFTER UPDATE ON main.{table}
                 BEGIN {finished} {} {}
                 INSERT INTO {name} VALUES({LEFT},{old}),({ARRIVED},{new}); END;",
                present("NEW"),
                present("OLD"),
                present("OLD"),
                present("NEW"),
            ))?;
            if layout.cascading.contains(&index) {
                let toward = if announced {
                    format!(",({TOWARD},{new})")
                } else {
                    String::new()
                };
                db.execute_batch(&format!(
                    "CREATE TEMP TRIGGER {name}_before BEFORE UPDATE ON main.{table}
                     BEGIN INSERT INTO {name} VALUES({LEAVING},{old}){toward}; END;"
                ))?;
            }
            logs.push(Log {
                table: index,
                name,
                keys,
            });
        }
        Ok(Self(logs))
    }
    pub fn finish(self, db: &Connection, layout: &Layout) -> Result<Trace> {
        let mut trace = Trace::default();
        for Log { table, name, keys } in self.0 {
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
            trace.follow(log)?;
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
        let keys = [
            ("INTEGER PRIMARY KEY", ""),
            ("REAL PRIMARY KEY NOT NULL", ""),
            ("PRIMARY KEY", "WITHOUT ROWID"),
        ];
        let moved_child = "AFTER UPDATE OF k ON b WHEN OLD.k<>NEW.k AND NEW.k<10";
        let moving = "BEFORE UPDATE OF k ON a WHEN OLD.k<>NEW.k";
        // SQLite leaves it undefined what happens to a row that is removed
        // or moved by its own BEFORE trigger. None of these does that.
        let actions = [
            // A cascade refills the key that its parent leaves.
            (moved_child, "INSERT OR IGNORE INTO a(k) VALUES(OLD.k)"),
            (
                "AFTER DELETE ON b",
                "INSERT OR IGNORE INTO a(k) VALUES(OLD.k)",
            ),
            (
                moved_child,
                "UPDATE a SET k=OLD.k WHERE k=OLD.k+1 AND k<>NEW.k",
            ),
            // It moves or replaces a row before its update has returned.
            (moved_child, "UPDATE a SET k=k+20 WHERE k=NEW.k"),
            (
                moved_child,
                "DELETE FROM a WHERE k=NEW.k; INSERT OR IGNORE INTO a(k) VALUES(NEW.k)",
            ),
            (
                "AFTER DELETE ON b",
                "INSERT OR IGNORE INTO a(k) VALUES(OLD.k); UPDATE a SET k=k+30 WHERE k=OLD.k",
            ),
            // Others change the new key before the update.
            (moving, "UPDATE a SET k=k+10 WHERE k=NEW.k"),
            (moving, "DELETE FROM a WHERE k=NEW.k"),
            (moving, "INSERT OR IGNORE INTO a(k) VALUES(NEW.k)"),
            (
                moving,
                "DELETE FROM a WHERE k=NEW.k; INSERT OR IGNORE INTO a(k) VALUES(NEW.k)",
            ),
            (moving, "UPDATE a SET up=NULL WHERE k IN (OLD.k,NEW.k)"),
            (
                "AFTER UPDATE OF k ON a WHEN OLD.k<>NEW.k",
                "UPDATE a SET k=OLD.k WHERE k=NEW.k+1",
            ),
            ("AFTER UPDATE ON a", "SELECT 1"),
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut pick = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let (mut moved, mut replaced) = (0, 0);
        for round in 0..2400 {
            let (key, options) = keys[round % keys.len()];
            let mut ddl = format!(
                "CREATE TABLE a(k {key}, tag INT DEFAULT (fsync_id()),
                     up INT REFERENCES a ON UPDATE CASCADE ON DELETE SET NULL) {options};
                 CREATE TABLE b(id INTEGER PRIMARY KEY, k INT REFERENCES a
                     ON UPDATE CASCADE ON DELETE CASCADE);"
            );
            for (i, (event, action)) in actions.iter().enumerate() {
                if pick(4) == 0 {
                    ddl.push_str(&format!("CREATE TRIGGER t{i} {event} BEGIN {action}; END;"));
                }
            }
            let layout = Layout::compile(&Schema::new(ddl)).unwrap();
            let db = Engine::new(&layout.schema.ddl).unwrap();
            // The two write paths differ in this setting. Only the full one
            // runs triggers of the application.
            let recursive = !layout.schema.ddl.contains("TRIGGER") && pick(2) == 0;
            db.conn
                .pragma_update(None, "recursive_triggers", recursive)
                .unwrap();
            db.batch(
                "INSERT INTO a(k,up) VALUES(0,NULL),(1,0),(2,2),(3,2);
                 INSERT INTO b VALUES(1,0),(2,1),(3,1)",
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
                let conflict = match pick(4) {
                    0 => "ABORT",
                    1 => "IGNORE",
                    2 => "REPLACE",
                    _ => "FAIL",
                };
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
                assert_eq!(
                    actual, expected,
                    "round {round}: {key:?} after {script:?} with {}",
                    layout.schema.ddl
                );
                moved += usize::from(expected.is_some_and(|k| *k != key));
                replaced += usize::from(expected.is_none() && before.contains_key(&key));
            }
        }
        assert!(moved > 100 && replaced > 100, "{moved} {replaced}");
    }

    /// Looking up announced updates must not grow with the number of rows.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn large_shifts_of_referenced_keys_stay_within_the_statement_budget() {
        for key in [
            "k INTEGER PRIMARY KEY, g INTEGER",
            "g INTEGER, k INTEGER, PRIMARY KEY(g,k)",
        ] {
            let reference = if key.starts_with('g') { "g,k" } else { "k" };
            let layout = Layout::compile(&Schema::new(format!(
                "CREATE TABLE a({key});
                 CREATE TABLE b(id INTEGER PRIMARY KEY, g INTEGER, k INTEGER,
                     FOREIGN KEY({reference}) REFERENCES a ON UPDATE CASCADE);
                 CREATE INDEX i ON b(g,k);
                 CREATE INDEX j ON b(k);
                 CREATE TRIGGER room BEFORE UPDATE OF k ON a WHEN NEW.k<>OLD.k
                     BEGIN UPDATE a SET k=-k WHERE k=NEW.k AND g=NEW.g; END;"
            )))
            .unwrap();
            let db = Engine::new(&layout.schema.ddl).unwrap();
            db.batch(
                "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<6000)
                 INSERT INTO a(g,k) SELECT 1,n FROM r;
                 INSERT INTO b SELECT k,g,k FROM a;",
            )
            .unwrap();
            let tx = db.conn.unchecked_transaction().unwrap();
            let journal = Journal::begin(&tx, &layout).unwrap();
            for sql in [
                "UPDATE a SET k=k+10000",
                "UPDATE OR IGNORE a SET k=10001",
                "UPDATE a SET k=k-10000 WHERE k>0",
            ] {
                db.one(sql, [], false).unwrap();
            }
            journal.finish(&tx, &layout).unwrap();
        }
    }
}
