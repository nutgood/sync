//! Verified document materialization and self-contained checkpoint objects.
//! The digest always comes from a verified tree. A historical scratch fold
//! must never replace the current local row with an older snapshot.

use fsync_chunk::plaintext::{Kind, Plaintext};
use fsync_chunk::{chunk_id, container, edges_hash};
use fsync_crypto::chunk::manifest_root_key;
use fsync_crypto::secret::FileKey;
use fsync_crypto::wrap::{SYM_WRAP_LEN, sym_unwrap};
use fsync_document::Replica;
use fsync_proto::codec::Bytes;
use fsync_proto::ids::Hash32;
use fsync_proto::op::{OpPlain, PayloadBody, SnapshotBody, SnapshotPlain, file_key_ad};
use fsync_tree::{DocState, SnapshotInput, TreeState};
use zeroize::Zeroizing;

use crate::inner::{Inner, SpaceCell, SpaceState};
use crate::keyring::keys::Deriver;
use crate::objects::Stage;
use crate::store::{JobChunk, UploadJob, cbor_record, put_rec, table};
use crate::tree::{ClientPages, terr};
use crate::{
    BlobKind, ChunkId, Error, ManifestId, NodeId, SpaceId, StoreError, VersionId, WriteBatch,
};

/// Most recent signed history break, excluding ordinary key rotations.
pub(crate) fn last_break_epoch(cell: &SpaceCell) -> Option<u32> {
    let view = cell.view()?;
    (1..=view.state.current_epoch()?)
        .rev()
        .find(|&e| view.state.is_history_break(e))
}

/// Sequence immediately preceding the boundary. The first batch beyond it
/// starts a fresh, content-only causal history for every live document.
pub(crate) fn last_break(cell: &SpaceCell) -> Option<u64> {
    let view = cell.view()?;
    let n = view.state.epoch_entry(last_break_epoch(cell)?)?;
    Some(view.state.log_anchor(n).0)
}

pub(super) struct Stored {
    pub(super) state: Hash32,
    pub(super) snapshot: Bytes,
}
cbor_record!(Stored {
    state: "state",
    snapshot: "snapshot"
});

pub(super) fn key(space: SpaceId, node: NodeId) -> Vec<u8> {
    [&space.0[..], &node.0].concat()
}

pub(super) fn persist(batch: &mut WriteBatch, space: SpaceId, node: NodeId, doc: &Replica) {
    put_rec(
        batch,
        table::DOCUMENT,
        key(space, node),
        &Stored {
            state: Hash32(doc.state_hash()),
            snapshot: Bytes(doc.snapshot()),
        },
    );
}

/// A single, immutable object. E2EE uses a fresh key for every export.
/// Plaintext keeps an independent random wrapping token for the shared
/// version and grant machinery. The token is not needed to read the bytes.
pub(crate) struct Sealed {
    pub(crate) manifest_id: ManifestId,
    pub(crate) object: Vec<u8>,
    pub(crate) key: FileKey,
}

pub(crate) fn seal(cell: &SpaceCell, replica: &Replica) -> Result<Sealed, Error> {
    let key = FileKey::generate()?;
    let bytes = Zeroizing::new(replica.snapshot());
    let object = match Plaintext::scope(cell.confidentiality()?, cell.id) {
        Some(scope) => scope.pack(Kind::Snapshot, &bytes).map(|s| s.container),
        None => {
            let (root, prefix) = manifest_root_key(&key);
            container::seal(&root, &prefix, &bytes)
        }
    }
    .map_err(|e| Error::Protocol(format!("document snapshot: {e}")))?;
    let manifest_id = ManifestId(chunk_id(&object).0);
    Ok(Sealed {
        manifest_id,
        object,
        key,
    })
}

type Restore = fn(&[u8], [u8; 32]) -> Result<Replica, fsync_document::Error>;

/// None means that authenticated writer data failed to open or match the
/// declared state. Missing epoch keys, transport and store faults are errors,
/// never a reason for a peer to commit a different tree.
pub(super) async fn open(
    inner: &Inner,
    cell: &SpaceCell,
    input: &SnapshotInput,
) -> Result<Option<Replica>, Error> {
    open_with(inner, cell, input, Replica::restore).await
}

async fn open_with(
    inner: &Inner,
    cell: &SpaceCell,
    input: &SnapshotInput,
    restore: Restore,
) -> Result<Option<Replica>, Error> {
    let (Some(epoch), Some(wrap)) = (input.fk_epoch, input.fk.as_ref()) else {
        return Ok(None);
    };
    let keys = Deriver::new(inner)
        .epoch_keys(&cell.id, epoch)
        .ok_or(Error::KeyUnavailable)?;
    let Ok(fk) = sym_unwrap(
        &keys.sek.file_key_wrap_key(&input.node.0),
        wrap,
        &file_key_ad(&cell.id, epoch, &VersionId(input.manifest_id)),
    ) else {
        return Ok(None);
    };
    let mut fetched = false;
    let object = if let Some(bytes) = inner
        .db
        .blob_get(BlobKind::Pending, &input.manifest_id)
        .await?
    {
        bytes
    } else if let Some(bytes) = crate::objects::cache::get_intact(inner, &input.manifest_id).await?
    {
        bytes
    } else {
        fetched = true;
        crate::checkpoint::fetch_object(inner, &cell.id, &ManifestId(input.manifest_id)).await?
    };
    if chunk_id(&object).0 != input.manifest_id {
        return Err(Error::Protocol(
            "Document object does not match its ID".into(),
        ));
    }
    let result = match keys.plaintext(cell.id) {
        Some(scope) => scope
            .unpack(
                Kind::Snapshot,
                fsync_chunk::ChunkId(input.manifest_id),
                &object,
            )
            .map(<[u8]>::to_vec),
        None => {
            let (root, prefix) = manifest_root_key(&FileKey::from_bytes(*fk));
            container::open(&root, &prefix, None, &object)
        }
    };
    let Ok(bytes) = result else {
        return Ok(None);
    };
    let replica = super::verdict(restore(&Zeroizing::new(bytes), input.state))?;
    if replica.is_some() && fetched {
        crate::objects::cache::put_optional(inner, &input.manifest_id, &object).await?;
    }
    Ok(replica)
}

/// The replica of a state in the verified tree. The tree already settled that
/// this state is valid, possibly by the rules of an earlier build.
pub(super) async fn verified(
    inner: &Inner,
    cell: &SpaceCell,
    node: NodeId,
    doc: &DocState,
) -> Result<(Replica, bool), Error> {
    if let Some(saved) = inner
        .db
        .get_rec::<Stored>(table::DOCUMENT, &key(cell.id, node))
        .await?
        && saved.state.0 == doc.state
    {
        let replica = super::verdict(Replica::restore_accepted(&saved.snapshot, doc.state))?
            .ok_or_else(|| StoreError::Corrupt("invalid verified document".into()))?;
        return Ok((replica, false));
    }
    let snapshot = doc
        .snapshot
        .as_ref()
        .filter(|s| s.at_seq >= doc.last.seq)
        .ok_or_else(|| Error::Store(StoreError::Corrupt("document state is missing".into())))?;
    let input = SnapshotInput {
        node,
        manifest_id: snapshot.manifest_id,
        at_seq: snapshot.at_seq,
        state: doc.state,
        fk_epoch: snapshot.fk_epoch,
        fk: snapshot.fk.clone(),
    };
    let replica = open_with(inner, cell, &input, Replica::restore_accepted)
        .await?
        .ok_or_else(|| {
            Error::FaultyWriter("Document snapshot does not match the verified state.".into())
        })?;
    Ok((replica, true))
}

/// Load only a committed tree while holding its space mutex. Fetch on first
/// access to a cold checkpoint document and save it for future offline use.
pub(crate) async fn load(
    inner: &Inner,
    cell: &SpaceCell,
    state: &TreeState<ClientPages>,
    node: NodeId,
) -> Result<Replica, Error> {
    let Some(doc) = state.record(node).await.map_err(terr)?.and_then(|r| r.doc) else {
        return Ok(Replica::default());
    };
    let (replica, fetched) = verified(inner, cell, node, &doc).await?;
    if fetched {
        let mut b = WriteBatch::default();
        persist(&mut b, cell.id, node, &replica);
        inner.db.commit(b).await?;
    }
    Ok(replica)
}

/// Keep the verified replica locally. Uncommitted edits remain durable in
/// their own outbox entries and are charged once their signed batch arrives.
pub(crate) async fn retain(
    inner: &Inner,
    cell: &SpaceCell,
    node: NodeId,
) -> Result<crate::store::PinDocument, Error> {
    let mut st = cell.state.lock().await;
    if !crate::log::ensure_tree(inner, cell, &mut st).await? {
        return Err(Error::KeyUnavailable);
    }
    let tree = &st.tree.as_ref().ok_or(Error::KeyUnavailable)?.state;
    let replica = load(inner, cell, tree, node).await?;
    Ok(crate::store::PinDocument {
        node,
        state: Hash32(replica.state_hash()),
        size: replica.snapshot().len() as u64,
    })
}

/// A history break must not overtake a queued edit or snapshot.
pub(crate) async fn has_pending(inner: &Inner, cell: &SpaceCell) -> Result<bool, Error> {
    Ok(crate::outbox::active_intents(inner, &cell.id)
        .await?
        .iter()
        .any(|i| {
            i.ops
                .iter()
                .any(|op| op.kind == "doc" || super::is_snapshot(op))
        }))
}

/// A checkpoint or history break may follow a local edit before run() gets
/// a turn. Resume interrupted snapshot uploads and settle local drafts.
pub(crate) async fn settle_pending(inner: &Inner, cell: &SpaceCell) -> Result<(), Error> {
    if has_pending(inner, cell).await? {
        crate::outbox::settle(inner, cell).await?;
    }
    Ok(())
}

/// A document snapshot handed to the outbox.
#[derive(Clone, Copy)]
pub(crate) struct Submitted {
    state: Hash32,
    at_seq: u64,
    at_ms: u64,
}

/// A signed snapshot can fail to fit a nearly full node record.
/// A retry with the identical head cannot help and would loop forever.
fn not_accepted() -> Error {
    Error::InvalidArgument(
        "The document snapshot was not accepted. Check the document metadata size before retrying."
            .into(),
    )
}

pub(crate) enum Progress {
    Safe,
    Settle,
    Submitted(NodeId, Hash32),
}

/// Snapshot up to 16 documents per signed batch to bound staging space.
/// The caller settles this intent outside the space mutex and checks again.
/// A background caller cannot settle. It never stages behind a queued edit,
/// nor the same document again and again while other devices edit it.
pub(crate) async fn stage(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    previous: Option<(NodeId, Hash32)>,
    background: bool,
) -> Result<Progress, Error> {
    if !crate::log::ensure_tree(inner, cell, st).await? {
        return Err(Error::KeyUnavailable);
    }
    let tree = &st.tree.as_ref().ok_or(Error::KeyUnavailable)?.state;
    if let Some(marker) = super::history::marker(cell, tree).await? {
        // A competing checkpoint request must not publish the old tree
        // (or an old snapshot FK) under the new epoch before the duty runs.
        if crate::outbox::active_intents(inner, &cell.id)
            .await?
            .is_empty()
        {
            crate::outbox::enqueue(
                inner,
                &cell.id,
                "Start a new document history".into(),
                vec![marker],
                vec![],
                0,
                |_| WriteBatch::default(),
            )
            .await?;
        }
        return Ok(Progress::Settle);
    }
    let pending = tree.unsafe_documents().await.map_err(terr)?;
    if pending.is_empty() {
        return Ok(Progress::Safe);
    }
    if crate::outbox::active_intents(inner, &cell.id)
        .await?
        .iter()
        .flat_map(|i| &i.ops)
        .any(|op| super::is_snapshot(op) || background && op.kind == "doc")
    {
        return Ok(Progress::Settle);
    }
    let local = inner.ready_identity()?;
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    if !cell.rec.borrow().followed
        || !view
            .local_member(inner, &crate::MemberId::from(local.account_id()))
            .is_some_and(|m| m.role.can_write())
    {
        return Err(Error::InvalidArgument(
            "A writer must snapshot pending document changes before checkpointing.".into(),
        ));
    }
    let now = inner.now_ms();
    let mut nodes = Vec::new();
    for node in pending {
        let last = cell.snapshots.borrow().get(&node).copied();
        if background && let Some(last) = last {
            let doc = tree.record(node).await.map_err(terr)?.and_then(|r| r.doc);
            if doc.is_some_and(|d| d.state == last.state.0 && d.last.seq <= last.at_seq) {
                return Err(not_accepted());
            }
            if now.abs_diff(last.at_ms) < crate::config::SNAPSHOT_RETRY_MS {
                continue;
            }
        }
        nodes.push(node);
        if nodes.len() == 16 {
            break;
        }
    }
    if nodes.is_empty() {
        return Ok(Progress::Settle);
    }
    let seq = cell.rec.borrow().seq;
    let prov = crate::tree::prov_locked(inner, cell, st).await?;
    let mut stage = Stage::new(inner, cell, &prov)?;
    let tree = &st.tree.as_ref().ok_or(Error::KeyUnavailable)?.state;
    let max = inner.api.instance()?.limits.max_batch_bytes;
    let mut progress = Progress::Settle;
    let mut submitted = Vec::new();
    for node in nodes {
        let replica = load(inner, cell, tree, node).await?;
        let state = Hash32(replica.state_hash());
        if previous == Some((node, state)) {
            return Err(not_accepted());
        }
        let sealed = seal(cell, &replica)?;
        let id = sealed.manifest_id;
        let size = sealed.object.len() as u64;
        let edges = edges_hash(&[]);
        let mut op = crate::objects::plain_op(
            &OpPlain::Snapshot(SnapshotPlain {
                manifest_id: id,
                edges_hash: edges,
            }),
            &PayloadBody::Snapshot(SnapshotBody {
                seq,
                state,
                node_id: node,
                fk_wrap: [0; SYM_WRAP_LEN],
            }),
            Some(node),
        );
        op.fk = Some(*sealed.key.expose_secret());
        if stage.ops.is_empty() {
            crate::check_tx_size(inner, std::slice::from_ref(&op))?;
            progress = Progress::Submitted(node, state);
        } else if crate::tx_estimate(&stage.ops) + crate::op_estimate(&op) > max {
            break;
        }
        stage.push(op).await?;
        inner
            .db
            .blob_put(BlobKind::Pending, &id.0, &sealed.object)
            .await?;
        stage.pending_bytes += size;
        submitted.push((
            node,
            Submitted {
                state,
                at_seq: seq,
                at_ms: now,
            },
        ));
        stage.uploads.push(UploadJob {
            edges: vec![],
            chunks: vec![JobChunk(ChunkId(id.0), size)],
            locality: stage.keys.stk.tree_locality(),
            uploaded: 0,
            edges_done: false,
            edges_hash: edges,
            manifest_id: id,
        });
    }
    crate::check_tx_size(inner, &stage.ops)?;
    stage
        .commit(inner, cell, "Save document snapshots".into())
        .await?;
    cell.snapshots.borrow_mut().extend(submitted);
    Ok(progress)
}
