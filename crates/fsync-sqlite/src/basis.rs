//! Recovering a writer's view after a concurrent change. An authored edit
//! records a verified cursor and the identities of the queued edits it saw.
//! These hints do not influence conflict resolution or grant any authority.
//! A chain of thousands of consecutive offline edits needs a single span.
//! Interleaved handles and cancellations can split a tail into several spans.
use crate::{Database, Error, Layout, Result, history::Replay, receipts::Receipt};
use fsync_client::streams::{Entry, StreamReader};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) type Tag = [u8; 32];

#[derive(Serialize, Deserialize)]
struct Span(u64, #[serde(with = "serde_bytes")] Tag);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Basis {
    pub through: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tail: Vec<Span>,
}

impl Basis {
    pub fn capture(db: &Database) -> Self {
        let mut tail: Vec<Span> = vec![];
        for receipt in &db.receipts {
            if let Some(Span(n, last)) = tail.last_mut()
                && receipt.previous == Some(*last)
            {
                *n += 1;
                *last = receipt.tag;
            } else {
                tail.push(Span(1, receipt.tag));
            }
        }
        Self {
            through: db.through,
            tail,
        }
    }
    pub fn previous(&self) -> Option<Tag> {
        self.tail.last().map(|s| s.1)
    }
    // A receipt only needs one link. Do not retain the changeset or
    // deserialize its potentially large cell values a second time.
    pub fn predecessor(data: &[u8]) -> Option<Tag> {
        #[derive(Deserialize)]
        struct Header {
            basis: Option<Basis>,
        }
        if data.first()? >> 5 != 5 {
            return None;
        }
        let header: Header = ciborium::de::from_reader_with_recursion_limit(data, 32).ok()?;
        header.basis?.previous()
    }

    async fn positions(
        &self,
        reader: &StreamReader,
        target: &Entry,
        generation: u32,
    ) -> Result<Vec<u64>> {
        if self.through >= target.seq {
            return Err(Error::UnavailableBasis);
        }
        if self.tail.is_empty() {
            return Ok(vec![]);
        }
        let mut chain = BTreeMap::new();
        let mut cursor = self.through;
        'scan: loop {
            let page = reader.read(cursor, 8).await?;
            if page.is_empty() {
                break;
            }
            for e in page {
                if e.pending || e.seq >= target.seq {
                    break 'scan;
                }
                cursor = e.seq;
                if e.device == target.device && reader.generation_at(e.seq) == Some(generation) {
                    let r = Receipt::from_entry(&e);
                    chain.entry(r.tag).or_insert((e.seq, r.previous));
                }
            }
        }
        if target.pending {
            // Only this exact stream and the old sharing period qualify.
            // Read one body at a time and keep only the linked receipts.
            for (index, draft) in reader.blocked().iter().enumerate() {
                let position = reader.verified().saturating_add(index as u64 + 1);
                if position >= target.seq {
                    break;
                }
                if draft.device == target.device && draft.generation == generation {
                    let entry = reader.blocked_entry(draft).await?;
                    let r = Receipt::from_entry(&entry);
                    chain.entry(r.tag).or_insert((position, r.previous));
                }
            }
        }
        // Validate strictly descending positions to rule out duplicates
        // and cycles, regardless of the span lengths supplied by a writer.
        let mut result = vec![];
        let mut before = target.seq;
        for &Span(length, head) in self.tail.iter().rev() {
            if length == 0 || length > chain.len() as u64 {
                return Err(Error::UnavailableBasis);
            }
            let mut cursor = Some(head);
            for _ in 0..length {
                let (seq, previous) = chain
                    .get(&cursor.ok_or(Error::UnavailableBasis)?)
                    .ok_or(Error::UnavailableBasis)?;
                if *seq >= before {
                    return Err(Error::UnavailableBasis);
                }
                before = *seq;
                result.push(*seq);
                cursor = *previous;
            }
        }
        result.reverse();
        Ok(result)
    }

    pub async fn restore(
        &self,
        layout: &Layout,
        reader: &StreamReader,
        target: &Entry,
        generation: u32,
    ) -> Result<Replay> {
        let positions = self.positions(reader, target, generation).await?;
        let mut state = Replay::default();
        state.read(layout, reader, 0, Some(self.through)).await?;
        // A member with an older bridge may be looking at a different
        // private copy. Only the writer's own generation is relevant.
        if state.generation != generation {
            state.model = state.newer.remove(&generation).unwrap_or_default();
            state.generation = generation;
        }
        state.newer.clear();
        for seq in positions {
            let e = if seq <= reader.verified() {
                verified(reader, seq).await?
            } else {
                let index = usize::try_from(seq - reader.verified() - 1)
                    .map_err(|_| Error::UnavailableBasis)?;
                let draft = reader.blocked().get(index).ok_or(Error::UnavailableBasis)?;
                reader.blocked_entry(draft).await?
            };
            if let Err(err) = state.apply(layout, generation, &e) {
                state
                    .rejected
                    .push(crate::RejectedChange::from_error(&e, err)?);
            }
        }
        state.apply(layout, generation, target)?;
        Ok(state)
    }
}

pub(crate) async fn verified(reader: &StreamReader, seq: u64) -> Result<Entry> {
    if seq == 0 || seq > reader.verified() {
        return Err(Error::Stale);
    }
    reader
        .read(seq - 1, 1)
        .await?
        .pop()
        .filter(|e| e.seq == seq && !e.pending)
        .ok_or(Error::Stale)
}
