//! A grant without history cuts all Loro dependencies at the signed log
//! anchor. Only the old members applying the log see the input to this step.
//! New members bootstrap from a checkpoint of the fresh images.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use fsync_document::Replica;
use fsync_proto::codec::{Bytes, from_slice};
use fsync_proto::ids::Hash32;
use fsync_tree::keys::{self, Key};
use fsync_tree::{MetaOp, NodeRecord, ROOT, TreeState, kind};

use super::{snapshot, tags};
use crate::host::WriteOp;
use crate::inner::{Inner, SpaceCell};
use crate::keyring::keys::Deriver;
use crate::log::receipts::Receipts;
use crate::store::{PlainOp, decode_overlay_value, put_rec, table};
use crate::tree::{ClientPages, terr};
use crate::{DeviceId, Error, NodeId, SpaceId, StoreError, WriteBatch};

pub(crate) struct Boundary {
    epoch: u32,
    author: DeviceId,
    space: SpaceId,
}

/// At most one reset per log position, including consecutive changes of
/// membership between batches. Only inspect epochs anchored at seq - 1.
pub(crate) fn boundary(cell: &SpaceCell, seq: u64, epoch: u32) -> Option<Boundary> {
    let view = cell.view()?;
    for e in (1..=epoch).rev() {
        let n = view.state.epoch_entry(e)?;
        let entry = view.entries.get(n as usize)?;
        if entry.log_seq.checked_add(1) != Some(seq) {
            break;
        }
        if view.state.is_history_break(e) {
            return Some(Boundary {
                epoch: e,
                space: cell.id,
                author: entry.device_id,
            });
        }
    }
    None
}

pub(super) fn needs_cut(record: &NodeRecord) -> bool {
    record.kind == kind::DOCUMENT
        && (record.doc.is_some() || record.meta.keys().any(|k| k.starts_with(tags::PREFIX)))
}

/// The keyring can arrive before the first batch of its epoch. Until that
/// batch is verified, editors must use the identical content-only replica
/// the fold will construct, without mutating the verified tree.
pub(super) fn at_tip(cell: &SpaceCell) -> Option<Boundary> {
    let epoch = cell.view()?.state.current_epoch()?;
    boundary(cell, cell.rec.borrow().seq.checked_add(1)?, epoch)
}

/// If keyring discovery succeeded but fetching its anchor failed, the
/// content to copy is still unknown. Never accept a draft against a partial
/// old history under the newly observed epoch.
pub(super) fn require_anchor(cell: &SpaceCell) -> Result<(), Error> {
    if snapshot::last_break(cell).is_some_and(|seq| cell.rec.borrow().seq < seq) {
        return Err(Error::InvalidArgument(
            "Sync the document's new sharing settings before editing.".into(),
        ));
    }
    Ok(())
}

fn marker_op() -> PlainOp {
    crate::log::build::plain_meta(&MetaOp {
        node: ROOT,
        set: BTreeMap::from([("fsync.document.boundary".into(), None)]),
    })
}

/// A tag can be the first local action after the grant. A snapshot must
/// cover an earlier *post-cut* position even if the document is still empty.
/// Queue that position before preparing its snapshot, including offline.
pub(super) async fn before_tag(inner: &Inner, cell: &SpaceCell) -> Result<(), Error> {
    require_anchor(cell)?;
    if at_tip(cell).is_none() {
        return Ok(());
    }
    let op = marker_op();
    if !crate::outbox::active_intents(inner, &cell.id)
        .await?
        .iter()
        .any(|intent| intent.ops.contains(&op))
    {
        crate::outbox::enqueue(
            inner,
            &cell.id,
            "Start a new document history".into(),
            vec![op],
            vec![],
            0,
            |_| WriteBatch::default(),
        )
        .await?;
    }
    Ok(())
}

/// With no regular file rewraps, a metadata deletion on a reserved absent
/// field supplies the first batch. It carries no content or previous tags.
pub(crate) async fn marker(
    cell: &SpaceCell,
    state: &TreeState<ClientPages>,
) -> Result<Option<PlainOp>, Error> {
    if snapshot::last_break(cell) != Some(cell.rec.borrow().seq) {
        return Ok(None);
    }
    let mut after = None;
    loop {
        let page = state.records(after, 256).await.map_err(terr)?;
        let Some((last, _)) = page.last() else {
            return Ok(None);
        };
        after = Some(*last);
        // An untouched document has no DocState yet. Its first update or
        // named snapshot still needs a position after this signed anchor.
        if page.iter().any(|(_, record)| record.kind == kind::DOCUMENT) {
            return Ok(Some(marker_op()));
        }
    }
}

fn image_key(space: SpaceId, node: NodeId, epoch: u32) -> Vec<u8> {
    [&space.0[..], &node.0, &[0], &epoch.to_be_bytes()].concat()
}

fn label_prefix(space: SpaceId, node: NodeId) -> Vec<u8> {
    [&space.0[..], &node.0, &[1]].concat()
}

fn parent_key(space: SpaceId, node: NodeId) -> Vec<u8> {
    [&space.0[..], &node.0, &[2]].concat()
}

/// A document as it was before a rebuild (C-12.5), in the order of rebuilds.
/// The empty row keeps listing versions independent of their size.
fn replaced_prefix(space: SpaceId, node: NodeId) -> Vec<u8> {
    [&space.0[..], &node.0, &[3]].concat()
}

fn replaced_key(space: SpaceId, node: NodeId, state: &[u8]) -> Vec<u8> {
    [&space.0[..], &node.0, &[4], state].concat()
}

/// Whether replacing the `old` replica by `next` loses nothing that someone
/// could read. Being unable to tell never blocks the replacement: a private
/// copy too many does no harm.
fn contains(next: &Replica, old: &snapshot::Stored) -> bool {
    let Ok(prior) = Replica::restore_accepted(&old.snapshot, old.state.0) else {
        return false;
    };
    let (now, before) = (next.content(), prior.content());
    let same = now.runs == before.runs && now.fields == before.fields && now.items == before.items;
    let empty = before.runs.is_empty() && before.fields.is_empty() && before.items.is_empty();
    same || empty || next.version_hash(&before.frontier) == Ok(old.state.0)
}

/// Another build accepted changes which these rules reject. The shared
/// document loses them on every device, but the content someone could read
/// here stays available as a private version.
async fn keep(
    inner: &Inner,
    out: &mut WriteBatch,
    space: SpaceId,
    node: NodeId,
    old: &snapshot::Stored,
) -> Result<(), Error> {
    let key = replaced_key(space, node, &old.state.0);
    if inner.db.get(table::DOCUMENT_ARCHIVE, &key).await?.is_some() {
        return Ok(());
    }
    let mut label = replaced_prefix(space, node);
    label.extend_from_slice(&inner.now_ms().to_be_bytes());
    label.extend_from_slice(&old.state.0);
    out.put(table::DOCUMENT_ARCHIVE, label, Vec::new());
    put_rec(out, table::DOCUMENT_ARCHIVE, key, old);
    Ok(())
}

/// Which documents of the stored tree its replacement can differ in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The base stays. Only the log after it is judged again.
    Suffix,
    /// Another checkpoint takes the place of the base, possibly one by a
    /// device that judged earlier changes differently.
    Base,
}

/// The document of `next` as this fold produced it, or as its tree names it.
/// `None` if there is none, or if this device cannot open it now.
async fn replica_in<'a>(
    inner: &Inner,
    cell: &SpaceCell,
    node: NodeId,
    record: &NodeRecord,
    folded: &'a super::fold::Fold,
) -> Result<Option<(Cow<'a, Replica>, bool)>, Error> {
    if let Some(replica) = folded.replica(node) {
        return Ok(Some((Cow::Borrowed(replica), false)));
    }
    let Some(doc) = &record.doc else {
        return Ok(None);
    };
    match snapshot::verified(inner, cell, node, doc).await {
        Ok((replica, fetched)) => Ok(Some((Cow::Owned(replica), fetched))),
        Err(e) if e.is_document_stop() || crate::checkpoint::rules::missing(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Compare the documents of the stored tree with those of `next`, which is
/// about to replace it, and add what must survive to the same commit. Reads
/// local rows only, because the pages of the old base may be released.
pub(crate) async fn keep_replaced(
    inner: &Inner,
    cell: &SpaceCell,
    next: &TreeState<ClientPages>,
    folded: &super::fold::Fold,
    scope: Scope,
    out: &mut WriteBatch,
) -> Result<(), Error> {
    let s = cell.id;
    match scope {
        Scope::Suffix => {
            let corrupt = |e: String| Error::Store(StoreError::Corrupt(format!("overlay: {e}")));
            for (key, value) in inner.db.scan_prefix(table::TREE_OVERLAY, &s.0).await? {
                let Ok(Key::Node(node)) = keys::parse(&key[16..]) else {
                    continue;
                };
                let Some(record) =
                    decode_overlay_value(&value).map_err(|e| corrupt(e.to_string()))?
                else {
                    continue;
                };
                let record = NodeRecord::decode(&record).map_err(|e| corrupt(e.to_string()))?;
                // Content that never reached this device cannot be lost here.
                if let Some(doc) = record.doc
                    && let Some(old) = inner
                        .db
                        .get_rec::<snapshot::Stored>(table::DOCUMENT, &snapshot::key(s, node))
                        .await?
                        .filter(|row| row.state.0 == doc.state)
                {
                    keep_document(inner, cell, next, folded, node, &old, out).await?;
                }
            }
        }
        Scope::Base => {
            // One row can be 4 MB. Do not hold all of them at once.
            let end = crate::store::prefix_end(&s.0);
            let mut from = s.0.to_vec();
            loop {
                let rows = inner
                    .db
                    .scan(table::DOCUMENT, &from, end.as_deref(), 8)
                    .await?;
                let Some((last, _)) = rows.last() else {
                    break;
                };
                from = [last, &[0][..]].concat();
                for (key, value) in rows {
                    let node = key.get(16..).and_then(NodeId::from_bytes);
                    // A damaged row holds nothing to save. Reading the
                    // document later fetches its verified snapshot.
                    if let (Some(node), Ok(old)) = (node, from_slice(&value)) {
                        keep_document(inner, cell, next, folded, node, &old, out).await?;
                    }
                }
            }
        }
    }
    // A replay also writes the private copies of a history break again.
    for op in &folded.archives().ops {
        let WriteOp::Put { key, value, .. } = op else {
            continue;
        };
        if key.get(32) != Some(&0) || key.get(..16) != Some(&s.0[..]) {
            continue;
        }
        let Some(node) = NodeId::from_bytes(&key[16..32]) else {
            continue;
        };
        let Some(old) = inner
            .db
            .get_rec::<snapshot::Stored>(table::DOCUMENT_ARCHIVE, key)
            .await?
        else {
            continue;
        };
        let new: snapshot::Stored = from_slice(value).map_err(|_| self::corrupt())?;
        if new.state == old.state {
            continue;
        }
        let kept = Replica::restore_accepted(&new.snapshot, new.state.0)
            .is_ok_and(|replica| contains(&replica, &old));
        if !kept {
            keep(inner, out, s, node, &old).await?;
        }
    }
    Ok(())
}

async fn keep_document(
    inner: &Inner,
    cell: &SpaceCell,
    next: &TreeState<ClientPages>,
    folded: &super::fold::Fold,
    node: NodeId,
    old: &snapshot::Stored,
    out: &mut WriteBatch,
) -> Result<(), Error> {
    let record = next.record(node).await.map_err(terr)?;
    if record.as_ref().is_some_and(|r| {
        // Someone erased this document from Trash. Do not bring it back.
        crate::trash::discarded(r) || r.doc.as_ref().is_some_and(|d| d.state == old.state.0)
    }) {
        return Ok(());
    }
    let replica = match &record {
        Some(record) => replica_in(inner, cell, node, record, folded).await?,
        None => None,
    };
    if let Some((replica, true)) = &replica {
        // Reading this document must keep working offline.
        snapshot::persist(out, cell.id, node, replica);
    }
    if replica.is_none_or(|(replica, _)| !contains(&replica, old)) {
        keep(inner, out, cell.id, node, old).await?;
    }
    Ok(())
}

/// An earlier build set edits of this device aside as conflicts, but these
/// rules accept them, so `next` contains them. Settle those entries, or they
/// would ask someone to recover text that is already there. Others stay.
pub(crate) async fn settle_restored(
    inner: &Inner,
    cell: &SpaceCell,
    next: &TreeState<ClientPages>,
    folded: &super::fold::Fold,
    seq: u64,
    receipts: &mut Receipts,
    out: &mut WriteBatch,
) -> Result<(), Error> {
    let Ok(me) = inner.ready_identity() else {
        return Ok(());
    };
    for intent in crate::outbox::rejected_edits(inner, &cell.id).await? {
        let Some((node, update)) = super::pending::edit(&intent)? else {
            continue;
        };
        // A hidden document is why the entry exists, or it still needs one.
        if next.path(node).await.map_err(terr)?.is_none() {
            continue;
        }
        let Some(record) = next.record(node).await.map_err(terr)? else {
            continue;
        };
        let Ok((peer, end)) = fsync_document::update_end(&update) else {
            continue;
        };
        let has = |f: &super::Frontier| f.get(&peer).is_some_and(|&n| n >= end);
        if folded.copied(node).is_some_and(has)
            || replica_in(inner, cell, node, &record, folded)
                .await?
                .is_some_and(|(replica, _)| has(&replica.frontier_of(me.device_id())))
        {
            receipts.confirm(inner, out, cell.id, &intent, seq).await?;
        }
    }
    Ok(())
}

struct Parent {
    node: NodeId,
    epoch: u32,
    space: SpaceId,
}
crate::store::cbor_record!(Parent {
    node: "node",
    epoch: "epoch",
    space: "space"
});

/// The verified parent log is the only place where a previous reader sees
/// both the private versions and the new child ID. The parent emits moves
/// breadth first. A node whose parent did not move becomes the child's ROOT.
pub(super) async fn promotion(
    out: &mut WriteBatch,
    inner: &Inner,
    cell: &SpaceCell,
    state: &TreeState<ClientPages>,
    moved: &fsync_tree::VersionInput,
    epoch: u32,
    changed: Option<&Replica>,
) -> Result<(), Error> {
    let Some(child) = moved.dest else {
        return Ok(());
    };
    let node = moved.node;
    let Some(record) = state
        .record(node)
        .await
        .map_err(terr)?
        .filter(|r| r.kind == kind::DOCUMENT && r.moved_to == Some(child))
    else {
        return Ok(());
    };
    let descendant = if let Some(id) = record.parent {
        state
            .record(id)
            .await
            .map_err(terr)?
            .is_some_and(|p| p.moved_to == Some(child))
    } else {
        false
    };
    let target = if descendant { node } else { ROOT };
    put_rec(
        out,
        table::DOCUMENT_ARCHIVE,
        parent_key(child, target),
        &Parent {
            node,
            space: cell.id,
            epoch,
        },
    );
    if record.meta.keys().any(|k| k.starts_with(tags::PREFIX)) {
        let fetched;
        let previous = if let Some(r) = changed {
            r
        } else {
            fetched = match &record.doc {
                Some(doc) => snapshot::verified(inner, cell, node, doc).await?.0,
                None => Replica::default(),
            };
            &fetched
        };
        // Epoch zero cannot be a history break. Reserve that slot for
        // the final tagged state of this node in its original space.
        save_archive(out, cell.id, node, 0, &record, previous, true);
    }
    Ok(())
}

impl Boundary {
    pub(super) fn copy(&self, node: NodeId, source: &Replica) -> Result<Replica, Error> {
        let peer = fsync_crypto::hash::hash(
            fsync_crypto::ctx::DOCUMENT_HISTORY_BREAK,
            &[&self.space.0, &node.0, &self.epoch.to_be_bytes()],
        );
        let mut seed = [0; 8];
        seed.copy_from_slice(&peer[..8]);
        let (replica, _) = source
            .fresh_copy(self.author, Some(u64::from_be_bytes(seed)))
            .map_err(super::engine)?;
        Ok(replica)
    }

    /// One prior verified image per tagged or hidden document, never a
    /// second copy for each name. These rows are excluded from checkpoints.
    pub(super) fn archive(
        &self,
        out: &mut WriteBatch,
        node: NodeId,
        record: &NodeRecord,
        previous: &Replica,
        live: bool,
    ) {
        save_archive(out, self.space, node, self.epoch, record, previous, live);
    }
}

fn save_archive(
    out: &mut WriteBatch,
    space: SpaceId,
    node: NodeId,
    epoch: u32,
    record: &NodeRecord,
    previous: &Replica,
    live: bool,
) {
    let mut prefix = label_prefix(space, node);
    prefix.extend_from_slice(&epoch.to_be_bytes());
    let mut saved = false;
    for (key, value) in &record.meta {
        if let Some(label) = key.strip_prefix(tags::PREFIX)
            && !label.is_empty()
            && tags::epoch(value).is_some()
        {
            let key = [&prefix[..], label.as_bytes()].concat();
            out.put(table::DOCUMENT_ARCHIVE, key, value.clone());
            saved = true;
        }
    }
    if !live && record.doc.is_some() {
        // A trashed document must not reappear in the new shared
        // checkpoint. Keep its latest content as a local restore point.
        out.put(table::DOCUMENT_ARCHIVE, prefix, Vec::new());
        saved = true;
    }
    if saved {
        put_rec(
            out,
            table::DOCUMENT_ARCHIVE,
            image_key(space, node, epoch),
            &snapshot::Stored {
                state: Hash32(previous.state_hash()),
                snapshot: Bytes(previous.snapshot()),
            },
        );
    }
}

pub(super) struct Archive {
    pub(super) node: NodeId,
    pub(super) space: SpaceId,
    /// Key of the replica in the same table.
    pub(super) image: Vec<u8>,
    pub(super) tag: Vec<u8>,
}

fn corrupt() -> Error {
    Error::Store(StoreError::Corrupt("Invalid local document archive".into()))
}

/// Current shared names win. Preserve access to an older local copy if a
/// later participant independently chooses the same label.
pub(super) async fn archived(
    inner: &Inner,
    cell: &SpaceCell,
    node: NodeId,
    record: &NodeRecord,
) -> Result<BTreeMap<String, Archive>, Error> {
    let mut result = BTreeMap::new();
    let mut space = cell.id;
    let mut node = node;
    let mut through = u32::MAX;
    let mut seen = BTreeSet::new();
    let keys = Deriver::new(inner);
    while seen.insert(space) {
        let prefix = label_prefix(space, node);
        let rows = inner
            .db
            .scan_prefix(table::DOCUMENT_ARCHIVE, &prefix)
            .await?;
        for (key, tag) in rows.into_iter().rev() {
            let key = &key[prefix.len()..];
            let epoch = u32::from_be_bytes(
                key.get(..4)
                    .and_then(|b| b.try_into().ok())
                    .ok_or_else(corrupt)?,
            );
            if epoch > through
                || (epoch == 0 && cell.id == space)
                || (epoch > 0 && keys.epoch_keys(&space, epoch - 1).is_none())
            {
                continue;
            }
            let name = std::str::from_utf8(&key[4..]).map_err(|_| corrupt())?;
            let base = if name.is_empty() {
                format!("Before sharing (epoch {epoch})")
            } else {
                name.to_owned()
            };
            let mut name = base.clone();
            let mut n = 0;
            while record.meta.contains_key(&format!("{}{name}", tags::PREFIX))
                || result.contains_key(&name)
            {
                n += 1;
                name = if epoch == 0 && n == 1 {
                    format!("{base} (before promotion)")
                } else if n == 1 {
                    format!("{base} (before share {epoch})")
                } else {
                    format!("{base} (before share {epoch}, {n})")
                };
            }
            result.insert(
                name,
                Archive {
                    node,
                    space,
                    image: image_key(space, node, epoch),
                    tag,
                },
            );
        }
        let prefix = replaced_prefix(space, node);
        for (key, _) in inner
            .db
            .scan_prefix(table::DOCUMENT_ARCHIVE, &prefix)
            .await?
        {
            let state = key.get(prefix.len() + 8..).ok_or_else(corrupt)?;
            let base = "Before update";
            let mut name = base.to_owned();
            let mut n = 1;
            while record.meta.contains_key(&format!("{}{name}", tags::PREFIX))
                || result.contains_key(&name)
            {
                n += 1;
                name = format!("{base} ({n})");
            }
            result.insert(
                name,
                Archive {
                    node,
                    space,
                    image: replaced_key(space, node, state),
                    tag: Vec::new(),
                },
            );
        }
        let Some(parent) = inner
            .db
            .get_rec::<Parent>(table::DOCUMENT_ARCHIVE, &parent_key(space, node))
            .await?
        else {
            break;
        };
        // A moved payload alone is not authoritative about another space. Check
        // the child's signed parent and this device's original epoch access.
        if inner
            .space_cell(&space)
            .and_then(|c| c.view())
            .and_then(|v| v.state.parent())
            != Some(parent.space)
            || keys.epoch_keys(&parent.space, parent.epoch).is_none()
        {
            break;
        }
        space = parent.space;
        node = parent.node;
        through = parent.epoch;
    }
    Ok(result)
}

pub(super) async fn archived_replica(inner: &Inner, image: &[u8]) -> Result<Replica, Error> {
    let prior = inner
        .db
        .get_rec::<snapshot::Stored>(table::DOCUMENT_ARCHIVE, image)
        .await?
        .ok_or_else(corrupt)?;
    super::verdict(Replica::restore_accepted(&prior.snapshot, prior.state.0))?.ok_or_else(corrupt)
}
