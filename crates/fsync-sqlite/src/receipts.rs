//! Acknowledging an unchanged local tail should not require replaying a
//! large database. Match the complete ordered tail from a frozen reader.
//! Any cancellation, interleaving, changed payload, rejection or grant
//! falls back to a normal replay.
use crate::{
    Database, Result,
    basis::{Basis, Tag},
};
use fsync_client::{
    DeviceId,
    streams::{Entry, EntryId, StreamReader},
};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub tag: Tag,
    pub previous: Option<Tag>,
}
impl Receipt {
    pub fn from_entry(e: &Entry) -> Self {
        Self::new(e.device, e.id, &e.data, Basis::predecessor(&e.data))
    }
    fn new(device: DeviceId, id: EntryId, data: &[u8], previous: Option<Tag>) -> Self {
        let mut h = blake3::Hasher::new_derive_key("org.fsync/sqlite/receipt/v1");
        h.update(&device.0).update(&id).update(data);
        Self {
            tag: *h.finalize().as_bytes(),
            previous,
        }
    }
}

impl Database {
    pub(crate) async fn enqueue(&mut self, data: &[u8]) -> Result<()> {
        let device = self.log.device_id()?;
        let previous = Basis::predecessor(data);
        let id = self.log.append(data).await?;
        self.receipts.push(Receipt::new(device, id, data, previous));
        self.pending += 1;
        Ok(())
    }

    pub(crate) async fn acknowledge(&mut self, reader: &StreamReader) -> Result<bool> {
        if self.through > reader.verified()
            || self.current != reader.history_generation()
            || self.pending != self.receipts.len()
            || self.rejected.iter().any(|e| e.pending)
        {
            return Ok(false);
        }
        let mut after = self.through;
        let mut count = 0;
        let mut confirmed = Vec::new();
        loop {
            let page = reader.read(after, 8).await?;
            if page.is_empty() {
                break;
            }
            for e in page {
                if e.through != 0 || self.receipts.get(count) != Some(&Receipt::from_entry(&e)) {
                    return Ok(false);
                }
                if !e.pending {
                    confirmed.push(e.seq);
                }
                after = e.seq;
                count += 1;
            }
        }
        if count != self.pending {
            return Ok(false);
        }
        self.receipts.drain(..confirmed.len());
        self.pending -= confirmed.len();
        self.confirmed.extend(confirmed);
        self.through = reader.verified();
        self.log = reader.guarded();
        Ok(true)
    }
}
