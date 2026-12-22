//! History guards apply to the local outbox as well as a peer's verified
//! fold. Keep blocked provisional values available only for explicit export.
use fsync_crypto::secret::FileKey;
use fsync_tree::{Input, journal::Header};

use super::{Entry, EventLog, history};
use crate::blobs::{BlobRef, NAME};
use crate::inner::{Inner, SpaceCell};
use crate::objects::read::{Reader, open_object};
use crate::store::{Intent, PlainOp};
use crate::{Error, Space, SpaceId, StoreError, Sync, outbox, tree};

pub(crate) const HISTORY_CHANGED: &str = "history_changed";

fn fragment(op: &PlainOp) -> Option<(Header, u32, Vec<u8>)> {
    if op.kind != "meta" {
        return None;
    }
    let Input::Meta(m) = tree::plain_input(op)? else {
        return None;
    };
    let (h, i, payload) = Header::from_op(&m)?;
    Some((h, i, payload.to_vec()))
}

fn first(intent: &Intent) -> Option<Header> {
    Some(fragment(intent.ops.first()?)?.0)
}

pub(crate) fn has_draft(intent: &Intent) -> bool {
    first(intent).is_some_and(|h| h.stream.name() != NAME || !intent.uploads.is_empty())
}

pub(crate) fn is_blob_rewrap(intent: &Intent) -> bool {
    intent.uploads.is_empty() && first(intent).is_some_and(|h| h.stream.name() == NAME)
}

pub(crate) fn guarded_intent(intent: &Intent) -> bool {
    first(intent).is_some_and(|h| h.guard.is_some())
}

pub(crate) fn stale(cell: &SpaceCell, intent: &Intent) -> Result<bool, Error> {
    let Some(epoch) = first(intent).and_then(|h| h.guard) else {
        return Ok(false);
    };
    Ok(history(cell)?.0 != epoch)
}

// Called under the space lock so a queue transition cannot race a
// reader's history window. Never opens a large event body while listing.
pub(super) async fn withheld(
    log: &EventLog,
    current: u32,
) -> Result<Vec<super::BlockedEntry>, Error> {
    let mut results = Vec::new();
    for row in outbox::intents(&log.space.inner, &log.space.id).await? {
        let Some(header) = first(&row) else { continue };
        if header.stream == log.key
            && let Some(generation) = header.guard
            && generation != current
        {
            results.push(super::BlockedEntry {
                intent: row.id,
                id: header.id,
                device: header.device,
                generation,
                created_ms: row.created_ms,
            });
        }
    }
    Ok(results)
}

fn corrupt() -> Error {
    Error::Store(StoreError::Corrupt(
        "Incomplete pending application event".into(),
    ))
}

fn unpack(intent: &Intent) -> Result<(Header, Vec<u8>), Error> {
    let header = first(intent).ok_or(Error::NotFound)?;
    if intent.ops.len()
        != header.parts as usize + usize::from(header.object || header.stream.name() == NAME)
    {
        return Err(corrupt());
    }
    let mut data = Vec::new();
    for (i, op) in intent.ops.iter().take(header.parts as usize).enumerate() {
        let (part, number, bytes) = fragment(op).ok_or_else(corrupt)?;
        if part != header || number as usize != i {
            return Err(corrupt());
        }
        data.extend_from_slice(&bytes);
    }
    Ok((header, data))
}

/// A blocked draft can outlive access to the space. Read its local chunks
/// with the staged file key, independently of the old epoch keyring.
async fn emit(
    inner: &Inner,
    cell: &SpaceCell,
    row: &Intent,
    bytes: &[u8],
    blob: bool,
    mut sink: impl AsyncFnMut(usize, &[u8]) -> Result<(), Error>,
) -> Result<u64, Error> {
    let descriptor = BlobRef::from_bytes(bytes).map_err(|_| corrupt())?;
    if !row.uploads.contains(&descriptor.id()) || (!blob && !descriptor.validate_event()) {
        return Err(corrupt());
    }
    let fk = row.ops.get(1).and_then(|op| op.fk).ok_or_else(corrupt)?;
    let m = descriptor.material(FileKey::from_bytes(fk));
    let opened = open_object(inner, &cell.id, cell.base(), &m).await?;
    if opened.manifest.size != m.size
        || opened.manifest.media_type.as_deref() != Some(&m.media_type)
    {
        return Err(corrupt());
    }
    let mut reader = Reader::new(cell.id, cell.base(), opened, (0, m.size));
    let inline = reader.inline().unwrap_or_default();
    sink(0, inline).await?;
    let mut size = inline.len() as u64;
    while !reader.done() {
        for chunk in reader.next_group(inner).await? {
            size = size.checked_add(chunk.len() as u64).ok_or_else(corrupt)?;
            if size > m.size {
                return Err(corrupt());
            }
            sink(0, &chunk).await?;
        }
    }
    if size != m.size {
        return Err(corrupt());
    }
    Ok(size)
}

pub(crate) async fn export(
    inner: &Inner,
    cell: &SpaceCell,
    intent: &Intent,
    mut sink: impl AsyncFnMut(usize, &[u8]) -> Result<(), Error>,
) -> Result<(String, u64), Error> {
    let (h, bytes) = unpack(intent)?;
    let blob = h.stream.name() == NAME;
    let size = if h.object || blob {
        emit(inner, cell, intent, &bytes, blob, sink).await?
    } else {
        sink(0, &bytes).await?;
        bytes.len() as u64
    };
    let name = if blob {
        "unsynced-blob.bin"
    } else {
        "unsynced-change.bin"
    };
    Ok((name.into(), size))
}

async fn pending(space: Space, id: u64, log: Option<&EventLog>) -> Result<Entry, Error> {
    let cell = space.inner.space_cell(&space.id).ok_or(Error::NotFound)?;
    let _guard = cell.state.lock().await;
    let (index, intent) = outbox::intents(&space.inner, &space.id)
        .await?
        .into_iter()
        .enumerate()
        .find(|(_, intent)| intent.id == id)
        .ok_or(Error::NotFound)?;
    let (header, mut data) = unpack(&intent)?;
    if log.is_some_and(|l| l.key != header.stream) {
        return Err(Error::NotFound);
    }
    if header.object && header.stream.name() != NAME {
        let bytes = std::mem::take(&mut data);
        emit(
            &space.inner,
            &cell,
            &intent,
            &bytes,
            false,
            async |_, chunk| {
                data.extend_from_slice(chunk);
                Ok(())
            },
        )
        .await?;
    }
    Ok(Entry {
        seq: cell.rec().seq.saturating_add(index as u64 + 1),
        pending: true,
        account: header.account,
        device: header.device,
        id: header.id,
        through: header.through,
        data,
    })
}

impl Sync {
    /// Recover a queued application event, including one blocked because
    /// sharing changed. The provisional cursor is never a durable position.
    /// Reading the data does not consume the write or re-publish it.
    pub async fn pending_stream_entry(&self, space: SpaceId, intent: u64) -> Result<Entry, Error> {
        pending(
            Space {
                inner: self.inner.clone(),
                id: space,
            },
            intent,
            None,
        )
        .await
    }
}

impl EventLog {
    /// Recover a queued write only if it belongs to this exact name and version.
    pub async fn pending_entry(&self, intent: u64) -> Result<Entry, Error> {
        pending(self.space.clone(), intent, Some(self)).await
    }
}
