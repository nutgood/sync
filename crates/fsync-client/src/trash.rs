//! Owner-confirmed removal of file versions. Keep an encrypted directory
//! marker so a new device or checkpoint can distinguish this from normal
//! trash. Do not follow mounts, change grants or alter the tree encoding.

use std::collections::HashSet;

use crate::store::{Intent, IntentState};
use fsync_crypto::hash::hash;
use fsync_proto::ids::Head;
use fsync_tree::{NodeRecord, ROOT, TreeOp, kind};

use crate::tree::terr;
use crate::{Error, MetaValue, NodeId, NodeInfo, Space, SpaceId, VersionId, objects, outbox, tree};

pub(crate) const FIELD: &str = "fsync.trash.discarded";
const PAGE: usize = 64;

const CHANGED: &str = "Trash changed. Refresh and review the remaining items before deleting them.";

pub(crate) fn changed() -> Error {
    Error::InvalidArgument(CHANGED.into())
}

fn pending_changes() -> Error {
    Error::InvalidArgument(
        "This drive has pending changes. Finish syncing or check Sync details before emptying Trash.".into(),
    )
}

fn syncing(queue: &[Intent]) -> bool {
    queue
        .first()
        .is_some_and(|i| i.state != IntentState::Blocked)
}

fn check_queue(queue: &[Intent], selection: Option<&HashSet<NodeId>>) -> Result<(), Error> {
    let Some(first) = queue.first() else {
        return Ok(());
    };
    // Deletion may pass a definitively refused upload, never an ambiguous
    // send, another discard, or a pending change to a selected entry.
    if syncing(queue)
        || first.blocked.as_deref() != Some("quota_exceeded")
        || queue
            .iter()
            .any(|i| i.signed.is_some() || i.discard_base_head.is_some())
    {
        return Err(pending_changes());
    }
    if let Some(ids) = selection {
        for op in queue.iter().flat_map(|i| &i.ops) {
            if op.node_id.is_some_and(|id| ids.contains(&id))
                || destination(op).is_some_and(|parent| ids.contains(&parent))
            {
                return Err(Error::InvalidArgument(
                    "A pending change affects an item in Trash. Retry or cancel that change first."
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

fn destination(op: &crate::store::PlainOp) -> Option<NodeId> {
    match tree::plain_input(op) {
        Some(fsync_tree::Input::Tree(
            TreeOp::Create { parent, .. } | TreeOp::Move { parent, .. },
        )) => Some(parent),
        Some(fsync_tree::Input::Mount(m)) => Some(m.parent),
        _ => None,
    }
}

// Recognize the exact version tombstone + tree delete shape emitted by
// versions::delete. Never split a transaction, move data, or pass a signed
// operation to make space. A node without heads has only the tree delete.
fn deletion(intent: &Intent) -> Option<NodeId> {
    if !intent.uploads.is_empty()
        || intent.derivative.is_some()
        || intent.discard_base_head.is_some()
    {
        return None;
    }
    let (last, prefix) = intent.ops.split_last()?;
    let fsync_tree::Input::Tree(TreeOp::Delete { node }) = tree::plain_input(last)? else {
        return None;
    };
    match prefix {
        [] => Some(node),
        [op] if matches!(tree::plain_input(op), Some(fsync_tree::Input::Version(v))
          if v.node==node && v.kind==fsync_tree::HeadKind::Tombstone) =>
        {
            Some(node)
        }
        _ => None,
    }
}

/// Only owner-confirmed Trash selections can pass a quota failure. Consult
/// the verified tree, not the optimistic overlay that already hides them.
pub(crate) async fn next_delete(
    inner: &crate::inner::Inner,
    cell: &crate::inner::SpaceCell,
    rows: &[Intent],
    roots: &HashSet<NodeId>,
) -> Result<Option<usize>, Error> {
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    // Continue a send made in this loop, even if quota retry just ran.
    if first.state == IntentState::Sent
        && first.signed.is_some()
        && deletion(first).is_some_and(|n| roots.contains(&n))
    {
        return Ok(Some(0));
    }
    check_queue(rows, None)?;
    let Some((index, node)) = rows.iter().enumerate().skip(1).find_map(|(idx, i)| {
        if i.state != IntentState::Ready {
            return None;
        }
        deletion(i).filter(|n| roots.contains(n)).map(|n| (idx, n))
    }) else {
        return Ok(None);
    };
    let snapshot = {
        let mut state = cell.state.lock().await;
        if cell.rec().owner != inner.ready_identity()?.account_id()
            || !crate::log::ensure_tree(inner, cell, &mut state).await?
        {
            return Ok(None);
        }
        state
            .tree
            .as_ref()
            .ok_or(Error::KeyUnavailable)?
            .state
            .fork()
    };
    let Some(ancestors) = snapshot.ancestors(node).await.map_err(terr)? else {
        return Ok(None);
    };
    let mut touched = HashSet::new();
    for prior in &rows[..index] {
        if prior.state == IntentState::Blocked && prior.blocked.as_deref() != Some("quota_exceeded")
        {
            return Ok(None);
        }
        for op in &prior.ops {
            if op.node_id.is_some_and(|id| ancestors.contains(&id)) {
                return Ok(None);
            }
            touched.extend(op.node_id);
            touched.extend(destination(op));
        }
    }
    // A queued child may no longer be visible in the optimistic overlay.
    for id in touched {
        if id == node
            || snapshot
                .ancestors(id)
                .await
                .map_err(terr)?
                .is_some_and(|parents| parents.contains(&node))
        {
            return Ok(None);
        }
    }
    Ok(Some(index))
}

pub(crate) fn discarded(rec: &NodeRecord) -> bool {
    rec.deleted
        // A signed edit already in transit can arrive after the discard.
        // Its live branch must be recoverable and removable on every device.
        && rec.heads.iter().all(|h| h.kind == fsync_tree::HeadKind::Tombstone)
        && rec.meta.get(FIELD).is_some_and(
            |v| matches!(MetaValue::decode_bytes(v),Some(MetaValue::Bytes(b)) if b.len()==16),
        )
}

/// A late create or move into a discarded folder has no reachable path.
/// Expose only the first surviving entry below the discarded ancestor.
pub(crate) async fn orphan(
    tree: &fsync_tree::TreeState<tree::ClientPages>,
    rec: &NodeRecord,
) -> Result<bool, Error> {
    if rec.deleted || rec.moved_to.is_some() {
        return Ok(false);
    }
    let Some(parent) = rec.parent else {
        return Ok(false);
    };
    Ok(tree
        .record(parent)
        .await
        .map_err(terr)?
        .as_ref()
        .is_some_and(discarded))
}

impl NodeInfo {
    /// Removed from ordinary Trash. A discarded mount is a hidden shortcut,
    /// never a request to erase the shared space it points to.
    pub fn discarded(&self) -> bool {
        self.deleted && matches!(self.meta.get(FIELD),Some(MetaValue::Bytes(v)) if v.len()==16)
    }
}

/// An exact, space-local deletion preview. Show its counts before confirming
/// with [`Space::discard_trash`]. Discard the plan if the user cancels.
#[derive(Debug)]
pub struct TrashPlan {
    space: SpaceId,
    head: Head,
    nodes: Vec<NodeId>,
    fingerprints: Vec<[u8; 32]>,
    roots: usize,
    mounts: usize,
}

impl TrashPlan {
    /// Number of files, folders and documents, including live descendants.
    pub fn items(&self) -> usize {
        self.nodes.len() - self.mounts
    }
    /// Number of shared shortcuts. Neither grants nor child data are deleted.
    pub fn shortcuts(&self) -> usize {
        self.mounts
    }
    /// Stable ID of the selected entries and their verified contents. A UI can
    /// keep just this value and the root IDs while awaiting confirmation.
    pub fn id(&self) -> [u8; 32] {
        let mut hash = fsync_crypto::hash::Hasher::new("sync trash preview v1");
        hash.update(&self.space.0);
        hash.update(&(self.roots as u64).to_be_bytes());
        for (node, stamp) in self.nodes.iter().zip(&self.fingerprints) {
            hash.update(&node.0);
            hash.update(stamp);
        }
        hash.finalize()
    }
}

impl Space {
    /// Build an online preview for directly deleted nodes in this space.
    /// An independently trashed descendant is a separate selection. A live
    /// descendant of a deleted folder is included automatically.
    pub async fn plan_trash(&self, roots: &[NodeId]) -> Result<TrashPlan, Error> {
        if roots.is_empty() || roots.contains(&ROOT) {
            return Err(Error::InvalidArgument("Select a trashed item.".into()));
        }
        let cell = self.check_writable()?;
        if let Err(e) = outbox::settle(&self.inner, &cell).await {
            let queue = outbox::active_intents(&self.inner, &self.id).await?;
            if queue.is_empty() || check_queue(&queue, None).is_err() {
                return Err(e);
            }
        }
        self.preview_trash(roots).await
    }

    /// Preview using the verified tree without starting or waiting for uploads.
    /// A busy caller can retry after sync. Quota-blocked uploads are preserved.
    pub async fn preview_trash(&self, roots: &[NodeId]) -> Result<TrashPlan, Error> {
        self.try_preview_trash(roots)
            .await?
            .ok_or_else(pending_changes)
    }

    /// Like [`Self::preview_trash`], but return `None` while local changes
    /// are syncing. A UI may check again before showing its first confirmation.
    /// Never use this to retry a confirmed deletion against a newer tree.
    pub async fn try_preview_trash(&self, roots: &[NodeId]) -> Result<Option<TrashPlan>, Error> {
        if roots.is_empty() || roots.contains(&ROOT) {
            return Err(Error::InvalidArgument("Select a trashed item.".into()));
        }
        let cell = self.check_writable()?;
        let inner = &self.inner;
        let selected = roots.iter().copied().collect::<HashSet<_>>();
        let pending = outbox::active_intents(inner, &self.id).await?;
        if syncing(&pending) {
            return Ok(None);
        }
        check_queue(&pending, None)?;
        if !pending.is_empty() {
            outbox::sync_trash_deletes(inner, &cell, &selected).await?;
        }
        crate::sync_loop::catch_up(inner, &cell).await?;
        let (snapshot, head, queue) = {
            let mut state = cell.state.lock().await;
            let rec = cell.rec();
            if rec.owner != inner.ready_identity()?.account_id() {
                return Err(Error::InvalidArgument(
                    "Only the drive owner can empty trash.".into(),
                ));
            }
            let queue = outbox::active_intents(inner, &self.id).await?;
            if syncing(&queue) {
                return Ok(None);
            }
            check_queue(&queue, Some(&selected))?;
            if !crate::log::ensure_tree(inner, &cell, &mut state).await? {
                return Err(Error::KeyUnavailable);
            }
            (
                state
                    .tree
                    .as_ref()
                    .ok_or(Error::KeyUnavailable)?
                    .state
                    .fork(),
                rec.head,
                queue,
            )
        };
        // Breadth first, then reverse for deletion. A partial operation
        // leaves the parent visible in Trash until its contents are handled.
        let mut nodes = roots.to_vec();
        let mut fingerprints = Vec::new();
        let mut seen = HashSet::new();
        let mut mounts = 0;
        let mut at = 0;
        let mut records = Vec::new().into_iter();
        while at < nodes.len() {
            let id = nodes[at];
            if id == ROOT || !seen.insert(id) {
                return Err(changed());
            }
            if records.len() == 0 {
                records = crate::tree::walk_records(&snapshot, nodes[at..].iter().copied())
                    .await?
                    .into_iter();
            }
            let rec = records.next().flatten().ok_or_else(changed)?;
            let root = at < roots.len();
            if rec.moved_to.is_some()
                || discarded(&rec)
                || (root && !rec.deleted && !orphan(&snapshot, &rec).await?)
                || (!root && rec.deleted)
            {
                return Err(changed());
            }
            fingerprints.push(hash("sync trash entry v1", &[&rec.encode()]));
            at += 1;
            if rec.mount.is_some() {
                mounts += 1;
            } else if rec.kind == kind::FOLDER {
                let mut after: Option<(String, NodeId)> = None;
                loop {
                    let page = snapshot
                        .children(id, after.as_ref().map(|(n, id)| (n.as_str(), *id)), 256)
                        .await
                        .map_err(terr)?;
                    nodes.extend(page.iter().map(|(_, child)| *child));
                    if page.len() < 256 {
                        break;
                    }
                    after = page.last().cloned();
                }
            }
        }
        check_queue(&queue, Some(&seen))?;
        nodes.reverse();
        fingerprints.reverse();
        Ok(Some(TrashPlan {
            space: self.id,
            head,
            nodes,
            fingerprints,
            roots: roots.len(),
            mounts,
        }))
    }

    /// Permanently remove only the items in a confirmed plan. Each page of
    /// up to 64 entries commits atomically. After a conflict or interruption,
    /// refresh before offering to remove any remaining items. A transmitted
    /// page with an unknown outcome is retried at the same signed head.
    pub async fn discard_trash(&self, plan: TrashPlan) -> Result<(), Error> {
        if plan.space != self.id {
            return Err(changed());
        }
        let cell = self.check_writable()?;
        self.enable_tree_v2().await?;
        let mut head = plan.head;
        let mut remaining: HashSet<_> = plan.nodes.iter().copied().collect();
        for (page, nodes) in plan.nodes.chunks(PAGE).enumerate() {
            let mut retries = 0;
            loop {
                let current = cell.rec().head;
                if current != head {
                    // Another writer may have changed anything, including
                    // the children of a folder. Rebuild all uncommitted pages
                    // and require exactly the same confirmed selection.
                    let start = page * PAGE;
                    let roots: Vec<_> = plan.nodes[start..]
                        .iter()
                        .rev()
                        .take(plan.roots)
                        .copied()
                        .collect();
                    let fresh = self.preview_trash(&roots).await?;
                    if fresh.nodes != plan.nodes[start..]
                        || fresh.fingerprints != plan.fingerprints[start..]
                    {
                        return Err(changed());
                    }
                    head = fresh.head;
                }
                match self.discard_page(head, nodes, &remaining).await {
                    Ok(next) => {
                        // If a second append followed ours, force a new
                        // selection check before signing the next page.
                        if let Some(next) = next {
                            head = next;
                        }
                        break;
                    }
                    Err(Error::InvalidArgument(s))
                        if s == CHANGED && retries < 5 && cell.rec().head != head =>
                    {
                        retries += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            for id in nodes {
                remaining.remove(id);
            }
        }
        Ok(())
    }

    async fn discard_page(
        &self,
        head: Head,
        nodes: &[NodeId],
        remaining: &HashSet<NodeId>,
    ) -> Result<Option<Head>, Error> {
        let cell = self.check_writable()?;
        let receipt = MetaValue::Bytes(objects::new_node_id()?.0.to_vec()).to_bytes();
        let previous = self
            .staged("Empty trash".into(), async |inner, cell, stage| {
                let rec = cell.rec();
                if rec.head != head || rec.owner != stage.account {
                    return Err(changed());
                }
                check_queue(
                    &outbox::active_intents(inner, &cell.id).await?,
                    Some(remaining),
                )?;
                stage.discard_base_head = Some(head);
                for &id in nodes {
                    let entry = stage.record(id).await?.ok_or_else(changed)?;
                    if entry.moved_to.is_some() || discarded(&entry) {
                        return Err(changed());
                    }
                    if entry.mount.is_none() && !entry.heads.is_empty() {
                        let parents = entry
                            .heads
                            .iter()
                            .map(|h| VersionId(h.version_id))
                            .collect();
                        stage.tombstone(id, parents).await?;
                    }
                    if !entry.deleted {
                        stage.tree(TreeOp::Delete { node: id }).await?;
                    }
                    stage.meta(id, FIELD, Some(receipt.clone())).await?;
                    // A full record can refuse an extra metadata field.
                    // Never request pruning if the local reducer refused it.
                    let after = stage.record(id).await?.ok_or_else(changed)?;
                    if !discarded(&after) || after.meta.get(FIELD) != Some(&receipt) {
                        return Err(changed());
                    }
                }
                Ok(rec.seq)
            })
            .await?;
        outbox::settle_discard(&self.inner, &cell).await?;
        // Read from the verified tree, never a provisional deletion.
        // A background outbox worker may have handled the response.
        let mut state = cell.state.lock().await;
        let rec = cell.rec();
        if rec.seq <= previous || !crate::log::ensure_tree(&self.inner, &cell, &mut state).await? {
            return Err(changed());
        }
        let tree = &state.tree.as_ref().ok_or(Error::KeyUnavailable)?.state;
        for &id in nodes {
            let entry = tree.record(id).await.map_err(terr)?.ok_or_else(changed)?;
            if !discarded(&entry) || entry.meta.get(FIELD) != Some(&receipt) {
                return Err(changed());
            }
        }
        Ok((rec.seq == previous + 1).then_some(rec.head))
    }
}
