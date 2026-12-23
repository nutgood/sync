//! Strict two-phase locking for Sync's ordered key/value interface.
//!
//! A serializable PostgreSQL scan can take a predicate lock on a whole
//! index page including unrelated tenants. Repeated inserts into sparse
//! ranges then abort each other. Instead every *writer* follows these rules:
//!
//! * Before accessing a key, take a shared lock for a read, exclusive for
//!   a change. This covers absent keys and zero counters too. Reverse
//!   links use shared chunk intent and an exclusive space for point writes
//!   with an exclusive chunk for reads (see requests).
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
//! All locks discovered inside the callback are nonblocking. Point requests never escalate
//! to an exclusive table lock, even for a very large fan-out. All writers must follow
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

// PostgreSQL truncates unlogged relations on crash or promotion. Fill
// the same deterministic, non-sensitive rows once on the new primary.
// New connections may race with each other, so check again under lock.
pub(super) fn ensure_guards(conn: &mut super::pool::Connection) -> Result<()> {
    let mut tx = conn.transaction()?;
    tx.batch_execute("SELECT pg_advisory_xact_lock(65109, 4)")?;
    tx.execute(
        "INSERT INTO fsync_guard (slot)
         SELECT generate_series(1, $1::int) WHERE NOT EXISTS (SELECT FROM fsync_guard)",
        &[&SLOTS],
    )?;
    tx.commit()
}

// PostgreSQL tuple locks are tracked on disk instead of taking one
// shared-memory entry per prefix. A collision may serialize independent
// keys. It never allows a conflicting read or write to escape.
// Changing the mapping requires a coordinated schema upgrade. One
// million numeric rows take about 59 MiB on a PostgreSQL 19 primary.
const SLOTS: i32 = 1 << 20;

// Separate the thousands of shared chunk intents in a wide copy from
// unrelated exclusive locks (including the destination space itself).
// The high bit tags a space only in the reverse index's logical namespace.
const SPACE_GUARD: i64 = 1 << 31;

fn physical(key: i64) -> i32 {
    let table = (key >> 32) as u8;
    let hash = key as u32 ^ u32::from(table).wrapping_mul(0x9e3779b9);
    let offset = if table == Table::ChunkSpace.id() && key & SPACE_GUARD == 0 {
        SLOTS / 2
    } else {
        0
    };
    offset + (hash % (SLOTS / 2) as u32) as i32 + 1
}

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
        let Some(&(key, _)) = locks.conflicts.first() else {
            return;
        };
        // The intent lock must precede all prefix locks in this table.
        retry
            .until
            .get_or_insert_with(|| Instant::now() + LOCK_BUDGET);
        // Learn every unavailable row in a page, even if the first
        // callback consumed its error. Never retry one missing row at a time.
        for &(id, write) in &locks.conflicts {
            let root = id & !0xffff_ffff_i64;
            retry.needed.entry(root).or_insert(false);
            *retry.needed.entry(id).or_default() |= write;
        }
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
    conflicts: Vec<(i64, bool)>,
}

pub(super) fn prefix_len(table: Table) -> usize {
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
    let mut slot = u32::from_be_bytes(hash.as_bytes()[..4].try_into().unwrap());
    if table == Table::ChunkSpace {
        slot &= !(SPACE_GUARD as u32);
    }
    scope(table) | i64::from(slot.max(1))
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

// Probe and immediately release a shared gate before locking each
// candidate row. This prevents barging while a writer is waiting, without
// keeping thousands of advisory locks for a large manifest or scan. CASE
// evaluates the unlock only after a successful probe. Close the connection
// on statement errors in case cancellation landed between those calls.
macro_rules! open_gate {
    () => {
        " AND CASE WHEN pg_try_advisory_lock_shared(-slot::bigint)
            THEN pg_advisory_unlock_shared(-slot::bigint) ELSE false END "
    };
}

impl Locks {
    pub(super) fn contested(&self) -> Option<Table> {
        self.conflicts
            .first()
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
            let mut guards = BTreeMap::new();
            for (&key, &write) in &retry.needed {
                if key & 0xffff_ffff == 0 {
                    tx.prelock(key, write, false, retry.remaining()?)?;
                } else {
                    *guards.entry(physical(key)).or_insert(false) |= write;
                }
                locks.held.insert(key, write);
            }
            for (slot, write) in guards {
                tx.prelock(i64::from(slot), write, true, retry.remaining()?)?;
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
        self.conflicts.push((key, write));
        Err(StoreError::Conflict)
    }

    /// A reverse link is keyed by (chunk, space). Rows for thousands of
    /// unrelated chunks may share a physical guard with another copy.
    /// Take shared intent on each chunk and serialize point mutations on
    /// the space. Two writes of the same key always meet at that space.
    /// Every reader, prefix probe and range deletion takes the chunk
    /// exclusively, excluding all point writers in its predicate. Broader
    /// ranges still exclude the entire table. Noncanonical keys retain
    /// exclusive prefix locking even on a point write.
    fn requests(&self, access: Access<'_>) -> [Option<(i64, i64, bool)>; 2] {
        let (table, slot, write) = match access {
            Access::Key(t, k, w) => (t, Some(key_lock(t, k)), w),
            Access::Range(t, r, w) => (t, range_lock(t, r), w),
            Access::Relay => return [None; 2],
        };
        let root = scope(table);
        if self.enough(root, true) {
            return [None; 2];
        }
        let Some(slot) = slot else {
            return [Some((root, root, true)), None];
        };
        let need = |id, exclusive| (!self.enough(id, exclusive)).then_some((root, id, exclusive));
        if let Access::Key(Table::ChunkSpace, key, true) = access
            && key.len() == 48
        {
            return [
                need(slot, false),
                need(key_lock(table, &key[32..]) | SPACE_GUARD, true),
            ];
        }
        [need(slot, write || table == Table::ChunkSpace), None]
    }

    pub fn acquire(&mut self, tx: &mut Transaction<'_>, access: Access<'_>) -> Result<()> {
        for (root, slot, write) in self.requests(access).into_iter().flatten() {
            self.acquire_one(tx, root, slot, write)?;
        }
        Ok(())
    }

    fn acquire_one(
        &mut self,
        tx: &mut Transaction<'_>,
        root: i64,
        slot: i64,
        write: bool,
    ) -> Result<()> {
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
            concat!(
                "SELECT pg_try_advisory_xact_lock_shared($1), EXISTS(
                SELECT FROM fsync_guard WHERE slot=$2",
                open_gate!(),
                "FOR UPDATE SKIP LOCKED)"
            )
        } else {
            concat!(
                "SELECT pg_try_advisory_xact_lock_shared($1), EXISTS(
                SELECT FROM fsync_guard WHERE slot=$2",
                open_gate!(),
                "FOR SHARE SKIP LOCKED)"
            )
        };
        let row = tx
            .query_one(sql, &[&root, &physical(slot)])
            .inspect_err(|_| tx.discard())?;
        if !row.get::<_, bool>(0) {
            return self.conflict(root, false);
        }
        if !row.get::<_, bool>(1) {
            return self.conflict(slot, write);
        }
        self.held.insert(slot, write);
        Ok(())
    }

    /// Acquire the table intents and all prefix rows in one round trip.
    /// SKIP LOCKED never permits an incomplete page to reach the caller.
    pub fn acquire_page(
        &mut self,
        tx: &mut Transaction<'_>,
        page: &[super::batch::Key],
        write: bool,
    ) -> Result<()> {
        let mut requests = BTreeMap::new();
        let mut roots = Vec::new();
        for (table, key) in page {
            for (root, slot, exclusive) in self
                .requests(Access::Key(*table, key, write))
                .into_iter()
                .flatten()
            {
                roots.push(root);
                // The same physical slot can cover multiple logical keys.
                // The stronger mode must win regardless of request order.
                let held = requests.entry(physical(slot)).or_insert((slot, exclusive));
                if exclusive {
                    *held = (slot, true);
                }
                self.held.insert(slot, exclusive);
            }
        }
        if requests.is_empty() {
            return Ok(());
        }
        roots.sort_unstable();
        roots.dedup();
        let mut reads = Vec::new();
        let mut writes = Vec::new();
        for (&slot, &(_, exclusive)) in &requests {
            if exclusive {
                writes.push(slot);
            } else {
                reads.push(slot);
            }
        }
        let sql = concat!(
            "SELECT k, pg_try_advisory_xact_lock_shared(k) FROM unnest($1::bigint[]) AS intents(k)
             UNION ALL SELECT slot::bigint, true FROM
              (SELECT slot FROM fsync_guard WHERE slot=ANY($2::int[])",
            open_gate!(),
            "FOR UPDATE SKIP LOCKED) AS writers
             UNION ALL SELECT slot::bigint, true FROM
              (SELECT slot FROM fsync_guard WHERE slot=ANY($3::int[])",
            open_gate!(),
            "FOR SHARE SKIP LOCKED) AS readers"
        );
        let rows = tx
            .query(sql, &[&roots, &writes, &reads])
            .inspect_err(|_| tx.discard())?;
        let mut intents = 0;
        for row in rows {
            let key: i64 = row.get(0);
            if key >= NAMESPACE {
                if !row.get::<_, bool>(1) {
                    self.conflicts.push((key, false));
                }
                intents += 1;
            } else {
                requests.remove(&(key as i32));
            }
        }
        if intents != roots.len() {
            return Err(StoreError::Backend(
                "incomplete PostgreSQL intent response".into(),
            ));
        }
        self.conflicts.extend(requests.into_values());
        if !self.conflicts.is_empty() {
            return Err(StoreError::Conflict);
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
            Table::ChunkSpace,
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
