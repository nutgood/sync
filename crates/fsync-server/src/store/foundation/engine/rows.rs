use super::*;
use crate::store::{
    CounterRows, Dir, KeyPages, KeyRange, ReadTx, TableKind, WriteTx, check_limit, require_kind,
};
use foundationdb::options::ConflictRangeType;
use std::ops::Bound;

// Group at most one table in one space (or the first half of an account
// id). A concurrent change elsewhere in that group can cause a retry.
const GROUP: usize = TABLE_START + 16;

fn counter(table: Table, v: &[u8]) -> Result<i64> {
    Ok(i64::from_le_bytes(v.try_into().map_err(|_| {
        StoreError::Corrupt {
            table: table.name(),
            msg: "invalid counter".into(),
        }
    })?))
}

impl Tx<'_> {
    fn bounds(&self, table: Table, r: KeyRange<'_>) -> Result<(Vec<u8>, Vec<u8>)> {
        let bound = |b: Bound<&[u8]>, end: bool| {
            let key = match b {
                Bound::Unbounded => return Ok(self.store.key(table.id() + u8::from(end), &[])),
                Bound::Included(k) | Bound::Excluded(k) => k,
            };
            let mut k = self.key(table, key)?;
            if matches!(b, Bound::Included(_)) == end {
                k.push(0);
            }
            Ok(k)
        };
        Ok((bound(r.start, false)?, bound(r.end, true)?))
    }

    fn fetch(
        &mut self,
        updating: bool,
        keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<()> {
        // Initiate a bounded wave before waiting for the first result.
        let mut keys = keys.peekable();
        while keys.peek().is_some() {
            let mut pending = Vec::new();
            for (t, k) in keys.by_ref().take(4096) {
                if updating && t == Table::AcctReserved {
                    self.reserve(&k)?;
                }
                let key = self.key(t, &k)?;
                if !self.cache.contains_key(&key) {
                    pending.push(key);
                }
            }
            pending.sort_unstable();
            pending.dedup();
            let mut wave = Vec::with_capacity(pending.len());
            // A 5,000-edge registration reads tens of thousands of keys.
            // Replace many point predicates with a *superset*, never
            // narrower, bounded to a single table and account or space.
            // Negative lookups are inside the same conflict range.
            for group in pending.chunk_by(|a, b| a.len() >= GROUP && b.starts_with(&a[..GROUP])) {
                // Ordinary chunk publication modifies these two indexes.
                // Keep their exact key predicates even in a maximum-size
                // manifest, so unrelated uploads do not restart the slice.
                let id = group[0][ROOT_LEN];
                let covered = group.len() >= 128
                    && id != Table::OwnerChunk.id()
                    && id != Table::SpaceChunk.id();
                if covered {
                    self.bulk.entry(group[0][..GROUP].to_vec()).or_default();
                    let mut end = group.last().unwrap().clone();
                    end.push(0);
                    self.raw
                        .add_conflict_range(&group[0], &end, ConflictRangeType::Read)
                        .map_err(classify)?;
                }
                wave.extend(group.iter().map(|k| (self.raw.get(k, covered), k)));
            }
            for (read, k) in wave {
                let v = block_on(read).map_err(classify)?;
                self.cache.insert(k.clone(), v.map(|v| v.to_vec()));
            }
            self.parts.prefetch(
                self.store,
                &self.raw,
                pending
                    .iter()
                    .filter_map(|k| self.cache.get(k)?.as_deref().map(|v| (k.as_slice(), v))),
            )?;
        }
        Ok(())
    }

    fn head(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(v) = self.cache.get(k) {
            return Ok(v.clone());
        }
        let v = get(&self.raw, k)?;
        self.cache.insert(k.to_vec(), v.clone());
        Ok(v)
    }

    // The driver counts both endpoints of every read and write conflict
    // range towards the transaction limit. Replace thousands of individual
    // write ranges with one covering range on first mutation. Install that
    // range *before* suppressing the default and only for a contained key.
    fn before_point_write(&mut self, k: &[u8]) -> Result<()> {
        if let Some(prefix) = k.get(..GROUP)
            && let Some(installed) = self.bulk.get_mut(prefix)
        {
            if !*installed {
                let (_, end) = prefix_range(prefix);
                self.raw
                    .add_conflict_range(prefix, &end, ConflictRangeType::Write)
                    .map_err(classify)?;
                *installed = true;
            }
            self.raw
                .set_option(TransactionOption::NextWriteNoWriteConflictRange)
                .map_err(classify)?;
        }
        Ok(())
    }

    fn page(
        &mut self,
        table: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Rows> {
        require_kind(table, TableKind::Map)?;
        check_limit(limit)?;
        let (lo, hi) = self.bounds(table, r)?;
        let mut out = Vec::new();
        let mut left = bytes;
        walk(&self.raw, lo, hi, limit, dir == Dir::Desc, |k, head| {
            let size = parts::length(head)?;
            if !out.is_empty() && size > left {
                return Ok(false);
            }
            left = left.saturating_sub(size);
            out.push((k.to_vec(), head.to_vec()));
            Ok(true)
        })?;
        self.parts.prefetch(
            self.store,
            &self.raw,
            out.iter()
                .map(|(key, head)| (key.as_slice(), head.as_slice())),
        )?;
        out.into_iter()
            .map(|(key, head)| {
                Ok((
                    key[TABLE_START..].to_vec(),
                    self.parts.decode(self.store, &self.raw, &key, &head)?,
                ))
            })
            .collect()
    }
}

impl ReadTx for Tx<'_> {
    fn prefetch(&mut self, keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>) -> Result<()> {
        self.checked(|tx| tx.fetch(false, keys))
    }
    fn get(&mut self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.checked(|tx| {
            require_kind(t, TableKind::Map)?;
            let k = tx.key(t, key)?;
            tx.head(&k)?
                .map(|head| tx.parts.decode(tx.store, &tx.raw, &k, &head))
                .transpose()
        })
    }
    fn scan(&mut self, t: Table, r: KeyRange<'_>, limit: usize, dir: Dir) -> Result<Rows> {
        self.scan_capped(t, r, limit, dir, usize::MAX)
    }
    fn scan_capped(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Rows> {
        self.checked(|tx| tx.page(t, r, limit, dir, bytes))
    }
    fn prefix_keys(&mut self, t: Table, prefixes: &[Vec<u8>], count: usize) -> Result<KeyPages> {
        self.checked(|tx| {
            check_limit(prefixes.len().max(1).saturating_mul(count))?;
            let mut pages = Vec::with_capacity(prefixes.len());
            let group = prefixes
                .first()
                .and_then(|p| p.get(..16))
                .filter(|g| prefixes.len() >= 128 && prefixes.iter().all(|p| p.starts_with(g)));
            if let Some(g) = group {
                let (lo, hi) = prefix_range(&tx.key(t, g)?);
                tx.raw
                    .add_conflict_range(&lo, &hi, ConflictRangeType::Read)
                    .map_err(classify)?;
            }
            for chunk in prefixes.chunks(128) {
                let mut requests = Vec::with_capacity(chunk.len());
                for p in chunk {
                    let bounds = tx.bounds(t, KeyRange::prefix(p, &mut Vec::new()))?;
                    let options = RangeOption {
                        limit: Some(count),
                        ..RangeOption::from(bounds)
                    };
                    requests.push((tx.raw.get_range(&options, 1, group.is_some()), options));
                }
                for (first, mut opts) in requests {
                    let mut batch = block_on(first).map_err(classify)?;
                    let mut keys = Vec::new();
                    let mut iteration = 1;
                    loop {
                        keys.extend(batch.iter().map(|row| row.key()[TABLE_START..].to_vec()));
                        let Some(next) = opts.next_range(&batch) else {
                            break;
                        };
                        opts = next;
                        iteration += 1;
                        batch = block_on(tx.raw.get_range(&opts, iteration, group.is_some()))
                            .map_err(classify)?;
                    }
                    pages.push(keys);
                }
            }
            Ok(pages)
        })
    }
    fn counter(&mut self, t: Table, key: &[u8]) -> Result<i64> {
        self.checked(|tx| {
            require_kind(t, TableKind::Counter)?;
            let k = tx.key(t, key)?;
            tx.head(&k)?.as_deref().map_or(Ok(0), |v| counter(t, v))
        })
    }
    fn scan_counters(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<CounterRows> {
        self.checked(|tx| {
            require_kind(t, TableKind::Counter)?;
            check_limit(limit)?;
            let (lo, hi) = tx.bounds(t, r)?;
            let mut rows = Vec::new();
            walk(&tx.raw, lo, hi, limit, dir == Dir::Desc, |k, v| {
                rows.push((k[TABLE_START..].to_vec(), counter(t, v)?));
                Ok(true)
            })?;
            Ok(rows)
        })
    }
}

impl WriteTx for Tx<'_> {
    fn maintenance_page(&self, requested: usize) -> usize {
        // Releasing the final reference changes at least eight indexes,
        // including quota, per edge. Leave room for nested manifests.
        requested.min(1_000)
    }
    fn broadcast(&mut self, signal: crate::store::Signal<'_>) -> Result<()> {
        self.checked(|tx| tx.signal(signal))
    }
    fn prefetch_for_update(
        &mut self,
        keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>,
    ) -> Result<()> {
        self.checked(|tx| tx.fetch(true, keys))
    }
    fn put(&mut self, t: Table, key: &[u8], value: &[u8]) -> Result<()> {
        self.checked(|tx| {
            require_kind(t, TableKind::Map)?;
            let k = tx.key(t, key)?;
            tx.parts.replace(&k, tx.cache.get(&k));
            let head = tx
                .parts
                .encode(&k, value, tx.plan.as_deref().expect("write plan"))?;
            tx.before_point_write(&k)?;
            tx.raw.set(&k, &head);
            tx.cache.insert(k, Some(head));
            Ok(())
        })
    }
    fn delete(&mut self, t: Table, key: &[u8]) -> Result<()> {
        self.checked(|tx| {
            let k = tx.key(t, key)?;
            if t.kind() == TableKind::Map {
                tx.parts.replace(&k, tx.cache.get(&k));
            }
            tx.before_point_write(&k)?;
            tx.raw.clear(&k);
            tx.cache.insert(k, None);
            Ok(())
        })
    }
    fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<()> {
        self.checked(|tx| {
            let (lo, hi) = tx.bounds(t, r)?;
            if lo < hi {
                if t.kind() == TableKind::Map {
                    tx.parts.clear(&lo, &hi);
                }
                tx.raw.clear_range(&lo, &hi);
                tx.cache.retain(|k, _| k < &lo || k >= &hi);
            }
            Ok(())
        })
    }
    fn add(&mut self, t: Table, key: &[u8], delta: i64) -> Result<()> {
        self.checked(|tx| {
            if t == Table::AcctReserved {
                tx.reserve(key)?;
            }
            // Native ADD wraps on overflow. A normal read conflict on this
            // key makes checked arithmetic and zero deletion atomic as well.
            let n = tx
                .counter(t, key)?
                .checked_add(delta)
                .ok_or_else(|| invalid("counter overflow"))?;
            let k = tx.key(t, key)?;
            tx.before_point_write(&k)?;
            if n == 0 {
                tx.raw.clear(&k);
                tx.cache.insert(k, None);
            } else {
                let bytes = n.to_le_bytes();
                tx.raw.set(&k, &bytes);
                tx.cache.insert(k, Some(bytes.to_vec()));
            }
            Ok(())
        })
    }
}
