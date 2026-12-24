//! Split map values without exposing intermediate protocol state. Small values
//! live inline. A larger value has an immutable, random generation and exactly
//! one visible head. The sparse reverse index makes range deletes independent
//! of how much data the deleted rows contain.

use super::*;
use crate::store::MAX_VALUE_BYTES;
use std::collections::HashSet;

const PART: usize = 90_000;
const INLINE: u8 = 0;
const EXTERNAL: u8 = 1;
const SPILLS: u8 = 0xf0;
const BODY: u8 = 0xf1;
const ORPHAN: u8 = 0xf2;
const GROUP: usize = 32;
type Id = [u8; 16];

fn corrupt() -> StoreError {
    StoreError::Corrupt {
        table: "foundationdb",
        msg: "invalid multipart metadata".into(),
    }
}

fn id(value: &[u8]) -> Result<&Id> {
    value.try_into().map_err(|_| corrupt())
}

pub(super) fn length(value: &[u8]) -> Result<usize> {
    match value.split_first() {
        Some((&INLINE, rest)) => Ok(rest.len()),
        Some((&EXTERNAL, rest)) if rest.len() == 20 => {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            (PART..=MAX_VALUE_BYTES)
                .contains(&len)
                .then_some(len)
                .ok_or_else(corrupt)
        }
        _ => Err(corrupt()),
    }
}

// The lower 7 bits identify the table. This projection preserves the
// ordering of bounds, including the exclusive upper end of the table.
fn owner(mut key: Vec<u8>) -> Vec<u8> {
    key[ROOT_LEN] |= 0x80;
    key
}

#[derive(Default)]
pub(super) struct Pending {
    blobs: HashMap<Vec<u8>, (Id, Vec<u8>)>,
    points: HashSet<Vec<u8>>,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Pending {
    pub(super) fn encode(&mut self, key: &[u8], bytes: &[u8]) -> Result<Vec<u8>> {
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(invalid("metadata value exceeds 40 MiB"));
        }
        if bytes.len() < PART {
            return Ok([&[INLINE], bytes].concat());
        }
        let generation =
            crate::ids::random_bytes::<16>().map_err(|_| invalid("generation unavailable"))?;
        self.blobs
            .insert(key.to_vec(), (generation, bytes.to_vec()));
        Ok([
            &[EXTERNAL][..],
            &(bytes.len() as u32).to_be_bytes(),
            &generation,
        ]
        .concat())
    }

    pub(super) fn decode(
        &self,
        store: &FoundationStore,
        tx: &Transaction,
        key: &[u8],
        head: &[u8],
    ) -> Result<Vec<u8>> {
        let size = length(head)?;
        if head[0] == INLINE {
            return Ok(head[1..].to_vec());
        }
        let generation = id(&head[5..])?;
        if let Some((current, body)) = self.blobs.get(key) {
            if current != generation || body.len() != size {
                return Err(corrupt());
            }
            return Ok(body.clone());
        }
        let prefix = store.key(BODY, generation);
        let (lo, hi) = prefix_range(&prefix);
        let mut data = Vec::with_capacity(size);
        walk(tx, lo, hi, size.div_ceil(PART) + 1, false, |key, bytes| {
            let i = (data.len() / PART) as u16;
            if key[prefix.len()..] != i.to_be_bytes()
                || bytes.len() != PART.min(size - data.len())
                || bytes.is_empty()
            {
                return Err(corrupt());
            }
            data.extend_from_slice(bytes);
            Ok(true)
        })?;
        if data.len() != size {
            return Err(corrupt());
        }
        Ok(data)
    }

    pub(super) fn replace(&mut self, key: &[u8], old: Option<&Option<Vec<u8>>>) {
        self.blobs.remove(key);
        if !matches!(old, Some(None)) && !matches!(old, Some(Some(v)) if v.first() == Some(&INLINE))
        {
            self.points.insert(key.to_vec());
        }
    }

    pub(super) fn clear(&mut self, lo: &[u8], hi: &[u8]) {
        self.blobs
            .retain(|k, _| k.as_slice() < lo || k.as_slice() >= hi);
        self.ranges.push((lo.to_vec(), hi.to_vec()));
    }

    pub(super) fn finish(self, store: &FoundationStore, tx: &Transaction) -> Result<()> {
        if self.blobs.is_empty() && self.points.is_empty() && self.ranges.is_empty() {
            return Ok(());
        }
        // Only tables that have ever held multipart values need an owner
        // lookup on a blind overwrite. This predicate conflicts with the
        // first spill, even if that write came from a different replica.
        let (a, b) = prefix_range(&store.key(SPILLS, &[]));
        let mut active = HashSet::new();
        for (key, _) in range(tx, a, b, 128, false)? {
            active.insert(*key.get(TABLE_START).ok_or_else(corrupt)?);
        }
        let mut points = self
            .points
            .into_iter()
            .filter(|key| active.contains(&key[ROOT_LEN]))
            .map(owner);
        loop {
            let reads: Vec<_> = points
                .by_ref()
                .take(512)
                .map(|k| (tx.get(&k, false), k))
                .collect();
            if reads.is_empty() {
                break;
            }
            for (read, key) in reads {
                if let Some(v) = block_on(read).map_err(classify)? {
                    store.clear_body(tx, id(&v)?);
                    tx.clear(&key);
                }
            }
        }
        for (lo, hi) in self.ranges {
            if !active.contains(&lo[ROOT_LEN]) {
                continue;
            }
            let (lo, hi) = (owner(lo), owner(hi));
            walk(
                tx,
                lo.clone(),
                hi.clone(),
                i32::MAX as usize,
                false,
                |_, v| {
                    store.clear_body(tx, id(v)?);
                    Ok(true)
                },
            )?;
            tx.clear_range(&lo, &hi);
        }
        if self.blobs.is_empty() {
            return Ok(());
        }
        let mut budget = 8_000_000usize
            .saturating_sub(block_on(tx.get_approximate_size()).map_err(classify)? as usize);
        for (key, (generation, bytes)) in self.blobs {
            if active.insert(key[ROOT_LEN]) {
                tx.set(&store.key(SPILLS, &[key[ROOT_LEN]]), &[]);
            }
            tx.set(&owner(key), &generation);
            let size = bytes.len() + bytes.len().div_ceil(PART) * 128;
            if size <= budget {
                store.parts(tx, &generation, 0, &bytes);
                budget -= size;
            } else {
                store.stage(tx, &generation, &bytes)?;
            }
        }
        Ok(())
    }
}

impl FoundationStore {
    fn parts(&self, tx: &Transaction, generation: &Id, start: usize, data: &[u8]) {
        let mut key = self.key(BODY, generation);
        for (i, part) in data.chunks(PART).enumerate() {
            key.truncate(TABLE_START + generation.len());
            key.extend_from_slice(&((start + i) as u16).to_be_bytes());
            tx.set(&key, part);
        }
    }

    fn clear_body(&self, tx: &Transaction, generation: &Id) {
        let (lo, hi) = prefix_range(&self.key(BODY, generation));
        tx.clear_range(&lo, &hi);
    }

    // The large body cannot fit in one native transaction. It is invisible
    // until the original transaction publishes its head AND clears the
    // orphan ticket. The parent reads a guard inside the generation prefix,
    // never written by staging. A concurrent reaper clearing that prefix
    // conflicts with publication. Neither time nor a cleanup delay is a lock.
    fn stage(&self, parent: &Transaction, generation: &Id, data: &[u8]) -> Result<()> {
        let version = block_on(parent.get_read_version()).map_err(classify)?;
        let ticket = self.key(ORPHAN, &[&version.to_be_bytes()[..], generation].concat());
        get(parent, &self.key(BODY, generation))?;
        for (i, group) in data.chunks(PART * GROUP).enumerate() {
            self.retry(|tx| {
                if i == 0 {
                    tx.set(&ticket, &[]);
                } else if get(tx, &ticket)?.is_none() {
                    return Err(StoreError::Superseded);
                }
                self.parts(tx, generation, i * GROUP, group);
                Ok(())
            })?;
        }
        parent.clear(&ticket);
        Ok(())
    }

    /// Reclaim one bounded page of unpublished bodies. The grace interval is
    /// in database versions. Correctness is protected by conflicts, even
    /// across a large jump of the cluster version.
    pub fn cleanup_orphans(&self) -> Result<usize> {
        self.retry(|tx| {
            let version = block_on(tx.get_read_version()).map_err(classify)?;
            self.reap_parts(tx, (version - 60_000_000).max(0))
        })
    }

    fn reap_parts(&self, tx: &Transaction, before: i64) -> Result<usize> {
        let lo = self.key(ORPHAN, &[]);
        let hi = self.key(ORPHAN, &before.to_be_bytes());
        let expired = range(tx, lo, hi, 128, false)?;
        for (ticket, _) in &expired {
            let generation = id(ticket.get(TABLE_START + 8..).ok_or_else(corrupt)?)?;
            self.clear_body(tx, generation);
            tx.clear(ticket);
        }
        Ok(expired.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
    fn orphan_cleanup_cannot_race_publication() -> Result<()> {
        let store = FoundationStore::open(&FoundationConfig {
            cluster_file: Some(
                std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
                    .unwrap()
                    .into(),
            ),
            prefix: Some(hex::encode(crate::ids::random_bytes::<8>().unwrap())),
            ..Default::default()
        })?;
        let marker = store.key(Table::Host.id(), b"published");
        let generation = [11; 16];
        let data = vec![42; 2 * PART];
        let parent = store.begin()?;
        store.stage(&parent, &generation, &data)?;
        parent.set(&marker, b"yes");
        assert_eq!(store.retry(|tx| store.reap_parts(tx, i64::MAX))?, 1);
        assert!(matches!(commit(parent), Err(StoreError::Conflict)));
        assert!(get(&store.begin()?, &marker)?.is_none());
        let bodies = || {
            let (lo, hi) = prefix_range(&store.key(BODY, &[]));
            Ok::<_, StoreError>(range(&store.begin()?, lo, hi, 10, false)?.len())
        };
        assert_eq!(bodies()?, 0);

        let parent = store.begin()?;
        store.stage(&parent, &[12; 16], &data)?;
        parent.set(&marker, b"yes");
        let reaper = store.begin()?;
        assert_eq!(store.reap_parts(&reaper, i64::MAX)?, 1);
        commit(parent)?;
        assert!(matches!(commit(reaper), Err(StoreError::Conflict)));
        assert_eq!(store.retry(|tx| store.reap_parts(tx, i64::MAX))?, 0);
        assert_eq!(bodies()?, 2);
        Ok(())
    }
}
