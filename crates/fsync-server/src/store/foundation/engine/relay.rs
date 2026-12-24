//! Ordered effects use the native commit version, transaction position
//! within that version and an ordinal. Cursor advances and retention use
//! this same ordering. LIVE payloads never enter a mutation.

use super::*;
use crate::store::Signal;
use bytes::Bytes;
use foundationdb::options::{ConflictRangeType, MutationType};

const LOG: u8 = 0xd5;
const FLOOR: u8 = 0xd6;
const VOLATILE: u8 = 0xd7;
const PAGE: usize = 512;
const BUDGET: usize = 2 * 1024 * 1024;

impl Tx<'_> {
    pub(super) fn signal(&mut self, signal: Signal<'_>) -> Result<()> {
        match signal {
            Signal::Ordered(parts) => {
                for part in parts {
                    if part.len() > 90_000 {
                        return Err(invalid("replica event exceeds one value"));
                    }
                    let mut k = self.store.key(LOG, &[0xff; 10]);
                    k.extend_from_slice(&self.next_event.to_be_bytes());
                    // The last four bytes tell libfdb_c where to insert
                    // the 10-byte versionstamp. They aren't stored.
                    k.extend_from_slice(&(TABLE_START as u32).to_le_bytes());
                    self.raw
                        .atomic_op(&k, part, MutationType::SetVersionstampedKey);
                    self.next_event = self
                        .next_event
                        .checked_add(1)
                        .ok_or_else(|| invalid("event ordinal overflow"))?;
                }
            }
            Signal::Live { message, .. } => {
                let active = self.store.current()?;
                if message.len() > 70_000 || !message.starts_with(&active.id().to_be_bytes()) {
                    return Err(StoreError::Interrupted);
                }
                // A read-only commit would skip conflict validation for the
                // session and space authorization that preceded this call.
                // A write conflict range forces validation without storing data.
                let (lo, hi) = prefix_range(&self.store.key(VOLATILE, &active.id().to_be_bytes()));
                self.raw
                    .add_conflict_range(&lo, &hi, ConflictRangeType::Write)
                    .map_err(classify)?;
                self.live.push(Bytes::copy_from_slice(message));
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Cursor {
    next: Vec<u8>,
    pub version: i64,
}

pub(crate) struct Page {
    pub cursor: Cursor,
    pub records: Vec<Vec<u8>>,
    pub caught_up: bool,
}

impl FoundationStore {
    pub(crate) fn after(&self, version: i64) -> Cursor {
        Cursor {
            next: self.key(LOG, &version.saturating_add(1).to_be_bytes()),
            version,
        }
    }

    pub(crate) fn poll(&self, start: &Cursor) -> Result<Page> {
        // A rejected read is safe to retry from precisely the same cursor.
        // The caller bounds the whole retry loop. Fences and retention
        // gaps still interrupt the session immediately.
        poll_from(start, |cursor| self.poll_once(cursor))
    }

    fn poll_once(&self, start: &Cursor) -> Result<Page> {
        let tx = self.begin_with_timeout(membership::CONTROL_TIMEOUT_MS)?;
        self.fence(&tx)?;
        let version = block_on(tx.get_read_version()).map_err(classify)?;
        if version < start.version
            || get(&tx, &self.key(FLOOR, &[]))?.is_some_and(|floor| start.next < floor)
        {
            return Err(StoreError::Interrupted);
        }
        let mut cursor = self.after(version);
        let mut records = Vec::new();
        let mut total = 0;
        let mut caught_up = true;
        walk(
            &tx,
            start.next.clone(),
            cursor.next.clone(),
            PAGE,
            false,
            |key, value| {
                if key.len() != TABLE_START + 14 {
                    return Err(invalid("malformed relay versionstamp"));
                }
                records.push(value.to_vec());
                total += value.len();
                if total >= BUDGET || records.len() >= PAGE {
                    cursor.next = key.to_vec();
                    cursor.next.push(0);
                    caught_up = false;
                    return Ok(false);
                }
                Ok(true)
            },
        )?;
        Ok(Page {
            cursor,
            records,
            caught_up,
        })
    }

    pub(crate) fn expire_relay(&self, before: i64) -> Result<()> {
        if before <= 0 {
            return Ok(());
        }
        self.retry(|tx| {
            self.fence(tx)?;
            let floor = self.key(FLOOR, &[]);
            let end = self.key(LOG, &before.to_be_bytes());
            if get(tx, &floor)?.is_none_or(|prev| prev < end) {
                tx.clear_range(&self.key(LOG, &[]), &end);
                tx.set(&floor, &end);
            }
            Ok(())
        })
    }
}

fn poll_from(start: &Cursor, mut read: impl FnMut(&Cursor) -> Result<Page>) -> Result<Page> {
    retry(|| read(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_poll_rejections_retry_the_same_position() -> Result<()> {
        let start = Cursor {
            next: vec![3, 1, 2],
            version: 99,
        };
        let mut errors = [1009, 1037, 1078, 1213].into_iter();
        let result = poll_from(&start, |pos| {
            assert_eq!(pos.next, [3, 1, 2]);
            assert_eq!(pos.version, 99);
            if let Some(code) = errors.next() {
                return Err(classify(FdbError::from_code(code)));
            }
            Ok(Page {
                cursor: pos.clone(),
                records: vec![vec![4]],
                caught_up: true,
            })
        })?;
        assert_eq!(result.records, [vec![4]]);
        Ok(())
    }
}
