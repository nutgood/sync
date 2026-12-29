//! Logical operations. A device reads its local snapshot, records the exact
//! versions it supersedes, and commits a single immutable changeset. No SQL,
//! row offsets, JavaScript numbers, or page images occur in this encoding.
pub(crate) mod baseline;
mod combine;
mod location;
mod patch;
pub(crate) use patch::Patch;
mod rowids;
mod selection;
pub(crate) use rowids::Aliases;

use std::collections::{BTreeMap, BTreeSet};

use fsync_client::{DeviceId, streams::MAX_ENTRY_BYTES};
use fsync_document::{Edit, Peer, Replica};
use rusqlite::types::{Assign, ToSql, Value, ValueRef};
use serde::{Deserialize, Serialize};

use crate::{
    Error, Result,
    schema::{Layout, Merge, Table},
};

/// Storage classes are exact. Real is the binary64 bit pattern. SQLite
/// canonicalizes NaN to NULL. Use bitwise ordering solely as a stable map key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Atom {
    Null,
    Integer(i64),
    Real(u64),
    Text(String),
    Blob(#[serde(with = "serde_bytes")] Vec<u8>),
}
impl Atom {
    pub fn read(v: ValueRef<'_>) -> Result<Self> {
        Ok(match v {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(n) => Self::Integer(n),
            ValueRef::Real(x) => Self::Real(if x == 0.0 { 0 } else { x.to_bits() }),
            ValueRef::Blob(b) => Self::Blob(b.to_vec()),
            ValueRef::Text(s) => {
                Self::Text(std::str::from_utf8(s).map_err(|_| Error::Text)?.to_owned())
            }
        })
    }
    pub fn from_value(v: &Value) -> Result<Self> {
        Self::read(v.into())
    }
    pub fn value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Integer(i) => Value::Integer(*i),
            Self::Real(x) => Value::Real(f64::from_bits(*x)),
            Self::Text(s) => Value::Text(s.clone()),
            Self::Blob(b) => Value::Blob(b.clone()),
        }
    }
    /// The form of a value in a column with INTEGER or NUMERIC affinity.
    /// SQLite stores a REAL there as the integer it equals, except that some
    /// versions keep a negative zero or -2^63. A register must not depend on
    /// that. The bits differ for a negative zero, which is never valid here.
    pub fn integral(self) -> Self {
        if let Self::Real(bits) = self {
            // Saturates, so that 2^63 looks like the largest integer.
            let n = f64::from_bits(bits) as i64;
            if n != i64::MAX && (n as f64).to_bits() == bits {
                return Self::Integer(n);
            }
        }
        self
    }
    fn validate(&self) -> Result<()> {
        if let Self::Real(bits) = self
            && (f64::from_bits(*bits).is_nan() || *bits == (-0.0f64).to_bits())
        {
            return Err(Error::InvalidChange);
        }
        Ok(())
    }
}
impl ToSql for Atom {
    fn to_sql(&self, a: Assign<'_>) -> rusqlite::Result<()> {
        match self {
            Self::Text(s) => s.to_sql(a),
            Self::Blob(b) => b.to_sql(a),
            _ => self.value().to_sql(a),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key {
    pub table: usize,
    pub values: Vec<Atom>,
}
pub(crate) type Rows = BTreeMap<Key, Vec<Atom>>;

/// A dot is scoped by the actual authenticated device. The digest includes a
/// random nonce, so two equal local increments are two independent operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Revision {
    #[serde(with = "serde_bytes")]
    device: [u8; 16],
    #[serde(with = "serde_bytes")]
    digest: [u8; 16],
}
impl Revision {
    /// Whether this is the shared initial state of a new generation.
    pub fn is_initial(self) -> bool {
        self.device == [0; 16]
    }
    /// Signing device, or zero for a content-addressed initial state.
    pub fn device(self) -> DeviceId {
        DeviceId(self.device)
    }
    /// Stable ID independent of the server's ordering of concurrent writes.
    pub fn id(self) -> String {
        format!("{}:{}", self.device(), hex::encode(self.digest))
    }
    fn new(author: DeviceId, data: &[u8]) -> Self {
        let mut digest = [0; 16];
        digest.copy_from_slice(&blake3::hash(data).as_bytes()[..16]);
        Self {
            device: author.0,
            digest,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Delta {
    v: u8,
    #[serde(with = "serde_bytes")]
    schema: [u8; 32],
    #[serde(with = "serde_bytes")]
    nonce: [u8; 16],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) basis: Option<crate::basis::Basis>,
    ops: Vec<Mutation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    replacements: BTreeMap<Key, selection::Replacement>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sequences: crate::sequence::Sequences,
}

#[derive(Serialize, Deserialize)]
enum Mutation {
    Create {
        key: Key,
        cells: Vec<ColumnEdit>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        replaces: Vec<Revision>,
    },
    Modify {
        key: Key,
        birth: Revision,
        cells: Vec<(usize, ColumnEdit)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        movement: Option<location::Move>,
    },
    Select {
        key: Key,
        winner: Revision,
        observed: Vec<Revision>,
        seen: Vec<Revision>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        reviewed: selection::Reviewed,
    },
    Combine {
        key: Key,
        births: Vec<Revision>,
    },
    Delete {
        key: Key,
        births: Vec<Revision>,
    },
}
impl Mutation {
    /// A transaction can refill an occupied address with a fresh row or
    /// with an existing row moved from a different key.
    fn destination(&self) -> Option<&Key> {
        match self {
            Self::Create { key, .. } => Some(key),
            Self::Modify {
                key,
                movement: Some(m),
                ..
            } if key != &m.to => Some(&m.to),
            _ => None,
        }
    }

    fn key(&self) -> &Key {
        match self {
            Self::Create { key, .. }
            | Self::Select { key, .. }
            | Self::Combine { key, .. }
            | Self::Modify { key, .. }
            | Self::Delete { key, .. } => key,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum ColumnEdit {
    Set {
        value: Atom,
        seen: Vec<Revision>,
    },
    Add(i128),
    Members {
        add: Vec<String>,
        remove: Vec<(String, Vec<Revision>)>,
    },
    Text(#[serde(with = "serde_bytes")] Vec<u8>),
}

/// Whether a decoded event is the only encoding of its content. Compare in
/// place, because the canonical form can be longer than any valid event.
fn canonical(event: &impl Serialize, bytes: &[u8]) -> bool {
    struct Expected<'a>(&'a [u8]);
    impl std::io::Write for Expected<'_> {
        fn write(&mut self, part: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .strip_prefix(part)
                .ok_or(std::io::ErrorKind::InvalidData)?;
            Ok(part.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut rest = Expected(bytes);
    ciborium::into_writer(event, &mut rest).is_ok() && rest.0.is_empty()
}

type Values = BTreeMap<Revision, Atom>;
type Members = BTreeMap<String, BTreeSet<Revision>>;
#[derive(Clone)]
pub(crate) enum Cell {
    Register(Values),
    Counter(i128),
    Set(Members),
    Text {
        doc: Box<Replica>,
        peer: Option<Peer>,
    },
}
pub(crate) type Row = Vec<Cell>;
type Versions = BTreeMap<Revision, Row>;

#[derive(Default, Clone)]
pub(crate) struct Model {
    pub rows: BTreeMap<Key, Versions>,
    pub seen: BTreeSet<Revision>,
    // Row and operation identities share the dependency index.
    pub(crate) transactions: usize,
    pub sequences: crate::sequence::Sequences,
    groups: BTreeMap<usize, combine::Groups>,
    // Only rows whose key has changed need a location register.
    pub(crate) locations: BTreeMap<Revision, location::Positions>,
    // Temporary replay state, released at durable boundaries. Only needed
    // when a removal is ordered before a concurrent join on that key.
    pub(crate) retired: BTreeMap<Key, Versions>,
    choices: BTreeMap<Key, selection::Choices>,
}

fn string_set(value: &Atom) -> Result<BTreeSet<String>> {
    let Atom::Text(json) = value else {
        return Err(Error::Policy("Set columns require a JSON array of strings"));
    };
    serde_json::from_str(json)
        .map_err(|_| Error::Policy("Set columns require a JSON array of strings"))
}

/// Convert the difference between two visible text values into a Loro edit.
/// Positions are Unicode scalars. Concurrent insertions retain independent IDs.
fn splice(a: &str, b: &str) -> Edit {
    let start = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let x = a.chars().count() - start;
    let y = b.chars().count() - start;
    let tail = a
        .chars()
        .rev()
        .zip(b.chars().rev())
        .take(x.min(y))
        .take_while(|(x, y)| x == y)
        .count();
    Edit::Splice {
        at: start,
        delete: x - tail,
        insert: b.chars().skip(start).take(y - tail).collect(),
    }
}

impl Cell {
    fn empty(kind: Merge) -> Self {
        match kind {
            Merge::Register => Self::Register(Values::new()),
            Merge::Counter => Self::Counter(0),
            Merge::Set => Self::Set(Members::new()),
            Merge::Text => Self::Text {
                doc: Box::default(),
                peer: None,
            },
        }
    }
    pub fn value(&self) -> Result<Atom> {
        Ok(match self {
            Self::Register(v) => v.last_key_value().ok_or(Error::InvalidChange)?.1.clone(),
            Self::Counter(n) => Atom::Integer(i64::try_from(*n).map_err(|_| Error::Overflow)?),
            Self::Set(m) => Atom::Text(
                serde_json::to_string(&m.keys().collect::<Vec<_>>())
                    .map_err(|_| Error::InvalidChange)?,
            ),
            Self::Text { doc, .. } => Atom::Text(doc.content().text()),
        })
    }
    fn change(&self, author: DeviceId, value: &Atom) -> Result<ColumnEdit> {
        Ok(match self {
            Self::Register(current) => ColumnEdit::Set {
                value: value.clone(),
                seen: current.keys().copied().collect(),
            },
            Self::Counter(before) => {
                let Atom::Integer(n) = value else {
                    return Err(Error::Policy("Counters require non-null integers"));
                };
                ColumnEdit::Add(i128::from(*n).checked_sub(*before).ok_or(Error::Overflow)?)
            }
            Self::Set(members) => {
                let next = string_set(value)?;
                let add = next
                    .iter()
                    .filter(|item| !members.contains_key(*item))
                    .cloned()
                    .collect();
                let remove = members
                    .iter()
                    .filter(|(x, _)| !next.contains(*x))
                    .map(|(x, dots)| (x.clone(), dots.iter().copied().collect()))
                    .collect();
                ColumnEdit::Members { add, remove }
            }
            Self::Text { doc, peer } => {
                let Atom::Text(text) = value else {
                    return Err(Error::Policy("Collaborative text requires non-null TEXT"));
                };
                let edit = splice(&doc.content().text(), text);
                let change = doc.edit(author, *peer, None, &[edit])?;
                ColumnEdit::Text(change.map(|c| c.update).unwrap_or_default())
            }
        })
    }
    fn apply(
        &mut self,
        rev: Revision,
        edit: ColumnEdit,
        past: &BTreeSet<Revision>,
        local: bool,
    ) -> Result<()> {
        match (self, edit) {
            (Self::Register(values), ColumnEdit::Set { value, seen }) => {
                value.validate()?;
                for parent in seen {
                    if !past.contains(&parent) {
                        return Err(Error::MissingDependency);
                    }
                    values.remove(&parent);
                }
                values.insert(rev, value);
            }
            (Self::Counter(n), ColumnEdit::Add(delta)) => {
                let next = n.checked_add(delta).ok_or(Error::Overflow)?;
                // A repair may need a larger correction than a delta between
                // two i64s. It must bring a suppressed sum back into range.
                if delta.unsigned_abs() > u128::from(u64::MAX) && i64::try_from(next).is_err() {
                    return Err(Error::InvalidChange);
                }
                *n = next;
            }
            (Self::Set(members), ColumnEdit::Members { add, remove }) => {
                for (name, dots) in remove {
                    for parent in dots {
                        if !past.contains(&parent) {
                            return Err(Error::MissingDependency);
                        }
                        if let Some(set) = members.get_mut(&name) {
                            set.remove(&parent);
                            if set.is_empty() {
                                members.remove(&name);
                            }
                        }
                    }
                }
                for name in add {
                    members.entry(name).or_default().insert(rev);
                }
            }
            (Self::Text { doc, peer }, ColumnEdit::Text(update)) => {
                if !update.is_empty() {
                    let next = doc.apply(rev.device(), &update)?;
                    let (&id, &end) = next
                        .content()
                        .frontier
                        .iter()
                        .find(|(id, end)| doc.content().frontier.get(id) != Some(*end))
                        .ok_or(Error::InvalidChange)?;
                    // Restrict this profile to plain text. Formatting, item and map
                    // changes belong in the standalone rich document API.
                    let c = next.content();
                    if !c.items.is_empty()
                        || !c.fields.is_empty()
                        || c.runs.iter().any(|r| !r.styles.is_empty())
                    {
                        return Err(Error::InvalidChange);
                    }
                    // A peer is owned by this open handle. Another handle on
                    // the same device may write concurrently. Never adopt its
                    // sequence counter merely because the signer matches.
                    if local {
                        *peer = Some(Peer { id, next: end });
                    }
                    **doc = next;
                }
            }
            _ => return Err(Error::InvalidChange),
        }
        Ok(())
    }
}

pub(crate) fn values(row: &Row) -> Result<Vec<Atom>> {
    row.iter().map(Cell::value).collect()
}

fn create(key: Key, table: &Table, author: DeviceId, row: &[Atom]) -> Result<Mutation> {
    if row.len() != table.columns.len() {
        return Err(Error::InvalidChange);
    }
    let cells = table
        .columns
        .iter()
        .zip(row)
        .map(|(c, v)| Cell::empty(c.merge).change(author, v))
        .collect::<Result<Vec<_>>>()?;
    Ok(Mutation::Create {
        key,
        cells,
        replaces: vec![],
    })
}

impl Delta {
    fn make(layout: &Layout, ops: Vec<Mutation>) -> Result<Self> {
        let mut nonce = [0; 16];
        fsync_crypto::rng::fill(&mut nonce)
            .map_err(|_| crate::Error::Sync(fsync_client::Error::Rng))?;
        Ok(Self {
            v: 2,
            schema: layout.hash,
            nonce,
            basis: None,
            ops,
            replacements: BTreeMap::new(),
            sequences: BTreeMap::new(),
        })
    }

    pub(crate) fn with_sequences(
        layout: &Layout,
        delta: Option<Self>,
        sequences: crate::sequence::Sequences,
    ) -> Result<Option<Self>> {
        if sequences.is_empty() {
            return Ok(delta);
        }
        let mut d = match delta {
            Some(d) => d,
            None => Self::make(layout, vec![])?,
        };
        d.sequences = sequences;
        Ok(Some(d))
    }

    pub(crate) fn check_visible(
        &self,
        model: &Model,
        view: &crate::Projection,
        revision: Revision,
    ) -> Result<()> {
        for (i, op) in self.ops.iter().enumerate() {
            let (key, expected) = match op {
                Mutation::Delete { .. } => continue,
                Mutation::Modify {
                    key,
                    birth,
                    movement,
                    ..
                } => (movement.as_ref().map_or(key, |m| &m.to), *birth),
                Mutation::Create { key, .. } => (key, self.dot(revision, i)),
                Mutation::Select { key, winner, .. } => (key, *winner),
                Mutation::Combine { key, births } => {
                    (key, *births.last().ok_or(Error::InvalidChange)?)
                }
            };
            let projected = view.aliases.projected(key, expected);
            // A different birth may also have this key. Returning success
            // in that case would make the next UPDATE edit the wrong row.
            let displayed = view.aliases.target(projected, model).map(|(_, id, _)| id);
            if !view.visible.contains_key(projected) || displayed != Some(expected) {
                return Err(Error::Constraint("A saved row would be hidden by an unresolved conflict or constraint. Resolve the conflict first.".into()));
            }
        }
        Ok(())
    }

    pub(crate) fn joined_births(self) -> impl Iterator<Item = Revision> {
        let legacy = self.v == 1;
        self.ops.into_iter().flat_map(move |op| match op {
            Mutation::Combine { key, births } if legacy => {
                births.into_iter().map(|r| r.legacy(&key)).collect()
            }
            Mutation::Combine { births, .. } => births,
            _ => Vec::new(),
        })
    }

    pub(crate) fn changes(&self) -> crate::Changes {
        let mut counts = crate::Changes::default();
        for op in &self.ops {
            match op {
                Mutation::Create { replaces, .. } => {
                    counts.inserted += 1;
                    counts.deleted += usize::from(!replaces.is_empty());
                }
                Mutation::Modify { .. } => counts.updated += 1,
                Mutation::Delete { .. } => counts.deleted += 1,
                Mutation::Select { .. } => counts.selected += 1,
                Mutation::Combine { .. } => counts.combined += 1,
            }
        }
        counts
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes).map_err(|_| Error::InvalidChange)?;
        if bytes.len() > MAX_ENTRY_BYTES {
            return Err(Error::Sync(fsync_client::Error::TxTooLarge));
        }
        Ok(bytes)
    }

    pub(crate) fn decode(bytes: &[u8], layout: &Layout) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_ENTRY_BYTES {
            return Err(Error::InvalidChange);
        }
        let mut input = bytes;
        let delta: Self = ciborium::de::from_reader_with_recursion_limit(&mut input, 32)
            .map_err(|_| Error::InvalidChange)?;
        if !input.is_empty()
            || !matches!(delta.v, 1 | 2)
            || (delta.ops.is_empty() && delta.sequences.is_empty())
            || !canonical(&delta, bytes)
        {
            return Err(Error::InvalidChange);
        }
        if delta.schema != layout.hash {
            return Err(Error::SchemaMismatch);
        }
        Ok(delta)
    }
}

impl Model {
    #[cfg(test)]
    pub fn diff(
        &self,
        layout: &Layout,
        author: DeviceId,
        before: &Rows,
        after: &Rows,
    ) -> Result<Option<Delta>> {
        self.diff_traced(
            layout,
            author,
            before,
            after,
            &crate::replacement::Trace::default(),
        )
    }

    pub fn diff_traced(
        &self,
        layout: &Layout,
        author: DeviceId,
        before: &Rows,
        after: &Rows,
        trace: &crate::replacement::Trace,
    ) -> Result<Option<Delta>> {
        let mut ops = Vec::new();
        let aliases = Aliases::new(layout, self);
        let mut retained = BTreeSet::new();
        for (key, desired) in after {
            let table = layout.tables.get(key.table).ok_or(Error::InvalidChange)?;
            // Do not let an insert or a key move replace unprojected data.
            if !table.implicit && !before.contains_key(key) && self.rows.contains_key(key) {
                return Err(Error::Constraint(format!(
                    "A hidden row in {} already has this key. Repair it in Conflicts or use a different key.",
                    table.name
                )));
            }
            let Some(source) = trace.origin(key).filter(|k| before.contains_key(*k)) else {
                ops.push(create(key.clone(), table, author, desired)?);
                continue;
            };
            if !retained.insert(source) {
                return Err(Error::InvalidChange);
            }
            if before.get(source) == Some(desired) {
                continue;
            }
            let (original, birth, row) =
                aliases.target(source, self).ok_or(Error::InvalidChange)?;
            let movement = (source != key).then(|| self.movement(birth, key.clone()));
            let mut changes = Vec::new();
            for (i, (cell, value)) in row.iter().zip(desired).enumerate() {
                if table.columns[i].key != 0 {
                    continue;
                }
                match cell.value() {
                    Ok(v) if v == *value => continue,
                    Ok(_) | Err(Error::Overflow) => changes.push((i, cell.change(author, value)?)),
                    Err(err) => return Err(err),
                }
            }
            if !changes.is_empty() || movement.is_some() {
                ops.push(Mutation::Modify {
                    key: original.clone(),
                    birth,
                    movement,
                    cells: changes,
                })
            }
        }
        for address in before.keys().filter(|k| !retained.contains(*k)) {
            let (key, birth, _) = aliases.target(address, self).ok_or(Error::InvalidChange)?;
            ops.push(Mutation::Delete {
                key: key.clone(),
                births: self.constituents(key, vec![birth]),
            });
        }
        if ops.is_empty() {
            Ok(None)
        } else {
            let mut delta = Delta::make(layout, ops)?;
            for key in delta.ops.iter().filter_map(Mutation::destination) {
                if !layout.tables[key.table].implicit
                    && let Some(review) = self.replacement(key, retained.contains(key))?
                {
                    delta.replacements.insert(key.clone(), review);
                }
            }
            Ok(Some(delta))
        }
    }

    /// An explicit repair can name values the SQL projection cannot see.
    pub(crate) fn repair(
        &self,
        layout: &Layout,
        author: DeviceId,
        key: Key,
        replacements: &[(&str, Value)],
    ) -> Result<Delta> {
        let aliases = Aliases::new(layout, self);
        let (key, birth, row) = aliases.target(&key, self).ok_or(Error::Stale)?;
        let table = &layout.tables[key.table];
        let mut cells = Vec::new();
        let mut touched = BTreeSet::new();
        for (name, value) in replacements {
            let index = table
                .columns
                .iter()
                .position(|c| c.name == *name && c.key == 0)
                .ok_or(Error::Policy("Choose an existing non-key column to repair"))?;
            if !touched.insert(index) {
                return Err(Error::Policy("Supply each repair column only once"));
            }
            let value = table.convert(index, value)?;
            cells.push((index, row[index].change(author, &value)?));
        }
        if cells.is_empty() {
            return Err(Error::Policy("Supply at least one replacement value"));
        }
        Delta::make(
            layout,
            vec![Mutation::Modify {
                key: key.clone(),
                birth,
                movement: None,
                cells,
            }],
        )
    }

    /// Resolve an existing register, even if the chosen value already happens
    /// to be the displayed winner.
    pub fn resolve(
        &self,
        layout: &Layout,
        author: DeviceId,
        key: Key,
        index: usize,
        value: &Value,
    ) -> Result<Delta> {
        let aliases = Aliases::new(layout, self);
        let (key, birth, row) = aliases.target(&key, self).ok_or(Error::Stale)?;
        let cell = row.get(index).ok_or(Error::InvalidChange)?;
        if !matches!(cell, Cell::Register(_)) || layout.tables[key.table].columns[index].key != 0 {
            return Err(Error::Policy("Only a non-key register can be resolved"));
        }
        let value = layout.tables[key.table].convert(index, value)?;
        let cell = cell.change(author, &value)?;
        Delta::make(
            layout,
            vec![Mutation::Modify {
                key: key.clone(),
                birth,
                movement: None,
                cells: vec![(index, cell)],
            }],
        )
    }

    pub fn retain(&self, layout: &Layout, key: Key, winner: Option<Revision>) -> Result<Delta> {
        if layout.tables[key.table].implicit {
            if winner.is_some() {
                return Err(Error::Stale);
            }
            let aliases = Aliases::new(layout, self);
            let (key, birth, _) = aliases.target(&key, self).ok_or(Error::Stale)?;
            return Delta::make(
                layout,
                vec![Mutation::Delete {
                    key: key.clone(),
                    births: vec![birth],
                }],
            );
        }
        if let Some(winner) = winner {
            return Delta::make(layout, vec![self.select(key, winner)?]);
        }
        let (&birth, _) = self
            .displayed(&key, self.rows.get(&key).ok_or(Error::Stale)?)
            .ok_or(Error::Stale)?;
        let births = self.constituents(&key, vec![birth]);
        Delta::make(layout, vec![Mutation::Delete { key, births }])
    }

    /// Continue every text document as a new peer. The next edit then cannot
    /// repeat operation counters of a write this model has not seen.
    pub(crate) fn forget_peers(&mut self) {
        for cell in self
            .rows
            .values_mut()
            .chain(self.retired.values_mut())
            .chain(self.choices.values_mut().map(|c| c.parked()))
            .flat_map(|versions| versions.values_mut())
            .flatten()
        {
            if let Cell::Text { peer, .. } = cell {
                *peer = None;
            }
        }
    }

    /// Continue the text peers of this handle after replaying the log. Each
    /// new peer counts towards the lifetime limit of a document. Only for a
    /// handle that knows the outcome of all its writes. A cancelled one
    /// leaves the replayed peer behind its counter, which then stays unused.
    pub(crate) fn keep_peers(&mut self, previous: &Self) {
        let mut peers = BTreeMap::new();
        for (key, versions) in &previous.rows {
            for (birth, row) in versions {
                for (i, cell) in row.iter().enumerate() {
                    if let Cell::Text { peer: Some(p), .. } = cell {
                        peers.insert((key.table, *birth, i), *p);
                    }
                }
            }
        }
        if peers.is_empty() {
            return;
        }
        for (key, versions) in &mut self.rows {
            for (birth, row) in versions {
                for (i, cell) in row.iter_mut().enumerate() {
                    if let Cell::Text { doc, peer } = cell
                        && let Some(p) = peers.get(&(key.table, *birth, i))
                        && doc.content().frontier.get(&p.id) == Some(&p.next)
                    {
                        *peer = Some(*p);
                    }
                }
            }
        }
    }

    /// Replay in causal order. A deleted birth stays absent. Delayed edits to
    /// it can never attach themselves to a later row reusing the same SQL key.
    /// Stage the entire delta first so malformed input has no partial effects.
    pub fn apply(&mut self, layout: &Layout, author: DeviceId, data: &[u8]) -> Result<Revision> {
        self.fold(layout, author, data, false)
    }
    pub fn apply_local(
        &mut self,
        layout: &Layout,
        author: DeviceId,
        data: &[u8],
    ) -> Result<Revision> {
        self.fold(layout, author, data, true)
    }
    fn fold(
        &mut self,
        layout: &Layout,
        author: DeviceId,
        data: &[u8],
        local: bool,
    ) -> Result<Revision> {
        let revision = Revision::new(author, data);
        if !self.seen.contains(&revision) {
            self.prepare(layout, revision, data, local)?.install(self);
        }
        Ok(revision)
    }

    pub fn prepare_local(&self, layout: &Layout, author: DeviceId, data: &[u8]) -> Result<Patch> {
        let revision = Revision::new(author, data);
        if self.seen.contains(&revision) {
            return Err(Error::Stale);
        }
        self.prepare(layout, revision, data, true)
    }
}
