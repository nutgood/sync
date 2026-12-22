//! A SQL key is a mutable address. A row's birth is immutable. Two devices
//! can assign distinct addresses to the same birth. Keep those assignments
//! in one multi-value register, including composite keys as a single value.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Move {
    pub to: Key,
    pub seen: Vec<Revision>,
}

pub(crate) type Positions = BTreeMap<Revision, Key>;

impl Revision {
    fn scoped(self, tag: &str, context: impl Serialize) -> Revision {
        let mut hash = blake3::Hasher::new_derive_key(tag);
        hash.update(&self.digest);
        ciborium::into_writer(&context, &mut hash)
            .expect("serializing a row identifier into memory");
        let mut digest = [0; 16];
        digest.copy_from_slice(&hash.finalize().as_bytes()[..16]);
        Self {
            device: self.device,
            digest,
        }
    }
    /// Version 1 used the transaction id for all births in one batch.
    /// Qualify it with the original key without changing any cell's dots.
    pub(super) fn legacy(self, key: &Key) -> Revision {
        self.scoped("org.fsync/sqlite/keyed-birth/v1", key)
    }
}

impl Delta {
    /// Operations in the same transaction can now meet in a later merge.
    /// Keep each one's identity distinct even for a multi-row INSERT.
    pub(super) fn dot(&self, revision: Revision, index: usize) -> Revision {
        if self.v == 1 || self.ops.len() == 1 {
            revision
        } else {
            revision.scoped("org.fsync/sqlite/operation/v2", index as u64)
        }
    }
}

impl Mutation {
    pub(super) fn births(&self) -> &[Revision] {
        match self {
            Self::Create { replaces, .. } => replaces,
            Self::Modify { birth, .. } => std::slice::from_ref(birth),
            Self::Select { observed, .. } => observed,
            Self::Combine { births, .. } | Self::Delete { births, .. } => births,
        }
    }

    pub(super) fn legacy_ids(&mut self) -> Result<()> {
        let key = self.key().clone();
        let to_id = |rev: Revision| rev.legacy(&key);
        let ids = match self {
            Self::Create { replaces, .. } => replaces,
            Self::Modify {
                birth, movement, ..
            } => {
                if movement.is_some() {
                    return Err(Error::InvalidChange);
                }
                *birth = to_id(*birth);
                return Ok(());
            }
            Self::Select {
                winner,
                observed,
                reviewed,
                ..
            } => {
                *winner = to_id(*winner);
                *reviewed = std::mem::take(reviewed)
                    .into_iter()
                    .map(|(r, v)| (to_id(r), v))
                    .collect();
                observed
            }
            Self::Combine { births, .. } | Self::Delete { births, .. } => births,
        };
        for id in ids.iter_mut() {
            *id = to_id(*id);
        }
        ids.sort_unstable();
        Ok(())
    }
}

impl Model {
    pub(super) fn movement(&self, birth: Revision, to: Key) -> Move {
        let seen = self
            .locations
            .get(&birth)
            .into_iter()
            .flat_map(|r| r.keys().copied())
            .collect();
        Move { to, seen }
    }
    pub(crate) fn resolve_key(
        &self,
        layout: &Layout,
        at: Key,
        revision: Revision,
    ) -> Result<Delta> {
        let aliases = Aliases::new(layout, self);
        let (key, birth, _) = aliases.target(&at, self).ok_or(Error::Stale)?;
        let to = self
            .locations
            .get(&birth)
            .and_then(|p| p.get(&revision))
            .ok_or(Error::Stale)?;
        if to != key && self.rows.contains_key(to) {
            return Err(Error::Key("The destination is already in use.".into()));
        }
        Delta::make(
            layout,
            vec![Mutation::Modify {
                key: key.clone(),
                birth,
                cells: vec![],
                movement: Some(self.movement(birth, to.clone())),
            }],
        )
    }

    pub(crate) fn release_retired(
        &mut self,
        joins: Option<&BTreeMap<Revision, u64>>,
        through: u64,
    ) {
        self.retired.retain(|key, versions| {
            versions.retain(|id, _| {
                let keep = joins.is_some_and(|joins| {
                    let needed = |id: Revision| joins.get(&id).is_some_and(|&seq| seq > through);
                    needed(*id)
                        || self
                            .groups
                            .get(&key.table)
                            .is_some_and(|g| g.members(*id).any(needed))
                });
                if !keep {
                    self.locations.remove(id);
                }
                keep
            });
            !versions.is_empty()
        });
    }
}

impl Key {
    pub(super) fn validate(&self, table: &Table) -> Result<()> {
        if self.values.len() != table.key_indices().len()
            || self.values.contains(&Atom::Null)
            || (table.implicit && !matches!(self.values.as_slice(), [Atom::Integer(_)]))
        {
            return Err(Error::InvalidChange);
        }
        for x in &self.values {
            x.validate()?;
        }
        Ok(())
    }
    pub(super) fn of(index: usize, table: &Table, row: &Row) -> Result<Self> {
        Ok(Self {
            table: index,
            values: table
                .key_indices()
                .iter()
                .map(|i| row[*i].value())
                .collect::<Result<_>>()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Projection, Schema};

    #[test]
    fn pre_move_batches_keep_their_register_dependencies_when_rows_are_rekeyed() {
        let l = Layout::compile(&Schema::new("CREATE TABLE t(k INT PRIMARY KEY, v TEXT)")).unwrap();
        let mut m = Model::default();
        let a = DeviceId([1; 16]);
        let b = DeviceId([2; 16]);
        let key = |n| Key {
            table: 0,
            values: vec![Atom::Integer(n)],
        };
        let text = |s: &str| Atom::Text(s.into());
        let mut batch = Delta::make(
            &l,
            vec![
                create(key(1), &l.tables[0], a, &[Atom::Integer(1), text("one")]).unwrap(),
                create(key(2), &l.tables[0], a, &[Atom::Integer(2), text("two")]).unwrap(),
            ],
        )
        .unwrap();
        batch.v = 1;
        let old = m.apply(&l, a, &batch.encode().unwrap()).unwrap();
        let mut legacy_edit = Delta::make(
            &l,
            vec![Mutation::Modify {
                key: key(1),
                birth: old,
                movement: None,
                cells: vec![(
                    1,
                    ColumnEdit::Set {
                        value: text("first"),
                        seen: vec![old],
                    },
                )],
            }],
        )
        .unwrap();
        legacy_edit.v = 1;
        let p = Projection::build(&l, &m).unwrap();
        let swap = crate::stage(&l, &m, &p, a, |tx| {
            tx.batch("UPDATE t SET k=3 WHERE k=1; UPDATE t SET k=1 WHERE k=2")
        })
        .unwrap()
        .1
        .unwrap();
        let (legacy, modern) = (legacy_edit.encode().unwrap(), swap.encode().unwrap());
        for order in [[(b, &legacy), (a, &modern)], [(a, &modern), (b, &legacy)]] {
            let mut replica = m.clone();
            for (author, bytes) in order {
                replica.apply(&l, author, bytes).unwrap();
            }
            let x = Projection::build(&l, &replica).unwrap();
            assert_eq!(x.visible[&key(1)][1], text("two"));
            assert_eq!(x.visible[&key(3)][1], text("first"));
            assert!(x.conflicts.is_empty());
            assert_eq!(replica.transactions, 3);
        }
    }
}
