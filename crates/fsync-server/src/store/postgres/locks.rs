//! Strict two-phase locking for Sync's ordered key/value interface.
//!
//! A serializable PostgreSQL scan can take a predicate lock on a whole
//! index page including unrelated tenants. Repeated inserts into sparse
//! ranges then abort each other. Instead every *writer* follows these rules:
//!
//! * Before accessing a key, take a shared lock for a read, exclusive for
//!   a change. This covers absent keys and zero counters too.
//! * Lock the entire predicate of a scan, even if it is empty or limited.
//!   A range wholly inside one prefix has the same lock as every key it
//!   can contain. Anything broader locks the logical table exclusively.
//!   Narrow accesses always hold shared intent on that table.
//! * Issue the actual SQL in a separate READ COMMITTED statement AFTER
//!   acquiring the lock, so it observes all prior conflicting commits.
//!   Hold every lock until commit/rollback. A failed lock poisons the
//!   transaction, even when the callback catches the error.
//!
//! Thus conflicting transactions serialize in commit order. A read-only
//! callback takes one MVCC snapshot and can be ordered at that snapshot.
//! A conflict identifies the precise lock to queue on before the next
//! attempt. Only these predeclared locks can block, in ascending order.
//! All locks discovered inside the callback are nonblocking. Bulk operations
//! escalate only within the affected logical table. All writers must follow
//! the protocol, including maintenance and imports.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{KeyRange, Query, Result, StoreError, Table, Transaction};

// One-bigint locks occupy a separate namespace from the two-int session
// locks. Use a stable encoding across processes and software upgrades.
const NAMESPACE: i64 = 0x5359_0000_0000_0000;
const MAX_PREFIXES: usize = 64;
const PER_TABLE: usize = 32;
// All retries share one queueing budget, including time in the local queue.
const LOCK_BUDGET: Duration = Duration::from_secs(4);

/// Hints carried across retries of exactly one callback. Only failed
/// lock acquisitions add a hint. Never reuse them for another request.
#[derive(Default)]
pub struct WriteRetry {
    needed: BTreeMap<i64, bool>,
    local: Option<Arc<Mutex<()>>>,
    pub(super) local_wait: Duration,
    until: Option<Instant>,
}

impl WriteRetry {
    pub(super) fn remaining(&self) -> Result<Duration> {
        self.until.map_or(Ok(LOCK_BUDGET), |until| {
            until
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(StoreError::Conflict)
        })
    }

    pub(in crate::store) async fn enter(&mut self) -> Result<Option<OwnedMutexGuard<()>>> {
        let Some(lock) = self.local.clone() else {
            return Ok(None);
        };
        let start = Instant::now();
        let guard = tokio::time::timeout(self.remaining()?, lock.lock_owned())
            .await
            .map_err(|_| StoreError::Conflict)?;
        self.local_wait = start.elapsed();
        Ok(Some(guard))
    }

    pub(super) fn contended(&self) -> bool {
        !self.needed.is_empty()
    }
}

/// Queue contending requests before checkout so a single owner cannot
/// consume every connection waiting for the same database lock. Collisions
/// affect only requests already retrying, never the uncontended path.
pub(super) struct Queues(Vec<Arc<Mutex<()>>>);

impl Queues {
    pub fn new() -> Self {
        Self((0..1024).map(|_| Arc::new(Mutex::new(()))).collect())
    }
    pub fn record(&self, retry: &mut WriteRetry, locks: &Locks) {
        let Some((key, write)) = locks.conflict else {
            return;
        };
        // The intent lock must precede all prefix locks in this table.
        retry
            .until
            .get_or_insert_with(|| Instant::now() + LOCK_BUDGET);
        let root = key & !0xffff_ffff_i64;
        retry.needed.entry(root).or_insert(false);
        *retry.needed.entry(key).or_default() |= write;
        let index = ((key ^ (key >> 32)) as usize) % self.0.len();
        retry.local = Some(self.0[index].clone());
    }
}

#[derive(Clone, Copy)]
pub(super) enum Access<'a> {
    Key(Table, &'a [u8], bool),
    Range(Table, KeyRange<'a>, bool),
    Relay,
}

#[derive(Default)]
pub(super) struct Locks {
    held: HashMap<i64, bool>,
    conflict: Option<(i64, bool)>,
}

fn prefix_len(table: Table) -> usize {
    match table {
        // These tables start with a short text discriminator or time.
        Table::Transient
        | Table::Due
        | Table::Host
        | Table::IdemExpiry
        | Table::ReservationExpiry
        | Table::MstatePending
        | Table::ObjectReap
        | Table::OwnerChunkStaged
        | Table::OwnerChunkDel => 24,
        // Point-only lookups. An issuer or scope alone can span every
        // account of a deployment. A scan still covers the whole table.
        Table::Identity | Table::IdentityReset | Table::Idem => usize::MAX,
        _ => 8,
    }
}

fn scope(table: Table) -> i64 {
    NAMESPACE | i64::from(table.id()) << 32
}

fn key_lock(table: Table, key: &[u8]) -> i64 {
    let key = &key[..key.len().min(prefix_len(table))];
    // Expiry indexes sort by time, but writers touch many timestamps
    // for one owner. A narrow range fixes both the timestamp and owner.
    let key = match table {
        Table::OwnerChunkStaged | Table::OwnerChunkDel | Table::MstatePending => {
            key.get(8..).unwrap_or(key)
        }
        _ => key,
    };
    let hash = blake3::hash(key);
    // A collision only adds contention. Zero is reserved for the table.
    let slot = u32::from_be_bytes(hash.as_bytes()[..4].try_into().unwrap()).max(1);
    scope(table) | i64::from(slot)
}

fn range_lock(table: Table, range: KeyRange<'_>) -> Option<i64> {
    let first = match range.start {
        Bound::Included(k) | Bound::Excluded(k) => k.get(..prefix_len(table))?,
        Bound::Unbounded => return None,
    };
    let mut upper = Vec::new();
    crate::store::prefix_successor(first, &mut upper);
    if upper.is_empty()
        || match range.end {
            Bound::Included(k) => k < upper.as_slice(),
            Bound::Excluded(k) => k <= upper.as_slice(),
            Bound::Unbounded => false,
        }
    {
        Some(key_lock(table, first))
    } else {
        None
    }
}

impl Locks {
    pub(super) fn contested(&self) -> Option<Table> {
        self.conflict
            .and_then(|(key, _)| Table::from_id((key >> 32) as u8))
    }

    pub(super) fn covers_table(&self) -> bool {
        self.held
            .iter()
            .any(|(&key, &exclusive)| exclusive && key & 0xffff_ffff == 0)
    }

    pub fn start(tx: &mut Transaction<'_>, retry: &WriteRetry) -> Result<Self> {
        let mut locks = Self::default();
        if !retry.needed.is_empty() {
            // At most two keys per conflict (intent and prefix). All
            // blocking acquisitions use the same total order. An upgrade
            // during a callback always uses a try-lock, never a wait.
            for (&key, &write) in &retry.needed {
                tx.prelock(key, write, retry.remaining()?)?;
                locks.held.insert(key, write);
            }
        }
        Ok(locks)
    }

    fn enough(&self, key: i64, write: bool) -> bool {
        self.held
            .get(&key)
            .is_some_and(|exclusive| *exclusive || !write)
    }

    fn conflict(&mut self, key: i64, write: bool) -> Result<()> {
        self.conflict = Some((key, write));
        Err(StoreError::Conflict)
    }

    /// A request for an entire table uses root as both ids.
    fn request(&self, access: Access<'_>) -> Option<(i64, i64, bool)> {
        let (table, slot, write) = match access {
            Access::Key(t, k, w) => (t, Some(key_lock(t, k)), w),
            Access::Range(t, r, w) => (t, range_lock(t, r), w),
            Access::Relay => return None,
        };
        let root = scope(table);
        if self.enough(root, true) {
            return None;
        }
        let slot = slot.filter(|&key| {
            self.held.contains_key(&key)
                || (self.held.len() < MAX_PREFIXES
                    && (self.held.len() < PER_TABLE
                        || self.held.keys().filter(|&&k| k >> 32 == root >> 32).count()
                            < PER_TABLE))
        });
        let Some(slot) = slot else {
            return Some((root, root, true));
        };
        (!self.enough(slot, write)).then_some((root, slot, write))
    }

    pub fn acquire(&mut self, tx: &mut Transaction<'_>, access: Access<'_>) -> Result<()> {
        let Some((root, slot, write)) = self.request(access) else {
            return Ok(());
        };
        if root == slot {
            if !tx
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&root])?
                .get::<_, bool>(0)
            {
                return self.conflict(root, true);
            }
            self.held.insert(root, true);
            return Ok(());
        };
        let sql = if write {
            "SELECT pg_try_advisory_xact_lock_shared($1),pg_try_advisory_xact_lock($2)"
        } else {
            "SELECT pg_try_advisory_xact_lock_shared($1),pg_try_advisory_xact_lock_shared($2)"
        };
        let row = tx.query_one(sql, &[&root, &slot])?;
        if !row.get::<_, bool>(0) {
            return self.conflict(root, false);
        }
        if !row.get::<_, bool>(1) {
            return self.conflict(slot, write);
        }
        self.held.insert(slot, write);
        Ok(())
    }

    /// Compute the same requests as point accesses, then acquire all
    /// missing locks in one round trip. Never execute a data statement
    /// before every result is successful. Any failure poisons the callback.
    pub fn acquire_page(
        &mut self,
        tx: &mut Transaction<'_>,
        page: &[super::batch::Key],
        write: bool,
    ) -> Result<()> {
        let mut requests = BTreeMap::new();
        for (table, key) in page {
            if let Some((root, slot, exclusive)) = self.request(Access::Key(*table, key, write)) {
                requests.entry(root).or_insert(false);
                *requests.entry(slot).or_default() |= exclusive;
                self.held.insert(slot, exclusive);
            }
        }
        if requests.is_empty() {
            return Ok(());
        }
        let (keys, modes): (Vec<i64>, Vec<bool>) = requests.into_iter().unzip();
        let rows = tx.query(
            "SELECT k, exclusive_lock, CASE WHEN exclusive_lock
                THEN pg_try_advisory_xact_lock(k) ELSE pg_try_advisory_xact_lock_shared(k) END
             FROM unnest($1::bigint[], $2::boolean[]) AS locks(k, exclusive_lock)",
            &[&keys, &modes],
        )?;
        if rows.len() != keys.len() {
            return Err(StoreError::Backend(
                "incomplete PostgreSQL lock response".into(),
            ));
        }
        for row in rows {
            if !row.get::<_, bool>(2) {
                return self.conflict(row.get(0), row.get(1));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_in_a_narrow_scan_is_covered_by_its_lock() {
        for t in [
            Table::Space,
            Table::NsUsed,
            Table::Host,
            Table::Transient,
            Table::OwnerChunkStaged,
            Table::OwnerChunkDel,
            Table::MstatePending,
        ] {
            let mut keys = vec![Vec::new()];
            for stem in [0u8, 1, 128, 254, 255] {
                for n in [1, prefix_len(t) - 1, prefix_len(t), prefix_len(t) + 1] {
                    let first = vec![stem; n];
                    for ext in [&[][..], &[0], &[1, 255], &[255, 255]] {
                        keys.push([first.as_slice(), ext].concat());
                    }
                }
            }
            let mut bounds = vec![Bound::Unbounded];
            for k in &keys {
                bounds.push(Bound::Included(k.as_slice()));
                bounds.push(Bound::Excluded(k.as_slice()));
            }
            for start in &bounds {
                for end in &bounds {
                    let range = KeyRange::new(*start, *end);
                    if let Some(slot) = range_lock(t, range) {
                        for k in &keys {
                            if range.contains(k) {
                                assert_eq!(slot, key_lock(t, k));
                            }
                        }
                    }
                }
            }
        }
    }
}
