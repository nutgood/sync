//! A peer counter and a recoverable copy of the visible content commit with
//! every locally authored update. Neither is sent as part of the update.

use fsync_document::{Change, Peer, Replica};
use fsync_proto::codec::{Bytes, from_slice};
use fsync_proto::op::{OpPlain, PayloadBody, SnapshotBody};
use fsync_tree::{Input, TreeOp, TreeState, kind};

use super::{Content, Edit, Frontier, judge, snapshot, tags, verdict};
use crate::inner::{Inner, SpaceCell, SpaceState};
use crate::store::{Intent, PlainOp, cbor_record, outbox_key, put_rec, table};
use crate::tree::{ClientPages, terr};
use crate::{
    DeviceId, Error, NodeId, SpaceId, StoreError, Sync, WriteBatch, objects, outbox, tree,
};

struct LocalPeer {
    id: u64,
    next: u32,
}
cbor_record!(LocalPeer {
    id: "id",
    next: "next"
});

struct Draft {
    seq: u64,
    name: String,
    epoch: u32,
    source: Bytes,
    content: Bytes,
}
cbor_record!(Draft {
    seq: "seq",
    name: "name",
    epoch: "epoch",
    source: "source",
    content: "content"
});

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Source {
    pub base: Frontier,
    pub hash: [u8; 32],
    pub peer: u64,
    pub edits: Vec<Edit>,
}

fn peer_key(space: SpaceId, node: NodeId, device: DeviceId) -> Vec<u8> {
    [&space.0[..], &node.0, &device.0].concat()
}

pub(super) async fn peer(
    inner: &Inner,
    space: SpaceId,
    node: NodeId,
    device: DeviceId,
) -> Result<Option<Peer>, Error> {
    let row = inner
        .db
        .get_rec::<LocalPeer>(table::DOCUMENT_PEER, &peer_key(space, node, device))
        .await?;
    row.map(|p| {
        Ok(Peer {
            id: p.id,
            next: i32::try_from(p.next)
                .map_err(|_| StoreError::Corrupt("Invalid peer counter".into()))?,
        })
    })
    .transpose()
}

pub(super) async fn enqueue(
    inner: &Inner,
    cell: &SpaceCell,
    node: NodeId,
    name: &str,
    change: Change,
    source: Source,
) -> Result<(), Error> {
    let device = inner.ready_identity()?.device_id();
    let peer = LocalPeer {
        id: change.peer.id,
        next: change.peer.next as u32,
    };
    let draft = Draft {
        seq: cell.rec.borrow().seq,
        name: format!("{name}.document.json"),
        epoch: cell
            .view()
            .and_then(|v| v.state.current_epoch())
            .ok_or(Error::KeyUnavailable)?,
        source: Bytes(
            serde_json::to_vec(&source)
                .map_err(|_| Error::Protocol("Could not persist document edits".into()))?,
        ),
        content: Bytes(
            serde_json::to_vec(change.replica.content())
                .map_err(|_| Error::Protocol("Could not save document draft".into()))?,
        ),
    };
    let ops = vec![objects::plain_op(
        &OpPlain::Doc,
        &PayloadBody::Doc(Bytes(change.update)),
        Some(node),
    )];
    crate::check_tx_size(inner, &ops)?;
    outbox::enqueue(
        inner,
        &cell.id,
        format!("Edit document {name}"),
        ops,
        vec![],
        0,
        |id| {
            let mut b = WriteBatch::default();
            put_rec(
                &mut b,
                table::DOCUMENT_PEER,
                peer_key(cell.id, node, device),
                &peer,
            );
            put_rec(
                &mut b,
                table::DOCUMENT_DRAFT,
                outbox_key(&cell.id, id),
                &draft,
            );
            b
        },
    )
    .await?;
    Ok(())
}

// The public edit API always emits a single doc update. Multi-operation
// internal batches, including document promotion, use a separate path.
pub(crate) fn has_draft(intent: &Intent) -> bool {
    matches!(intent.ops.as_slice(), [op] if op.kind == "doc")
}

/// After a stale device skips pruned history, reproduce an unsigned edit
/// against the authenticated checkpoint, never against guessed positions.
/// Keep the input cursor intact when a later queued edit or tag refers to it.
/// The replacement update and its peer allocation commit with the signature.
pub(crate) async fn reapply(
    inner: &Inner,
    cell: &SpaceCell,
    st: &SpaceState,
    intent: &mut Intent,
    extra: &mut WriteBatch,
) -> Result<bool, Error> {
    let floor = cell.rec.borrow().base_seq;
    if !has_draft(intent) {
        return Ok(true);
    }
    let last_break = snapshot::last_break_epoch(cell);
    if floor == 0 && last_break.is_none() {
        return Ok(true);
    }
    let key = outbox_key(&cell.id, intent.id);
    let Some(mut draft) = inner
        .db
        .get_rec::<Draft>(table::DOCUMENT_DRAFT, &key)
        .await?
    else {
        // Imports without a recorded origin cannot cross a history break.
        return Ok(last_break.is_none());
    };
    if last_break.is_some_and(|epoch| draft.epoch < epoch)
        || snapshot::last_break(cell)
            .is_some_and(|anchor| draft.seq < anchor || cell.rec.borrow().seq < anchor)
    {
        return Ok(false);
    }
    if draft.seq >= floor {
        return Ok(true);
    }
    let node = intent.ops[0]
        .node_id
        .ok_or_else(|| StoreError::Corrupt("Missing document target".into()))?;
    let mut source: Source = serde_json::from_slice(&draft.source)
        .map_err(|_| StoreError::Corrupt("Invalid document edit source".into()))?;
    let state = &st.tree.as_ref().ok_or(Error::KeyUnavailable)?.state;
    let replica = signing_replica(inner, cell, state, node).await?;
    if verdict(replica.version_hash(&source.base))? != Some(source.hash) {
        return Ok(false);
    }
    let device = inner.ready_identity()?.device_id();
    let referenced = outbox::active_intents(inner, &cell.id)
        .await?
        .iter()
        .any(|i| {
            i.id > intent.id
                && i.ops
                    .iter()
                    .any(|op| op.node_id == Some(node) && (op.kind == "doc" || is_tag(op)))
        });
    let peer = referenced.then(|| Peer {
        id: source.peer,
        next: source.base.get(&source.peer).copied().unwrap_or(0),
    });
    let edited = replica.edit(device, peer, Some(&source.base), &source.edits);
    let Some(change) = verdict(edited)?.flatten() else {
        return Ok(false);
    };
    if referenced {
        // Later local edits name these exact operation IDs. Do not orphan them.
        let Some(expected) = judge(&replica, device, &update(&intent.ops[0])?)? else {
            return Ok(false);
        };
        if change.replica.state_hash() != expected.state_hash() {
            return Ok(false);
        }
    } else {
        source.peer = change.peer.id;
        draft.source = Bytes(
            serde_json::to_vec(&source)
                .map_err(|_| Error::Protocol("Could not persist document edits".into()))?,
        );
        let allocated = LocalPeer {
            id: change.peer.id,
            next: change.peer.next as u32,
        };
        put_rec(
            extra,
            table::DOCUMENT_PEER,
            peer_key(cell.id, node, device),
            &allocated,
        );
    }
    intent.ops[0] = objects::plain_op(
        &OpPlain::Doc,
        &PayloadBody::Doc(Bytes(change.update)),
        Some(node),
    );
    draft.seq = cell.rec.borrow().seq;
    put_rec(extra, table::DOCUMENT_DRAFT, key, &draft);
    Ok(true)
}

pub(crate) async fn export_draft(
    inner: &Inner,
    space: &SpaceId,
    id: u64,
) -> Result<(String, Vec<u8>), Error> {
    let draft = inner
        .db
        .get_rec::<Draft>(table::DOCUMENT_DRAFT, &outbox_key(space, id))
        .await?
        .ok_or(Error::NotFound)?;
    Ok((draft.name, draft.content.0))
}

impl Sync {
    /// Recover a queued document edit, even if the document has been deleted
    /// or access was revoked. This is a copy of the visible rich content, not
    /// a replay of its history. Call `edit(&draft.copy_edits())` on a fresh
    /// document to save a conflict copy before discarding the blocked intent.
    pub async fn pending_document(&self, space: SpaceId, intent: u64) -> Result<Content, Error> {
        let (_, bytes) = export_draft(&self.inner, &space, intent).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| Error::Store(StoreError::Corrupt("Invalid document draft".into())))
    }
}

/// Target and update of an intent that holds a single edit.
pub(super) fn edit(intent: &Intent) -> Result<Option<(NodeId, Bytes)>, Error> {
    match intent.ops.as_slice() {
        [op] if has_draft(intent) => op.node_id.map(|id| Ok((id, update(op)?))).transpose(),
        _ => Ok(None),
    }
}

fn update(op: &PlainOp) -> Result<Bytes, Error> {
    from_slice(&op.body)
        .map_err(|_| Error::Store(StoreError::Corrupt("Invalid local document update".into())))
}

/// Whether this operation creates the document itself.
fn creates(op: &PlainOp, id: NodeId) -> bool {
    op.kind == "tree"
        && matches!(tree::plain_input(op), Some(Input::Tree(TreeOp::Create { node, .. })) if node == id)
}

pub(super) async fn replay(
    inner: &Inner,
    cell: &SpaceCell,
    id: NodeId,
    doc: &mut Replica,
) -> Result<(), Error> {
    let history = snapshot::last_break_epoch(cell);
    for intent in outbox::active_intents(inner, &cell.id).await? {
        let mut created = false;
        for op in intent.ops {
            if history.is_some() && !created && creates(&op, id) {
                created = true;
            }
            if op.kind == "doc" && op.node_id == Some(id) {
                let unavailable = || {
                    Error::InvalidArgument(
                        "This edit needs an unavailable revision. Export the local copy from Sync details.".into(),
                    )
                };
                // Even a self-contained insert into an empty document cannot
                // become a base for more edits once a grant cut its history.
                // A copy is different. It creates the document in the same
                // batch, so its whole history starts wherever that batch
                // lands. It has no draft row, and signing never withholds it.
                if !created
                    && let Some(epoch) = history
                    && inner
                        .db
                        .get_rec::<Draft>(table::DOCUMENT_DRAFT, &outbox_key(&cell.id, intent.id))
                        .await?
                        .is_none_or(|draft| draft.epoch < epoch)
                {
                    continue;
                }
                let author = inner.ready_identity()?.device_id();
                *doc = judge(doc, author, &update(&op)?)?.ok_or_else(unavailable)?;
            }
        }
    }
    Ok(())
}

async fn signing_replica(
    inner: &Inner,
    cell: &SpaceCell,
    state: &TreeState<ClientPages>,
    node: NodeId,
) -> Result<Replica, Error> {
    let replica = snapshot::load(inner, cell, state, node).await?;
    if let Some(cut) = super::history::at_tip(cell) {
        cut.copy(node, &replica)
    } else {
        Ok(replica)
    }
}

pub(crate) fn is_tag(op: &PlainOp) -> bool {
    op.kind == "meta"
        && matches!(tree::plain_input(op), Some(Input::Meta(m)) if m.set.keys().any(|k| k.starts_with(tags::PREFIX)))
}

pub(crate) fn is_snapshot(op: &PlainOp) -> bool {
    // Raw application blobs also have a Snapshot envelope, with no doc_id.
    op.kind == "snapshot" && op.node_id.is_some()
}

/// The snapshot file key must never be rewrapped into an epoch in which a
/// recipient should only have access to the new, content-only history.
pub(crate) async fn snapshot_allowed(
    cell: &SpaceCell,
    state: &TreeState<ClientPages>,
    intent: &Intent,
    op: &PlainOp,
) -> Result<bool, Error> {
    let Some(anchor) = snapshot::last_break(cell) else {
        return Ok(true);
    };
    let Some(node) = op.node_id else {
        return Ok(true);
    };
    let body: SnapshotBody = from_slice(&op.body)
        .map_err(|_| StoreError::Corrupt("Invalid pending document snapshot".into()))?;
    if node != body.node_id || body.seq <= anchor || cell.rec.borrow().seq <= anchor {
        return Ok(false);
    }
    let Some(record) = state.record(node).await.map_err(terr)? else {
        return Ok(false);
    };
    if record.kind != kind::DOCUMENT {
        return Ok(false);
    }
    let Some(current) = record.doc else {
        return Ok(body.state.0 == Replica::default().state_hash());
    };
    // The tag metadata (checked separately against the new replica below)
    // can also designate a historical state within the post-break history.
    let named = intent
        .ops
        .iter()
        .any(|candidate| candidate.node_id == Some(node) && is_tag(candidate));
    Ok(current.last.seq > anchor && (body.state.0 == current.state || named))
}

/// Recheck only the head intent against the verified tree. A later queued
/// restore cannot establish the dependencies of an earlier update.
pub(crate) async fn can_sign(
    inner: &Inner,
    cell: &SpaceCell,
    state: &TreeState<ClientPages>,
    op: &PlainOp,
    input: &Input,
) -> Result<bool, Error> {
    let node = match input {
        Input::Doc(d) => d.node,
        Input::Meta(m) if m.set.keys().any(|k| k.starts_with(tags::PREFIX)) => m.node,
        _ => return Ok(true),
    };
    if state.path(node).await.map_err(terr)?.is_none()
        || state
            .record(node)
            .await
            .map_err(terr)?
            .is_none_or(|r| r.kind != kind::DOCUMENT)
    {
        return Ok(false);
    }
    let replica = signing_replica(inner, cell, state, node).await?;
    match input {
        Input::Doc(_) => {
            let author = inner.ready_identity()?.device_id();
            Ok(judge(&replica, author, &update(op)?)?.is_some())
        }
        Input::Meta(m) => {
            let min_epoch = snapshot::last_break_epoch(cell).unwrap_or(0);
            for (_, value) in m.set.iter().filter(|(k, _)| k.starts_with(tags::PREFIX)) {
                let Some(bytes) = value.as_deref() else {
                    return Ok(false);
                };
                if tags::epoch(bytes).is_none_or(|e| e < min_epoch)
                    || !tags::valid(&replica, bytes)?
                {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(true),
    }
}
