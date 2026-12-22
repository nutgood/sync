//! Trace each row's path through the local transaction. The two snapshots
//! alone can't distinguish an UPDATE from REPLACE, a key swap or reuse of
//! a rowid. Temporary SQL tables roll back with the originating statement
//! and receive the effects of triggers and foreign key actions too.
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
pub(crate) struct Journal(Vec<(usize, String, usize)>);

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
}

pub(crate) fn is_hook(table: &str, trigger: Option<&str>) -> bool {
    table.starts_with(PREFIX)
        && trigger.is_some_and(|s| {
            matches!(
                s.strip_prefix(table),
                Some("_insert" | "_update" | "_delete")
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
                 BEGIN INSERT INTO {name} VALUES(1,{new}); END;
                 CREATE TEMP TRIGGER {name}_delete AFTER DELETE ON main.{table}
                 BEGIN INSERT INTO {name} VALUES(2,{old}); END;
                 CREATE TEMP TRIGGER {name}_update AFTER UPDATE ON main.{table}
                 BEGIN INSERT INTO {name} VALUES(3,{old}),(4,{new}); END;",
                table = ident(&table.name)
            ))?;
            logs.push((index, name, keys.len()));
        }
        Ok(Self(logs))
    }
    pub fn finish(self, db: &Connection) -> Result<Trace> {
        let mut trace = Trace::default();
        for (table, name, width) in self.0 {
            {
                let mut stmt = db.prepare(&format!("SELECT * FROM temp.{name} ORDER BY rowid"))?;
                let mut cursor = stmt.query([])?;
                let mut old = None;
                while let Some(row) = cursor.next()? {
                    let values = (1..=width)
                        .map(|i| Atom::read(row.get_ref(i)?))
                        .collect::<Result<Vec<_>>>()?;
                    let key = Key { table, values };
                    trace.touched.insert(key.clone());
                    match row.get::<_, i64>(0)? {
                        1 => {
                            trace.paths.insert(key, None);
                        }
                        2 => {
                            trace.paths.remove(&key);
                        }
                        3 => old = Some(key),
                        4 => trace.update(old.take().ok_or(Error::InvalidChange)?, key),
                        _ => return Err(Error::InvalidChange),
                    }
                }
            }
            // Dropping the log doesn't drop triggers attached to main.
            db.execute_batch(&format!(
                "DROP TRIGGER temp.{name}_insert; DROP TRIGGER temp.{name}_delete;
                 DROP TRIGGER temp.{name}_update; DROP TABLE temp.{name}"
            ))?;
        }
        Ok(trace)
    }
}
