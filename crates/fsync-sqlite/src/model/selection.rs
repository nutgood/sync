//! Choosing between two inserts expresses a preference, never a deletion.
//! A multi-value register holds the active decisions, including the row
//! identities each chooser could see. A new, unobserved insert is untouched.
//! Park the losing rows so two opposite, concurrent choices restore the
//! conflict with every intervening edit intact.
use super::*;

pub(super) type Reviewed = BTreeMap<Revision, [u8; 16]>;

// A preference only covers the exact state the chooser could have read.
// All maps here are ordered. Local peer counters and the order of delivery
// are irrelevant. A text frontier names the integrated Loro operations.
fn fingerprint(row: &Row) -> Result<[u8; 16]> {
    let mut hash = blake3::Hasher::new_derive_key("org.fsync/sqlite/reviewed/v1");
    for cell in row {
        match cell {
            Cell::Register(v) => ciborium::into_writer(&(0u8, v), &mut hash),
            Cell::Counter(n) => ciborium::into_writer(&(1u8, n), &mut hash),
            Cell::Set(m) => ciborium::into_writer(&(2u8, m), &mut hash),
            Cell::Text { doc, .. } => {
                ciborium::into_writer(&(3u8, &doc.content().frontier), &mut hash)
            }
        }
        .map_err(|_| Error::InvalidChange)?;
    }
    let mut tag = [0; 16];
    tag.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    Ok(tag)
}

/// A SQL replacement names its new winner implicitly, by the create or
/// move operation which filled this key. Its revision depends on the
/// encoded change itself, so it cannot appear in the payload.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Replacement {
    // A row was deleted and its address was reused. Choose its replacement.
    Reinsert {
        seen: Vec<Revision>,
        reviewed: Reviewed,
    },
    // The old row moved elsewhere. Keep every other insert up for review.
    Shift {
        seen: Vec<Revision>,
    },
}

#[derive(Clone)]
struct Decision {
    display_only: bool,
    winner: Revision,
    observed: Vec<Revision>,
    reviewed: Reviewed,
}

#[derive(Clone, Default)]
pub(super) struct Choices {
    decisions: BTreeMap<Revision, Decision>,
    parked: Versions,
}

impl Model {
    pub(super) fn all_births(&self, key: &Key) -> Vec<Revision> {
        let mut births = self
            .rows
            .get(key)
            .into_iter()
            .flat_map(|versions| versions.keys().copied())
            .collect::<Vec<_>>();
        if let Some(choices) = self.choices.get(key) {
            births.extend(choices.parked.keys().copied());
            births.sort_unstable();
        }
        births
    }

    pub(super) fn select(&self, key: Key, winner: Revision) -> Result<Mutation> {
        let eligible = self.rows.get(&key).ok_or(Error::Stale)?;
        if eligible.len() < 2 || !eligible.contains_key(&winner) {
            return Err(Error::Stale);
        }
        let observed = self.all_births(&key);
        let (seen, reviewed) = self.review(&key, winner, eligible)?;
        Ok(Mutation::Select {
            key,
            winner,
            observed,
            seen,
            reviewed,
        })
    }

    // A plain DELETE withdraws only the matched row. If the same transaction
    // fills that address again, the incoming row must win over the other
    // observed inserts. As with choose(), a later unseen edit reopens them.
    pub(super) fn replacement(&self, key: &Key, shifted: bool) -> Result<Option<Replacement>> {
        let Some(rows) = self.rows.get(key).filter(|r| r.len() > 1) else {
            return Ok(None);
        };
        if shifted {
            let seen = self
                .choices
                .get(key)
                .into_iter()
                .flat_map(|c| c.decisions.iter())
                .filter_map(|(&id, d)| d.display_only.then_some(id))
                .collect();
            return Ok(Some(Replacement::Shift { seen }));
        }
        let displaced = *self.displayed(key, rows).ok_or(Error::Stale)?.0;
        let (seen, reviewed) = self.review(key, displaced, rows)?;
        Ok(Some(Replacement::Reinsert { seen, reviewed }))
    }

    /// A key swap can leave a conflict at a reused address. The incoming
    /// row is the one SQLite just wrote. Show it last in the alternatives
    /// and route subsequent queries and updates to that same row.
    pub(crate) fn displayed<'a>(
        &self,
        key: &Key,
        rows: &'a Versions,
    ) -> Option<(&'a Revision, &'a Row)> {
        if rows.len() > 1
            && let Some(c) = self.choices.get(key)
        {
            for d in c.decisions.values().rev().filter(|d| d.display_only) {
                if let Some(current) = rows.get_key_value(&d.winner) {
                    return Some(current);
                }
            }
        }
        rows.last_key_value()
    }

    fn review(
        &self,
        key: &Key,
        except: Revision,
        eligible: &Versions,
    ) -> Result<(Vec<Revision>, Reviewed)> {
        let seen = self
            .choices
            .get(key)
            .into_iter()
            .flat_map(|c| c.decisions.keys().copied())
            .collect();
        let mut reviewed = Reviewed::new();
        for (&birth, row) in eligible
            .iter()
            .chain(self.choices.get(key).into_iter().flat_map(|c| &c.parked))
        {
            if birth != except {
                reviewed.insert(birth, fingerprint(row)?);
            }
        }
        Ok((seen, reviewed))
    }
}

impl Choices {
    pub(super) fn parked(&mut self) -> &mut Versions {
        &mut self.parked
    }

    pub(super) fn unpack(&mut self, versions: &mut Versions) {
        versions.append(&mut self.parked);
    }

    pub(super) fn replace(
        &mut self,
        rev: Revision,
        winner: Revision,
        replacement: Replacement,
        past: &BTreeSet<Revision>,
    ) -> Result<()> {
        let (seen, reviewed) = match replacement {
            Replacement::Reinsert { seen, reviewed } => (seen, reviewed),
            Replacement::Shift { seen } => {
                if !seen.windows(2).all(|pair| pair[0] < pair[1]) {
                    return Err(Error::InvalidChange);
                }
                if seen.iter().any(|r| !past.contains(r)) {
                    return Err(Error::MissingDependency);
                }
                for old in seen {
                    if self.decisions.get(&old).is_some_and(|d| d.display_only) {
                        self.decisions.remove(&old);
                    }
                }
                self.decisions.insert(
                    rev,
                    Decision {
                        display_only: true,
                        winner,
                        observed: Vec::new(),
                        reviewed: Reviewed::new(),
                    },
                );
                return Ok(());
            }
        };
        if reviewed.is_empty() || reviewed.contains_key(&winner) {
            return Err(Error::InvalidChange);
        }
        let mut observed: Vec<_> = reviewed.keys().copied().collect();
        observed.insert(observed.partition_point(|&r| r < winner), winner);
        self.select(rev, winner, observed, seen, reviewed, past)
    }

    pub(super) fn select(
        &mut self,
        rev: Revision,
        winner: Revision,
        observed: Vec<Revision>,
        seen: Vec<Revision>,
        reviewed: Reviewed,
        past: &BTreeSet<Revision>,
    ) -> Result<()> {
        if observed.len() < 2
            || !observed.windows(2).all(|pair| pair[0] < pair[1])
            || observed.binary_search(&winner).is_err()
            || !seen.windows(2).all(|pair| pair[0] < pair[1])
            || (!reviewed.is_empty()
                && reviewed
                    .keys()
                    .ne(observed.iter().filter(|&&r| r != winner)))
        {
            return Err(Error::InvalidChange);
        }
        // For a fresh insert, the revision of the implicit decision is
        // also its winner. All other references must predate this change.
        if observed
            .iter()
            .any(|r| !past.contains(r) && !(*r == winner && winner == rev))
            || seen.iter().any(|r| !past.contains(r))
        {
            return Err(Error::MissingDependency);
        }
        for old in seen {
            self.decisions.remove(&old);
        }
        self.decisions.insert(
            rev,
            Decision {
                display_only: false,
                winner,
                observed,
                reviewed,
            },
        );
        Ok(())
    }

    // A concurrent combination also means "keep this row". It takes
    // precedence over a concurrent attempt to suppress the combined data.
    // A later, informed selection can replace that preference.
    pub(super) fn combined(&mut self, rev: Revision, birth: Revision) {
        self.decisions.insert(
            rev,
            Decision {
                display_only: false,
                winner: birth,
                observed: Vec::new(),
                reviewed: Reviewed::new(),
            },
        );
    }

    pub(super) fn project(
        mut self,
        versions: &mut Versions,
        groups: &combine::Groups,
    ) -> Result<Option<Self>> {
        let target = |birth| groups.target(birth);
        // A concurrent combination can make a withdrawn component
        // part of a live group again. Keep the preference until another
        // choice explicitly observes and supersedes it.
        if self.decisions.is_empty() {
            return Ok(None);
        }
        let mut wanted = BTreeSet::new();
        let mut observed = BTreeSet::new();
        for d in self.decisions.values() {
            // A winner can leave this key or be withdrawn. Keep a
            // dismissed alternative hidden only while its exact review
            // token still matches, even after the winner is gone.
            if versions.contains_key(&target(d.winner)) {
                wanted.insert(target(d.winner));
            }
            for &birth in &d.observed {
                let chosen = target(birth);
                let Some(row) = versions.get(&chosen) else {
                    continue;
                };
                // Old selections have no review tokens and retain their
                // original semantics. A changed loser is presented again
                // in either replay order, even for a counter-only edit.
                if let Some(tag) = d.reviewed.get(&birth)
                    && *tag != fingerprint(row)?
                {
                    continue;
                }
                observed.insert(chosen);
            }
        }
        for birth in observed.difference(&wanted) {
            if let Some(row) = versions.remove(birth) {
                self.parked.insert(*birth, row);
            }
        }
        Ok(Some(self))
    }
}
