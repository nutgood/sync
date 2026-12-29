//! A new generation starts with visible SQL values only. A canonical copy
//! has a stable row birth even if two devices independently publish the
//! same example, migration or post-grant copy. The signed envelope always
//! retains the actual writer. No history, old row id, or peer is copied.
use super::*;
use crate::projection::Projection;

use crate::sequence::Sequences;

#[derive(Deserialize)]
struct Baseline(
    u8,
    #[serde(with = "serde_bytes")] [u8; 32],
    u32,
    Rows,
    #[serde(default)] Sequences,
    #[serde(default)] Option<u32>,
);

/// The same fields without a copy. Leave out what an older reader rejects.
struct Content<'a>(u8, &'a [u8; 32], u32, &'a Rows, &'a Sequences, Option<u32>);

impl Serialize for Content<'_> {
    fn serialize<S: serde::Serializer>(&self, out: S) -> std::result::Result<S::Ok, S::Error> {
        let Self(version, hash, generation, rows, sequences, source) = self;
        let hash = serde_bytes::Bytes::new(*hash);
        if let Some(source) = source {
            (version, hash, generation, rows, sequences, source).serialize(out)
        } else if sequences.is_empty() {
            (version, hash, generation, rows).serialize(out)
        } else {
            (version, hash, generation, rows, sequences).serialize(out)
        }
    }
}

pub(crate) fn encode(
    layout: &Layout,
    generation: u32,
    rows: &Rows,
    sequences: &Sequences,
) -> Result<Vec<u8>> {
    serialize(2, layout, generation, rows, sequences, None)
}

pub(crate) fn publication(
    layout: &Layout,
    source: u32,
    generation: u32,
    rows: &Rows,
) -> Result<Vec<u8>> {
    serialize(2, layout, generation, rows, &Sequences::new(), Some(source))
}

fn serialize(
    version: u8,
    layout: &Layout,
    generation: u32,
    rows: &Rows,
    sequences: &Sequences,
    source: Option<u32>,
) -> Result<Vec<u8>> {
    let mut out = vec![];
    ciborium::into_writer(
        &Content(version, &layout.hash, generation, rows, sequences, source),
        &mut out,
    )
    .map_err(|_| Error::InvalidChange)?;
    if out.len() > MAX_ENTRY_BYTES {
        return Err(Error::Sync(fsync_client::Error::TxTooLarge));
    }
    Ok(out)
}

fn initial(merge: Merge, value: Atom, rev: Revision, peer_id: u64) -> Result<Cell> {
    value.validate()?;
    Ok(match (merge, value) {
        (Merge::Register, v) => Cell::Register(BTreeMap::from([(rev, v)])),
        (Merge::Counter, Atom::Integer(n)) => Cell::Counter(i128::from(n)),
        (Merge::Set, v) => Cell::Set(
            string_set(&v)?
                .into_iter()
                .map(|s| (s, BTreeSet::from([rev])))
                .collect(),
        ),
        (Merge::Text, Atom::Text(s)) => {
            let mut doc = Replica::default();
            let mut peer = Peer {
                id: peer_id,
                next: 0,
            };
            let mut at = 0;
            let mut chars = s.chars().peekable();
            while chars.peek().is_some() {
                let insert: String = chars.by_ref().take(32768).collect();
                let end = at + insert.chars().count();
                let op = Edit::Splice {
                    at,
                    delete: 0,
                    insert,
                };
                let c = doc
                    .edit(rev.device(), Some(peer), None, &[op])?
                    .ok_or(Error::InvalidChange)?;
                doc = c.replica;
                peer = c.peer;
                at = end;
            }
            Cell::Text {
                doc: Box::new(doc),
                peer: None,
            }
        }
        (Merge::Counter, _) => return Err(Error::Policy("Counters require non-null integers")),
        (Merge::Text, _) => return Err(Error::Policy("Collaborative text requires non-null TEXT")),
    })
}

impl Model {
    pub(crate) fn apply_event(
        &mut self,
        layout: &Layout,
        author: DeviceId,
        generation: u32,
        data: &[u8],
    ) -> Result<Revision> {
        self.apply_received(layout, author, generation, data)
            .map(|(rev, _)| rev)
    }

    pub(crate) fn apply_received(
        &mut self,
        layout: &Layout,
        author: DeviceId,
        generation: u32,
        data: &[u8],
    ) -> Result<(Revision, Option<u32>)> {
        // The array form is deliberately disjoint from the changeset map.
        if !matches!(data.first(), Some(0x84..=0x86)) {
            return Ok((self.apply(layout, author, data)?, None));
        }
        if data.len() > MAX_ENTRY_BYTES {
            return Err(Error::InvalidChange);
        }
        let mut input = data;
        let Baseline(version, hash, epoch, rows, sequences, source) =
            ciborium::de::from_reader_with_recursion_limit(&mut input, 32)
                .map_err(|_| Error::InvalidChange)?;
        if hash != layout.hash {
            return Err(Error::SchemaMismatch);
        }
        if !(1..=2).contains(&version)
            || epoch != generation
            || !input.is_empty()
            || source.is_some_and(|from| version != 2 || from >= epoch || !sequences.is_empty())
            || !canonical(
                &Content(version, &hash, generation, &rows, &sequences, source),
                data,
            )
        {
            return Err(Error::InvalidChange);
        }
        let rev = Revision::new(DeviceId([0; 16]), data);
        if self.seen.contains(&rev) {
            return Ok((rev, source));
        }
        // Validate each baseline in isolation. Two independently valid
        // baselines may violate a constraint together. Those rows must
        // remain available for normal conflict resolution.
        let mut next = Model::default();
        let mut ids = BTreeMap::new();
        crate::sequence::merge(&mut next.sequences, layout, sequences)?;
        for (key, values) in rows {
            let t = layout.tables.get(key.table).ok_or(Error::InvalidChange)?;
            if t.key(key.table, &values)? != key {
                return Err(Error::InvalidChange);
            }
            // The key and initial values, not the rest of the migration,
            // identify this row. Equal source rows have common ancestors
            // even when two offline copies differ elsewhere. Preserve the
            // original identity and Loro peer for version 1 baselines.
            let (birth, peer_id) = if version == 1 {
                (rev, 0)
            } else {
                let mut bytes = Vec::new();
                ciborium::into_writer(
                    &("row", serde_bytes::Bytes::new(&hash), epoch, &key, &values),
                    &mut bytes,
                )
                .map_err(|_| Error::InvalidChange)?;
                let birth = Revision::new(DeviceId([0; 16]), &bytes);
                let peer =
                    u64::from_le_bytes(birth.digest[..8].try_into().unwrap()).min(u64::MAX - 1);
                (birth, peer)
            };
            // Identities cover the original bytes, unlike the address.
            let id = birth.legacy(&key);
            let key = key.canonical(t);
            let row = values
                .into_iter()
                .enumerate()
                .map(|(i, v)| initial(t.columns[i].merge, t.canonical(i, v), birth, peer_id))
                .collect::<Result<Row>>()?;
            crate::sequence::advance(&mut next.sequences, layout, &key);
            if ids.insert(key.clone(), id).is_some() {
                return Err(Error::InvalidChange);
            }
            next.rows.insert(key, BTreeMap::from([(birth, row)]));
        }
        let view = Projection::build(layout, &next)?;
        if !view.conflicts.is_empty() {
            return Err(Error::Constraint(
                "Initial rows violate the local schema".into(),
            ));
        }
        // No fallible work beyond this point. A consumed birth remains
        // in the dependency index, so a late duplicate never resurrects
        // a deleted row or overwrites earlier edits.
        for (key, versions) in next.rows {
            for (birth, row) in versions {
                if version == 1 || self.seen.insert(birth) {
                    let id = ids[&key];
                    self.seen.insert(id);
                    self.rows.entry(key.clone()).or_default().insert(id, row);
                }
            }
        }
        for (table, n) in next.sequences {
            let high = self.sequences.entry(table).or_default();
            *high = (*high).max(n);
        }
        self.seen.insert(rev);
        self.transactions += 1;
        Ok((rev, source))
    }
}

pub(crate) fn summary(layout: &Layout, data: &[u8]) -> Option<crate::Changes> {
    let Baseline(version, hash, _, rows, _, source) =
        ciborium::de::from_reader_with_recursion_limit(data, 32).ok()?;
    (hash == layout.hash && (1..=2).contains(&version)).then_some(crate::Changes {
        initial: true,
        publication: source.is_some(),
        inserted: rows.len(),
        ..Default::default()
    })
}
