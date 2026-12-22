//! Historical transaction inspection. The live database retains only a u64
//! sequence per acknowledged event in addition to its normal reduction state.
//! Requested pages are opened on demand from an authenticated stream reader.
use crate::{
    Database, Delta, Error, Historical, Rejection, Result, basis::verified, history::Replay,
    model::baseline,
};
use fsync_client::{
    AccountId, DeviceId,
    streams::{Entry, EntryId, StreamReader},
};

/// Row operations described by the writer. A concurrent deletion can make
/// a valid edit ineffective in the merged database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Changes {
    /// A standalone copy used to seed, import or migrate a database.
    pub initial: bool,
    /// A baseline shared explicitly after an access change.
    pub publication: bool,
    /// New rows, including replacements and initial copies.
    pub inserted: usize,
    /// Modifications to existing rows.
    pub updated: usize,
    /// Removed keys, including a removal followed by reuse of a key.
    pub deleted: usize,
    /// Decisions to keep one of several independent inserts.
    pub selected: usize,
    /// Decisions to combine all observed inserts on one key.
    pub combined: usize,
}

/// Summary of a complete, verified SQLite event. The sequence is a stable
/// space cursor, not a sequential SQLite transaction number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Signed log position.
    pub seq: u64,
    /// Identity of the signing account.
    pub account: AccountId,
    /// Identity of the signing device.
    pub device: DeviceId,
    /// Stable entry ID scoped to the signing device.
    pub id: EntryId,
    /// Sharing period of this change.
    pub generation: u32,
    /// Size of the unencrypted logical payload in bytes.
    pub bytes: usize,
    /// Operations, if the payload uses this schema.
    pub changes: Option<Changes>,
    /// Why this transaction was excluded from the merged projection.
    pub rejected: Option<Rejection>,
    /// A baseline or a change containing causal context. A missing dependency
    /// can still prevent reconstruction of the writer's view.
    pub authored: bool,
}

impl Database {
    /// Total verified events visible to this handle, including skipped and
    /// identical repeated seeds. Excludes pending writes. Call [Self::refresh]
    /// after an acknowledgement or space change.
    pub fn history_len(&self) -> usize {
        self.confirmed.len()
    }

    fn describe(&self, reader: &StreamReader, e: &Entry) -> Result<Change> {
        let mut authored = false;
        let changes = if matches!(e.data.first(), Some(0x84..=0x86)) {
            let info = baseline::summary(&self.layout, &e.data);
            authored = info.is_some();
            info
        } else if let Ok(delta) = Delta::decode(&e.data, &self.layout) {
            authored = delta.basis.is_some();
            Some(delta.changes())
        } else {
            None
        };
        Ok(Change {
            seq: e.seq,
            account: e.account,
            device: e.device,
            id: e.id,
            bytes: e.data.len(),
            generation: reader.generation_at(e.seq).ok_or(Error::Stale)?,
            changes,
            authored,
            rejected: self
                .rejected
                .iter()
                .find(|r| !r.pending && r.seq == e.seq)
                .map(|r| r.reason),
        })
    }

    /// Verified database transactions, newest first. Pass None for the first
    /// page, then the previous page's last position (exclusive). Limit 1–64.
    /// The cursor includes unrelated space writes, so gaps are normal.
    pub async fn history(&self, before: Option<u64>, limit: usize) -> Result<Vec<Change>> {
        if !(1..=64).contains(&limit) {
            return Err(Error::Query(
                "History pages must contain between 1 and 64 transactions".into(),
            ));
        }
        let end = before.map_or(self.confirmed.len(), |pos| {
            self.confirmed.partition_point(|&seq| seq < pos)
        });
        let keys = &self.confirmed[end.saturating_sub(limit)..end];
        let Some(&first) = keys.first() else {
            return Ok(vec![]);
        };
        let reader = self.log.reader().await?;
        let mut cursor = first - 1;
        let mut page = Vec::with_capacity(keys.len());
        while page.len() < keys.len() {
            let entries = reader.read(cursor, keys.len() - page.len()).await?;
            if entries.is_empty() {
                return Err(Error::Stale);
            }
            for e in entries {
                if e.pending || keys[page.len()] != e.seq {
                    return Err(Error::Stale);
                }
                cursor = e.seq;
                page.push(self.describe(&reader, &e)?);
            }
        }
        page.reverse();
        Ok(page)
    }

    /// Reconstruct the state an individual writer saved, before reconciling
    /// concurrent edits. This is a local, read-only recovery tool. A writer
    /// describes its own inputs, so use [Self::at] to inspect the verified
    /// merged prefix. Neither view runs SQL supplied by another device.
    ///
    /// A baseline returns its own rows. An edit is replayed over the writer's
    /// verified prefix and exact, ordered queue of locally observed writes.
    /// If a required write was discarded the call fails rather than guessing.
    pub async fn as_written(&self, seq: u64) -> Result<Historical> {
        if self.confirmed.binary_search(&seq).is_err() {
            return Err(Error::Stale);
        }
        let reader = self.log.reader().await?;
        let e = verified(&reader, seq).await?;
        let generation = reader.generation_at(seq).ok_or(Error::Stale)?;
        let state = if matches!(e.data.first(), Some(0x84..=0x86)) {
            let mut state = Replay::default();
            state.apply(&self.layout, generation, &e)?;
            state
        } else {
            let basis = Delta::decode(&e.data, &self.layout)?
                .basis
                .ok_or(Error::UnavailableBasis)?;
            basis.restore(&self.layout, &reader, &e, generation).await?
        };
        self.historical(seq, state)
    }
}
