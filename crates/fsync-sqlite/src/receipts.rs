//! Acknowledging an unchanged local tail should not require replaying a
//! large database. Match the complete ordered tail from a frozen reader.
//! Any cancellation, interleaving, changed payload, rejection or grant
//! falls back to a normal replay.
//!
//! Dropping a write while the host commits it leaves its outcome unknown.
//! The handle remembers such a write and looks for it before the next one.
use crate::{
    Database, Error, Projection, Result,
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
        // A cancelled or failed append may still reach the outbox. There is
        // no await between a successful return and the caller installing the
        // new model, so the mark can be cleared here.
        self.uncertain = Some(*blake3::hash(data).as_bytes());
        let id = self.log.append(data).await?;
        self.receipts.push(Receipt::new(device, id, data, previous));
        self.pending += 1;
        self.uncertain = None;
        Ok(())
    }

    /// Account for a write whose outcome is unknown before making another.
    /// Add nothing else to the snapshot: the user has not seen what other
    /// devices or handles did in the meantime. See [Database::refresh].
    ///
    /// A host can finish the commit even later than this check. Two writes
    /// then simply become concurrent, as if made through separate handles.
    /// That requires new text peers, since the first write may have used the
    /// next counters of the current ones.
    pub(crate) async fn recover(&mut self) -> Result<()> {
        let Some(digest) = self.uncertain else {
            return Ok(());
        };
        let device = self.log.device_id()?;
        let reader = self.log.reader().await?;
        let mut after = self.through.min(reader.verified());
        let mut saved = None;
        while saved.is_none() {
            let page = reader.read(after, 8).await?;
            let Some(last) = page.last() else { break };
            after = last.seq;
            // The payload contains a random nonce. An initial copy does not,
            // but applying the same one again has no effect.
            saved = page.into_iter().find(|e| {
                e.device == device && e.through == 0 && *blake3::hash(&e.data).as_bytes() == digest
            });
        }
        let mut next = self.replay();
        next.model.forget_peers();
        let mut view = None;
        if let Some(e) = &saved {
            let generation = reader.generation_at(e.seq).ok_or(Error::InvalidChange)?;
            next.apply(&self.layout, generation, e)?;
            next.model.release_retired(None, 0);
            view = Some(Projection::build(&self.layout, &next.model)?);
        }
        if let (Some(e), Some(view)) = (saved, view) {
            self.view = view;
            self.receipts.push(Receipt::from_entry(&e));
            self.pending += 1;
        }
        self.model = next.model;
        self.generation = next.generation;
        self.newer = next.newer;
        self.uncertain = None;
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
