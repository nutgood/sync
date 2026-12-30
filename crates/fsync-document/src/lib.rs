//! Isolated Loro 1.x documents for Draft 0.3 §§6.6–6.8.
//!
//! A candidate update is always evaluated in a fresh, bounded engine. Only a
//! successful result can replace the verified snapshot. No network, disk, clock,
//! shared mutable editor or host callback participates in a merge.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use fsync_crypto::{ctx, hash, rng};
use fsync_proto::codec::{Decoder, Encode, Encoder};
use fsync_proto::ids::DeviceId;
use loro::{
    ContainerID, ContainerType, EncodedBlobMode, ExportMode, ID, LoroDoc, LoroError, LoroValue,
    MemoryBudget, MemoryLimitKind, TextDelta, VersionVector,
};
use serde::{Deserialize, Serialize};

mod cost;

/// Raise this whenever a build can judge an update, a snapshot or the copy into
/// a new history differently from the one before. Clients then replay what an
/// earlier build judged. A test compares it with a set of verdicts.
pub const RULES: u32 = 1;
/// Application and peer-independent limits for the v1 note profile.
pub const MAX_UPDATE: usize = 512 * 1024;
/// Fits in a single padded snapshot chunk even with a version and peer table.
pub const MAX_SNAPSHOT: usize = 4_000_000;
/// Longest snapshot that opens. Every snapshot is now stored in a portable form
/// within `MAX_SNAPSHOT`. An earlier build stored what its engine produced and
/// allowed this much more for it. It still fits in one chunk.
const MAX_STORED: usize = MAX_SNAPSHOT + 128 * 1024;
/// Budget for encoded visible state, including rich text attributes.
pub const MAX_VISIBLE: usize = 512 * 1024;
const MAX_PEERS: usize = 4096;
const MAX_OPS: i64 = 8_000_000;
const MAX_CELLS: usize = 16384;
const MAX_CHANGES: u32 = 100_000;
/// What a change may cost, and what the history it extends may cost, in the
/// portable units of the `cost` module. This is the budget of earlier builds,
/// which compared it with an estimate that depends on the device. The units
/// follow the lowest of those estimates, so every history that any build could
/// load stays below it. Both are compared on their own because an engine near
/// its budget moved the history out of the way before it loaded a change.
const MAX_COST: u64 = 96 * 1024 * 1024;
/// What a change and the history before it may cost once merged. A document
/// over `max_cost` opens, but it accepts no further changes.
fn max_stored_cost() -> u64 {
    2 * max_cost()
}
/// A copy of valid content can need a few bytes more than the content did, for
/// a longer counter or peer ID. A signed history break cannot fail for that.
const COPY_MARGIN: usize = 64;
/// A local safety stop, never a validity rule. The engine estimates memory
/// from the size of its own types, so the same history costs more on a 64-bit
/// host than in WebAssembly. The portable cost is identical on every device and
/// keeps that estimate below about 370 MiB. From 85% of the budget on, the
/// engine would also start to reorganize its history.
const MEMORY_BUDGET: usize = 512 * 1024 * 1024;

/// Failure of one atomic engine operation. Data from the document never appears here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Invalid binary update, snapshot, data type, or unsupported operation.
    #[error("invalid document payload")]
    Invalid,
    /// An author does not own every change in the update.
    #[error("document peer belongs to a different device")]
    Peer,
    /// A counter was repeated or skipped or dependencies are absent.
    #[error("document history is not continuous")]
    History,
    /// State, operation count or encoded bytes would exceed the v1 limits.
    #[error("document exceeds the supported limits")]
    Limit,
    /// A range or field is invalid for the editor's base revision.
    #[error("invalid document edit")]
    Edit,
    /// Platform randomness failed.
    #[error("document peer randomness unavailable")]
    Rng,
    /// This device ran out of its memory budget. This says nothing about the
    /// validity of the input: another device can accept the same bytes. Callers
    /// must stop and keep their state, never record the operation as invalid.
    #[error("not enough memory for this document on this device")]
    Memory,
    /// The engine stopped unexpectedly. The input may be valid, and WebAssembly
    /// cannot recover from this at all, so it is not a verdict either.
    #[error("the document engine stopped unexpectedly")]
    Engine,
}

impl Error {
    /// Whether the failure depends on this device rather than on the input.
    /// Such a result must never decide the outcome of a signed operation.
    pub fn is_local(self) -> bool {
        matches!(self, Self::Rng | Self::Memory | Self::Engine)
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Loro counters are exclusive end positions, keyed by unsigned 64-bit peer ID.
pub type Frontier = BTreeMap<u64, i32>;

/// Rich text styles shared by the editor and deterministic state encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum Style {
    /// Strong emphasis.
    Bold = 1,
    /// Emphasis.
    Italic = 2,
    /// Underlining.
    Underline = 3,
    /// Inline code.
    Code = 4,
    /// Highlighted text.
    Highlight = 5,
}
impl Style {
    fn key(self) -> &'static str {
        match self {
            Self::Bold => "bold",
            Self::Italic => "italic",
            Self::Underline => "underline",
            Self::Code => "code",
            Self::Highlight => "highlight",
        }
    }
    fn parse(key: &str) -> Result<Self> {
        [
            Self::Bold,
            Self::Italic,
            Self::Underline,
            Self::Code,
            Self::Highlight,
        ]
        .into_iter()
        .find(|style| style.key() == key)
        .ok_or(Error::Invalid)
    }
}

/// An edit uses Unicode scalar positions in the visible text, never byte offsets.
/// A group of edits commits atomically, in order, against one chosen frontier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Edit {
    /// Replace a run of characters, including insertion and deletion.
    Splice {
        /// First character.
        at: usize,
        /// Number of characters replaced.
        delete: usize,
        /// New characters.
        insert: String,
    },
    /// Set or remove a style over a non-empty half-open range.
    Format {
        /// First character.
        start: usize,
        /// One after the last character.
        end: usize,
        /// Attribute.
        style: Style,
        /// False to remove the attribute.
        enabled: bool,
    },
    /// Set or remove a string field in the shared map.
    Field {
        /// Field name.
        key: String,
        /// None deletes the field.
        value: Option<String>,
    },
    /// Insert a string (for example a track ID) into the shared sequence.
    InsertItem {
        /// Index before which to insert.
        at: usize,
        /// New entry.
        value: String,
    },
    /// Remove an item by index in the editor's revision.
    DeleteItem {
        /// Item index.
        at: usize,
    },
}

/// A maximal, uniformly styled text run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// Unicode text, never interpreted as HTML.
    pub text: String,
    /// Sorted, unique attributes.
    pub styles: Vec<Style>,
}

/// A stable, read-only image. A caller can keep its frontier while editing.
#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    /// Text runs in document order.
    pub runs: Vec<Run>,
    /// String fields sorted by UTF-8 key.
    pub fields: BTreeMap<String, String>,
    /// Ordered list values.
    pub items: Vec<String>,
    /// Version vector for concurrent edits and tags.
    pub frontier: Frontier,
}

impl Content {
    /// Plain text export.
    pub fn text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }

    /// Fresh insertion operations for a new document (no old causal history).
    pub fn copy_edits(&self) -> Vec<Edit> {
        let mut ops = Vec::new();
        if !self.runs.is_empty() {
            ops.push(Edit::Splice {
                at: 0,
                delete: 0,
                insert: self.text(),
            });
        }
        let mut start = 0;
        for run in &self.runs {
            let end = start + run.text.chars().count();
            for style in &run.styles {
                ops.push(Edit::Format {
                    start,
                    end,
                    style: *style,
                    enabled: true,
                });
            }
            start = end;
        }
        for (key, value) in &self.fields {
            ops.push(Edit::Field {
                key: key.clone(),
                value: Some(value.clone()),
            });
        }
        for (at, value) in self.items.iter().enumerate() {
            ops.push(Edit::InsertItem {
                at,
                value: value.clone(),
            });
        }
        ops
    }

    /// Digest of the visible state and the owner of every peer.
    fn digest(&self, owners: &BTreeMap<u64, DeviceId>, max: usize) -> Result<[u8; 32]> {
        let mut out = Encoder::new();
        out.array(4);
        out.array(self.runs.len());
        for r in &self.runs {
            out.array(2);
            out.text(&r.text);
            out.array(r.styles.len());
            for style in &r.styles {
                out.u64(*style as u64);
            }
        }
        out.array(self.fields.len());
        for (key, value) in &self.fields {
            out.array(2);
            out.text(key);
            out.text(value);
        }
        out.array(self.items.len());
        for value in &self.items {
            out.text(value);
        }
        out.array(self.frontier.len());
        for (&peer, &end) in &self.frontier {
            out.array(3);
            out.u64(peer);
            out.i64(i64::from(end));
            owners.get(&peer).ok_or(Error::Peer)?.encode(&mut out);
        }
        let bytes = out.into_vec();
        if bytes.len() > max {
            return Err(Error::Limit);
        }
        Ok(hash::hash(ctx::DOC_STATE, &[&bytes]))
    }
}

/// Last locally allocated peer and its expected end counter. Persist with the outbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    /// Random identifier, scoped to this one document on this device.
    pub id: u64,
    /// Counter after the last locally generated operation.
    pub next: i32,
}

/// The result of a local change, ready to enqueue in the encrypted outbox.
pub struct Change {
    /// Exactly one author's binary Loro update.
    pub update: Vec<u8>,
    /// Save this at the same time as the update.
    pub peer: Peer,
    /// Validated result on top of the most recent local state.
    pub replica: Replica,
}

/// Immutable image plus update history for one small document.
#[derive(Clone)]
pub struct Replica {
    content: Content,
    owners: BTreeMap<u64, DeviceId>,
    updates: Vec<u8>,
    hash: [u8; 32],
    cost: u64,
}

impl Default for Replica {
    fn default() -> Self {
        // Canonical CBOR for [[], [], [], []].
        Self {
            content: Content::default(),
            owners: BTreeMap::new(),
            updates: Vec::new(),
            hash: hash::hash(ctx::DOC_STATE, &[&[0x84, 0x80, 0x80, 0x80, 0x80]]),
            cost: 0,
        }
    }
}

fn isolated<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(|| {
        #[cfg(feature = "test-hooks")]
        assert!(!TEST_PANIC.get(), "simulated document engine panic");
        f()
    }))
    .unwrap_or(Err(Error::Engine))
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static TEST_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Simulate an engine panic inside the unwind boundary on this test thread.
#[cfg(feature = "test-hooks")]
#[must_use]
pub fn test_engine_panic() -> impl Drop {
    struct Restore(bool, std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_PANIC.set(self.0);
        }
    }
    Restore(TEST_PANIC.replace(true), std::marker::PhantomData)
}

/// Separate this device's memory from the verdict on the input. The other two
/// memory kinds count encoded bytes and pending dependencies, which are the
/// same everywhere.
fn failure(error: &LoroError, otherwise: Error) -> Error {
    match error.memory_limit_info().map(|limit| limit.kind) {
        Some(MemoryLimitKind::DocBudget | MemoryLimitKind::GlobalBudget) => Error::Memory,
        _ => otherwise,
    }
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn memory_budget() -> usize {
    MEMORY_BUDGET
}
#[cfg(not(any(test, feature = "test-hooks")))]
fn max_cost() -> u64 {
    MAX_COST
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static TEST_BUDGET: std::cell::Cell<usize> = const { std::cell::Cell::new(MEMORY_BUDGET) };
    static TEST_COST: std::cell::Cell<u64> = const { std::cell::Cell::new(MAX_COST) };
}
/// Limit this test thread's document budget until the guard is dropped.
#[cfg(feature = "test-hooks")]
#[must_use]
pub fn test_memory_budget(bytes: usize) -> impl Drop {
    struct Restore(usize, std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_BUDGET.set(self.0);
        }
    }
    Restore(TEST_BUDGET.replace(bytes), std::marker::PhantomData)
}

#[cfg(any(test, feature = "test-hooks"))]
fn memory_budget() -> usize {
    TEST_BUDGET.get()
}
#[cfg(any(test, feature = "test-hooks"))]
fn max_cost() -> u64 {
    TEST_COST.get()
}
/// Limit the portable cost on this test thread until the guard is dropped.
#[cfg(feature = "test-hooks")]
#[must_use]
pub fn test_max_cost(units: u64) -> impl Drop {
    struct Restore(u64, std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_COST.set(self.0);
        }
    }
    Restore(TEST_COST.replace(units), std::marker::PhantomData)
}

fn fresh() -> Result<LoroDoc> {
    let d = LoroDoc::new();
    d.try_set_memory_budget(
        MemoryBudget::new()
            .with_max_doc_bytes(memory_budget())
            .with_max_import_blob_bytes(MAX_STORED)
            .with_max_pending_bytes(0)
            .with_max_kv_block_cache_bytes(2 * 1024 * 1024)
            .with_max_decoded_value_cache_bytes(2 * 1024 * 1024),
    )
    .map_err(|e| failure(&e, Error::Limit))?;
    d.set_record_timestamp(false);
    d.set_change_merge_interval(0);
    Ok(d)
}

fn vector(d: &LoroDoc) -> Frontier {
    d.oplog_vv().iter().map(|(&p, &c)| (p, c)).collect()
}

fn check_vector(v: &Frontier) -> Result<()> {
    if v.len() > MAX_PEERS
        || v.values().any(|&n| n <= 0)
        || v.values().map(|&x| i64::from(x)).sum::<i64>() > MAX_OPS
    {
        return Err(Error::Limit);
    }
    Ok(())
}

fn check_roots(d: &LoroDoc, peer: u64, start: i32, end: i32) -> Result<()> {
    let roots = d
        .try_get_changed_containers_in(ID::new(peer, start), (end - start) as usize)
        .map_err(|e| failure(&e, Error::Invalid))?;
    for root in roots {
        let ContainerID::Root {
            name,
            container_type,
        } = root
        else {
            return Err(Error::Invalid);
        };
        if !matches!(
            (name.as_str(), container_type),
            ("text", ContainerType::Text)
                | ("fields", ContainerType::Map)
                | ("items", ContainerType::List)
        ) {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

fn read_content(d: &LoroDoc) -> Result<Content> {
    let text = d.get_text("text");
    let fields = d.get_map("fields");
    let items = d.get_list("items");
    if text.len_utf8() > MAX_VISIBLE || fields.len() > MAX_CELLS || items.len() > MAX_CELLS {
        return Err(Error::Limit);
    }
    let mut content = Content {
        frontier: vector(d),
        ..Default::default()
    };
    for delta in text.to_delta() {
        let TextDelta::Insert { insert, attributes } = delta else {
            return Err(Error::Invalid);
        };
        let mut styles = vec![];
        for (name, value) in attributes.unwrap_or_default() {
            match value {
                LoroValue::Bool(true) => styles.push(Style::parse(&name)?),
                LoroValue::Null => {}
                _ => return Err(Error::Invalid),
            }
        }
        styles.sort();
        if !insert.is_empty() {
            if let Some(r) = content.runs.last_mut().filter(|r| r.styles == styles) {
                r.text.push_str(&insert);
            } else {
                content.runs.push(Run {
                    text: insert,
                    styles,
                });
            }
        }
    }
    if content.runs.len() > MAX_CELLS {
        return Err(Error::Limit);
    }
    let LoroValue::Map(values) = fields.get_value() else {
        return Err(Error::Invalid);
    };
    for (k, v) in values.iter() {
        let LoroValue::String(s) = v else {
            return Err(Error::Invalid);
        };
        if k.is_empty() || k.len() > 255 {
            return Err(Error::Invalid);
        }
        content.fields.insert(k.clone(), s.to_string());
    }
    let LoroValue::List(values) = items.get_value() else {
        return Err(Error::Invalid);
    };
    for v in values.iter() {
        let LoroValue::String(s) = v else {
            return Err(Error::Invalid);
        };
        content.items.push(s.to_string());
    }
    Ok(content)
}

fn load_history(updates: &[u8]) -> Result<LoroDoc> {
    let d = fresh()?;
    if !updates.is_empty() {
        let meta = LoroDoc::decode_import_blob_meta(updates, true).map_err(|_| Error::Invalid)?;
        if !matches!(meta.mode, EncodedBlobMode::Updates) || meta.change_num > MAX_CHANGES {
            return Err(Error::Invalid);
        }
        let expected: Frontier = meta.partial_end_vv.iter().map(|(&p, &c)| (p, c)).collect();
        check_vector(&expected)?;
        let imported = d.import(updates).map_err(|e| failure(&e, Error::Invalid))?;
        if imported.pending.is_some() || vector(&d) != expected {
            return Err(Error::History);
        }
    }
    Ok(d)
}

// A failed export is the engine failing to encode our own state. It must
// never count as a rejection of a signed update or a queued local edit.
fn export_local(doc: &LoroDoc, mode: ExportMode<'_>) -> Result<Vec<u8>> {
    doc.export(mode).map_err(|_| Error::Engine)
}

/// The peer of one signed update and the exclusive end of its operations.
pub fn update_end(update: &[u8]) -> Result<(u64, i32)> {
    isolated(|| {
        cost::measure(update, max_cost())?;
        let meta = LoroDoc::decode_import_blob_meta(update, true).map_err(|_| Error::Invalid)?;
        let mut ends = meta.partial_end_vv.iter();
        match (ends.next(), ends.next()) {
            (Some((&peer, &end)), None) => Ok((peer, end)),
            _ => Err(Error::Invalid),
        }
    })
}

impl Replica {
    // These bytes have already passed verification. Only restore() judges
    // bytes supplied from outside this instance.
    fn reload(&self) -> Result<LoroDoc> {
        let d = load_history(&self.updates)
            .map_err(|e| if e.is_local() { e } else { Error::Engine })?;
        if vector(&d) != self.content.frontier {
            return Err(Error::Engine);
        }
        Ok(d)
    }

    /// Current visible state.
    pub fn content(&self) -> &Content {
        &self.content
    }

    /// The part of the frontier that this author wrote.
    pub fn frontier_of(&self, author: DeviceId) -> Frontier {
        self.content
            .frontier
            .iter()
            .filter(|(peer, _)| self.owners.get(peer) == Some(&author))
            .map(|(&peer, &end)| (peer, end))
            .collect()
    }

    /// Digest of canonical visible state and the ordered, owner-bound version vector.
    pub fn state_hash(&self) -> [u8; 32] {
        self.hash
    }

    /// Recreate only the visible content in a fresh causal history. No old
    /// inserts, tombstones, peers or deleted map/list values enter the copy.
    /// A signed history boundary supplies a deterministic peer seed so that
    /// independent verifiers get the same digest. Use `None` for promotion.
    /// The updates, in order, also construct the image from an empty replica.
    ///
    /// Without a seed every update obeys the limits of `apply`, which can fail
    /// for one field or item that nearly fills an update. A boundary has to
    /// succeed for all valid content and only its image is stored, so that copy
    /// may pass `MAX_UPDATE` and `MAX_VISIBLE` by a few bytes.
    pub fn fresh_copy(&self, author: DeviceId, seed: Option<u64>) -> Result<(Self, Vec<Vec<u8>>)> {
        let mut id = if let Some(seed) = seed {
            seed
        } else {
            let mut bytes = [0; 8];
            rng::fill(&mut bytes).map_err(|_| Error::Rng)?;
            u64::from_be_bytes(bytes)
        };
        while id == u64::MAX || self.owners.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        let margin = if seed.is_some() { COPY_MARGIN } else { 0 };
        let mut peer = Peer { id, next: 0 };
        let mut replica = Self::default();
        let mut updates = Vec::new();
        let mut work = vec![self.content.copy_edits()];
        while let Some(mut edits) = work.pop() {
            match replica.edit_within(author, Some(peer), None, &edits, margin) {
                Ok(Some(change)) => {
                    peer = change.peer;
                    replica = change.replica;
                    updates.push(change.update);
                }
                Ok(None) => {}
                Err(Error::Limit) if edits.len() > 1 => {
                    let tail = edits.split_off(edits.len() / 2);
                    work.push(tail);
                    work.push(edits);
                }
                Err(Error::Limit) => {
                    // Plain text may be accumulated by many smaller writes.
                    let Some(Edit::Splice {
                        at,
                        delete: 0,
                        mut insert,
                    }) = edits.pop()
                    else {
                        return Err(Error::Limit);
                    };
                    let mid = insert.chars().count() / 2;
                    if mid == 0 {
                        return Err(Error::Limit);
                    }
                    let byte = insert.char_indices().nth(mid).ok_or(Error::Limit)?.0;
                    let tail = insert.split_off(byte);
                    work.push(vec![Edit::Splice {
                        at: at + mid,
                        delete: 0,
                        insert: tail,
                    }]);
                    work.push(vec![Edit::Splice {
                        at,
                        delete: 0,
                        insert,
                    }]);
                }
                Err(e) => return Err(e),
            }
        }
        if replica.content.runs != self.content.runs
            || replica.content.fields != self.content.fields
            || replica.content.items != self.content.items
        {
            return Err(Error::Invalid);
        }
        Ok((replica, updates))
    }

    /// Opaque checkpoint body. Its version vector and ownership are verified on load.
    pub fn snapshot(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(3);
        e.u64(1);
        e.array(self.owners.len());
        for (id, owner) in &self.owners {
            e.array(2);
            e.u64(*id);
            owner.encode(&mut e);
        }
        e.bytes(&self.updates);
        e.into_vec()
    }

    /// Reconstruct from authenticated bytes in a fresh engine. The expected digest
    /// comes from the verified tree, never from the untrusted snapshot itself.
    pub fn restore(bytes: &[u8], expected: [u8; 32]) -> Result<Self> {
        Self::restore_within(bytes, expected, max_stored_cost())
    }

    /// As [`Self::restore`], for a state that a verified tree already holds.
    /// A build without the cost limit could accept a longer history than
    /// `restore` does. Its content stays readable while this device has the
    /// memory for it, and every further change is over the limit, so all
    /// devices reach the same verdict on it. Never use this to judge input.
    pub fn restore_accepted(bytes: &[u8], expected: [u8; 32]) -> Result<Self> {
        Self::restore_within(bytes, expected, MEMORY_BUDGET as u64)
    }

    fn restore_within(bytes: &[u8], expected: [u8; 32], max_cost: u64) -> Result<Self> {
        isolated(|| {
            if bytes.len() > MAX_STORED {
                return Err(Error::Limit);
            }
            let mut r = Decoder::new(bytes);
            let bad = |_| Error::Invalid;
            r.array_of(3).map_err(bad)?;
            if r.u64().map_err(bad)? != 1 {
                return Err(Error::Invalid);
            }
            let count = r.array().map_err(bad)?;
            if count > MAX_PEERS {
                return Err(Error::Limit);
            }
            let mut owners = BTreeMap::new();
            for _ in 0..count {
                r.array_of(2).map_err(bad)?;
                let p = r.u64().map_err(bad)?;
                if owners.last_key_value().is_some_and(|(&q, _)| p <= q) {
                    return Err(Error::Invalid);
                }
                owners.insert(p, r.decode().map_err(bad)?);
            }
            let updates = r.bytes().map_err(bad)?;
            r.finish().map_err(bad)?;
            let cost = cost::measure(updates, max_cost)?;
            let d = load_history(updates)?;
            let vv = vector(&d);
            if !vv.keys().eq(owners.keys()) {
                return Err(Error::Peer);
            }
            for (&peer, &end) in &vv {
                check_roots(&d, peer, 0, end)?;
            }
            let content = read_content(&d)?;
            let hash = content.digest(&owners, MAX_VISIBLE + COPY_MARGIN)?;
            if hash != expected {
                return Err(Error::Invalid);
            }
            Ok(Self {
                content,
                owners,
                updates: updates.to_vec(),
                hash,
                cost,
            })
        })
    }

    /// Join two independently created, verified histories with disjoint
    /// peer sets. This is useful when a user combines two independently
    /// created rows. It never imports an unverified author or reassigns a
    /// peer. Use [Self::apply] for edits to a common ancestor.
    pub fn join_independent(&self, other: &Self) -> Result<Self> {
        if other.owners.is_empty() {
            return Ok(self.clone());
        }
        if self.owners.is_empty() {
            return Ok(other.clone());
        }
        isolated(|| {
            let mut owners = self.owners.clone();
            for (&peer, &author) in &other.owners {
                if owners.insert(peer, author).is_some() {
                    return Err(Error::Peer);
                }
            }
            let mut expected = self.content.frontier.clone();
            expected.extend(&other.content.frontier);
            check_vector(&expected)?;
            if self.cost.max(other.cost) > max_cost() {
                return Err(Error::Limit);
            }
            let d = self.reload()?;
            let imported = d
                .import(&other.updates)
                .map_err(|e| failure(&e, Error::Engine))?;
            if imported.pending.is_some()
                || vector(&d) != expected
                || d.try_state_vv().map_err(|e| failure(&e, Error::Invalid))? != d.oplog_vv()
            {
                return Err(Error::History);
            }
            Self::from_merged(&d, owners, MAX_VISIBLE)
        })
    }

    fn from_merged(
        d: &LoroDoc,
        owners: BTreeMap<u64, DeviceId>,
        max_visible: usize,
    ) -> Result<Self> {
        let content = read_content(d)?;
        let hash = content.digest(&owners, max_visible)?;
        let updates = export_local(d, ExportMode::all_updates())?;
        // The engine wrote these bytes itself. If they cannot be read, that says
        // nothing about the update.
        let (updates, cost) = cost::canonical(updates, max_stored_cost()).map_err(|e| match e {
            Error::Limit => Error::Limit,
            _ => Error::Engine,
        })?;
        if updates.len() + 20 + owners.len() * 27 > MAX_SNAPSHOT
            || d.len_changes() > MAX_CHANGES as usize
        {
            return Err(Error::Limit);
        }
        Ok(Self {
            content,
            owners,
            updates,
            hash,
            cost,
        })
    }

    /// Import one complete signed update. v1 writers use one peer per update.
    /// Both the declared range and the engine's actual resulting vector must match.
    pub fn apply(&self, author: DeviceId, update: &[u8]) -> Result<Self> {
        self.apply_within(author, update, 0)
    }

    fn apply_within(&self, author: DeviceId, update: &[u8], margin: usize) -> Result<Self> {
        isolated(|| {
            if update.is_empty() || update.len() > MAX_UPDATE + margin {
                return Err(Error::Limit);
            }
            if self.cost > max_cost() {
                return Err(Error::Limit);
            }
            // Reading even the metadata makes the engine decode every operation.
            cost::measure(update, max_cost())?;
            let m = LoroDoc::decode_import_blob_meta(update, true).map_err(|_| Error::Invalid)?;
            if !matches!(m.mode, EncodedBlobMode::Updates)
                || m.change_num == 0
                || m.change_num > MAX_CHANGES
                || m.partial_end_vv.len() != 1
            {
                return Err(Error::Invalid);
            }
            let (&p, &end) = m.partial_end_vv.iter().next().ok_or(Error::Invalid)?;
            if self.owners.get(&p).is_some_and(|x| *x != author) || p == u64::MAX {
                return Err(Error::Peer);
            }
            let start = self.content.frontier.get(&p).copied().unwrap_or(0);
            if m.partial_start_vv.get(&p).copied().unwrap_or(0) != start || end <= start {
                return Err(Error::History);
            }
            let mut expected = self.content.frontier.clone();
            expected.insert(p, end);
            check_vector(&expected)?;
            let d = self.reload()?;
            let result = d.import(update).map_err(|e| failure(&e, Error::Invalid))?;
            if result.pending.is_some()
                || vector(&d) != expected
                || d.try_state_vv().map_err(|e| failure(&e, Error::Invalid))? != d.oplog_vv()
            {
                return Err(Error::History);
            }
            check_roots(&d, p, start, end)?;
            let mut owners = self.owners.clone();
            owners.insert(p, author);
            Self::from_merged(&d, owners, MAX_VISIBLE + margin)
        })
    }

    /// Prepare an update at the revision the user actually edited. The new
    /// operation is merged onto the latest state, so concurrent inserts survive.
    /// After restoring a device with an old counter, a new peer ID is allocated.
    pub fn edit(
        &self,
        author: DeviceId,
        peer: Option<Peer>,
        base: Option<&Frontier>,
        edits: &[Edit],
    ) -> Result<Option<Change>> {
        self.edit_within(author, peer, base, edits, 0)
    }

    fn edit_within(
        &self,
        author: DeviceId,
        peer: Option<Peer>,
        base: Option<&Frontier>,
        edits: &[Edit],
        margin: usize,
    ) -> Result<Option<Change>> {
        isolated(|| {
            if edits.len() > 3 * MAX_CELLS {
                return Err(Error::Limit);
            }
            let base = base.unwrap_or(&self.content.frontier);
            check_vector(base)?;
            let chosen = peer.filter(|p| {
                p.id != u64::MAX
                    && self.owners.get(&p.id).is_none_or(|x| *x == author)
                    && self.content.frontier.get(&p.id).copied().unwrap_or(0) == p.next
                    && base.get(&p.id).copied().unwrap_or(0) == p.next
            });
            let peer = match chosen {
                Some(p) => p.id,
                None => loop {
                    let mut bytes = [0; 8];
                    rng::fill(&mut bytes).map_err(|_| Error::Rng)?;
                    let id = u64::from_be_bytes(bytes);
                    if id != u64::MAX && !self.owners.contains_key(&id) {
                        break id;
                    }
                },
            };
            let d = self.at(base)?;
            d.set_peer_id(peer).map_err(|e| failure(&e, Error::Peer))?;
            let before = d.oplog_vv();
            for op in edits {
                apply_edit(&d, op)?;
            }
            d.try_commit().map_err(|e| failure(&e, Error::Edit))?;
            let after = d.oplog_vv();
            if after == before {
                return Ok(None);
            }
            let next = *after.get(&peer).ok_or(Error::History)?;
            let update = export_local(&d, ExportMode::updates(&before))?;
            let replica = self.apply_within(author, &update, margin)?;
            Ok(Some(Change {
                update,
                peer: Peer { id: peer, next },
                replica,
            }))
        })
    }

    /// Read at a causally closed frontier. An unknown revision is never rounded.
    pub fn version(&self, base: &Frontier) -> Result<Content> {
        isolated(|| read_content(&self.at(base)?))
    }

    /// Compute the same owner-bound digest as `state_hash` at a named revision.
    /// Peers added after this frontier do not participate in the digest.
    pub fn version_hash(&self, base: &Frontier) -> Result<[u8; 32]> {
        if base == &self.content.frontier {
            return Ok(self.hash);
        }
        self.version(base)?
            .digest(&self.owners, MAX_VISIBLE + COPY_MARGIN)
    }

    fn at(&self, base: &Frontier) -> Result<LoroDoc> {
        check_vector(base)?;
        let d = self.reload()?;
        if *base == self.content.frontier {
            return Ok(d);
        }
        if base
            .iter()
            .any(|(k, n)| self.content.frontier.get(k).is_none_or(|m| n > m))
        {
            return Err(Error::History);
        }
        let vv = base
            .iter()
            .map(|(&p, &n)| (p, n))
            .collect::<VersionVector>();
        let f = d
            .try_vv_to_frontiers(&vv)
            .map_err(|e| failure(&e, Error::History))?;
        let fork = d.fork_at(&f).map_err(|e| failure(&e, Error::History))?;
        fork.try_set_memory_budget(d.memory_budget())
            .map_err(|e| failure(&e, Error::Limit))?;
        if vector(&fork) != *base {
            return Err(Error::History);
        }
        Ok(fork)
    }
}

fn apply_edit(d: &LoroDoc, edit: &Edit) -> Result<()> {
    let bad = |e: LoroError| failure(&e, Error::Edit);
    match edit {
        Edit::Splice { at, delete, insert } => {
            let t = d.get_text("text");
            if at.checked_add(*delete).is_none_or(|n| n > t.len_unicode()) {
                return Err(Error::Edit);
            }
            if insert.len() > MAX_VISIBLE {
                return Err(Error::Limit);
            }
            if *delete > 0 {
                t.delete(*at, *delete).map_err(bad)?;
            }
            if !insert.is_empty() {
                t.insert(*at, insert).map_err(bad)?;
            }
        }
        Edit::Format {
            start,
            end,
            style,
            enabled,
        } => {
            let t = d.get_text("text");
            if start >= end || *end > t.len_unicode() {
                return Err(Error::Edit);
            }
            if *enabled {
                t.mark(*start..*end, style.key(), true).map_err(bad)?;
            } else {
                t.unmark(*start..*end, style.key()).map_err(bad)?;
            }
        }
        Edit::Field { key, value } => {
            if key.is_empty()
                || key.len() > 255
                || value.as_ref().is_some_and(|s| s.len() > MAX_VISIBLE)
            {
                return Err(Error::Edit);
            }
            let m = d.get_map("fields");
            if let Some(v) = value {
                m.insert(key, v.as_str()).map_err(bad)?;
            } else {
                m.delete(key).map_err(bad)?;
            }
        }
        Edit::InsertItem { at, value } => {
            let list = d.get_list("items");
            if *at > list.len() || value.len() > MAX_VISIBLE {
                return Err(Error::Edit);
            }
            list.insert(*at, value.as_str()).map_err(bad)?;
        }
        Edit::DeleteItem { at } => {
            let list = d.get_list("items");
            if *at >= list.len() {
                return Err(Error::Edit);
            }
            list.delete(*at, 1).map_err(bad)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
