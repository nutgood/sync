//! The durable offline queue (client.md C-16): records, lifecycle, ordering, blocking,
//! cancelling, and sending with the retry rules of C-17.

pub(crate) mod compact;

use fsync_proto::ErrorCode;
use fsync_proto::codec::Bytes;
use fsync_proto::ids::{ManifestId, NodeId, SpaceId};

use crate::error::{Error, TamperCheck, TamperReport};
use crate::events::Event;
use crate::host::WriteBatch;
use crate::inner::{Inner, SpaceCell, SpaceStatus, Wake};
use crate::keyring::keys::Deriver;
use crate::log::build::build_batch;
use crate::retry::Backoff;
use crate::store::{
    Intent, IntentState, OwnBatch, PlainOp, SignedBatch, outbox_key, own_batch_key, put_rec, table,
    version_key,
};

/// A short series of local file writes. Dropping the outermost guard wakes
/// the sender once for all pending spaces. Each write remains separately
/// durable and can still be flushed explicitly.
#[must_use]
pub struct FileWriteGroup(std::rc::Weak<Inner>);

impl FileWriteGroup {
    pub(crate) fn new(inner: &Inner) -> Self {
        inner.file_groups.set(inner.file_groups.get() + 1);
        Self(inner.me.clone())
    }
}

impl Drop for FileWriteGroup {
    fn drop(&mut self) {
        if let Some(inner) = self.0.upgrade() {
            let left = inner.file_groups.get() - 1;
            inner.file_groups.set(left);
            if left == 0
                && let Some(space) = inner.queued_file.take()
            {
                // Wake::Outbox always scans all spaces, including mounts.
                inner.wake(Wake::Outbox(space));
            }
        }
    }
}

impl crate::Sync {
    /// Coalesce background notifications while a host stages a short
    /// series of files. Useful for hosts that serialize access to a reader.
    /// Does not make a transaction. Use Space::put_many for atomic changes.
    pub fn group_file_writes(&self) -> FileWriteGroup {
        FileWriteGroup::new(&self.inner)
    }
}

/// A pending write as shown to the host (C-3.5 `Space::pending`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingWrite {
    /// Intent ID.
    pub intent: u64,
    /// UI label.
    pub label: String,
    /// Lifecycle state (`queued`, `uploading`, `ready`, `sent`, `blocked`).
    pub state: String,
    /// Code when blocked.
    pub blocked: Option<ErrorCode>,
    /// Kept for local recovery. Later writes can sync past this change.
    pub recovery_only: bool,
    /// Ciphertext bytes still to upload.
    pub pending_bytes: u64,
    /// Staged files that can be exported, even after the byte counter reaches zero.
    pub staged_files: usize,
    /// Creation time (ms).
    pub created_ms: u64,
}

impl From<&Intent> for PendingWrite {
    fn from(i: &Intent) -> Self {
        PendingWrite {
            intent: i.id,
            label: i.label.clone(),
            state: i.state.as_str().to_string(),
            blocked: i.blocked.as_deref().map(ErrorCode::parse),
            recovery_only: recovery_only(i),
            pending_bytes: i.pending_bytes,
            // A view also has upload jobs, but its derived pages aren't files.
            staged_files: i
                .ops
                .iter()
                .filter(|op| op.kind == "version")
                .count()
                .min(i.uploads.len())
                + usize::from(crate::document::has_draft(i))
                + usize::from(crate::streams::pending::has_draft(i)),
            created_ms: i.created_ms,
        }
    }
}

/// The items one local write changes. A host that keeps its own copies uses
/// this to protect them before it cancels the write.
#[derive(Clone, Debug)]
pub struct PendingItems {
    /// The write.
    pub write: PendingWrite,
    /// Nodes it creates, with their parents.
    pub created: Vec<(NodeId, NodeId)>,
    /// Nodes that get new file or document content.
    pub content: Vec<NodeId>,
    /// The file versions among that content.
    pub versions: Vec<(NodeId, crate::VersionId)>,
    /// Every node it changes, including those above.
    pub nodes: Vec<NodeId>,
    /// It also does something else, such as sharing or an event log write.
    pub other: bool,
}

impl PendingItems {
    fn read(intent: &Intent) -> Self {
        use fsync_tree::{Input, TreeOp};
        let mut items = PendingItems {
            write: PendingWrite::from(intent),
            created: Vec::new(),
            content: Vec::new(),
            versions: Vec::new(),
            nodes: Vec::new(),
            other: false,
        };
        for op in &intent.ops {
            let node = match crate::tree::plain_input(op) {
                Some(Input::Tree(tree)) => {
                    if let TreeOp::Create { node, parent, .. } = &tree {
                        items.created.push((*node, *parent));
                    }
                    tree.node()
                }
                Some(Input::Meta(meta)) => meta.node,
                Some(Input::Version(version)) => {
                    items.content.push(version.node);
                    items
                        .versions
                        .push((version.node, crate::VersionId(version.version_id)));
                    version.node
                }
                Some(Input::Doc(doc)) => {
                    items.content.push(doc.node);
                    doc.node
                }
                _ => {
                    items.other = true;
                    continue;
                }
            };
            items.nodes.push(node);
        }
        items
    }
}

impl crate::Sync {
    /// The items each local write of a space changes, in the order they were made.
    pub async fn pending_items(&self, space: SpaceId) -> Result<Vec<PendingItems>, Error> {
        let intents = intents(&self.inner, &space).await?;
        Ok(intents.iter().map(PendingItems::read).collect())
    }

    /// All local writes in space and intent order, including unfollowed spaces.
    pub async fn pending_writes(&self) -> Result<Vec<(SpaceId, PendingWrite)>, Error> {
        let mut writes = Vec::new();
        for (key, bytes) in self
            .inner
            .db
            .scan(table::OUTBOX, &[], None, usize::MAX)
            .await?
        {
            let space = key.get(..16).and_then(SpaceId::from_bytes).ok_or_else(|| {
                Error::Store(crate::host::StoreError::Corrupt("outbox key".into()))
            })?;
            let intent = decode_intent(&self.inner, &space, &bytes).await?;
            writes.push((space, PendingWrite::from(&intent)));
        }
        Ok(writes)
    }

    /// Cancel a local write, including after membership loss. Unknown outcomes are refused.
    pub async fn discard_pending_write(&self, space: SpaceId, intent: u64) -> Result<(), Error> {
        let cell = self.inner.space_cell(&space).ok_or(Error::NotFound)?;
        cancel(&self.inner, &cell, intent).await
    }

    /// Read staged uploads in operation order as (original basename, plaintext).
    /// A document edit yields its visible content as `<name>.document.json`.
    /// Event data and immutable blob uploads yield `unsynced-change.bin`
    /// and `unsynced-blob.bin`, respectively.
    /// Metadata and versions referencing existing objects have no staged upload.
    /// This buffers the entire result and never consumes the write.
    pub async fn export_pending_files(
        &self,
        space: SpaceId,
        intent: u64,
    ) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let files = self
            .stream_pending_files(space, intent, async |index, data| {
                if index == chunks.len() {
                    chunks.push(Vec::new());
                }
                chunks[index].extend_from_slice(data);
                Ok(())
            })
            .await?;
        Ok(files
            .into_iter()
            .zip(chunks)
            .map(|((name, _), data)| (name, data))
            .collect())
    }

    /// Stream staged plaintext in operation order, returning name and length for
    /// each file. The sink receives the zero-based file index and at least one
    /// chunk per file (possibly empty). It must discard output on error and
    /// must not re-enter this space. No membership or network is required.
    ///
    /// The contents of a file can take minutes to copy, so other operations in
    /// the space continue meanwhile. A write that settles or is discarded
    /// before its last byte was read may fail with `NotFound`.
    pub async fn stream_pending_files(
        &self,
        space: SpaceId,
        intent: u64,
        mut sink: impl AsyncFnMut(usize, &[u8]) -> Result<(), Error>,
    ) -> Result<Vec<(String, u64)>, Error> {
        let inner = &self.inner;
        let cell = inner.space_cell(&space).ok_or(Error::NotFound)?;
        let mut files = Vec::new();
        let mut staged = Vec::new();
        {
            let _guard = cell.state.lock().await;
            let row = load_intent(inner, &space, intent)
                .await?
                .ok_or(Error::NotFound)?;
            if crate::streams::pending::has_draft(&row) {
                let file = crate::streams::pending::export(inner, &cell, &row, sink).await?;
                return Ok(vec![file]);
            }
            if crate::document::has_draft(&row) {
                let (name, bytes) = crate::document::export_draft(inner, &space, intent).await?;
                sink(0, &bytes).await?;
                files.push((name, bytes.len() as u64));
            }
            for (idx, op) in row.ops.iter().enumerate() {
                let ("version", Some(node)) = (op.kind.as_str(), op.node_id) else {
                    continue;
                };
                // Address the staged record directly. A concurrent version can replace the index.
                let key = version_key(&space, &node, crate::objects::local_seq(intent), idx as u32);
                let v = inner
                    .db
                    .get_rec::<crate::store::VersionRecord>(table::VERSION, &key)
                    .await?
                    .ok_or(Error::NotFound)?;
                let manifest_id = v.manifest_id.ok_or(Error::NotFound)?;
                if !row.uploads.contains(&manifest_id) {
                    continue;
                }
                staged.push(crate::objects::Material {
                    version_id: v.version_id,
                    manifest_id,
                    edges_hash: v.edges_hash.ok_or(Error::NotFound)?,
                    fk: fsync_crypto::secret::FileKey::from_bytes(
                        v.fk.ok_or(Error::KeyUnavailable)?,
                    ),
                    name: v.name,
                    size: v.size,
                    mtime: v.mtime_ms as i64,
                    media_type: v.media_type,
                });
            }
        }
        for m in staged {
            if let Err(e) = self.stream_staged(&cell, &m, files.len(), &mut sink).await {
                // Its chunks go with it, which reads as a missing object.
                return Err(match load_intent(inner, &space, intent).await? {
                    None => Error::NotFound,
                    Some(_) => e,
                });
            }
            files.push((m.name, m.size));
        }
        Ok(files)
    }

    /// Read one staged object. It is immutable and verified on the way, so
    /// this needs no lock.
    async fn stream_staged(
        &self,
        cell: &SpaceCell,
        m: &crate::objects::Material,
        index: usize,
        sink: &mut impl AsyncFnMut(usize, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        use crate::objects::read::{Reader, open_object};
        let inner = &self.inner;
        let opened = open_object(inner, &cell.id, cell.base(), m).await?;
        let mut reader = Reader::new(cell.id, cell.base(), opened, (0, m.size));
        let inline = reader.inline().unwrap_or_default();
        let mut size = inline.len() as u64;
        sink(index, inline).await?;
        while !reader.done() {
            for piece in reader.next_group(inner).await? {
                size += piece.len() as u64;
                sink(index, &piece).await?;
            }
        }
        if size != m.size {
            return Err(Error::Protocol("pending file size mismatch".into()));
        }
        Ok(())
    }
}

/// Promotions and manual checkpoints require a settled local queue for the
/// affected space. Limit repeated attempts on one intent, not the batch size.
pub(crate) async fn settle(inner: &Inner, cell: &SpaceCell) -> Result<(), Error> {
    settle_pending(inner, cell, false).await
}

/// Await only a discard at the front of the queue. In particular, a quota
/// error on a parked upload is not a failure of the deletion that freed space.
pub(crate) async fn settle_discard(inner: &Inner, cell: &SpaceCell) -> Result<(), Error> {
    settle_pending(inner, cell, true).await
}

async fn settle_pending(inner: &Inner, cell: &SpaceCell, discard: bool) -> Result<(), Error> {
    let mut backoff = Backoff::new();
    let mut previous = None;
    let mut attempts = 0;
    loop {
        let Some(head) = active_intents(inner, &cell.id).await?.into_iter().next() else {
            return Ok(());
        };
        if discard && head.discard_base_head.is_none() {
            return Ok(());
        }
        if previous != Some(head.id) {
            previous = Some(head.id);
            attempts = 0;
        }
        if attempts >= 16 {
            return Err(Error::Offline);
        }
        attempts += 1;
        // Only background workers schedule transport retries. A scoped caller
        // needs the original failure while the intent stays durable.
        let result = flush_space(inner, cell, &mut backoff).await;
        if matches!(result, Err(Error::Offline)) {
            inner.set_online(false);
        }
        match result? {
            Flushed::RetryAfter(ms) => inner.host.clock.sleep_ms(ms).await,
            Flushed::Blocked
                if discard
                    && active_intents(inner, &cell.id)
                        .await?
                        .iter()
                        .all(|i| i.discard_base_head.is_none()) =>
            {
                return Ok(());
            }
            Flushed::Blocked => {
                return Err(Error::InvalidArgument(
                    "a blocked write must be retried or cancelled first".into(),
                ));
            }
            Flushed::Empty => return Ok(()),
            Flushed::Waiting => crate::sync_loop::catch_up(inner, cell).await?,
        }
    }
}

fn needs_validation(intent: &Intent) -> bool {
    // A discard plan already checked every node at its exact log head.
    // Do not run the live-parent check on descendants of trashed folders.
    if intent.discard_base_head.is_some() {
        return false;
    }
    crate::streams::guarded_intent(intent)
        || intent.ops.iter().any(|op| {
            matches!(op.kind.as_str(), "tree" | "version" | "doc")
                || crate::document::is_snapshot(op)
                || crate::document::is_tag(op)
        })
}

/// A soft delete may still be resolved by a restore. A promoted node
/// lives in a different space, so a write to its old location needs
/// recovery. When there is no record, the creator is missing
/// even if its local recovery row has already been discarded.
async fn unreachable(
    inner: &Inner,
    space: &SpaceId,
    tree: &fsync_tree::TreeState<crate::tree::ClientPages>,
    node: crate::NodeId,
    intent: u64,
) -> Result<&'static str, Error> {
    use crate::tree::terr;
    use fsync_tree::{Input, TreeOp};
    if let Some(record) = tree.record(node).await.map_err(terr)? {
        if record.moved_to.is_some() {
            return Ok(DESTINATION_MOVED);
        }
        if crate::trash::discarded(&record) {
            return Ok(DESTINATION_DISCARDED);
        }
        for parent in tree
            .ancestors(node)
            .await
            .map_err(terr)?
            .unwrap_or_default()
        {
            if let Some(ancestor) = tree.record(parent).await.map_err(terr)? {
                if ancestor.moved_to.is_some() {
                    return Ok(DESTINATION_MOVED);
                }
                if crate::trash::discarded(&ancestor) {
                    return Ok(DESTINATION_DISCARDED);
                }
            }
        }
        return Ok(DESTINATION_UNREACHABLE);
    }
    let discarded = intents(inner, space).await?.iter().any(|row| {
        row.id < intent
            && row.blocked.as_deref() == Some(DESTINATION_DISCARDED)
            && recovery_only(row)
            && row.ops.iter().any(|op| {
                matches!(crate::tree::plain_input(op),
                    Some(Input::Tree(TreeOp::Create { node: created, .. })) if created == node)
            })
    });
    Ok(if discarded {
        DESTINATION_DISCARDED
    } else {
        DEPENDENCY_UNAVAILABLE
    })
}

/// Replay just this intent. Later queued restores must not make an earlier write look safe.
async fn invalid_destination(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut crate::inner::SpaceState,
    intent: &Intent,
) -> Result<Option<&'static str>, Error> {
    use crate::tree::terr;
    use fsync_tree::{Input, OpPos, TreeOp};
    if !crate::log::ensure_tree(inner, cell, st).await? {
        return Err(Error::KeyUnavailable);
    }
    let mut tree = st.tree.as_ref().ok_or(Error::KeyUnavailable)?.state.fork();
    let seq = cell.rec().seq.max(
        tree.last_applied()
            .max(tree.base_pos())
            .map_or(0, |p| p.seq),
    ) + 1;
    let mut restored = std::collections::BTreeSet::new();
    for (idx, op) in intent.ops.iter().enumerate() {
        if crate::document::is_snapshot(op)
            && !crate::document::snapshot_allowed(cell, &tree, intent, op).await?
        {
            return Ok(Some(DESTINATION_UNREACHABLE));
        }
        let Some(input) = crate::tree::plain_input(op) else {
            continue;
        };
        let target = match &input {
            Input::Tree(TreeOp::Create { parent, .. } | TreeOp::Move { parent, .. }) => {
                Some(*parent)
            }
            Input::Tree(TreeOp::Rename { node, .. }) => Some(*node),
            Input::Version(v) if op.kind == "version" => Some(v.node),
            // Trash recovery may immediately move a restored orphan to the root.
            Input::Tree(TreeOp::Restore { node }) => {
                if tree
                    .record(*node)
                    .await
                    .map_err(terr)?
                    .is_some_and(|r| r.mount.is_none() && crate::trash::discarded(&r))
                {
                    // An unsigned offline restore of a now-discarded file
                    // cannot succeed. Preserve the notice and any staged data.
                    return Ok(Some(
                        if intent.uploads.is_empty() && !crate::document::has_draft(intent) {
                            RESTORE_EXPIRED
                        } else {
                            DESTINATION_DISCARDED
                        },
                    ));
                }
                restored.insert(*node);
                None
            }
            Input::Tree(TreeOp::Delete { node }) => {
                restored.remove(node);
                None
            }
            _ => None,
        };
        if let Some(node) = target
            && tree.path(node).await.map_err(terr)?.is_none()
        {
            return Ok(Some(
                unreachable(inner, &cell.id, &tree, node, intent.id).await?,
            ));
        }
        if (crate::document::has_draft(intent) || crate::document::is_tag(op))
            && !crate::document::can_sign(inner, cell, &tree, op, &input)
                .await
                .inspect_err(|e| inner.signing_wait(cell, intent.id, Some(e)))?
        {
            return Ok(Some(DESTINATION_UNREACHABLE));
        }
        tree.apply(
            OpPos {
                seq,
                idx: idx as u32,
            },
            input,
        )
        .await
        .map_err(terr)?;
    }
    for node in restored {
        if tree.path(node).await.map_err(terr)?.is_none() {
            return Ok(Some(
                unreachable(inner, &cell.id, &tree, node, intent.id).await?,
            ));
        }
    }
    Ok(None)
}

/// The on-disk conflict stays readable and non-retryable by earlier
/// clients. Newer clients retrieve the more specific reason separately.
pub(crate) fn put_recovery(b: &mut WriteBatch, s: &SpaceId, i: &mut Intent) {
    debug_assert!(recovery_only(i));
    if i.blocked.as_deref().is_some_and(|r| {
        matches!(
            r,
            CONFIRMATION_EXPIRED
                | DESTINATION_DISCARDED
                | DESTINATION_MOVED
                | RESTORE_EXPIRED
                | DEPENDENCY_UNAVAILABLE
        )
    }) && let Some(reason) = i.blocked.replace(WRITE_CONFLICT.into())
    {
        put_rec(b, table::META, crate::store::recovery_key(s, i.id), &reason);
    }
    put_rec(b, table::OUTBOX, outbox_key(s, i.id), i);
}

fn forget_recovery(b: &mut WriteBatch, s: &SpaceId, id: u64) {
    b.delete(table::META, crate::store::recovery_key(s, id));
    b.delete(table::META, crate::store::archived_signature_key(s, id));
}

/// A previous version can discard a conflict without knowing about
/// its display hint. Drop those orphan hints and signatures on open.
pub(crate) async fn prune_recovery(inner: &Inner) -> Result<(), Error> {
    use crate::store::RECOVERY_PREFIX;
    let mut b = WriteBatch::default();
    for (key, _) in inner.db.scan_prefix(table::META, RECOVERY_PREFIX).await? {
        let key = &key[RECOVERY_PREFIX.len()..];
        let (space, id) = key
            .split_at_checked(16)
            .and_then(|(s, id)| {
                Some((
                    SpaceId::from_bytes(s)?,
                    u64::from_be_bytes(id.try_into().ok()?),
                ))
            })
            .ok_or_else(|| crate::StoreError::Corrupt("recovery key".into()))?;
        if inner.db.get(table::OUTBOX, key).await?.is_none() {
            forget_recovery(&mut b, &space, id);
        }
    }
    if !b.ops.is_empty() {
        inner.db.commit(b).await?;
    }
    Ok(())
}

async fn decode_intent(inner: &Inner, s: &SpaceId, bytes: &[u8]) -> Result<Intent, Error> {
    let mut i: Intent = fsync_proto::from_slice(bytes)
        .map_err(|e| crate::StoreError::Corrupt(format!("intent: {e}")))?;
    if i.blocked.as_deref() == Some(WRITE_CONFLICT)
        && let Some(reason) = inner
            .db
            .get_rec::<String>(table::META, &crate::store::recovery_key(s, i.id))
            .await?
    {
        i.blocked = Some(reason);
    }
    Ok(i)
}

/// Every intent of a space, in `id` order (C-16.3).
pub(crate) async fn intents(inner: &Inner, s: &SpaceId) -> Result<Vec<Intent>, Error> {
    let mut v = Vec::new();
    for (_, b) in inner.db.scan_prefix(table::OUTBOX, &s.0).await? {
        v.push(decode_intent(inner, s, &b).await?);
    }
    Ok(v)
}

/// An acknowledged write that could not take effect keeps its staged data
/// for local export. It consumed a device sequence and must never be resent.
pub(crate) const WRITE_CONFLICT: &str = "write_conflict";
pub(crate) const CONFIRMATION_EXPIRED: &str = "confirmation_expired";
const RESTORE_EXPIRED: &str = "restore_expired";
const DEPENDENCY_UNAVAILABLE: &str = "dependency_unavailable";
const DESTINATION_MOVED: &str = "destination_moved";
const DESTINATION_DISCARDED: &str = "destination_discarded";
const DESTINATION_UNREACHABLE: &str = "destination_unreachable";

/// Conflicts are recovery records, not dependencies of later edits or of
/// checkpoint duties. Ordinary errors (quota, access, etc.) still stop the queue.
fn recovery_only(i: &Intent) -> bool {
    i.state == IntentState::Blocked
        && i.signed.is_none()
        && matches!(
            i.blocked.as_deref(),
            Some(
                WRITE_CONFLICT
                    | CONFIRMATION_EXPIRED
                    | DEPENDENCY_UNAVAILABLE
                    | RESTORE_EXPIRED
                    | DESTINATION_DISCARDED
                    | DESTINATION_MOVED
                    | crate::document::CONFLICT
                    | crate::streams::HISTORY_CHANGED
            )
        )
}

/// Document edits that reached the log but had no effect there.
pub(crate) async fn rejected_edits(inner: &Inner, s: &SpaceId) -> Result<Vec<Intent>, Error> {
    let mut rows = intents(inner, s).await?;
    rows.retain(|i| {
        recovery_only(i)
            && i.blocked.as_deref() == Some(WRITE_CONFLICT)
            && crate::document::has_draft(i)
    });
    Ok(rows)
}

pub(crate) async fn active_intents(inner: &Inner, s: &SpaceId) -> Result<Vec<Intent>, Error> {
    let mut rows = intents(inner, s).await?;
    rows.retain(|i| !recovery_only(i));
    // A validated, head-bound deletion may be queued behind an unrelated
    // quota-blocked write. Preserve the order of all other intents across
    // restarts and automatic retries. Never pass a signed batch.
    // A delete that passed a refused upload can still be in flight when
    // retry_blocked runs or the process restarts. Replay its assigned device
    // sequence first, even after the old quota error has been cleared.
    if let Some(pos) = rows
        .iter()
        .position(|i| i.signed.is_some())
        .or_else(|| rows.iter().position(|i| i.discard_base_head.is_some()))
        && pos > 0
    {
        rows[..=pos].rotate_right(1);
    }
    Ok(rows)
}

/// Dropping a store future need not cancel the underlying transaction.
/// Invalidate on ordinary return and cancellation alike. A later read is
/// ordered after the write by the store, so it sees the actual outcome.
async fn commit_outbox(inner: &Inner, s: SpaceId, batch: WriteBatch) -> Result<(), Error> {
    struct Invalidate<'a> {
        inner: &'a Inner,
        space: SpaceId,
        returned: bool,
    }
    impl Drop for Invalidate<'_> {
        fn drop(&mut self) {
            if let Some(cell) = self.inner.space_cell(&self.space) {
                crate::tree::invalidate(&cell);
            }
            if !self.returned {
                // The caller can't notify the sender after cancellation.
                self.inner.outbox_counts_stale.set(true);
                self.inner.wake(Wake::Outbox(self.space));
            }
        }
    }
    let mut guard = Invalidate {
        inner,
        space: s,
        returned: false,
    };
    let result = inner.db.commit(batch).await;
    guard.returned = true;
    result.map_err(Error::from)
}

/// Enqueues one intent (one future batch, spec 13.2) together with the `extra` writes
/// (built from the new intent's ID) in one commit (C-10.1 step 6). Returns its ID.
pub(crate) async fn enqueue(
    inner: &Inner,
    s: &SpaceId,
    label: String,
    ops: Vec<PlainOp>,
    uploads: Vec<ManifestId>,
    pending_bytes: u64,
    extra: impl FnOnce(u64) -> WriteBatch,
) -> Result<u64, Error> {
    enqueue_guarded(
        inner,
        s,
        label,
        ops,
        uploads,
        pending_bytes,
        None,
        None,
        extra,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn enqueue_guarded(
    inner: &Inner,
    s: &SpaceId,
    label: String,
    ops: Vec<PlainOp>,
    uploads: Vec<ManifestId>,
    pending_bytes: u64,
    discard_base_head: Option<fsync_proto::ids::Head>,
    derivative: Option<crate::store::Derivative>,
    extra: impl FnOnce(u64) -> WriteBatch,
) -> Result<u64, Error> {
    if ops.is_empty() {
        return Err(Error::InvalidArgument(
            "an intent needs at least one op".into(),
        ));
    }
    let allocation = inner.intent_lock.lock().await;
    let (id, mut b) = inner.db.next_intent(1).await?;
    let intent = Intent {
        id,
        ops,
        label,
        state: if uploads.is_empty() {
            IntentState::Ready
        } else {
            IntentState::Queued
        },
        signed: None,
        blocked: None,
        uploads,
        attempts: 0,
        created_ms: inner.now_ms(),
        pending_bytes,
        discard_base_head,
        derivative,
    };
    put_rec(&mut b, table::OUTBOX, outbox_key(s, id), &intent);
    b.extend(extra(id));
    inner.transfers.unlanded(*s, id);
    inner.transfers.committing(*s, id)?;
    commit_outbox(inner, *s, b).await?;
    drop(allocation);
    inner.transfers.queued(*s, id, pending_bytes);
    // A new intent is never blocked: the counts grow by it, with no outbox scan per write.
    inner.update_status(|st| {
        st.pending_batches += 1;
        st.pending_bytes += pending_bytes;
    });
    if intent.uploads.len() == 1 && inner.file_groups.get() > 0 {
        inner.queued_file.set(Some(*s));
    } else {
        inner.wake(Wake::Outbox(*s));
    }
    Ok(id)
}

/// Enqueues several intents (consecutive IDs, in order) and the `extra` writes built from
/// their IDs in one commit (C-5.3 item 5: rewrap intents with their duty). No intents
/// still commits `extra`.
pub(crate) async fn enqueue_many(
    inner: &Inner,
    s: &SpaceId,
    intents: Vec<(String, Vec<PlainOp>)>,
    extra: impl FnOnce(Vec<u64>) -> WriteBatch,
) -> Result<Vec<u64>, Error> {
    let allocation = inner.intent_lock.lock().await;
    let (first, mut b) = inner.db.next_intent(intents.len() as u64).await?;
    let mut ids = Vec::with_capacity(intents.len());
    for (k, (label, ops)) in intents.into_iter().enumerate() {
        if ops.is_empty() {
            return Err(Error::InvalidArgument(
                "an intent needs at least one op".into(),
            ));
        }
        let id = first + k as u64;
        let intent = Intent {
            id,
            ops,
            label,
            state: IntentState::Ready,
            signed: None,
            blocked: None,
            uploads: Vec::new(),
            attempts: 0,
            created_ms: inner.now_ms(),
            pending_bytes: 0,
            discard_base_head: None,
            derivative: None,
        };
        put_rec(&mut b, table::OUTBOX, outbox_key(s, id), &intent);
        ids.push(id);
    }
    b.extend(extra(ids.clone()));
    commit_outbox(inner, *s, b).await?;
    drop(allocation);
    // Schedule the sender before the recount can yield to cancellation.
    inner.wake(Wake::Outbox(*s));
    refresh_counts(inner).await?;
    Ok(ids)
}

/// A cancelled commit may have completed. Re-read even if the next
/// network operation fails or the affected space is still in backoff.
pub(crate) async fn repair_counts(inner: &Inner) -> Result<(), Error> {
    if inner.outbox_counts_stale.get() {
        refresh_counts(inner).await?;
    }
    Ok(())
}

/// Recomputes `Status.pending_batches/pending_bytes/blocked` from the outbox.
pub(crate) async fn refresh_counts(inner: &Inner) -> Result<(), Error> {
    // Serialize with the fast increment in enqueue. A cancellation during
    // this scan must not be lost when the count is published.
    inner.outbox_counts_stale.set(true);
    let _allocation = inner.intent_lock.lock().await;
    let mut stale = inner.signing_stops();
    let mut n = 0u64;
    let mut bytes = 0u64;
    let mut blocked = Vec::new();
    let mut queued = std::collections::HashMap::new();
    for (k, v) in inner.db.scan(table::OUTBOX, &[], None, usize::MAX).await? {
        let s = k
            .get(..16)
            .and_then(SpaceId::from_bytes)
            .ok_or_else(|| crate::StoreError::Corrupt("outbox key".into()))?;
        let i = decode_intent(inner, &s, &v).await?;
        if i.state != IntentState::Blocked && stale.get(&s) == Some(&i.id) {
            stale.remove(&s);
        }
        n += 1;
        bytes += i.pending_bytes;
        queued.insert((s, i.id), i.pending_bytes);
        if i.state == IntentState::Blocked {
            blocked.push((
                s,
                i.id,
                ErrorCode::parse(i.blocked.as_deref().unwrap_or("internal")),
            ));
        }
    }
    // An interrupted discard can empty a queue. The sender no
    // longer visits it, so clear the old stop here after a full scan.
    for (s, id) in stale {
        if let Some(cell) = inner.space_cell(&s) {
            inner.signing_wait(&cell, id, None);
        }
    }
    inner.update_status(|s| {
        s.pending_batches = n;
        s.pending_bytes = bytes;
        s.blocked = blocked;
    });
    inner.transfers.settle(&queued);
    inner.outbox_counts_stale.set(false);
    Ok(())
}

async fn put_intent(inner: &Inner, s: &SpaceId, i: &Intent) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    put_rec(&mut b, table::OUTBOX, outbox_key(s, i.id), i);
    inner.db.commit(b).await?;
    Ok(())
}

async fn load_intent(inner: &Inner, s: &SpaceId, id: u64) -> Result<Option<Intent>, Error> {
    Ok(inner.db.get_rec(table::OUTBOX, &outbox_key(s, id)).await?)
}

/// Blocks an intent (C-16.4) and emits `WriteBlocked`.
pub(crate) async fn block(
    inner: &Inner,
    s: &SpaceId,
    mut i: Intent,
    code: ErrorCode,
) -> Result<(), Error> {
    i.state = IntentState::Blocked;
    i.blocked = Some(code.as_str().to_string());
    if recovery_only(&i) {
        let mut b = WriteBatch::default();
        i.pending_bytes = 0;
        put_recovery(&mut b, s, &mut i);
        inner.db.commit(b).await?;
        if let Some(cell) = inner.space_cell(s) {
            crate::tree::invalidate(&cell);
        }
    } else {
        put_intent(inner, s, &i).await?;
    }
    refresh_counts(inner).await?;
    inner.emit(Event::WriteBlocked {
        space: *s,
        intent: i.id,
        code,
    });
    Ok(())
}

/// C-9.5 steps 1–6: builds and signs the batch of intent `id` and commits the signed form,
/// the `own_batch` row and `space.device_seq` (C-5.3 item 3) before anything is sent.
pub(crate) async fn sign_intent(inner: &Inner, cell: &SpaceCell, id: u64) -> Result<(), Error> {
    sign(inner, cell, id, None, &[]).await.map(|_| ())
}

/// A revoked space can refuse the pull before we ever append. Mark its
/// first write just as we would on a refused append, and restart the
/// queue scan. Cancellation can win while the request is in flight.
async fn pull_before_sign(inner: &Inner, cell: &SpaceCell, id: u64) -> Result<Option<bool>, Error> {
    match crate::sync_loop::catch_up_covered(inner, cell).await {
        Ok(covered) => Ok(Some(covered)),
        Err(Error::Server {
            code: code @ (ErrorCode::NotMember | ErrorCode::NotFound),
            ..
        }) => {
            let _guard = cell.state.lock().await;
            if let Some(current) = load_intent(inner, &cell.id, id).await?
                && current.signed.is_none()
                && current.state != IntentState::Blocked
            {
                block(inner, &cell.id, current, code).await?;
            }
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// With a budget, return false without consuming a sequence if this write
/// needs the staged path or fresh state before signing.
async fn sign(
    inner: &Inner,
    cell: &SpaceCell,
    id: u64,
    budget: Option<usize>,
    tail: &[Intent],
) -> Result<bool, Error> {
    let s = cell.id;
    let mut st = cell.state.lock().await;
    cell.check_not_faulted()?;
    let needs_pull = {
        let rec = cell.rec.borrow();
        // A restored root can be behind just like a partially loaded child.
        rec.pending_promotion.is_some() || !cell.initial_log_covered.get()
    };
    if needs_pull {
        drop(st);
        let Some(covered) = pull_before_sign(inner, cell, id).await? else {
            return Ok(true);
        };
        st = cell.state.lock().await;
        cell.check_not_faulted()?;
        if !covered {
            return Err(Error::server(fsync_proto::Problem::new(
                ErrorCode::Unavailable,
                "waiting for the current log before signing",
            )));
        }
    }
    let Some(mut intent) = load_intent(inner, &s, id).await? else {
        return Ok(true);
    };
    if intent.signed.is_some() || recovery_only(&intent) {
        return Ok(true);
    }
    if budget.is_some() && !compact::candidate(&intent) {
        return Ok(false);
    }
    // Recheck queued rows under the space lock. A user can cancel an
    // individual file after the queue scan but before signing.
    let own_ops = intent.ops.len();
    let own_uploads = intent.uploads.len();
    for row in tail {
        if load_intent(inner, &s, row.id).await?.as_ref() != Some(row) {
            return Ok(false);
        }
        intent.ops.extend_from_slice(&row.ops);
        intent.uploads.extend_from_slice(&row.uploads);
    }
    if intent
        .discard_base_head
        .is_some_and(|head| head != cell.rec().head)
    {
        drop(st);
        cancel(inner, cell, id).await?;
        return Err(crate::trash::changed());
    }
    if crate::streams::stale(cell, &intent)? {
        if budget.is_some() {
            return Ok(false);
        }
        if intent.derivative.is_some() {
            drop(st);
            return cancel(inner, cell, id).await.map(|_| true);
        }
        return block(
            inner,
            &s,
            intent,
            ErrorCode::Other(crate::streams::HISTORY_CHANGED.into()),
        )
        .await
        .map(|_| true);
    }
    if matches!(*cell.status.borrow(), SpaceStatus::KeyUnavailable) {
        // C-9.7 case 3: queued but not signed meanwhile.
        return Err(Error::KeyUnavailable);
    }
    let mut b = WriteBatch::default();
    let invalid = if needs_validation(&intent) {
        invalid_destination(inner, cell, &mut st, &intent).await?
    } else {
        None
    };
    let valid = invalid.is_none()
        && crate::document::reapply(inner, cell, &st, &mut intent, &mut b)
            .await
            .inspect_err(|e| inner.signing_wait(cell, id, Some(e)))?;
    inner.signing_wait(cell, id, None);
    if !valid {
        // A remote restore or history change might make this valid. Let
        // the normal pre-sign pull run before deciding to block it.
        if budget.is_some() {
            return Ok(false);
        }
        let reason = if crate::document::has_draft(&intent)
            || intent.ops.iter().any(crate::document::is_snapshot)
        {
            crate::document::CONFLICT
        } else {
            invalid.unwrap_or(DESTINATION_UNREACHABLE)
        };
        return block(inner, &s, intent, ErrorCode::Other(reason.into()))
            .await
            .map(|_| true);
    }
    let identity = inner.ready_identity()?;
    let view = cell
        .view()
        .ok_or_else(|| Error::Protocol("space keyring not verified".into()))?;
    let epoch = view
        .state
        .current_epoch()
        .ok_or_else(|| Error::Protocol("keyring without an epoch".into()))?;
    let keys = Deriver::new(inner)
        .epoch_keys(&s, epoch)
        .ok_or(Error::KeyUnavailable)?;
    let mut rec = cell.rec();
    let max = inner.api.instance()?.limits.max_batch_bytes;
    let built = match build_batch(&s, &view, &keys, &identity, &rec, &intent.ops, max) {
        Ok(b) => b,
        Err(Error::TxTooLarge) if !tail.is_empty() => return Ok(false),
        Err(Error::TxTooLarge) => {
            block(inner, &s, intent, ErrorCode::BatchTooLarge).await?;
            return Err(Error::TxTooLarge);
        }
        Err(e) => return Err(e),
    };
    if let Some(limit) = budget
        && !compact::fits(inner, &s, &intent, &built, limit).await?
    {
        return Ok(false);
    }
    let device_seq = built.batch.device_seq;
    intent.signed = Some(SignedBatch {
        bytes: Bytes(built.bytes),
        epoch: built.epoch,
        device_seq,
        keyring_len: built.batch.keyring_len,
        commit_after: budget.map(|_| built.batch.seen_seq),
        commit_members: (!tail.is_empty()).then(|| tail.iter().map(|row| row.id).collect()),
    });
    intent.ops.truncate(own_ops);
    intent.uploads.truncate(own_uploads);
    intent.state = IntentState::Sent;
    rec.device_seq = device_seq;
    let reapplied = !b.ops.is_empty();
    for mut row in tail.iter().cloned() {
        row.state = IntentState::Sent;
        put_rec(&mut b, table::OUTBOX, outbox_key(&s, row.id), &row);
    }
    put_rec(&mut b, table::OUTBOX, outbox_key(&s, id), &intent);
    put_rec(
        &mut b,
        table::OWN_BATCH,
        own_batch_key(&s, device_seq),
        &OwnBatch {
            batch_id: built.batch.id(),
            intent_id: id,
        },
    );
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    *cell.rec.borrow_mut() = rec;
    if reapplied {
        crate::tree::invalidate(cell);
    }
    Ok(true)
}

/// Re-signing (C-9.5): deletes the `own_batch` row, sets `space.device_seq` back to
/// `signed.device_seq - 1` (or to `device_seq_floor` when the server is ahead), clears
/// `signed`, in one commit. Only for definitive rejections.
async fn unsign(
    inner: &Inner,
    cell: &SpaceCell,
    original: &Intent,
    device_seq_floor: Option<u64>,
) -> Result<bool, Error> {
    let id = original.id;
    let s = cell.id;
    let _g = cell.state.lock().await;
    let Some(mut intent) = load_intent(inner, &s, id).await? else {
        return Ok(false);
    };
    if recovery_only(&intent) || intent.signed != original.signed {
        return Ok(false);
    }
    let Some(signed) = intent.signed.take() else {
        return Ok(false);
    };
    let mut rec = cell.rec();
    rec.device_seq = match device_seq_floor {
        Some(f) => f,
        None => signed.device_seq.saturating_sub(1),
    };
    let mut b = WriteBatch::default();
    queue_unsigned(inner, &mut b, &s, intent, signed).await?;
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    *cell.rec.borrow_mut() = rec;
    Ok(true)
}

/// A verified promotion or a write from before a restore won this device
/// position. Release the newer signature in the same commit. Never
/// rewind the counter or report a receipt for the displaced intent.
pub(crate) async fn displace(
    inner: &Inner,
    b: &mut WriteBatch,
    s: &SpaceId,
    id: u64,
    device_seq: u64,
) -> Result<(), Error> {
    if let Some(mut intent) = load_intent(inner, s, id).await?
        && !recovery_only(&intent)
        && let Some(signed) = intent.signed.take()
        && signed.device_seq == device_seq
    {
        return queue_unsigned(inner, b, s, intent, signed).await;
    }
    b.delete(table::OWN_BATCH, own_batch_key(s, device_seq));
    Ok(())
}

async fn queue_unsigned(
    inner: &Inner,
    b: &mut WriteBatch,
    s: &SpaceId,
    mut intent: Intent,
    signed: SignedBatch,
) -> Result<(), Error> {
    let id = intent.id;
    // Catch-up can displace a signature after a definitive refusal. Keep
    // that refusal and the user's choice to retry or discard the write.
    if intent.state != IntentState::Blocked {
        intent.state = if signed.commit_after.is_some() && !intent.uploads.is_empty() {
            IntentState::Queued
        } else {
            IntentState::Ready
        };
    }
    b.delete(table::OWN_BATCH, own_batch_key(s, signed.device_seq));
    for mut row in compact::members(inner, s, id, &signed).await? {
        row.state = IntentState::Queued;
        put_rec(b, table::OUTBOX, outbox_key(s, row.id), &row);
    }
    put_rec(b, table::OUTBOX, outbox_key(s, id), &intent);
    Ok(())
}

/// Remove a provisional version. A confirmed batch writes its durable
/// index in the same commit, so a read of the old index cannot decide
/// whether to delete it. A discarded batch has no replacement index.
pub(crate) async fn forget_staged_versions(
    inner: &Inner,
    b: &mut WriteBatch,
    s: &SpaceId,
    intent: &Intent,
    confirmed: bool,
) -> Result<(), Error> {
    let seq = crate::objects::local_seq(intent.id);
    for (i, op) in intent.ops.iter().enumerate() {
        if let (Some(n), "version" | "tombstone" | "moved") = (op.node_id, op.kind.as_str()) {
            b.delete(table::VERSION, version_key(s, &n, seq, i as u32));
            if !confirmed && let Some(v) = crate::store::plain_version_id(op) {
                // A verified record can already supersede this local index,
                // including the acknowledged version of a hidden file.
                let key = crate::store::version_idx_key(s, &v);
                if inner.db.get(table::VERSION_IDX, &key).await?
                    == Some(crate::store::version_idx_value(&n, seq, i as u32))
                {
                    b.delete(table::VERSION_IDX, key);
                }
            }
        }
    }
    Ok(())
}

/// C-16.5: deletes an intent that is not sent (or sent and definitively rejected), its
/// upload jobs and local version records, in one commit.
pub(crate) async fn cancel(inner: &Inner, cell: &SpaceCell, id: u64) -> Result<(), Error> {
    let s = cell.id;
    let _g = cell.state.lock().await;
    let Some(intent) = load_intent(inner, &s, id).await? else {
        return Err(Error::NotFound);
    };
    if intent.state == IntentState::Sent {
        return Err(Error::InvalidArgument(
            "the intent was sent; its outcome is not known yet".into(),
        ));
    }
    let mut b = WriteBatch::default();
    b.delete(table::OUTBOX, outbox_key(&s, id));
    for op in &intent.ops {
        // Never sent, so a checkpoint may stage the same snapshot again.
        if crate::document::is_snapshot(op)
            && let Some(node) = op.node_id
        {
            cell.snapshots.borrow_mut().remove(&node);
        }
    }
    if recovery_only(&intent) {
        forget_recovery(&mut b, &s, id);
    }
    if crate::document::has_draft(&intent) {
        b.delete(table::DOCUMENT_DRAFT, outbox_key(&s, id));
    }
    let mut rolled_back = None;
    if let Some(signed) = &intent.signed {
        b.delete(table::OWN_BATCH, own_batch_key(&s, signed.device_seq));
        // A definitively rejected batch consumed no server `device_seq`: give it back, as
        // `unsign` does, or the next batch leaves a gap (`bad_device_seq`, C-16.3).
        let mut rec = cell.rec();
        if rec.device_seq == signed.device_seq {
            rec.device_seq = signed.device_seq.saturating_sub(1);
            put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
            rolled_back = Some(rec);
        }
    }
    for m in &intent.uploads {
        b.delete(table::PENDING_OBJ, crate::store::pending_obj_key(&s, m));
    }
    forget_staged_versions(inner, &mut b, &s, &intent, false).await?;
    // Pending blobs of the cancelled jobs go after their rows (C-2.4 rule).
    let mut blobs = Vec::new();
    for m in &intent.uploads {
        if let Some(j) = inner
            .db
            .get_rec::<crate::store::UploadJob>(
                table::PENDING_OBJ,
                &crate::store::pending_obj_key(&s, m),
            )
            .await?
        {
            blobs.extend(j.chunks.iter().map(|c| c.0));
        }
    }
    let allocation = inner.intent_lock.lock().await;
    commit_outbox(inner, s, b).await?;
    inner.outbox_counts_stale.set(true);
    drop(allocation);
    inner.signing_wait(cell, id, None);
    inner
        .transfers
        .update(s, id, crate::TransferPhase::Cancelled, Some(0));
    if let Some(rec) = rolled_back {
        *cell.rec.borrow_mut() = rec;
    }
    inner.wake(Wake::Outbox(s));
    crate::objects::release_pending(inner, blobs).await?;
    refresh_counts(inner).await?;
    Ok(())
}

/// After `cancel` deleted `intent` while its uploads ran (C-16.5): removes any upload job
/// row the worker wrote back and the `Pending` blobs no other job lists.
async fn drop_cancelled_jobs(inner: &Inner, s: &SpaceId, intent: &Intent) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    let mut blobs = Vec::new();
    for m in &intent.uploads {
        let k = crate::store::pending_obj_key(s, m);
        if let Some(j) = inner
            .db
            .get_rec::<crate::store::UploadJob>(table::PENDING_OBJ, &k)
            .await?
        {
            blobs.extend(j.chunks.iter().map(|c| c.0));
            b.delete(table::PENDING_OBJ, k);
        }
    }
    inner.db.commit(b).await?;
    crate::objects::release_pending(inner, blobs).await?;
    Ok(())
}

/// What [`flush_space`] reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flushed {
    /// No intent left.
    Empty,
    /// The first intent was sent; waiting for it to appear in the log.
    Waiting,
    /// The queue is blocked (C-16.4).
    Blocked,
    /// Retry after this many ms (repeated conflicts or redirects).
    RetryAfter(u64),
}

/// The outbox worker of one space (C-16.3): strictly in `id` order, at most one intent sent
/// and unverified at a time.
pub(crate) async fn flush_space(
    inner: &Inner,
    cell: &SpaceCell,
    backoff: &mut Backoff,
) -> Result<Flushed, Error> {
    let _worker = cell.outbox.lock().await;
    flush_locked(inner, cell, backoff, None).await
}

/// Sync only already requested, independent moves into Trash. A preview
/// never starts a parked upload, even if an automatic retry races this call.
pub(crate) async fn sync_trash_deletes(
    inner: &Inner,
    cell: &SpaceCell,
    roots: &std::collections::HashSet<crate::NodeId>,
) -> Result<(), Error> {
    let Some(_worker) = cell.outbox.try_lock() else {
        return Ok(());
    };
    match flush_locked(inner, cell, &mut Backoff::new(), Some(roots)).await? {
        Flushed::Empty | Flushed::Blocked => Ok(()),
        Flushed::RetryAfter(_) | Flushed::Waiting => Err(Error::Offline),
    }
}

/// A restored backup can sign at an occupied sequence. A concurrent
/// pull must neither accept the different record nor fault the space
/// while the response deciding between those cases is still in flight.
#[derive(Clone, Copy)]
pub(crate) struct Appending {
    pub intent: u64,
    pub device_seq: u64,
    pub reply: AppendReply,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppendReply {
    Waiting,
    Accepted,
    Occupied,
    StaleKeyring,
}

pub(crate) struct AppendGuard<'a>(&'a SpaceCell);

impl<'a> AppendGuard<'a> {
    pub(crate) fn start(cell: &'a SpaceCell, intent: u64, device_seq: u64) -> Self {
        debug_assert!(cell.append.get().is_none());
        cell.append.set(Some(Appending {
            intent,
            device_seq,
            reply: AppendReply::Waiting,
        }));
        Self(cell)
    }

    pub(crate) fn received(&self, result: &Result<bool, Error>) {
        let Some(mut current) = self.0.append.get() else {
            return;
        };
        // Only the refusal for this exact append permits reconciliation.
        // Publish it before looking up the current row or awaiting any lock.
        current.reply = match result {
            Ok(_) => AppendReply::Accepted,
            Err(Error::Server {
                code: ErrorCode::BadDeviceSeq,
                problem,
            }) if problem.seq.is_some_and(|seq| seq >= current.device_seq) => AppendReply::Occupied,
            Err(Error::Server {
                code: ErrorCode::StaleKeyring,
                ..
            }) => AppendReply::StaleKeyring,
            _ => AppendReply::Waiting,
        };
        self.0.append.set(Some(current));
    }
}

impl Drop for AppendGuard<'_> {
    fn drop(&mut self) {
        self.0.append.set(None);
    }
}

// C-16.3: the caller holds the space's outbox lock.
async fn flush_locked(
    inner: &Inner,
    cell: &SpaceCell,
    backoff: &mut Backoff,
    trash: Option<&std::collections::HashSet<crate::NodeId>>,
) -> Result<Flushed, Error> {
    let s = cell.id;
    let mut retries = Retries::default();
    loop {
        cell.check_not_faulted()?;
        cell.check_engine()?;
        let mut list = active_intents(inner, &s).await?;
        inner.reconcile_signing_stop(cell, &list);
        if let Some(roots) = trash {
            let Some(index) = crate::trash::next_delete(inner, cell, &list, roots).await? else {
                return Ok(Flushed::Empty);
            };
            list.swap(0, index);
        }
        let Some(first) = list.first() else {
            return Ok(Flushed::Empty);
        };
        if matches!(*cell.status.borrow(), SpaceStatus::KeyUnavailable) {
            return Err(Error::KeyUnavailable);
        }
        // The commit endpoint checks the exact signed base under the same
        // lock as the append. A stale base forces a verified pull and a
        // new validation before signing again.
        if !retries.legacy
            && compact::candidate(first)
            && !inner.api.host.transport.offline_hint()
            && let Some(limit) = inner.api.instance()?.limits.commit_bytes
            && first.pending_bytes < u64::from(limit)
        {
            let limit = limit.min(fsync_proto::api::COMMIT_BYTES) as usize;
            let mut count = if retries.solo {
                1
            } else {
                compact::prefix(&list, limit)
            };
            while count > 1 {
                if sign(inner, cell, first.id, Some(limit), &list[1..count]).await? {
                    break;
                }
                // Exact encoded size, a missing chunk or a cancelled row
                // may shorten a group. A single large file still streams.
                count /= 2;
            }
            if count > 1 || sign(inner, cell, first.id, Some(limit), &[]).await? {
                continue;
            }
        }
        let first = list.remove(0);
        // Background workers and promotion can flush without a preceding pull.
        // Check guarded objects before uploading chunks and again
        // before signing. A grant can occur during a long upload.
        let validate = first.state == IntentState::Ready && needs_validation(&first)
            || matches!(first.state, IntentState::Queued | IntentState::Uploading)
                && crate::streams::guarded_intent(&first);
        if validate && pull_before_sign(inner, cell, first.id).await?.is_none() {
            continue;
        }
        match first.state {
            IntentState::Blocked | IntentState::Queued | IntentState::Uploading => {
                // C-16.5: `cancel` runs under the space mutex and may delete the intent while
                // its uploads run (they do not hold the mutex). Every write of the intent
                // here re-reads it under the mutex, so a cancelled intent is never put back.
                {
                    let mut st = cell.state.lock().await;
                    let Some(mut i) = load_intent(inner, &s, first.id).await? else {
                        continue;
                    };
                    if i.state != first.state || i.signed != first.signed {
                        continue;
                    }
                    // Don't spend quota uploading bytes to a known discarded
                    // destination. A soft deletion can also become permanent
                    // while a write waits for a restore or additional quota.
                    // Use only the verified tree on hand. Ready writes are
                    // checked again after catch-up, just before signing.
                    if i.signed.is_none()
                        && i.derivative.is_none()
                        && matches!(
                            i.blocked.as_deref(),
                            None | Some(DESTINATION_UNREACHABLE | "quota_exceeded")
                        )
                        && cell.view().is_some_and(|v| {
                            v.state
                                .min_engine_at(v.state.len(), fsync_proto::op::TREE_ENGINE)
                                >= 2
                        })
                        && needs_validation(&i)
                        && let Some(
                            code @ (DESTINATION_DISCARDED
                            | DESTINATION_MOVED
                            | RESTORE_EXPIRED
                            | DEPENDENCY_UNAVAILABLE),
                        ) = invalid_destination(inner, cell, &mut st, &i).await?
                    {
                        block(inner, &s, i, ErrorCode::Other(code.into())).await?;
                        continue;
                    }
                    if i.state == IntentState::Blocked {
                        return Ok(Flushed::Blocked);
                    }
                    if crate::streams::stale(cell, &i)? {
                        if i.derivative.is_some() {
                            drop(st);
                            cancel(inner, cell, i.id).await?;
                            continue;
                        }
                        block(
                            inner,
                            &s,
                            i,
                            ErrorCode::Other(crate::streams::HISTORY_CHANGED.into()),
                        )
                        .await?;
                        continue;
                    }
                    if i.state == IntentState::Queued {
                        i.state = IntentState::Uploading;
                        put_intent(inner, &s, &i).await?;
                    }
                }
                let r = crate::objects::upload::run_uploads(inner, cell, &first).await;
                let _st = cell.state.lock().await;
                let Some(mut cur) = load_intent(inner, &s, first.id).await? else {
                    drop_cancelled_jobs(inner, &s, &first).await?;
                    continue;
                };
                match r {
                    Ok(()) => {}
                    Err(e) if e.outcome_unknown() => return Err(e),
                    Err(
                        e @ Error::Server {
                            code: ErrorCode::RateLimited | ErrorCode::LeaseHeld,
                            ..
                        },
                    ) => return Err(e),
                    Err(Error::Server { .. } | Error::Protocol(_)) if cur.derivative.is_some() => {
                        drop(_st);
                        cancel(inner, cell, cur.id).await?;
                        continue;
                    }
                    Err(Error::Server { code, .. }) => {
                        // C-16.4: quota_exceeded, not_writer, missing_chunk after retries...
                        block(inner, &s, cur, code).await?;
                        return Ok(Flushed::Blocked);
                    }
                    Err(Error::Protocol(m)) => {
                        // C-17.4 bad_chunk_id with a corrupt local blob: block.
                        let _ = m;
                        block(inner, &s, cur, ErrorCode::Other("protocol".into())).await?;
                        return Ok(Flushed::Blocked);
                    }
                    Err(e) => return Err(e),
                }
                cur.state = IntentState::Ready;
                cur.pending_bytes = 0;
                put_intent(inner, &s, &cur).await?;
                inner
                    .transfers
                    .update(s, cur.id, crate::TransferPhase::Pending, Some(0));
                refresh_counts(inner).await?;
                continue;
            }
            IntentState::Ready => {
                sign_intent(inner, cell, first.id).await?;
                continue;
            }
            IntentState::Sent => {}
        }
        let Some(signed) = first.signed.clone() else {
            return Err(Error::Protocol("sent intent without a signed batch".into()));
        };
        let snapshot = first.ops.iter().any(crate::document::is_snapshot);
        let append = AppendGuard::start(cell, first.id, signed.device_seq);
        let r = if signed.commit_after.is_some() {
            compact::send(inner, cell, &first, &signed).await
        } else {
            inner
                .api
                .log_append(
                    &s,
                    signed.bytes.0.clone(),
                    cell.base(),
                    first.discard_base_head.is_some(),
                    first.derivative,
                )
                .await
                .map(|_| false)
        };
        append.received(&r);
        match r {
            Ok(verified) => {
                inner.set_online(true);
                // C-9.6: require either the verified next record or a pull.
                let covered = verified || crate::sync_loop::catch_up_covered(inner, cell).await?;
                if !covered {
                    return Ok(Flushed::RetryAfter(backoff.next_delay()));
                }
                backoff.reset();
                if !reconciled(inner, cell, first.id, &signed).await? {
                    return Ok(Flushed::Waiting);
                }
                if snapshot {
                    // A checkpoint waited for this. The next queued edit
                    // would make its document unsafe again. Never settles,
                    // since this worker holds the outbox lock.
                    Box::pin(crate::sync_loop::after_push(inner, &s)).await?;
                }
            }
            Err(e) => {
                if let Some(f) =
                    handle_append_error(inner, cell, first, &signed, e, &mut retries, backoff)
                        .await?
                {
                    return Ok(f);
                }
            }
        }
    }
}

/// Per-flush retry counters of one space's outbox worker.
#[derive(Default)]
struct Retries {
    /// A group was rejected. Retry its members on their own so a quota
    /// or validation error affects only the appropriate queued write.
    solo: bool,
    /// An older region or intermediary did not accept the compact route.
    legacy: bool,
    /// Bound contention on the conditional log position.
    conflicts: u32,
    /// `stale_keyring` re-signs.
    stale: u32,
    /// `wrong_region` redirects followed.
    redirects: u32,
}

async fn reconciled(
    inner: &Inner,
    cell: &SpaceCell,
    id: u64,
    signed: &SignedBatch,
) -> Result<bool, Error> {
    let r = crate::checkpoint::pending::reconcile(inner, cell, id, signed).await;
    if matches!(r, Err(Error::Tamper(_))) {
        let _state = cell.state.lock().await;
        return crate::log::guard(inner, cell, r).await;
    }
    r
}

/// A realtime pull can settle the request while the HTTP response is
/// in flight. Never restore a stale copy of the sent row on rejection.
async fn block_sent(
    inner: &Inner,
    cell: &SpaceCell,
    original: &Intent,
    code: &ErrorCode,
) -> Result<Option<Flushed>, Error> {
    let _st = cell.state.lock().await;
    if let Some(current) = load_intent(inner, &cell.id, original.id).await?
        && current.signed == original.signed
        && !recovery_only(&current)
    {
        block(inner, &cell.id, current, code.clone()).await?;
        return Ok(Some(Flushed::Blocked));
    }
    Ok(None)
}

/// C-17.4 rows for log appends. `Ok(None)` = loop again.
async fn handle_append_error(
    inner: &Inner,
    cell: &SpaceCell,
    intent: Intent,
    signed: &SignedBatch,
    e: Error,
    retries: &mut Retries,
    backoff: &mut Backoff,
) -> Result<Option<Flushed>, Error> {
    let s = cell.id;
    if e.outcome_unknown() {
        // C-17.1: resend the same bytes after backoff.
        return Err(e);
    }
    let Error::Server { code, problem } = &e else {
        return Err(e);
    };
    inner.set_online(true);
    {
        let _st = cell.state.lock().await;
        if load_intent(inner, &s, intent.id)
            .await?
            .is_none_or(|i| recovery_only(&i) || i.signed.as_ref() != Some(signed))
        {
            return Ok(None);
        }
    }
    // Derived objects are disposable. A stale source or unsupported host
    // must not leave a preview blocking the original or later user writes.
    if intent.derivative.is_some()
        && !matches!(
            code,
            ErrorCode::BadDeviceSeq
                | ErrorCode::StaleKeyring
                | ErrorCode::LeaseHeld
                | ErrorCode::RateLimited
                | ErrorCode::WrongRegion
        )
    {
        cancel_sent(inner, cell, &intent).await?;
        return Ok(None);
    }
    // A rejected deletion has no user data to recover, and must not block
    // future writes or be retried against a newer view of the trash.
    if intent.discard_base_head.is_some()
        && matches!(
            code,
            ErrorCode::HeadConflict
                | ErrorCode::NotFound
                | ErrorCode::NotAdmin
                | ErrorCode::NotMember
                | ErrorCode::NotWriter
                | ErrorCode::InvalidRequest
                | ErrorCode::BatchTooLarge
                | ErrorCode::QuotaExceeded
        )
    {
        cancel_sent(inner, cell, &intent).await?;
        if *code == ErrorCode::HeadConflict {
            crate::sync_loop::catch_up(inner, cell).await?;
            return Err(crate::trash::changed());
        }
        return Err(e);
    }
    if signed.commit_members.is_some()
        && !matches!(
            code,
            ErrorCode::StaleKeyring
                | ErrorCode::BadDeviceSeq
                | ErrorCode::HeadConflict
                | ErrorCode::LeaseHeld
                | ErrorCode::WrongRegion
                | ErrorCode::RateLimited
                | ErrorCode::NotFound
                | ErrorCode::BatchTooLarge
        )
    {
        // Only a definitive rejection can split the group. The ordinary
        // single-write path still owns all per-intent error handling.
        retries.solo = true;
        unsign(inner, cell, &intent, None).await?;
        return Ok(None);
    }
    if let Some(after) = signed.commit_after
        && matches!(
            code,
            ErrorCode::HeadConflict | ErrorCode::NotFound | ErrorCode::BatchTooLarge
        )
    {
        // A lost response can be followed by compaction or a region
        // downgrade. Rule out acceptance before changing the signed bytes.
        if !crate::sync_loop::catch_up_covered(inner, cell).await? {
            return Ok(Some(Flushed::RetryAfter(backoff.next_delay())));
        }
        if reconciled(inner, cell, intent.id, signed).await? {
            return Ok(None);
        }
        if *code == ErrorCode::HeadConflict {
            if cell.rec.borrow().seq <= after {
                return Ok(Some(Flushed::RetryAfter(backoff.next_delay())));
            }
            retries.conflicts += 1;
        } else {
            retries.legacy = true;
        }
        unsign(inner, cell, &intent, None).await?;
        if retries.conflicts >= 3 {
            return Ok(Some(Flushed::RetryAfter(backoff.next_delay())));
        }
        return Ok(None);
    }
    match code {
        ErrorCode::StaleKeyring => {
            retries.stale += 1;
            // The server may have retired its replay row while we were
            // away. Verify any intervening checkpoint before re-signing.
            let covered = crate::sync_loop::catch_up_covered(inner, cell).await?;
            cell.check_engine()?;
            if !covered
                || cell.view().is_none_or(|v| {
                    v.state.len() <= signed.keyring_len
                        || cell.rec.borrow().seq < v.state.log_anchor(signed.keyring_len).0
                })
            {
                return Ok(Some(Flushed::RetryAfter(backoff.next_delay())));
            }
            if reconciled(inner, cell, intent.id, signed).await? {
                return Ok(None);
            }
            unsign(inner, cell, &intent, None).await?;
            if retries.stale >= crate::config::STALE_KEYRING_RETRIES {
                return Ok(Some(Flushed::RetryAfter(backoff.next_delay())));
            }
            Ok(None)
        }
        ErrorCode::BadDeviceSeq => {
            let server = problem.seq.unwrap_or(0);
            // Catch up first: if the log holds this intent's exact batch, it committed
            // (whatever the server answered). With `server >= device_seq` the local store
            // may have been restored from a copy, so a different batch of this device at
            // this `device_seq` is adopted instead of being a collision (Implementation
            // note e2e-8, replacing e2e-2); the bytes decide, not the server's claim.
            if !crate::sync_loop::catch_up_covered(inner, cell).await? {
                return Ok(Some(Flushed::RetryAfter(backoff.next_delay())));
            }
            if reconciled(inner, cell, intent.id, signed).await? {
                return Ok(None);
            }
            if server >= signed.device_seq {
                // Local store behind the server: re-sign above everything known.
                let floor = server.max(cell.rec().device_seq);
                unsign(inner, cell, &intent, Some(floor)).await?;
                return Ok(None);
            }
            if server + 1 < signed.device_seq {
                let r = TamperReport::space(
                    s,
                    TamperCheck::DeviceSeq,
                    format!(
                        "server device_seq {server} is below this device's {}",
                        signed.device_seq - 1
                    ),
                );
                let _state = cell.state.lock().await;
                crate::log::fault_space(inner, cell, r.clone()).await?;
                Err(Error::Tamper(r))
            } else {
                Ok(Some(Flushed::RetryAfter(backoff.next_delay())))
            }
        }
        ErrorCode::LeaseHeld | ErrorCode::RateLimited => Err(e),
        ErrorCode::WrongRegion => {
            // C-17.4: store the override and resend, once per flush; a second redirect
            // waits for backoff (a server alternating bases must not spin the worker).
            if retries.redirects >= 1 {
                return Ok(Some(Flushed::RetryAfter(backoff.next_delay())));
            }
            retries.redirects += 1;
            let _state = cell.state.lock().await;
            crate::sync_loop::set_region(inner, cell, problem.api.clone()).await?;
            Ok(None)
        }
        ErrorCode::MissingChunk if crate::streams::pending::is_blob_rewrap(&intent) => {
            // The grant's checkpoint depends on a current catalogue row
            // for every immutable blob. Keep this duty pending on failure.
            block_sent(inner, cell, &intent, code).await
        }
        ErrorCode::MissingChunk if intent.uploads.is_empty() => {
            // Restore/rewrap of a removed manifest: drop with VersionGone.
            let _ = cancel_sent(inner, cell, &intent).await;
            inner.emit(Event::WriteBlocked {
                space: s,
                intent: intent.id,
                code: code.clone(),
            });
            Ok(None)
        }
        ErrorCode::MissingChunk => {
            // C-17.4: reset the jobs and redo have/upload/edges, at most 3 times.
            if intent.attempts >= 3 {
                return block_sent(inner, cell, &intent, code).await;
            }
            if !unsign(inner, cell, &intent, None).await? {
                return Ok(None);
            }
            let _st = cell.state.lock().await;
            let mut b = WriteBatch::default();
            for m in &intent.uploads {
                let key = crate::store::pending_obj_key(&s, m);
                if let Some(mut j) = inner
                    .db
                    .get_rec::<crate::store::UploadJob>(table::PENDING_OBJ, &key)
                    .await?
                {
                    j.uploaded = 0;
                    j.edges_done = false;
                    put_rec(&mut b, table::PENDING_OBJ, key, &j);
                }
            }
            if let Some(mut i) = load_intent(inner, &s, intent.id).await? {
                i.attempts += 1;
                i.state = IntentState::Queued;
                put_rec(&mut b, table::OUTBOX, outbox_key(&s, i.id), &i);
            }
            inner.db.commit(b).await?;
            Ok(None)
        }
        ErrorCode::NotMember
        | ErrorCode::KeyNotHeld
        | ErrorCode::NotWriter
        | ErrorCode::NotAdmin => {
            {
                let _g = cell.state.lock().await;
                let _ = crate::keyring::fetch_keyring(inner, cell).await;
            }
            block_sent(inner, cell, &intent, code).await
        }
        ErrorCode::QuotaExceeded => {
            // A definitive rejection did not consume this device sequence.
            // Release it so an owner-confirmed deletion can free space.
            if !unsign(inner, cell, &intent, None).await? {
                return Ok(None);
            }
            let _guard = cell.state.lock().await;
            if let Some(current) = load_intent(inner, &s, intent.id).await? {
                block(inner, &s, current, code.clone()).await?;
                Ok(Some(Flushed::Blocked))
            } else {
                Ok(None)
            }
        }
        _ => block_sent(inner, cell, &intent, code).await,
    }
}

async fn cancel_sent(inner: &Inner, cell: &SpaceCell, intent: &Intent) -> Result<(), Error> {
    if unsign(inner, cell, intent, None).await? {
        cancel(inner, cell, intent.id).await?;
    }
    Ok(())
}

/// `Sync::retry_blocked` (C-16.4): blocked intents become ready again.
pub(crate) async fn unblock_all(inner: &Inner) -> Result<(), Error> {
    unblock(inner, false).await
}

/// The periodic automatic retry (C-16.4): only `quota_exceeded` intents are retried; the
/// other blocking codes (C-17.4, e.g. `invalid_request`) wait for `retry_blocked()`.
pub(crate) async fn unblock_quota(inner: &Inner) -> Result<(), Error> {
    unblock(inner, true).await
}

async fn unblock(inner: &Inner, quota_only: bool) -> Result<(), Error> {
    let retryable = |i: &Intent| {
        i.state == IntentState::Blocked
            && !recovery_only(i)
            && (!quota_only || i.blocked.as_deref() == Some(ErrorCode::QuotaExceeded.as_str()))
    };
    // The scan is a hint only. Cancellation, a checkpoint or a log pull
    // may settle a row while we wait for its space lock.
    let mut spaces = std::collections::BTreeSet::new();
    for (k, v) in inner.db.scan(table::OUTBOX, &[], None, usize::MAX).await? {
        let i: Intent = fsync_proto::from_slice(&v)
            .map_err(|e| crate::StoreError::Corrupt(format!("intent: {e}")))?;
        if retryable(&i) {
            let s = k
                .get(..16)
                .and_then(SpaceId::from_bytes)
                .ok_or_else(|| crate::StoreError::Corrupt("outbox key".into()))?;
            spaces.insert(s);
        }
    }
    for s in spaces {
        let Some(cell) = inner.space_cell(&s) else {
            continue;
        };
        let _g = cell.state.lock().await;
        let mut b = WriteBatch::default();
        let mut pending = Vec::new();
        for mut i in intents(inner, &s).await?.into_iter().filter(retryable) {
            i.state = if i.signed.is_some() {
                IntentState::Sent
            } else if i.uploads.is_empty() {
                IntentState::Ready
            } else {
                IntentState::Queued
            };
            i.blocked = None;
            put_rec(&mut b, table::OUTBOX, outbox_key(&s, i.id), &i);
            pending.push((i.id, i.pending_bytes));
        }
        if pending.is_empty() {
            continue;
        }
        inner.db.commit(b).await?;
        for (id, bytes) in pending {
            inner
                .transfers
                .update(s, id, crate::TransferPhase::Pending, Some(bytes));
        }
        inner.wake(Wake::Outbox(s));
    }
    refresh_counts(inner).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_spaces_do_not_reuse_queued_intent_ids() {
        use crate::testing::{CountingStore, TestClock, config};
        use fsync_tree::{NodeId, TreeOp};

        let store = CountingStore {
            yield_intent_read: true,
            ..Default::default()
        };
        let host = crate::Host::new(
            crate::api::testing::ScriptedTransport::new(),
            store,
            TestClock::new(1),
        );
        let inner = Inner::new(host, config("outbox"));
        let a = SpaceId([1; 16]);
        let b = SpaceId([2; 16]);
        let ops = || {
            vec![crate::log::build::plain_tree(&TreeOp::Delete {
                node: NodeId([3; 16]),
            })]
        };
        let one = |space, label: &str| {
            enqueue(&inner, space, label.into(), ops(), vec![], 0, |_| {
                WriteBatch::default()
            })
        };
        pollster::block_on(async {
            let batch = (0..3).map(|i| (format!("a{i}"), ops())).collect();
            let (first, other) = futures::join!(
                enqueue_many(&inner, &a, batch, |_| WriteBatch::default()),
                one(&b, "b"),
            );
            let later = one(&a, "later").await.unwrap();
            let rows = intents(&inner, &a).await.unwrap();
            assert_eq!(
                rows.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
                ["a0", "a1", "a2", "later"]
            );
            let mut ids = first.unwrap();
            ids.extend([other.unwrap(), later]);
            ids.sort_unstable();
            assert_eq!(ids, [1, 2, 3, 4, 5]);
        });
    }

    #[test]
    fn pending_write_view() {
        let i = Intent {
            id: 3,
            ops: vec![],
            label: "l".into(),
            state: IntentState::Blocked,
            signed: None,
            blocked: Some("quota_exceeded".into()),
            uploads: vec![],
            attempts: 0,
            created_ms: 5,
            pending_bytes: 7,
            discard_base_head: None,
            derivative: None,
        };
        let p = PendingWrite::from(&i);
        assert_eq!(p.state, "blocked");
        assert_eq!(p.blocked, Some(ErrorCode::QuotaExceeded));
    }

    /// client.md C-16.4 / C-17.4: the periodic retry unblocks only `quota_exceeded`
    /// intents; `retry_blocked()` unblocks every blocked intent.
    #[test]
    fn periodic_retry_only_quota() {
        let inner =
            crate::testing::fixtures::test_inner(crate::api::testing::ScriptedTransport::new());
        let s = SpaceId([1; 16]);
        let cell = SpaceCell::new(
            s,
            crate::store::SpaceRecord::new(
                "example".into(),
                fsync_proto::ids::AccountId([0; 32]),
                None,
            ),
        );
        inner.spaces.borrow_mut().insert(s, cell.clone());
        let mk = |id: u64, code: &str| Intent {
            id,
            ops: vec![],
            label: "l".into(),
            state: IntentState::Blocked,
            signed: None,
            blocked: Some(code.into()),
            uploads: vec![],
            attempts: 0,
            created_ms: 5,
            pending_bytes: 0,
            discard_base_head: None,
            derivative: None,
        };
        let mut b = WriteBatch::default();
        put_rec(
            &mut b,
            table::OUTBOX,
            outbox_key(&s, 1),
            &mk(1, "quota_exceeded"),
        );
        put_rec(
            &mut b,
            table::OUTBOX,
            outbox_key(&s, 2),
            &mk(2, "invalid_request"),
        );
        pollster::block_on(inner.db.commit(b)).unwrap();
        let state = |id: u64| {
            let i: Intent =
                pollster::block_on(inner.db.get_rec(table::OUTBOX, &outbox_key(&s, id)))
                    .unwrap()
                    .unwrap();
            i.state
        };
        // Hold the space lock across the initial retry scan. A concurrent
        // discard must not be undone by that stale snapshot.
        pollster::block_on(async {
            let mut extra = WriteBatch::default();
            put_rec(
                &mut extra,
                table::OUTBOX,
                outbox_key(&s, 3),
                &mk(3, "quota_exceeded"),
            );
            inner.db.commit(extra).await.unwrap();
            let lock = cell.state.lock().await;
            let mut retry = std::pin::pin!(unblock_quota(&inner));
            assert!(futures::poll!(&mut retry).is_pending());
            let mut discard = WriteBatch::default();
            discard.delete(table::OUTBOX, outbox_key(&s, 3));
            inner.db.commit(discard).await.unwrap();
            drop(lock);
            retry.await.unwrap();
            assert!(load_intent(&inner, &s, 3).await.unwrap().is_none());
        });
        assert_eq!(state(1), IntentState::Ready);
        assert_eq!(state(2), IntentState::Blocked);
        pollster::block_on(unblock_all(&inner)).unwrap();
        assert_eq!(state(2), IntentState::Ready);
    }
}

#[cfg(test)]
mod recovery;
