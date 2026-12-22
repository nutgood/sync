//! A join names exact row births. Count each contribution only once,
//! even when joins overlap. A removal only withdraws the births visible
//! to its author. While any member survives, keep the joined data intact,
//! including delayed edits. Deleting a group after seeing it withdraws
//! every member. A later independent insert never inherits that decision.
use super::*;

/// Per-key disjoint sets. Every alias points straight to the largest
/// revision in the group. Only partially withdrawn groups need tombstones.
#[derive(Default, Clone)]
pub(super) struct Groups {
    aliases: BTreeMap<Revision, Revision>,
    removed: BTreeSet<Revision>,
}

impl Model {
    pub fn combine(&self, layout: &Layout, key: Key) -> Result<Delta> {
        let versions = self.rows.get(&key).ok_or(Error::Stale)?;
        if versions.len() < 2 || layout.tables[key.table].implicit {
            return Err(Error::Stale);
        }
        Delta::make(
            layout,
            vec![Mutation::Combine {
                key,
                births: versions.keys().copied().collect(),
            }],
        )
    }

    pub(super) fn constituents(&self, key: &Key, mut births: Vec<Revision>) -> Vec<Revision> {
        if let Some(groups) = self.groups.get(&key.table) {
            let roots = births.iter().copied().collect::<BTreeSet<_>>();
            births.extend(
                groups
                    .aliases
                    .iter()
                    .filter_map(|(&member, target)| roots.contains(target).then_some(member)),
            );
            births.sort_unstable();
        }
        births
    }
}

impl Groups {
    pub(super) fn target(&self, birth: Revision) -> Revision {
        self.aliases.get(&birth).copied().unwrap_or(birth)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.aliases.is_empty()
    }

    pub(super) fn members(&self, root: Revision) -> impl Iterator<Item = Revision> + '_ {
        std::iter::once(root).chain(
            self.aliases
                .iter()
                .filter_map(move |(&member, &target)| (target == root).then_some(member)),
        )
    }

    pub(super) fn remove(
        &mut self,
        versions: &mut Versions,
        retired: &mut Versions,
        births: Vec<Revision>,
        seen: &BTreeSet<Revision>,
    ) -> Result<()> {
        if births.iter().any(|r| !seen.contains(r)) {
            return Err(Error::MissingDependency);
        }
        let mut targets = BTreeSet::new();
        for birth in births {
            let target = self.target(birth);
            if versions.contains_key(&target) {
                self.removed.insert(birth);
                targets.insert(target);
            }
        }
        for target in targets {
            if self.members(target).all(|r| self.removed.contains(&r)) {
                let row = versions.remove(&target).ok_or(Error::InvalidChange)?;
                retired.insert(target, row);
                // A fully removed target is absent. There is no need to
                // keep a deletion marker for every key ever used.
                self.removed.remove(&target);
                for (&member, &root) in &self.aliases {
                    if root == target {
                        self.removed.remove(&member);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn join(
        &mut self,
        versions: &mut Versions,
        retired: &mut Versions,
        births: Vec<Revision>,
        seen: &BTreeSet<Revision>,
    ) -> Result<()> {
        if births.len() < 2 || !births.windows(2).all(|w| w[0] < w[1]) {
            return Err(Error::InvalidChange);
        }
        if births.iter().any(|r| !seen.contains(r)) {
            return Err(Error::MissingDependency);
        }
        let roots = births
            .iter()
            .map(|&r| self.target(r))
            .collect::<BTreeSet<_>>();
        if roots.len() == 1 {
            return Ok(());
        }
        let winner = *roots.last().ok_or(Error::InvalidChange)?;
        let mut live = false;
        let mut joined: Option<Row> = None;
        for &root in roots.iter().rev() {
            let row = if let Some(row) = versions.remove(&root) {
                live = true;
                row
            } else {
                // A concurrent removal was delivered first. The replay
                // reader can recover this key from the encrypted log.
                let row = retired.remove(&root).ok_or(Error::MissingDependency)?;
                let removed = self.members(root).collect::<Vec<_>>();
                self.removed.extend(removed);
                row
            };
            if let Some(left) = joined.as_mut() {
                for (l, r) in left.iter_mut().zip(row) {
                    l.join(r)?;
                }
            } else {
                joined = Some(row);
            }
        }
        let row = joined.ok_or(Error::InvalidChange)?;
        for old in self.aliases.values_mut() {
            if roots.contains(old) {
                *old = winner;
            }
        }
        for &r in &roots {
            if r != winner {
                self.aliases.insert(r, winner);
            }
        }
        if live {
            versions.insert(winner, row);
        } else {
            retired.insert(winner, row);
            let dead = self.members(winner).collect::<Vec<_>>();
            for birth in dead {
                self.removed.remove(&birth);
            }
        }
        Ok(())
    }
}

impl Cell {
    fn join(&mut self, other: Self) -> Result<()> {
        match (self, other) {
            (Self::Register(a), Self::Register(b)) => {
                for (rev, v) in b {
                    if let Some(existing) = a.get(&rev)
                        && existing != &v
                    {
                        return Err(Error::InvalidChange);
                    }
                    a.insert(rev, v);
                }
            }
            (Self::Set(a), Self::Set(b)) => {
                for (name, dots) in b {
                    a.entry(name).or_default().extend(dots);
                }
            }
            (Self::Counter(a), Self::Counter(b)) => *a = a.checked_add(b).ok_or(Error::Overflow)?,
            (Self::Text { doc, peer }, Self::Text { doc: other, .. }) => {
                **doc = doc.join_independent(&other)?;
                *peer = None;
            }
            _ => return Err(Error::InvalidChange),
        }
        Ok(())
    }
}
