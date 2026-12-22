//! An implicit rowid is local presentation, not the identity of a row.
//! Colliding SQLite-generated numbers have different birth revisions. The
//! highest retains its number. Others receive stable negative aliases. Every
//! update carries the original number AND birth, including updates prepared
//! before the collision was visible or after the winner was deleted.
use super::*;
use std::borrow::Cow;

#[derive(Default)]
pub(crate) struct Aliases {
    by_alias: BTreeMap<Key, (Key, Revision)>,
    by_birth: BTreeMap<(Key, Revision), Key>,
}

impl Aliases {
    pub fn new(layout: &Layout, model: &Model) -> Self {
        let mut result = Self::default();
        if !layout.tables.iter().any(|t| t.implicit) {
            return result;
        }
        for (key, versions) in &model.rows {
            if versions.len() < 2 || !layout.tables[key.table].implicit {
                continue;
            }
            for &rev in versions.keys().rev().skip(1) {
                let mut hash = blake3::Hasher::new_derive_key("org.fsync/sqlite/rowid/v1");
                hash.update(&rev.device).update(&rev.digest);
                if let [Atom::Integer(i)] = key.values.as_slice() {
                    hash.update(&i.to_le_bytes());
                }
                let bits = u64::from_le_bytes(hash.finalize().as_bytes()[..8].try_into().unwrap());
                let mut number = -1 - ((bits & ((1 << 52) - 1)) as i64);
                loop {
                    let alias = Key {
                        table: key.table,
                        values: vec![Atom::Integer(number)],
                    };
                    if !model.rows.contains_key(&alias) && !result.by_alias.contains_key(&alias) {
                        result.by_alias.insert(alias.clone(), (key.clone(), rev));
                        result.by_birth.insert((key.clone(), rev), alias);
                        break;
                    }
                    number = number.checked_sub(1).unwrap_or(-1);
                }
            }
        }
        result
    }
    pub fn target<'a>(
        &'a self,
        key: &'a Key,
        model: &'a Model,
    ) -> Option<(&'a Key, Revision, &'a Row)> {
        if let Some((original, rev)) = self.by_alias.get(key) {
            Some((original, *rev, model.rows.get(original)?.get(rev)?))
        } else {
            let (rev, row) = model.displayed(key, model.rows.get(key)?)?;
            Some((key, *rev, row))
        }
    }
    pub fn projected<'a>(&'a self, key: &'a Key, revision: Revision) -> &'a Key {
        if self.by_birth.is_empty() {
            return key;
        }
        self.by_birth.get(&(key.clone(), revision)).unwrap_or(key)
    }
    pub fn expand<'a>(&self, model: &'a Model) -> Result<Cow<'a, BTreeMap<Key, Versions>>> {
        if self.by_alias.is_empty() {
            return Ok(Cow::Borrowed(&model.rows));
        }
        let mut rows = model.rows.clone();
        for (alias, (original, birth)) in &self.by_alias {
            let mut row = rows
                .get_mut(original)
                .and_then(|v| v.remove(birth))
                .ok_or(Error::InvalidChange)?;
            row[0] = Cell::Register(BTreeMap::from([(*birth, alias.values[0].clone())]));
            rows.insert(alias.clone(), BTreeMap::from([(*birth, row)]));
        }
        Ok(Cow::Owned(rows))
    }
}
