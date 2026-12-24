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
            (1..=MAX_VALUE_BYTES)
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

// Inline bytes for nontrivial values are budgeted across the entire
// transaction. A valid KeyringAppend may contain 4,096 entries or 256
// log batches, individually small but well above the native write limit.
const INLINE_BUDGET: usize = 1_500_000;
const TINY: usize = 512;
const STAGE_BYTES: usize = PART * GROUP;

struct Blob {
    generation: Id,
    bytes: Vec<u8>,
    digest: blake3::Hash,
    ticket: Option<i64>,
}

#[derive(Default)]
pub(super) struct Pending {
    inline: usize,
    loaded_bytes: usize,
    loaded: HashMap<Id, Vec<u8>>,
    blobs: HashMap<Vec<u8>, Blob>,
    points: HashSet<Vec<u8>>,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Pending {
    pub(super) fn encode(
        &mut self,
        key: &[u8],
        bytes: &[u8],
        plan: &WriteRetry,
    ) -> Result<Vec<u8>> {
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(StoreError::TooLarge);
        }
        if bytes.len() < PART
            && (bytes.len() <= TINY || self.inline.saturating_add(bytes.len()) <= INLINE_BUDGET)
        {
            self.inline = self.inline.saturating_add(bytes.len());
            return Ok([&[INLINE], bytes].concat());
        }
        let digest = blake3::Hasher::new()
            .update(&(key.len() as u32).to_be_bytes())
            .update(key)
            .update(bytes)
            .finalize();
        // Include the logical key in the digest. Two equal values at
        // different keys must always have independent lifetimes.
        let (generation, ticket) = match plan.staged.get(&digest) {
            Some(&(generation, version)) => (generation, Some(version)),
            None => (
                crate::ids::random_bytes::<16>().map_err(|_| invalid("generation unavailable"))?,
                None,
            ),
        };
        self.blobs.insert(
            key.to_vec(),
            Blob {
                generation,
                bytes: bytes.to_vec(),
                digest,
                ticket,
            },
        );
        Ok([
            &[EXTERNAL][..],
            &(bytes.len() as u32).to_be_bytes(),
            &generation,
        ]
        .concat())
    }
    // Bounded fan-out for pages of sub-PART external entries. Avoid a
    // separate database round trip per entry. Never fetch an entire large
    // body merely because its index was prefetched.
    pub(super) fn prefetch<'a>(
        &mut self,
        store: &FoundationStore,
        tx: &Transaction,
        heads: impl Iterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Result<()> {
        let mut pending = Vec::new();
        for (key, head) in heads {
            // Point prefetch mixes maps and counters. The first byte of
            // an unframed little-endian counter is not a value tag.
            if head.first() != Some(&EXTERNAL)
                || Table::from_id(key[ROOT_LEN])
                    .is_none_or(|t| t.kind() != crate::store::TableKind::Map)
                || self.blobs.contains_key(key)
            {
                continue;
            }
            let n = length(head)?;
            if n > PART || self.loaded_bytes + n > MAX_VALUE_BYTES {
                continue;
            }
            let generation = *id(&head[5..])?;
            if self.loaded.contains_key(&generation) {
                continue;
            }
            self.loaded_bytes += n;
            pending.push((generation, n));
        }
        for group in pending.chunks(128) {
            let reads = group
                .iter()
                .map(|(generation, _)| tx.get(&store.part(generation, 0), false))
                .collect::<Vec<_>>();
            for (&(generation, size), read) in group.iter().zip(reads) {
                let bytes = block_on(read).map_err(classify)?.ok_or_else(corrupt)?;
                if bytes.len() != size {
                    return Err(corrupt());
                }
                self.loaded.insert(generation, bytes.to_vec());
            }
        }
        Ok(())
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
        if let Some(Blob {
            generation: current,
            bytes: body,
            ..
        }) = self.blobs.get(key)
        {
            if current != generation || body.len() != size {
                return Err(corrupt());
            }
            return Ok(body.clone());
        }
        if let Some(bytes) = self.loaded.get(generation) {
            if bytes.len() != size {
                return Err(corrupt());
            }
            return Ok(bytes.clone());
        }
        // The immutable head specifies the exact number of body keys.
        // Read a wave of known keys at once instead of paging sequentially
        // through a range in iterator mode.
        let mut data = Vec::with_capacity(size);
        let count = size.div_ceil(PART);
        for start in (0..count).step_by(GROUP) {
            let reads = (start..count.min(start + GROUP))
                .map(|i| tx.get(&store.part(generation, i), false))
                .collect::<Vec<_>>();
            for read in reads {
                let bytes = block_on(read).map_err(classify)?.ok_or_else(corrupt)?;
                if bytes.len() != PART.min(size - data.len()) {
                    return Err(corrupt());
                }
                data.extend_from_slice(&bytes);
            }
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

    pub(super) fn finish(
        self,
        store: &FoundationStore,
        tx: &Transaction,
        plan: &mut WriteRetry,
    ) -> Result<()> {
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
        // Account for all reverse-index and ticket mutations before using
        // remaining headroom for bodies in the same native transaction.
        for (key, blob) in &self.blobs {
            if active.insert(key[ROOT_LEN]) {
                tx.set(&store.key(SPILLS, &[key[ROOT_LEN]]), &[]);
            }
            tx.set(&owner(key.clone()), &blob.generation);
        }
        let mut budget = 8_000_000usize
            .saturating_sub(block_on(tx.get_approximate_size()).map_err(classify)? as usize)
            .saturating_sub(self.blobs.len() * 256);
        let mut stage = Vec::new();
        let mut existing = Vec::new();
        for blob in self.blobs.into_values() {
            if let Some(version) = blob.ticket {
                existing.push((blob.digest, store.ticket(version, &blob.generation)));
                continue;
            }
            let size = blob.bytes.len() + blob.bytes.len().div_ceil(PART) * 128;
            if size <= budget {
                store.parts(tx, &blob.generation, 0, &blob.bytes);
                budget -= size;
            } else {
                stage.push(blob);
            }
        }
        // An expired generation must never be published. Reading its
        // ticket also conflicts with reclamation after this read version.
        let mut expired = false;
        for group in existing.chunks(512) {
            let reads = group
                .iter()
                .map(|(_, k)| tx.get(k, false))
                .collect::<Vec<_>>();
            for ((digest, k), read) in group.iter().zip(reads) {
                if block_on(read).map_err(classify)?.is_some() {
                    tx.clear(k);
                } else {
                    plan.staged.remove(digest);
                    expired = true;
                }
            }
        }
        if expired {
            return Err(StoreError::Conflict);
        }
        store.stage_all(tx, &stage, plan)
    }
}

impl FoundationStore {
    fn part(&self, generation: &Id, index: usize) -> Vec<u8> {
        let mut key = self.key(BODY, generation);
        key.extend_from_slice(&(index as u16).to_be_bytes());
        key
    }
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

    fn ticket(&self, version: i64, generation: &Id) -> Vec<u8> {
        self.key(ORPHAN, &[&version.to_be_bytes()[..], generation].concat())
    }

    // Each staged body is invisible until the original transaction publishes
    // the head and clears its ticket. Protect the empty generation prefix
    // key from a concurrent reaper's range clear. Staging only writes keys
    // strictly below that prefix, so it cannot conflict with the parent.
    fn protect(&self, parent: &Transaction, generation: &Id) -> Result<()> {
        let key = self.key(BODY, generation);
        let mut end = key.clone();
        end.push(0);
        parent
            .add_conflict_range(&key, &end, foundationdb::options::ConflictRangeType::Read)
            .map_err(classify)
    }

    fn stage_all(
        &self,
        parent: &Transaction,
        mut blobs: &[Blob],
        plan: &mut WriteRetry,
    ) -> Result<()> {
        if blobs.is_empty() {
            return Ok(());
        }
        let version = block_on(parent.get_read_version()).map_err(classify)?;
        while let Some(first) = blobs.first() {
            let count = if first.bytes.len() > STAGE_BYTES {
                self.stage(parent, &first.generation, &first.bytes)?;
                1
            } else {
                // Pack multiple values in one transport transaction. The
                // 512-row cap also bounds the number of ticket mutations.
                let mut left = STAGE_BYTES;
                let mut n = 0;
                for b in blobs.iter().take(512) {
                    if b.bytes.len() > left {
                        break;
                    }
                    self.protect(parent, &b.generation)?;
                    left -= b.bytes.len();
                    n += 1;
                }
                self.retry(|tx| {
                    for b in &blobs[..n] {
                        tx.set(&self.ticket(version, &b.generation), &[]);
                        self.parts(tx, &b.generation, 0, &b.bytes);
                    }
                    Ok(())
                })?;
                for b in &blobs[..n] {
                    parent.clear(&self.ticket(version, &b.generation));
                }
                n
            };
            for b in &blobs[..count] {
                plan.staged.insert(b.digest, (b.generation, version));
            }
            blobs = &blobs[count..];
        }
        Ok(())
    }

    fn stage(&self, parent: &Transaction, generation: &Id, data: &[u8]) -> Result<()> {
        let version = block_on(parent.get_read_version()).map_err(classify)?;
        let ticket = self.ticket(version, generation);
        self.protect(parent, generation)?;
        for (i, group) in data.chunks(STAGE_BYTES).enumerate() {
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
    pub(super) fn cleanup_orphans(&self) -> Result<usize> {
        let count = self.retry(|tx| {
            self.fence(tx)?;
            let version = block_on(tx.get_read_version()).map_err(classify)?;
            self.reap_parts(tx, (version - 60_000_000).max(0))
        })?;
        self.shared
            .reclaimed
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(count)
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
    #[test]
    #[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
    fn retry_reuses_only_live_tickets_for_the_same_key_and_bytes() -> Result<()> {
        let store = super::super::tests::open()?;
        let data = vec![4u8; 9 * 1024 * 1024];
        let mut plan = WriteRetry::default();
        let change = store.key(Table::Host.id(), b"interference");
        let attempt = |plan: &mut WriteRetry, conflict: bool| {
            store.write_attempt(plan, &mut |tx| {
                tx.get(Table::Host, b"interference")?;
                tx.put(Table::Log, b"value", &data)?;
                if conflict {
                    store.retry(|other| {
                        other.set(&change, &[INLINE]);
                        Ok(())
                    })?;
                }
                Ok(())
            })
        };
        assert!(matches!(
            attempt(&mut plan, true),
            Err(StoreError::Conflict)
        ));
        assert_eq!(plan.staged.len(), 1);
        let first = plan.staged.clone();
        assert!(matches!(
            attempt(&mut plan, true),
            Err(StoreError::Conflict)
        ));
        assert_eq!(first, plan.staged);
        assert_eq!(store.retry(|tx| store.reap_parts(tx, i64::MAX))?, 1);
        assert!(matches!(
            attempt(&mut plan, false),
            Err(StoreError::Conflict)
        ));
        assert!(plan.staged.is_empty());
        attempt(&mut plan, false)?;
        assert_ne!(first, plan.staged);
        assert_eq!(store.retry(|tx| store.reap_parts(tx, i64::MAX))?, 0);
        store.read(&mut |tx| {
            assert_eq!(
                tx.get(Table::Log, b"value")?.as_deref(),
                Some(data.as_slice())
            );
            Ok(())
        })
    }
}
