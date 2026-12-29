//! Bounded detail for deletions which span several audiences.
//!
//! The ordinary global barrier stays in place for older servers. The extra
//! row has the LAST_CONTROL prefix with no space suffix. Older readers only
//! fetch the longer keys and older writers can move the barrier without
//! updating this row. In that case the positions no longer match. Source
//! purge covers the whole prefix, including this row.

use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Controls advance the sequence and the journal cut. A content edit
/// advances the cut alone. Never compare a query cut to a feed sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Position {
    pub sequence: u64,
    pub cut: u64,
}

#[derive(Serialize, Deserialize)]
struct Removals {
    // Readers older than this may have missed a membership or policy change.
    base: Position,
    through: Position,
    affected: BTreeMap<SpaceId, Position>,
}

impl Removals {
    // Only a multi-audience deletion writes this record. Any incomplete
    // detail must leave the ordinary global barrier in effect.
    fn complete(&self) -> bool {
        (2..=feed::CHANGE_LIMIT).contains(&self.affected.len())
            && self.affected.iter().all(|(space, p)| {
                !space.is_zero()
                    && self.base.sequence < p.sequence
                    && p.sequence <= self.through.sequence
                    && self.base.cut < p.cut
                    && p.cut <= self.through.cut
            })
            && self
                .affected
                .values()
                .filter(|p| **p == self.through)
                .nth(1)
                .is_some()
    }

    fn extend(
        prior: Option<Self>,
        previous: Position,
        current: Position,
        spaces: BTreeSet<SpaceId>,
    ) -> Self {
        let mut records = prior
            .filter(|r| r.through == previous && r.complete())
            .unwrap_or(Self {
                base: previous,
                through: current,
                affected: BTreeMap::new(),
            });
        let added = spaces
            .iter()
            .filter(|s| !records.affected.contains_key(*s))
            .count();
        if records.affected.len() + added > feed::CHANGE_LIMIT {
            // Invalidate older cursors rather than accumulating history.
            records.base = previous;
            records.affected.clear();
        }
        records.through = current;
        for space in spaces {
            records.affected.insert(space, current);
        }
        records
    }

    fn covers_query(&self, floor: u64, cut: u64, audience: SpaceId) -> bool {
        self.through.cut == floor
            && self.base.cut <= cut
            && self.complete()
            && self
                .affected
                .get(&audience)
                .is_none_or(|pos| pos.cut <= cut)
    }
}

// All audiences whose readers could observe this object's removal. More
// paths than we can safely inspect here need the library-wide barrier.
// Include indexed links: they grant nothing, but do bound the owner's queries.
// Rows still awaiting cleanup can only widen the result.
fn trash_audiences(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    lib: &Library,
    object: &Endpoint,
) -> DbResult<Option<BTreeSet<SpaceId>>> {
    let mut found = BTreeSet::new();
    for kind in [BY_OBJECT, DIRECT_OBJECT] {
        let prefix = endpoint(kind, id, object);
        let mut end = Vec::new();
        let range = KeyRange::prefix(prefix.as_slice(), &mut end);
        let rows = tx.scan(T, range, feed::CHANGE_LIMIT + 1, Dir::Asc)?;
        if rows.len() > feed::CHANGE_LIMIT {
            return Ok(None);
        }
        let mut albums = BTreeSet::new();
        for (k, _) in rows {
            let tail = &k[prefix.as_slice().len()..];
            if kind == DIRECT_OBJECT {
                found.insert(SpaceId(tail.try_into().map_err(|_| bad())?));
            } else {
                // The policy precedes the collection.
                let album = tail
                    .get(16..32)
                    .and_then(|b| b.try_into().ok())
                    .ok_or_else(bad)?;
                albums.insert(RefId(album));
            }
        }
        if !albums.is_empty() {
            tx.prefetch(&mut albums.iter().map(|a| (T, alias(ALBUM, id, *a).into_vec())))?;
            for album in albums {
                let row: Album = load(tx, alias(ALBUM, id, album))?.ok_or_else(bad)?;
                found.insert(row.audience);
            }
        }
        if found.len() > feed::CHANGE_LIMIT || found.contains(&SpaceId::default()) {
            return Ok(None);
        }
    }
    // Nobody reaches an unshared object. Its source still sees the change.
    if found.is_empty() {
        found.insert(lib.source);
    }
    Ok(Some(found))
}

pub(super) fn record(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    lib: &mut Library,
    object: &Endpoint,
) -> DbResult<()> {
    let Some(mut spaces) = trash_audiences(tx, id, lib, object)? else {
        feed::control(tx, id, lib, None)?;
        return Ok(());
    };
    if spaces.len() == 1 {
        feed::control(tx, id, lib, spaces.pop_first())?;
        return Ok(());
    }

    let cut = lib.query_floor;
    let Some(sequence) = feed::control(tx, id, lib, None)? else {
        // The first barrier in an older store establishes a baseline.
        return Ok(());
    };
    if cut == 0 {
        return Ok(());
    }
    let previous = Position { sequence, cut };
    let current = Position {
        sequence: lib.sequence.checked_add(1).ok_or(StoreError::TooLarge)?,
        cut: lib.query_floor,
    };
    let slot = key(LAST_CONTROL, id);
    let prior = load(tx, slot.clone())?;
    let updated = Removals::extend(prior, previous, current, spaces);
    put(tx, slot, &updated)
}

/// True only for a query unaffected by every intervening global marker.
pub(super) fn unchanged(
    tx: &mut (impl ReadTx + ?Sized),
    id: LibraryId,
    floor: u64,
    cut: u64,
    audience: SpaceId,
) -> DbResult<bool> {
    Ok(load::<Removals>(tx, key(LAST_CONTROL, id))?
        .is_some_and(|r| r.covers_query(floor, cut, audience)))
}

/// Return the complete set to authorize, or None for a global restart.
/// A moved barrier can coalesce several deletes. Check these spaces before
/// advancing through any single-audience changes that interleave with them.
pub(super) fn since(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    barrier: Position,
    checked: u64,
) -> DbResult<Option<BTreeSet<SpaceId>>> {
    let Some(r) = load::<Removals>(tx, key(LAST_CONTROL, id))?
        .filter(|r| r.through == barrier && r.base.sequence <= checked && r.complete())
    else {
        return Ok(None);
    };
    Ok(Some(
        r.affected
            .into_iter()
            .filter_map(|(space, at)| (at.sequence > checked).then_some(space))
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MetaStore, sqlite::EmbeddedSqlite};

    const LIB: LibraryId = LibraryId([1; 16]);
    const A: SpaceId = SpaceId([1; 16]);
    const B: SpaceId = SpaceId([2; 16]);
    const C: SpaceId = SpaceId([3; 16]);
    const BASE: Position = Position {
        sequence: 7,
        cut: 11,
    };
    const FIRST: Position = Position {
        sequence: 9,
        cut: 19,
    };
    const SECOND: Position = Position {
        sequence: 12,
        cut: 27,
    };

    #[test]
    fn coalesced_deletes_cover_only_changes_since_the_readers_position() {
        let db = EmbeddedSqlite::open().unwrap();
        db.write(&mut |tx| {
            let first = Removals::extend(None, BASE, FIRST, [A, B].into());
            let both = Removals::extend(Some(first), FIRST, SECOND, [B, C].into());
            put(tx, key(LAST_CONTROL, LIB), &both)?;
            assert_eq!(since(tx, LIB, SECOND, 7)?, Some([A, B, C].into()));
            assert_eq!(since(tx, LIB, SECOND, 9)?, Some([B, C].into()));
            assert!(since(tx, LIB, SECOND, 6)?.is_none());
            assert!(!unchanged(tx, LIB, 27, 18, A)?);
            assert!(unchanged(tx, LIB, 27, 19, A)?);
            assert!(!unchanged(tx, LIB, 27, 19, B)?);
            assert!(!unchanged(tx, LIB, 27, 19, C)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn missing_or_stale_detail_cannot_skip_an_intervening_global_change() {
        let db = EmbeddedSqlite::open().unwrap();
        db.write(&mut |tx| {
            let slot = key(LAST_CONTROL, LIB);
            let pointer = slot.clone().id(&SpaceId::default().0);
            assert!(since(tx, LIB, FIRST, 7)?.is_none());
            let first = Removals::extend(None, BASE, FIRST, [A, B].into());
            put(tx, slot.clone(), &first)?;
            // A membership change or an older writer moves just the global
            // barrier. Keep its original single-SpaceId value readable.
            let gap = Position {
                sequence: 10,
                cut: 21,
            };
            put_cbor(tx, pointer.clone(), &gap.sequence)?;
            let row = key(CONTROL_CHANGE, LIB).u64(gap.sequence);
            put_cbor(tx, row.clone(), &SpaceId::default())?;
            assert_eq!(cbor::<u64>(tx, pointer)?, Some(10));
            assert_eq!(cbor::<SpaceId>(tx, row)?, Some(SpaceId::default()));
            assert!(since(tx, LIB, gap, 9)?.is_none());
            assert!(!unchanged(tx, LIB, 21, 19, C)?);
            let next = Removals::extend(load(tx, slot.clone())?, gap, SECOND, [A, B].into());
            put(tx, slot, &next)?;
            assert!(since(tx, LIB, SECOND, 9)?.is_none());
            assert_eq!(since(tx, LIB, SECOND, 10)?, Some([A, B].into()));
            assert!(!unchanged(tx, LIB, 27, 19, C)?);
            assert!(unchanged(tx, LIB, 27, 21, C)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn an_incomplete_record_keeps_the_global_barrier() {
        let db = EmbeddedSqlite::open().unwrap();
        db.write(&mut |tx| {
            let mut r = Removals::extend(None, BASE, FIRST, [A, B].into());
            r.affected.remove(&A);
            put(tx, key(LAST_CONTROL, LIB), &r)?;
            assert!(since(tx, LIB, FIRST, 7)?.is_none());
            assert!(!unchanged(tx, LIB, 19, 11, A)?);
            let next = Removals::extend(Some(r), FIRST, SECOND, [B, C].into());
            assert_eq!(next.base, FIRST);
            assert!(!next.covers_query(27, 11, A));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn the_audience_window_stays_bounded_and_restarts_older_cursors() {
        let full = (1..=feed::CHANGE_LIMIT)
            .map(|n| SpaceId([n as u8; 16]))
            .collect();
        let first = Removals::extend(None, BASE, FIRST, full);
        let latest = Removals::extend(Some(first), FIRST, SECOND, [A, SpaceId([255; 16])].into());
        assert_eq!(latest.base, FIRST);
        assert_eq!(latest.affected.len(), 2);
        assert!(!latest.covers_query(27, 11, C));
        assert!(latest.covers_query(27, 19, C));
        assert!(!latest.covers_query(27, 19, A));
    }
}
