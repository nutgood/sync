//! Lower-level application API (Draft 0.3 §13.4).
//!
//! `space.log().read(after, limit)` exposes the retained signed batches, including
//! an explicit checkpoint floor. A versioned [EventLog] also survives pruning:
//! its entries live in a separate key range of the authenticated tree. Register
//! local, deterministic code with [Space::register_type] to project a stream.
//! No application code runs on the server or arrives over the wire.
//!
//! ```
//! # async fn example(space: fsync_client::Space) -> Result<(),fsync_client::Error> {
//! use fsync_client::streams::Entry;
//! let total = space.register_type("example.likes", 1, |n: &mut i128, event: &Entry| {
//!     if let Ok(bytes) = event.data.as_slice().try_into() {
//!         *n += i64::from_be_bytes(bytes) as i128;
//!     }
//!     Ok(())
//! })?;
//! total.append(&1_i64.to_be_bytes()).await?;
//! let likes = total.state().await?;
//! # Ok(()) }
//! ```

pub(crate) mod pending;
mod retained;
#[cfg(test)]
mod tests;

pub(crate) use pending::{HISTORY_CHANGED, guarded_intent, stale};

use std::marker::PhantomData;
use std::rc::Rc;

use fsync_proto::codec::from_slice;
use fsync_proto::ids::Head;
use fsync_proto::log::{Batch, split_log_record};
use fsync_proto::op::{PayloadBody, PayloadHeader};
use fsync_tree::journal::{Header, MAX_PARTS, PART_BYTES, Stream};

use crate::inner::{Inner, KeyringView, SpaceCell};
use crate::keyring::keys::Deriver;
use crate::log::build::plain_meta;
use crate::store::{seq_key, table};
use crate::tree::{self, ProvTree};
use crate::{AccountId, DeviceId, Error, EventStream, Space, StoreError};

/// Hard bound per event, including out-of-line application snapshots.
pub const MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn period(view: &KeyringView, latest: u32) -> u32 {
    (1..=latest)
        .rev()
        .find(|&e| view.state.is_history_break(e))
        .unwrap_or(0)
}

pub(crate) fn history(cell: &SpaceCell) -> Result<(u32, u64), Error> {
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let epoch = period(
        &view,
        view.state.current_epoch().ok_or(Error::KeyUnavailable)?,
    );
    let floor = if epoch == 0 {
        0
    } else {
        view.state
            .log_anchor(view.state.epoch_entry(epoch).ok_or(Error::KeyUnavailable)?)
            .0
    };
    Ok((epoch, floor))
}

pub(crate) fn slot(
    inner: &Inner,
    space: crate::SpaceId,
    epoch: u32,
    name: &Stream,
) -> Option<Stream> {
    let keys = Deriver::new(inner).epoch_keys(&space, epoch)?;
    let token = fsync_crypto::hash::mac(
        keys.sek.expose_secret(),
        fsync_crypto::ctx::EVENT_INDEX,
        &[
            &space.0,
            &epoch.to_be_bytes(),
            &name.version().to_be_bytes(),
            name.name().as_bytes(),
        ],
    );
    Some(name.index(&token))
}
pub(crate) struct OfflineEntry {
    pub seq: u64,
    pub bytes: u64,
    pub object: Option<crate::blobs::BlobRef>,
}

/// A stable event id allocated before signing. Scope IDs by device.
pub type EntryId = [u8; 16];

/// The locally verified portion of the signed space log.
pub struct Log(Space);

/// A cursor page. If `after < base`, the cursor predates local retention.
/// Rebuild from a checkpoint or a named event stream before resuming at `base`.
pub struct LogPage {
    /// The checkpoint floor. The first locally retained batch is `base + 1`.
    pub base: u64,
    /// Highest sequence verified by this device.
    pub through: u64,
    /// Cursor for a subsequent page.
    pub next: u64,
    /// Contiguous, in increasing sequence order, never including unsigned edits.
    pub entries: Vec<LogRecord>,
}

/// A signed, encrypted batch. Parse the verified bytes as-is for audit tools.
pub struct LogRecord {
    /// Position in this space.
    pub seq: u64,
    /// Commitment through this record.
    pub head: Head,
    /// Canonical signed bytes.
    pub bytes: Vec<u8>,
    /// Decoded envelopes, including the signature and Merkle root.
    pub batch: Batch,
}

impl Space {
    /// An optional application cache belonging to one file. Slots 0 and 1
    /// each store a replaceable object with the lifetime of its version.
    pub fn derivative_stream(&self, node: crate::NodeId, slot: u32) -> Result<EventLog, Error> {
        let key = Stream::derivative(node, slot)
            .ok_or_else(|| Error::InvalidArgument("expected derivative slot 0 or 1".into()))?;
        Ok(EventLog {
            space: self.clone(),
            key,
            guard: None,
        })
    }
    /// Access the signed log. Use [Log::append] for application events.
    pub fn log(&self) -> Log {
        Log(self.clone())
    }

    /// Open a typed namespace in this space. Version numbers start at one.
    /// A different version is a separate stream, even if the name is unchanged.
    pub fn stream(&self, name: &str, version: u32) -> Result<EventLog, Error> {
        let key = Stream::new(name, version).ok_or_else(|| {
            Error::InvalidArgument(
                "A stream needs a UTF-8 name of 1–192 bytes without NUL and a nonzero version"
                    .into(),
            )
        })?;
        Ok(EventLog {
            space: self.clone(),
            key,
            guard: None,
        })
    }

    /// Attach a locally supplied deterministic reducer to one versioned stream.
    /// Each call returns an independent projection. Different applications may
    /// interpret the same authenticated bytes without global registration.
    pub fn register_type<S: Default, R: Reducer<S>>(
        &self,
        name: &str,
        version: u32,
        reducer: R,
    ) -> Result<Registered<S, R>, Error> {
        Ok(Registered {
            log: self.stream(name, version)?,
            reducer,
            marker: PhantomData,
        })
    }
}

fn page_limit(n: usize) -> Result<(), Error> {
    if !(1..=64).contains(&n) {
        return Err(Error::InvalidArgument("Page size must be 1 to 64".into()));
    }
    Ok(())
}

impl Log {
    /// Append a single encrypted event as one outbox intent and one signed batch.
    pub async fn append(&self, name: &str, version: u32, data: &[u8]) -> Result<EntryId, Error> {
        self.0.stream(name, version)?.append(data).await
    }

    /// Read locally verified, retained batches *after* a cursor. Limit 1–64.
    pub async fn read(&self, after: u64, limit: usize) -> Result<LogPage, Error> {
        page_limit(limit)?;
        let cell = self.0.cell()?;
        cell.check_not_faulted()?;
        let _guard = cell.state.lock().await;
        let rec = cell.rec();
        let mut page = LogPage {
            base: rec
                .tree_base
                .map_or(rec.base_seq, |b| b.seq.max(rec.base_seq)),
            through: rec.seq,
            next: after,
            entries: Vec::new(),
        };
        page.next = page.next.max(page.base);
        let corrupt = || Error::Store(StoreError::Corrupt("retained verified log".into()));
        while page.next < rec.seq && page.entries.len() < limit {
            let seq = page.next + 1;
            let raw = self
                .0
                .inner
                .db
                .get(table::BATCH_LOG, &seq_key(&cell.id, seq))
                .await?
                .ok_or_else(corrupt)?;
            let (position, head, bytes) = split_log_record(&raw).map_err(|_| corrupt())?;
            let batch: Batch = from_slice(bytes).map_err(|_| corrupt())?;
            if position != seq || batch.space_id != cell.id {
                return Err(corrupt());
            }
            page.entries.push(LogRecord {
                seq,
                head,
                bytes: bytes.to_vec(),
                batch,
            });
            page.next = seq;
        }
        Ok(page)
    }

    /// Locally decrypt an envelope. The caller must still interpret engine and
    /// policy rules. A malformed op can occur in an otherwise verified batch.
    pub fn open(
        &self,
        record: &LogRecord,
        index: usize,
    ) -> Result<(PayloadHeader, PayloadBody), Error> {
        let cell = self.0.cell()?;
        cell.check_not_faulted()?;
        if record.batch.space_id != cell.id {
            return Err(Error::InvalidArgument(
                "Batch belongs to a different space".into(),
            ));
        }
        let op = record.batch.ops.get(index).ok_or(Error::NotFound)?;
        let keys = Deriver::new(&self.0.inner)
            .epoch_keys(&cell.id, op.epoch)
            .ok_or(Error::KeyUnavailable)?;
        keys.payloads()
            .decode(&cell.id, op)
            .map_err(|_| Error::FaultyWriter("invalid operation".into()))
    }
}

/// A versioned event stream within a single encrypted space.
#[derive(Clone)]
pub struct EventLog {
    space: Space,
    key: Stream,
    guard: Option<(u32, u64)>,
}

/// Authenticated identity and bytes of a complete event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Log sequence number. Provisional sequence numbers can change on reconnect.
    pub seq: u64,
    /// Whether the event is still in this device's local outbox.
    pub pending: bool,
    /// Verified account (or this device's account for provisional writes).
    pub account: AccountId,
    /// Verified signing device, or this device.
    pub device: DeviceId,
    /// Stable id, independent of the provisional position.
    pub id: EntryId,
    /// Bytes as supplied by the writer. Validate them as untrusted input.
    pub data: Vec<u8>,
    /// Nonzero only for a replacement state covering this verified prefix.
    pub through: u64,
}

/// A local write withheld from this stream because a history-free grant
/// changed what later members may read. It is not a new member's data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedEntry {
    /// Local outbox position. Use the ID pair below to check for stale UI.
    pub intent: u64,
    /// Stable event identifier assigned before upload.
    pub id: EntryId,
    /// Local device which staged the write.
    pub device: DeviceId,
    /// History generation the application based the edit on.
    pub generation: u32,
    /// Time the edit was staged, in milliseconds since the Unix epoch.
    pub created_ms: u64,
}

/// Frozen read view, so an acknowledgement or concurrent upload cannot move a
/// pending event to an already visited page partway through a scan.
#[derive(Clone)]
pub struct StreamReader {
    space: Space,
    view: Rc<KeyringView>,
    windows: Vec<retained::Window>,
    blocked: Vec<BlockedEntry>,
    generation: u32,
    compacted: u64,
    tree: Rc<ProvTree>,
    key: Stream,
    verified: u64,
    floor: u64,
}

impl StreamReader {
    /// Use exactly this reader's sharing period for subsequent writes,
    /// including when two history-free grants have the same log anchor.
    pub fn guarded(&self) -> EventLog {
        EventLog {
            space: self.space.clone(),
            key: self.key.clone(),
            guard: Some((self.generation, self.floor)),
        }
    }

    /// Epoch of the last history-free grant, or zero before the first grant.
    pub fn history_generation(&self) -> u32 {
        self.generation
    }

    /// Latest history-free grant anchor, even if this device can still
    /// read earlier generations. Zero when no history was cut.
    pub fn history_floor(&self) -> u64 {
        self.floor
    }
    /// Highest verified cursor. Never persist a provisional position as a cursor.
    pub fn verified(&self) -> u64 {
        self.verified
    }

    /// History-guarded drafts on this device, in queue order. These are
    /// deliberately excluded from ordinary read and replay operations.
    pub fn blocked(&self) -> &[BlockedEntry] {
        &self.blocked
    }

    /// Read a withheld draft locally without sharing it. The position is
    /// scoped to this reader's blocked list, never a durable log cursor.
    pub async fn blocked_entry(&self, draft: &BlockedEntry) -> Result<Entry, Error> {
        let index = self
            .blocked
            .iter()
            .position(|p| p == draft)
            .ok_or(Error::NotFound)?;
        let mut e = self.guarded().pending_entry(draft.intent).await?;
        if e.device != draft.device || e.id != draft.id {
            return Err(Error::NotFound);
        }
        e.seq = self.verified.saturating_add(index as u64 + 1);
        Ok(e)
    }

    /// One page after the cursor including local edits. Limit 1–64.
    /// A page may end earlier to keep its decoded payload within 64 MiB.
    pub async fn read(&self, after: u64, limit: usize) -> Result<Vec<Entry>, Error> {
        page_limit(limit)?;
        let mut out = Vec::new();
        let mut bytes = 0usize;
        for event in self.indexed(after, limit).await? {
            bytes = bytes.saturating_add(event.size());
            if bytes > MAX_ENTRY_BYTES {
                break;
            }
            out.push(event.load(&self.space).await?);
        }
        Ok(out)
    }

    /// Return the last entry in this view, including provisional writes.
    /// Superseded objects are never downloaded. Bound the payload before
    /// fetching a referenced object, even if the author is untrusted.
    /// A derivative whose source version expired is a cache miss. Durable
    /// application streams still report their missing objects as errors.
    pub async fn latest(&self, max_bytes: usize) -> Result<Option<Entry>, Error> {
        let mut last = None;
        let mut after = 0;
        while let Some(next) = self.indexed(after, 16).await?.pop() {
            after = next.entry.seq;
            last = Some(next);
        }
        match last {
            Some(e) if e.size() > max_bytes => Err(Error::TxTooLarge),
            Some(e) => match e.load(&self.space).await {
                Err(Error::VersionGone | Error::NotFound) if self.key.source().is_some() => {
                    Ok(None)
                }
                other => other.map(Some),
            },
            None => Ok(None),
        }
    }

    /// Stage a complete replacement for a last-value stream. Store the
    /// payload outside the log even when small, so syncing the index does
    /// not fetch every attachment. Cover only this reader's verified
    /// prefix and reject writes across a history-free grant.
    pub async fn replace_object(&self, data: &[u8]) -> Result<EntryId, Error> {
        self.guarded().write(self.verified, data, true, None).await
    }

    /// Publish a replaceable, disposable application object, such as a
    /// thumbnail. Slot 0 and slot 1 each retain one manifest per version.
    /// Only the source author can publish. The server sees which opaque
    /// source version owns the attachment. Use a separate last-value stream
    /// per node and slot. Never use a derivative as the only copy of data.
    pub async fn replace_derivative(
        &self,
        node: crate::NodeId,
        version: crate::VersionId,
        slot: u32,
        data: &[u8],
    ) -> Result<EntryId, Error> {
        if slot > 1 {
            return Err(Error::InvalidArgument(
                "expected derivative slot 0 or 1".into(),
            ));
        }
        if self.key.source() != Some((node, slot)) {
            return Err(Error::InvalidArgument(
                "Expected a matching derivative stream.".into(),
            ));
        }
        self.space.enable_tree_v2().await?;
        self.guarded()
            .write(self.verified, data, true, Some((node, version, slot)))
            .await
    }

    /// Replay a snapshot followed by all subsequent and concurrent changes.
    /// Among concurrent snapshots prefer the greatest covered prefix and then
    /// the latest publication. Callers supplying snapshots must encode a complete
    /// state and handle `through != 0` as initialization.
    pub async fn replay(
        &self,
        mut visit: impl FnMut(&Entry) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut snapshot: Option<retained::Indexed> = None;
        let mut after = 0;
        loop {
            let page = self.indexed(after, 8).await?;
            if page.is_empty() {
                break;
            }
            for event in page {
                after = event.entry.seq;
                if event.entry.through != 0
                    && snapshot.as_ref().is_none_or(|s| {
                        (event.entry.through, event.entry.seq) > (s.entry.through, s.entry.seq)
                    })
                {
                    snapshot = Some(event);
                }
            }
        }
        after = 0;
        if let Some(s) = snapshot {
            after = s.entry.through;
            visit(&s.load(&self.space).await?)?;
        }
        loop {
            let page = self.indexed(after, 8).await?;
            if page.is_empty() {
                return Ok(());
            }
            for event in page {
                after = event.entry.seq;
                if event.entry.through == 0 {
                    visit(&event.load(&self.space).await?)?;
                }
            }
        }
    }
}

impl EventLog {
    /// Restrict writes to the history observed by a previous reader. A
    /// later no-history grant blocks stale writes before they are signed.
    pub fn guarded(&self, floor: u64) -> Self {
        let mut log = self.clone();
        // Record the actual epoch as well as its sequence. Two consecutive
        // breaks may have the same anchor, including an empty log at zero.
        let epoch = self
            .space
            .cell()
            .and_then(|cell| history(&cell))
            .map_or(u32::MAX, |v| v.0);
        log.guard = Some((epoch, floor));
        log
    }
    /// Space containing the stream.
    pub fn space(&self) -> &Space {
        &self.space
    }
    /// Name, as supplied by the application.
    pub fn name(&self) -> &str {
        self.key.name()
    }
    /// Independent format version.
    pub fn version(&self) -> u32 {
        self.key.version()
    }
    /// The local device. No application-provided actor identifier is trusted.
    pub fn device_id(&self) -> Result<DeviceId, Error> {
        Ok(self.space.inner.ready_identity()?.device_id())
    }

    /// Subscribe to local invalidations and verified updates via the client event bus.
    pub fn subscribe(&self) -> EventStream {
        self.space.inner.events.subscribe()
    }

    /// Take a consistent snapshot including provisional writes.
    pub async fn reader(&self) -> Result<StreamReader, Error> {
        let cell = self.space.cell()?;
        cell.check_not_faulted()?;
        let mut st = cell.state.lock().await;
        let tree = tree::prov_locked(&self.space.inner, &cell, &mut st).await?;
        let mut reader = self.snapshot(&cell, tree)?;
        if reader.generation > 0 {
            reader.blocked = pending::withheld(self, reader.generation).await?;
        }
        drop(st);
        reader.compacted = reader.provisional_floor().await?;
        Ok(reader)
    }

    /// Append locally and schedule the encrypted upload. Empty payloads are valid.
    pub async fn append(&self, data: &[u8]) -> Result<EntryId, Error> {
        self.write(0, data, false, None).await
    }

    /// Replace the stream prefix ending at `through` with a complete state.
    /// Use only for a version whose registered reducer understands snapshots.
    /// An unconfirmed edit cannot be included. This logically removes the prefix
    /// from future checkpoints, without purging prior retained ciphertext.
    pub async fn compact(&self, through: u64, state: &[u8]) -> Result<EntryId, Error> {
        if through == 0 {
            return Err(Error::InvalidArgument(
                "An empty prefix cannot be compacted".into(),
            ));
        }
        self.write(through, state, false, None).await
    }

    async fn write(
        &self,
        through: u64,
        data: &[u8],
        force_object: bool,
        source: Option<(crate::NodeId, crate::VersionId, u32)>,
    ) -> Result<EntryId, Error> {
        if self.key.name() == crate::blobs::NAME
            || self.key.source() != source.map(|(node, _, slot)| (node, slot))
        {
            return Err(Error::InvalidArgument("Reserved stream".into()));
        }
        if data.len() > MAX_ENTRY_BYTES {
            return Err(Error::TxTooLarge);
        }
        let parts = data.len().div_ceil(PART_BYTES).max(1) as u32;
        let mut id = [0; 16];
        fsync_crypto::rng::fill(&mut id).map_err(|_| Error::Rng)?;
        let cell = self.space.check_writable()?;
        let inner = &self.space.inner;
        let identity = inner.ready_identity()?;
        let check = |cell: &SpaceCell| -> Result<u32, Error> {
            let (epoch, floor) = history(cell)?;
            if self
                .guard
                .is_some_and(|expected| expected != (epoch, floor))
            {
                return Err(Error::InvalidArgument(HISTORY_CHANGED.into()));
            }
            if through > cell.rec().seq {
                return Err(Error::InvalidArgument(
                    "The compacted prefix is not verified".into(),
                ));
            }
            Ok(epoch)
        };
        let epoch = check(&cell)?;
        let mut h = Header {
            stream: self.key.clone(),
            account: identity.account_id(),
            device: identity.device_id(),
            id,
            parts,
            through,
            object: false,
            guard: self.guard.map(|_| epoch),
        };
        let mut ops = Vec::new();
        if !force_object && parts as usize <= MAX_PARTS {
            for index in 0..parts {
                let start = index as usize * PART_BYTES;
                let part = &data[start..(start + PART_BYTES).min(data.len())];
                ops.push(plain_meta(&h.op(index, part)));
            }
        }
        let object = if ops.is_empty()
            || crate::tx_estimate(&ops) > inner.api.instance()?.limits.max_batch_bytes
        {
            ops.clear();
            h.object = true;
            h.parts = 1;
            Some(crate::blobs::prepare_event(inner, &cell, data, self.guard.is_some()).await?)
        } else {
            None
        };
        self.space
            .staged(
                format!("append {}", self.key.name()),
                async move |inner, cell, stage| {
                    // Input and durable storage may have yielded across a grant.
                    check(cell)?;
                    if h.account != stage.account || h.device != stage.device {
                        return Err(Error::NoAccount);
                    }
                    if let Some((node, version, slot)) = source {
                        let entry = stage.record(node).await?.ok_or(Error::NotFound)?;
                        if entry.deleted
                            || entry.moved_to.is_some()
                            || !entry.winner().is_some_and(|h| {
                                h.kind == fsync_tree::HeadKind::Version && h.version_id == version.0
                            })
                        {
                            return Err(Error::VersionGone);
                        }
                        stage.derivative = Some(crate::store::Derivative {
                            tag: fsync_proto::ids::NodeTag(stage.keys.stk.node_tag(&node.0)),
                            slot,
                            version,
                        });
                    }
                    if let Some(object) = object {
                        crate::blobs::stage_object(
                            inner,
                            cell,
                            stage,
                            h,
                            "",
                            object,
                            crate::blobs::EVENT_MEDIA,
                        )
                        .await?;
                    } else {
                        for op in ops {
                            stage.push(op).await?;
                        }
                    }
                    Ok(id)
                },
            )
            .await
    }
}

/// A local projection. Identical ordered inputs must give identical state. A
/// reducer can ignore ill-formed records or report them as explicit errors.
pub trait Reducer<S> {
    /// Fold one application event, or load a snapshot when `event.through > 0`.
    fn apply(&self, state: &mut S, event: &Entry) -> Result<(), Error>;
}

impl<S, F: Fn(&mut S, &Entry) -> Result<(), Error>> Reducer<S> for F {
    fn apply(&self, state: &mut S, event: &Entry) -> Result<(), Error> {
        self(state, event)
    }
}

/// Handle to a named, versioned application reducer.
pub struct Registered<S, R> {
    log: EventLog,
    reducer: R,
    marker: PhantomData<S>,
}

impl<S: Default, R: Reducer<S>> Registered<S, R> {
    /// Underlying log, including access to snapshots and event subscriptions.
    pub fn stream(&self) -> &EventLog {
        &self.log
    }
    /// Append an operation.
    pub async fn append(&self, data: &[u8]) -> Result<EntryId, Error> {
        self.log.append(data).await
    }
    /// Rebuild over an immutable view, including unconfirmed local writes.
    pub async fn state(&self) -> Result<S, Error> {
        let mut state = S::default();
        self.log
            .reader()
            .await?
            .replay(|e| self.reducer.apply(&mut state, e))
            .await?;
        Ok(state)
    }
}
