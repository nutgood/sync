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

impl Mutation {
    /// Express every key and register the way SQLite will store it.
    pub(super) fn canonical(&mut self, table: &Table) {
        let address = |key: &mut Key| {
            let raw = Key {
                table: key.table,
                values: std::mem::take(&mut key.values),
            };
            *key = raw.canonical(table);
        };
        let register = |i: usize, edit: &mut ColumnEdit| {
            if let ColumnEdit::Set { value, .. } = edit {
                *value = table.canonical(i, std::mem::replace(value, Atom::Null));
            }
        };
        match self {
            Self::Create { key, cells, .. } => {
                address(key);
                for (i, edit) in cells.iter_mut().enumerate() {
                    register(i, edit);
                }
            }
            Self::Modify {
                key,
                cells,
                movement,
                ..
            } => {
                address(key);
                for (i, edit) in cells {
                    register(*i, edit);
                }
                if let Some(movement) = movement {
                    address(&mut movement.to);
                }
            }
            Self::Select { key, .. } | Self::Combine { key, .. } | Self::Delete { key, .. } => {
                address(key);
            }
        }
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
    /// The address of this row in SQL. Older or unusual writers can send a
    /// REAL that SQLite turns into an integer. Derive identities beforehand.
    pub(super) fn canonical(mut self, table: &Table) -> Self {
        for (i, value) in table.key_indices().into_iter().zip(&mut self.values) {
            *value = table.canonical(i, std::mem::replace(value, Atom::Null));
        }
        self
    }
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

    // A register or key that another SQLite version left as a REAL.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn events_with_a_real_in_an_integer_column_are_visible_and_editable() {
        let l = Layout::compile(&Schema::new(
            "CREATE TABLE t(k NUMERIC PRIMARY KEY, i INTEGER, r REAL)",
        ))
        .unwrap();
        let low = Atom::Real((i64::MIN as f64).to_bits());
        let zero = Atom::Real(0);
        let a = DeviceId([1; 16]);
        let key = |k: &Atom| Key {
            table: 0,
            values: vec![k.clone()],
        };
        let row = |k: &Atom, i: &Atom| {
            create(key(k), &l.tables[0], a, &[k.clone(), i.clone(), i.clone()]).unwrap()
        };
        let rows = vec![row(&zero, &low), row(&low, &zero)];
        let raw = |v, ops| {
            let mut d = Delta::make(&l, ops).unwrap();
            d.v = v;
            d.encode().unwrap()
        };
        let start = Rows::from([
            (key(&zero), vec![zero.clone(), low.clone(), low.clone()]),
            (key(&low), vec![low.clone(), zero.clone(), zero.clone()]),
        ]);
        let start = baseline::encode(&l, 0, &start, &Default::default()).unwrap();
        for first in [raw(2, rows), start] {
            let mut m = Model::default();
            m.apply_event(&l, a, 0, &first).unwrap();
            let p = Projection::build(&l, &m).unwrap();
            assert!(p.conflicts.is_empty(), "{:?}", p.conflicts);
            let sql = "SELECT k,i,r FROM t ORDER BY k";
            let (int, real) = (Value::Integer, Value::Real);
            assert_eq!(
                p.db.one(sql, [], true).unwrap().rows,
                [
                    [int(i64::MIN), int(0), real(0.0)],
                    [int(0), int(i64::MIN), real(i64::MIN as f64)]
                ]
            );
            let (_, edit) = crate::stage(&l, &m, &p, a, |tx| {
                tx.batch("DELETE FROM t WHERE k<0; UPDATE t SET k=3,i=4")
            })
            .unwrap();
            m.apply(&l, a, &edit.unwrap().encode().unwrap()).unwrap();
            let p = Projection::build(&l, &m).unwrap();
            assert_eq!(
                p.db.one(sql, [], true).unwrap().rows,
                [[int(3), int(4), real(i64::MIN as f64)]]
            );
        }
        // Version 1 derives the identity of a row from its original key.
        let mut m = Model::default();
        let old = m.apply(&l, a, &raw(1, vec![row(&zero, &zero)])).unwrap();
        let edit = Mutation::Modify {
            key: key(&zero),
            birth: old,
            movement: None,
            cells: vec![(
                1,
                ColumnEdit::Set {
                    value: Atom::Integer(8),
                    seen: vec![old],
                },
            )],
        };
        m.apply(&l, a, &raw(1, vec![edit])).unwrap();
        let p = Projection::build(&l, &m).unwrap();
        assert_eq!(p.visible[&key(&Atom::Integer(0))][1], Atom::Integer(8));
        // A negative zero never had a valid encoding.
        let negative = Atom::Real((-0.0f64).to_bits());
        let bad = raw(2, vec![row(&Atom::Integer(9), &negative)]);
        assert!(matches!(m.apply(&l, a, &bad), Err(Error::InvalidChange)));
    }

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
