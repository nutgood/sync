//! Transaction-local reads and deferred point writes. Every access, including
//! a cache hit, first passes through the same locks as an individual SQL
//! statement. A scan flushes prior changes unless the complete range
//! is available here. A range deletion invalidates cached rows and ranges.
//! Nothing survives the end of a callback or crosses retries.
use super::{Query, Result, StoreError, Table, TableKind, Transaction, db_error, table};
use std::collections::HashMap;

pub(super) type Key = (Table, Vec<u8>);
pub(super) const PAGE: usize = 2048;
const BUDGET: usize = 16 << 20;
const MAX_INLINE: usize = 4096;

// Small requests use point predicates. PostgreSQL can prune partitions
// before opening their indexes, including for mixed tables and binary keys.
// Only four small statement shapes per table. An out-of-bounds array subscript
// yields NULL and cannot match either non-null key component.
const SMALL: usize = 8;

fn point(i: usize) -> String {
    format!("(d.t=($1::smallint[])[{i}] AND d.k=($2::bytea[])[{i}])")
}

fn probes(name: &str, n: usize, counter: bool) -> String {
    let value = if counter {
        "d.n"
    } else if n <= 32 {
        // A page this small can include medium-sized values such as
        // account chains. Even 32 full entries total just 2 MiB, below
        // the 8 MiB maximum of a regular 2048-entry fetch.
        "CASE WHEN octet_length(d.v)<=65536 THEN d.v END"
    } else {
        "CASE WHEN octet_length(d.v)<=4096 THEN d.v END"
    };
    if n <= SMALL {
        return (1..=n.next_power_of_two())
            .map(|i| {
                format!(
                    "SELECT {i}::bigint, {value} FROM {name} d WHERE {}",
                    point(i)
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
    }
    // LIMIT keeps the lookup parameterized even with a cached generic
    // plan. A hash join here could scan every leaf to find a few rows.
    format!(
        "SELECT q.i, hit.v FROM unnest($1::smallint[], $2::bytea[])
             WITH ORDINALITY AS q(t,k,i) CROSS JOIN LATERAL
             (SELECT {value} v FROM {name} d WHERE d.t=q.t AND d.k=q.k LIMIT 1) hit"
    )
}

fn remove(name: &str, n: usize) -> String {
    if n <= SMALL {
        let predicate = (1..=n.next_power_of_two())
            .map(point)
            .collect::<Vec<_>>()
            .join(" OR ");
        return format!("DELETE FROM {name} d WHERE {predicate}");
    }
    format!(
        "DELETE FROM {name} d USING unnest($1::smallint[], $2::bytea[])
             AS q(t,k) WHERE d.t=q.t AND d.k=q.k"
    )
}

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
    // Complete, locked namespace counter ranges. Use the point entries
    // themselves for values so adds, deletes and zero crossings stay visible.
    namespaces: std::collections::HashSet<Key>,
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
        self.namespaces.clear();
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

    /// A quota check and its receipt both need totals across the owner's
    /// namespaces. The caller holds the full predicate lock. If the range
    /// fits on one page, we can keep its rows until the end of this attempt
    /// and include unflushed changes when computing either total.
    pub fn namespace_counters(
        &mut self,
        tx: &mut Transaction<'_>,
        t: Table,
        owner: &[u8],
        end: &[u8],
        limit: usize,
    ) -> Result<Option<super::CounterRows>> {
        let key = (t, owner.to_vec());
        if !self.namespaces.contains(&key) {
            let rows = tx.query(
                "SELECT k,n FROM fsync_counter WHERE t=$1 AND k>=$2 AND k<$3 ORDER BY k LIMIT $4",
                &[&i16::from(t.id()), &owner, &end, &(limit as i64)],
            )?;
            // A deletion in the page could pull an unseen row into view.
            // For large ranges keep the normal flush and paged scan.
            if rows.len() == limit {
                return Ok(None);
            }
            for row in rows {
                let k = (t, row.try_get(0).map_err(db_error)?);
                if !self.entries.contains_key(&k) {
                    let count = row.try_get(1).map_err(db_error)?;
                    self.insert(k, Value::Counter(count), false);
                }
            }
            self.cost += 128 + owner.len();
            self.namespaces.insert(key);
        }
        let mut out = Vec::new();
        for ((table, k), e) in &self.entries {
            if *table == t
                && k.starts_with(owner)
                && let Value::Counter(n) = e.value
                && n != 0
            {
                out.push((k.clone(), n));
            }
        }
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out.truncate(limit);
        Ok(Some(out))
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
            let sql = probes(name, inputs.len(), counter);
            let mut missing = vec![true; inputs.len()];
            for row in tx.query(&sql, &[&tags, &binary])? {
                let index: i64 = row.try_get(0).map_err(db_error)?;
                let i = index as usize - 1;
                // Rows wider than the prefetch cap are present but not
                // cached. A later single read returns their full contents.
                missing[i] = false;
                let value = if counter {
                    Value::Counter(row.try_get(1).map_err(db_error)?)
                } else {
                    let Some(bytes) = row.try_get(1).map_err(db_error)? else {
                        continue;
                    };
                    Value::Map(Some(bytes))
                };
                self.insert(inputs[i].clone(), value, false);
            }
            for (key, absent) in inputs.into_iter().zip(missing) {
                if absent {
                    let value = if counter {
                        Value::Counter(0)
                    } else {
                        Value::Map(None)
                    };
                    self.insert(key.clone(), value, false);
                }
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
                tx.execute(&remove(name, page.len()), &[&tags, &keys])?;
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
