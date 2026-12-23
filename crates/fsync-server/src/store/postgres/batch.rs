//! Transaction-local reads and deferred point writes. Every access, including
//! a cache hit, first passes through the same locks as an individual SQL
//! statement. A scan flushes prior changes. A range deletion also invalidates
//! cached rows. Nothing survives the end of a callback or crosses retries.
use super::{Query, Result, StoreError, Table, TableKind, Transaction, db_error, table};
use std::collections::HashMap;

pub(super) type Key = (Table, Vec<u8>);
pub(super) const PAGE: usize = 2048;
const BUDGET: usize = 16 << 20;
const MAX_INLINE: usize = 4096;

#[derive(Clone)]
enum Value {
    Map(Option<Vec<u8>>),
    Counter(i64),
}

struct Entry {
    value: Value,
    dirty: bool,
}

#[derive(Default)]
pub(super) struct Batch {
    entries: HashMap<Key, Entry>,
    cost: usize,
    dirty: bool,
}

impl Batch {
    fn insert(&mut self, key: Key, value: Value, dirty: bool) {
        // Count replacements as well. Flush a little early on a hot key
        // rather than retaining an unbounded set of pending mutations.
        self.cost += 128 + key.1.len();
        if let Value::Map(Some(v)) = &value {
            self.cost += v.len();
        }
        self.entries.insert(key, Entry { value, dirty });
        self.dirty |= dirty;
    }

    pub fn limit(&mut self, tx: &mut Transaction<'_>) -> Result<()> {
        if self.cost >= BUDGET {
            self.flush(tx)?;
            self.clear();
        }
        Ok(())
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.dirty = false;
        self.cost = 0;
    }

    pub fn get(
        &mut self,
        tx: &mut Transaction<'_>,
        t: Table,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let k = (t, key.to_vec());
        if let Some(Entry {
            value: Value::Map(v),
            ..
        }) = self.entries.get(&k)
        {
            return Ok(v.clone());
        }
        let value: Option<Vec<u8>> = tx
            .query_opt(
                &format!("SELECT v FROM {} WHERE t=$1 AND k=$2", table(t)),
                &[&i16::from(t.id()), &key],
            )?
            .map(|r| r.try_get(0).map_err(db_error))
            .transpose()?;
        if value.as_ref().is_none_or(|v| v.len() <= MAX_INLINE) {
            self.insert(k, Value::Map(value.clone()), false);
        }
        Ok(value)
    }

    pub fn counter(&mut self, tx: &mut Transaction<'_>, t: Table, key: &[u8]) -> Result<i64> {
        let k = (t, key.to_vec());
        if let Some(Entry {
            value: Value::Counter(n),
            ..
        }) = self.entries.get(&k)
        {
            return Ok(*n);
        }
        let n = tx
            .query_opt(
                "SELECT n FROM fsync_counter WHERE t=$1 AND k=$2",
                &[&i16::from(t.id()), &key],
            )?
            .map(|r| r.try_get(0).map_err(db_error))
            .transpose()?
            .unwrap_or(0);
        self.insert(k, Value::Counter(n), false);
        Ok(n)
    }

    pub fn put(&mut self, t: Table, key: &[u8], value: &[u8]) {
        self.insert((t, key.to_vec()), Value::Map(Some(value.to_vec())), true);
    }

    pub fn delete(&mut self, t: Table, key: &[u8]) {
        let v = match t.kind() {
            TableKind::Map => Value::Map(None),
            TableKind::Counter => Value::Counter(0),
        };
        self.insert((t, key.to_vec()), v, true);
    }

    pub fn add(
        &mut self,
        tx: &mut Transaction<'_>,
        t: Table,
        key: &[u8],
        delta: i64,
    ) -> Result<()> {
        let n = self
            .counter(tx, t, key)?
            .checked_add(delta)
            .ok_or_else(|| StoreError::Backend("PostgreSQL counter overflow".into()))?;
        self.insert((t, key.to_vec()), Value::Counter(n), true);
        Ok(())
    }

    /// The caller has already protected every key in this page. Use the
    /// input index for correlation, including absent rows and zero counters.
    pub fn prefetch(&mut self, tx: &mut Transaction<'_>, keys: &[Key]) -> Result<()> {
        for name in ["fsync_kv", "fsync_counter", "fsync_transient"] {
            let mut tags = Vec::new();
            let mut binary = Vec::new();
            let mut inputs = Vec::new();
            for key in keys {
                if table(key.0) == name && !self.entries.contains_key(key) {
                    tags.push(i16::from(key.0.id()));
                    binary.push(key.1.as_slice());
                    inputs.push(key);
                }
            }
            if tags.is_empty() {
                continue;
            }
            let counter = name == "fsync_counter";
            let cols = if counter {
                "coalesce(d.n,0)"
            } else {
                // Skip large values without confusing them with missing rows.
                "CASE WHEN octet_length(d.v) <= 4096 THEN d.v END, d.t IS NULL"
            };
            let sql = format!(
                "SELECT q.i, {cols} FROM unnest($1::smallint[], $2::bytea[])
                     WITH ORDINALITY AS q(t,k,i) LEFT JOIN {name} d USING(t,k)"
            );
            for row in tx.query(&sql, &[&tags, &binary])? {
                let index: i64 = row.try_get(0).map_err(db_error)?;
                let key = inputs[index as usize - 1];
                let value = if counter {
                    Value::Counter(row.try_get(1).map_err(db_error)?)
                } else {
                    let bytes: Option<Vec<u8>> = row.try_get(1).map_err(db_error)?;
                    if bytes.is_none() && !row.get::<_, bool>(2) {
                        continue;
                    }
                    Value::Map(bytes)
                };
                self.insert(key.clone(), value, false);
            }
        }
        Ok(())
    }

    /// Each key is present at most once. The values are already the final
    /// results of all earlier writes, including checked counter additions.
    pub fn flush(&mut self, tx: &mut Transaction<'_>) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        for name in ["fsync_kv", "fsync_counter", "fsync_transient"] {
            let mut puts = Vec::new();
            let mut deletes = Vec::new();
            for (key, entry) in &self.entries {
                if !entry.dirty || table(key.0) != name {
                    continue;
                }
                match &entry.value {
                    Value::Map(None) | Value::Counter(0) => deletes.push(key),
                    v => puts.push((key, v)),
                }
            }
            for page in deletes.chunks(PAGE) {
                let tags = page.iter().map(|k| i16::from(k.0.id())).collect::<Vec<_>>();
                let keys = page.iter().map(|k| k.1.as_slice()).collect::<Vec<_>>();
                tx.execute(
                    &format!(
                        "DELETE FROM {name} d USING unnest($1::smallint[], $2::bytea[])
                     AS q(t,k) WHERE d.t=q.t AND d.k=q.k"
                    ),
                    &[&tags, &keys],
                )?;
            }
            for page in puts.chunks(PAGE) {
                let mut tags = Vec::with_capacity(page.len());
                let mut keys = Vec::with_capacity(page.len());
                let mut bytes = Vec::new();
                let mut counts = Vec::new();
                for (key, value) in page {
                    tags.push(i16::from(key.0.id()));
                    keys.push(key.1.as_slice());
                    match value {
                        Value::Counter(n) => counts.push(*n),
                        Value::Map(Some(v)) => bytes.push(v.as_slice()),
                        Value::Map(None) => unreachable!(),
                    }
                }
                if !counts.is_empty() {
                    tx.execute(
                        "INSERT INTO fsync_counter(t,k,n)
                        SELECT * FROM unnest($1::smallint[], $2::bytea[], $3::bigint[])
                        ON CONFLICT (t,k) DO UPDATE SET n=EXCLUDED.n",
                        &[&tags, &keys, &counts],
                    )?;
                } else {
                    tx.execute(
                        &format!(
                            "INSERT INTO {name}(t,k,v)
                        SELECT * FROM unnest($1::smallint[], $2::bytea[], $3::bytea[])
                        ON CONFLICT (t,k) DO UPDATE SET v=EXCLUDED.v"
                        ),
                        &[&tags, &keys, &bytes],
                    )?;
                }
            }
        }
        // A range read needs preceding writes in the database, but it
        // does not invalidate any point read. Keep the bounded cache,
        // including explicit absences, until the transaction ends, a
        // range deletion invalidates it, or the budget is exhausted.
        for entry in self.entries.values_mut() {
            entry.dirty = false;
        }
        self.dirty = false;
        Ok(())
    }
}
