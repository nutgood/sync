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
//! A common gate bounds lock memory on bulk operations and gives a repeatedly
//! conflicting transaction a queued, exclusive turn. All writers of the
//! logical tables must use this protocol, including maintenance and imports.

use std::collections::HashMap;
use std::ops::Bound;

use super::{KeyRange, Query, Result, StoreError, Table, Transaction};

// One-bigint locks occupy a separate namespace from the two-int session
// locks. Use a stable encoding across processes and software upgrades.
const ROOT: i64 = 0x5359_0000_0000_0000;
const MAX_PREFIXES: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum Access<'a> {
    Key(Table, &'a [u8], bool),
    Range(Table, KeyRange<'a>, bool),
    Relay,
}

#[derive(Default)]
pub(super) struct Locks {
    exclusive: bool,
    held: HashMap<i64, bool>,
}

fn prefix_len(table: Table) -> usize {
    match table {
        // These tables start with a short text discriminator or time.
        Table::Transient
        | Table::Host
        | Table::IdemExpiry
        | Table::ReservationExpiry
        | Table::MstatePending
        | Table::ObjectReap
        | Table::OwnerChunkStaged
        | Table::OwnerChunkDel => 24,
        _ => 8,
    }
}

fn scope(table: Table) -> i64 {
    ROOT | i64::from(table.id()) << 32
}

fn key_lock(table: Table, key: &[u8]) -> i64 {
    let key = &key[..key.len().min(prefix_len(table))];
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
    pub fn start(tx: &mut Transaction<'_>, exclusive: bool) -> Result<Self> {
        let sql = if exclusive {
            "SELECT pg_advisory_xact_lock($1)"
        } else {
            "SELECT pg_advisory_xact_lock_shared($1)"
        };
        tx.query_one(sql, &[&ROOT])?;
        Ok(Self {
            exclusive,
            held: HashMap::new(),
        })
    }

    pub fn acquire(&mut self, tx: &mut Transaction<'_>, access: Access<'_>) -> Result<()> {
        if self.exclusive {
            return Ok(());
        }
        let (table, slot, write) = match access {
            Access::Key(t, k, w) => (t, Some(key_lock(t, k)), w),
            Access::Range(t, r, w) => (t, range_lock(t, r), w),
            // Append-only outbox rows and best-effort LIVE have no logical
            // keys. Mutation and delivery still share a commit boundary.
            Access::Relay => return Ok(()),
        };
        let root = scope(table);
        if self.held.contains_key(&root) {
            return Ok(());
        }
        let Some(slot) = slot else {
            if !tx
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&root])?
                .get::<_, bool>(0)
            {
                return Err(StoreError::Conflict);
            }
            self.held.insert(root, true);
            return Ok(());
        };
        if self
            .held
            .get(&slot)
            .is_some_and(|exclusive| *exclusive || !write)
        {
            return Ok(());
        }
        if self.held.len() >= MAX_PREFIXES {
            if !tx
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&ROOT])?
                .get::<_, bool>(0)
            {
                return Err(StoreError::Conflict);
            }
            self.exclusive = true;
            return Ok(());
        }
        // Never wait for an upgrade or hold two locks in a blocking cycle.
        let sql = if write {
            "SELECT pg_try_advisory_xact_lock_shared($1),pg_try_advisory_xact_lock($2)"
        } else {
            "SELECT pg_try_advisory_xact_lock_shared($1),pg_try_advisory_xact_lock_shared($2)"
        };
        let row = tx.query_one(sql, &[&root, &slot])?;
        if !row.get::<_, bool>(0) || !row.get::<_, bool>(1) {
            return Err(StoreError::Conflict);
        }
        self.held.insert(slot, write);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_in_a_narrow_scan_is_covered_by_its_lock() {
        for t in [Table::Space, Table::NsUsed, Table::Host, Table::Transient] {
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
