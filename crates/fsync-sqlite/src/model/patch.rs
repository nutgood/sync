//! Stage an entire authenticated transaction before installing any part of
//! it. Collect the affected rows by birth, apply the edits, then index them
//! by their current SQL address again. This permits key cycles and foreign
//! key cascades without exposing intermediate keys or flattening cell state.
use super::*;

type Tables = BTreeMap<usize, Vec<Operation>>;
struct Operation {
    dot: Revision,
    /// Identity of the row, if this operation creates one.
    birth: Revision,
    replacement: Option<selection::Replacement>,
    mutation: Mutation,
}

/// Just the affected keys. Installing touches neither SQLite nor storage.
pub(crate) struct Patch {
    changes: BTreeMap<Key, Versions>,
    selections: BTreeMap<Key, Option<selection::Choices>>,
    groups: BTreeMap<usize, combine::Groups>,
    retired: BTreeMap<Key, Versions>,
    locations: BTreeMap<Revision, Option<location::Positions>>,
    sequences: crate::sequence::Sequences,
    dots: BTreeSet<Revision>,
    revision: Revision,
}

impl Model {
    pub(super) fn prepare(
        &self,
        layout: &Layout,
        revision: Revision,
        data: &[u8],
        local: bool,
    ) -> Result<Patch> {
        let mut delta = Delta::decode(data, layout)?;
        let mut patch = Patch {
            changes: BTreeMap::new(),
            selections: BTreeMap::new(),
            groups: BTreeMap::new(),
            retired: BTreeMap::new(),
            locations: BTreeMap::new(),
            sequences: self.sequences.clone(),
            dots: BTreeSet::new(),
            revision,
        };
        crate::sequence::merge(
            &mut patch.sequences,
            layout,
            std::mem::take(&mut delta.sequences),
        )?;
        let mut tables = Tables::new();
        let mut targets = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let dots = (0..delta.ops.len())
            .map(|i| delta.dot(revision, i))
            .collect::<Vec<_>>();
        for (dot, mut op) in dots.into_iter().zip(delta.ops) {
            if delta.v == 1 {
                op.legacy_ids()?;
            }
            let key = op.key();
            let table = layout.tables.get(key.table).ok_or(Error::InvalidChange)?;
            key.validate(table)?;
            if table.implicit
                && !matches!(
                    &op,
                    Mutation::Modify { .. } | Mutation::Create { .. } | Mutation::Delete { .. }
                )
            {
                return Err(Error::InvalidChange);
            }
            if delta.v == 1 && !table.implicit && !keys.insert(key.clone()) {
                return Err(Error::InvalidChange);
            }
            if let Mutation::Create { .. } = op {
                if delta.v == 2 && !keys.insert(key.clone()) {
                    return Err(Error::InvalidChange);
                }
            } else {
                for &r in op.births() {
                    if !targets.insert((key.table, r)) {
                        return Err(Error::InvalidChange);
                    }
                }
            }
            if delta.v == 2 && dot != revision {
                patch.dots.insert(dot);
            }
            let replacement = op.destination().and_then(|k| delta.replacements.remove(k));
            if replacement.is_some() && (delta.v == 1 || table.implicit) {
                return Err(Error::InvalidChange);
            }
            if let Mutation::Modify {
                movement: Some(m), ..
            } = &op
            {
                if m.to.table != key.table {
                    return Err(Error::InvalidChange);
                }
                m.to.validate(table)?;
            }
            let birth = if delta.v == 1 { dot.legacy(key) } else { dot };
            let index = key.table;
            op.canonical(table);
            tables.entry(index).or_default().push(Operation {
                dot,
                birth,
                replacement,
                mutation: op,
            });
        }
        if !delta.replacements.is_empty() {
            return Err(Error::InvalidChange);
        }
        for (index, ops) in tables {
            let mut stage = TablePatch::load(self, index, &ops)?;
            for op in ops {
                stage.apply(self, layout, op, local, &mut patch)?;
            }
            stage.finish(&layout.tables[index], &mut patch)?;
        }
        Ok(patch)
    }
}

/// Work on one table at a time. A movement may have already happened on
/// another replica, so also load the destinations held in its register.
struct TablePatch {
    index: usize,
    rows: Versions,
    withdrawn: Versions,
    groups: combine::Groups,
    positions: BTreeMap<Revision, location::Positions>,
    choices: BTreeMap<Key, selection::Choices>,
    keys: BTreeSet<Key>,
}

impl TablePatch {
    fn load(m: &Model, index: usize, ops: &[Operation]) -> Result<Self> {
        let groups = m.groups.get(&index).cloned().unwrap_or_default();
        let mut keys = BTreeSet::new();
        for op in ops {
            let action = &op.mutation;
            keys.insert(action.key().clone());
            if let Mutation::Modify {
                movement: Some(movement),
                ..
            } = action
            {
                keys.insert(movement.to.clone());
            }
            for &birth in action.births() {
                if let Some(positions) = m.locations.get(&groups.target(birth)) {
                    if positions.values().any(|k| k.table != index) {
                        return Err(Error::InvalidChange);
                    }
                    keys.extend(positions.values().cloned());
                }
            }
        }
        let mut rows = Versions::new();
        let mut withdrawn = Versions::new();
        let mut choices = BTreeMap::new();
        for key in &keys {
            if let Some(current) = m.rows.get(key) {
                rows.extend(current.clone());
            }
            if let Some(mut c) = m.choices.get(key).cloned() {
                c.unpack(&mut rows);
                choices.insert(key.clone(), c);
            }
            if let Some(deleted) = m.retired.get(key) {
                withdrawn.extend(deleted.clone());
            }
        }
        let positions = rows
            .keys()
            .chain(withdrawn.keys())
            .filter_map(|id| m.locations.get(id).map(|p| (*id, p.clone())))
            .collect();
        Ok(Self {
            index,
            rows,
            withdrawn,
            groups,
            positions,
            choices,
            keys,
        })
    }

    fn apply(
        &mut self,
        m: &Model,
        layout: &Layout,
        op: Operation,
        local: bool,
        patch: &mut Patch,
    ) -> Result<()> {
        let table = &layout.tables[self.index];
        let Operation {
            dot,
            birth,
            replacement,
            mutation,
        } = op;
        if let Some(review) = replacement {
            let to = mutation.destination().ok_or(Error::InvalidChange)?;
            let winner = match &mutation {
                Mutation::Create { .. } => dot,
                Mutation::Modify { birth, .. } => *birth,
                _ => return Err(Error::InvalidChange),
            };
            self.choices
                .entry(to.clone())
                .or_default()
                .replace(dot, winner, review, &m.seen)?;
        }
        match mutation {
            Mutation::Create {
                key,
                cells,
                replaces,
            } => {
                if cells.len() != table.columns.len()
                    || (table.implicit && !replaces.is_empty())
                    || !replaces.windows(2).all(|w| w[0] < w[1])
                {
                    return Err(Error::InvalidChange);
                }
                self.groups
                    .remove(&mut self.rows, &mut self.withdrawn, replaces, &m.seen)?;
                let mut row = Vec::with_capacity(cells.len());
                for (col, edit) in table.columns.iter().zip(cells) {
                    let mut cell = Cell::empty(col.merge);
                    cell.apply(dot, edit, &m.seen, local)?;
                    row.push(cell);
                }
                if table.key(self.index, &values(&row)?)? != key {
                    return Err(Error::InvalidChange);
                }
                crate::sequence::advance(&mut patch.sequences, layout, &key);
                if birth != dot {
                    patch.dots.insert(birth);
                }
                if self.rows.insert(birth, row).is_some() {
                    return Err(Error::InvalidChange);
                }
            }
            Mutation::Select {
                key,
                winner,
                observed,
                seen,
                reviewed,
            } => {
                self.choices
                    .entry(key)
                    .or_default()
                    .select(dot, winner, observed, seen, reviewed, &m.seen)?;
            }
            Mutation::Combine { key, births } => {
                let one = *births.first().ok_or(Error::InvalidChange)?;
                let roots = births
                    .iter()
                    .map(|&r| self.groups.target(r))
                    .collect::<BTreeSet<_>>();
                self.groups
                    .join(&mut self.rows, &mut self.withdrawn, births, &m.seen)?;
                let root = self.groups.target(one);
                for from in roots {
                    if from != root
                        && let Some(pos) = self.positions.remove(&from)
                    {
                        self.positions.entry(root).or_default().extend(pos);
                        patch.locations.insert(from, None);
                    }
                }
                self.choices.entry(key).or_default().combined(dot, one);
            }
            Mutation::Delete { births, .. } => {
                if births.is_empty() || (table.implicit && births.len() != 1) {
                    return Err(Error::InvalidChange);
                }
                self.groups
                    .remove(&mut self.rows, &mut self.withdrawn, births, &m.seen)?;
            }
            Mutation::Modify {
                birth,
                cells,
                movement,
                ..
            } => {
                if !m.seen.contains(&birth) {
                    return Err(Error::MissingDependency);
                }
                if cells.is_empty() && movement.is_none() {
                    return Err(Error::InvalidChange);
                }
                let root = self.groups.target(birth);
                if let Some(movement) = &movement {
                    if !movement.seen.windows(2).all(|w| w[0] < w[1]) {
                        return Err(Error::InvalidChange);
                    }
                    if movement.seen.iter().any(|r| !m.seen.contains(r)) {
                        return Err(Error::MissingDependency);
                    }
                    crate::sequence::advance(&mut patch.sequences, layout, &movement.to);
                }
                if let Some(row) = self
                    .rows
                    .get_mut(&root)
                    .or_else(|| self.withdrawn.get_mut(&root))
                {
                    let mut touched = BTreeSet::new();
                    for (i, edit) in cells {
                        if !touched.insert(i) || table.columns.get(i).is_none_or(|c| c.key != 0) {
                            return Err(Error::InvalidChange);
                        }
                        row[i].apply(dot, edit, &m.seen, local)?;
                    }
                    if let Some(movement) = movement {
                        let pos = self.positions.entry(root).or_default();
                        for old in movement.seen {
                            pos.remove(&old);
                        }
                        pos.insert(dot, movement.to);
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self, table: &Table, patch: &mut Patch) -> Result<()> {
        for key in &self.keys {
            patch.changes.insert(key.clone(), Versions::new());
            patch.retired.insert(key.clone(), Versions::new());
        }
        let key_indices = table.key_indices();
        for (source, output) in [
            (self.rows, &mut patch.changes),
            (self.withdrawn, &mut patch.retired),
        ] {
            for (id, mut row) in source {
                let key = if let Some(positions) = self.positions.get(&id) {
                    let (&rev, to) = positions.last_key_value().ok_or(Error::InvalidChange)?;
                    for (&i, value) in key_indices.iter().zip(&to.values) {
                        row[i] = Cell::Register(BTreeMap::from([(rev, value.clone())]));
                    }
                    to.clone()
                } else {
                    Key::of(self.index, table, &row)?
                };
                output
                    .get_mut(&key)
                    .ok_or(Error::InvalidChange)?
                    .insert(id, row);
            }
        }
        for (key, c) in self.choices {
            let versions = patch.changes.get_mut(&key).ok_or(Error::InvalidChange)?;
            patch
                .selections
                .insert(key, c.project(versions, &self.groups)?);
        }
        for (id, positions) in self.positions {
            patch.locations.insert(id, Some(positions));
        }
        if !self.groups.is_empty() {
            patch.groups.insert(self.index, self.groups);
        }
        Ok(())
    }
}

impl Patch {
    /// A conflict-free SQL change can reuse its working projection when every
    /// modified row has exactly the value the reducer would have produced.
    pub(crate) fn matches(&self, rows: &Rows) -> bool {
        self.changes
            .iter()
            .all(|(key, versions)| match rows.get(key) {
                None => versions.is_empty(),
                Some(atoms) => {
                    versions.len() == 1
                        && versions
                            .values()
                            .next()
                            .is_some_and(|row| values(row).is_ok_and(|v| &v == atoms))
                }
            })
    }

    pub(crate) fn install(self, model: &mut Model) {
        for (key, versions) in self.changes {
            if versions.is_empty() {
                model.rows.remove(&key);
            } else {
                model.rows.insert(key, versions);
            }
        }
        for (key, choices) in self.selections {
            if let Some(c) = choices {
                model.choices.insert(key, c);
            } else {
                model.choices.remove(&key);
            }
        }
        model.groups.extend(self.groups);
        for (key, retired) in self.retired {
            if retired.is_empty() {
                model.retired.remove(&key);
            } else {
                model.retired.insert(key, retired);
            }
        }
        model.sequences = self.sequences;
        for (id, pos) in self.locations {
            if let Some(p) = pos {
                model.locations.insert(id, p);
            } else {
                model.locations.remove(&id);
            }
        }
        model.seen.extend(self.dots);
        model.seen.insert(self.revision);
        model.transactions += 1;
    }
}
