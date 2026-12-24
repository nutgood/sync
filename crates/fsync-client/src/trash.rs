//! Owner-confirmed removal of file versions. Keep an encrypted directory
//! marker so a new device or checkpoint can distinguish this from normal
//! trash. Do not follow mounts, change grants or alter the tree encoding.

use std::collections::HashSet;

use fsync_proto::ids::Head;
use fsync_tree::{NodeRecord, ROOT, TreeOp, kind};

use crate::tree::terr;
use crate::{Error, MetaValue, NodeId, NodeInfo, Space, SpaceId, VersionId, objects, outbox, tree};

pub(crate) const FIELD: &str = "fsync.trash.discarded";
const PAGE: usize = 64;

pub(crate) fn changed() -> Error {
    Error::InvalidArgument(
        "Trash changed. Refresh and review the remaining items before deleting them.".into(),
    )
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
    /// Stable ID of this selection and its verified log position. A UI can
    /// keep just this value and the root IDs while awaiting confirmation.
    pub fn id(&self) -> [u8; 32] {
        let mut hash = fsync_crypto::hash::Hasher::new("sync trash preview v1");
        hash.update(&self.space.0);
        hash.update(&self.head.0);
        for node in &self.nodes {
            hash.update(&node.0);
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
        let inner = &self.inner;
        self.flush().await?;
        crate::sync_loop::catch_up(inner, &cell).await?;
        let (snapshot, head) = {
            let mut state = cell.state.lock().await;
            let rec = cell.rec();
            if rec.owner != inner.ready_identity()?.account_id() {
                return Err(Error::InvalidArgument(
                    "Only the drive owner can empty trash.".into(),
                ));
            }
            if !outbox::active_intents(inner, &self.id).await?.is_empty() {
                return Err(changed());
            }
            (tree::prov_locked(inner, &cell, &mut state).await?, rec.head)
        };
        // Breadth first, then reverse for deletion. A partial operation
        // leaves the parent visible in Trash until its contents are handled.
        let mut nodes = roots.to_vec();
        let mut seen = HashSet::new();
        let mut mounts = 0;
        let mut at = 0;
        while at < nodes.len() {
            let id = nodes[at];
            if id == ROOT || !seen.insert(id) {
                return Err(changed());
            }
            let rec = snapshot
                .state
                .record(id)
                .await
                .map_err(terr)?
                .ok_or_else(changed)?;
            let root = at < roots.len();
            if rec.moved_to.is_some()
                || discarded(&rec)
                || (root && !rec.deleted && !orphan(&snapshot.state, &rec).await?)
                || (!root && rec.deleted)
            {
                return Err(changed());
            }
            at += 1;
            if rec.mount.is_some() {
                mounts += 1;
            } else if rec.kind == kind::FOLDER {
                let mut after: Option<(String, NodeId)> = None;
                loop {
                    let page = snapshot
                        .state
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
        nodes.reverse();
        Ok(TrashPlan {
            space: self.id,
            head,
            nodes,
            mounts,
        })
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
        let mut head = plan.head;
        for nodes in plan.nodes.chunks(PAGE) {
            let receipt = MetaValue::Bytes(objects::new_node_id()?.0.to_vec()).to_bytes();
            let previous = self
                .staged("Empty trash".into(), async |inner, cell, stage| {
                    let rec = cell.rec();
                    if rec.head != head
                        || rec.owner != stage.account
                        || !outbox::active_intents(inner, &cell.id).await?.is_empty()
                    {
                        return Err(changed());
                    }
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
                    }
                    Ok(rec.seq)
                })
                .await?;
            self.flush().await?;
            // Read from the verified tree, never a provisional deletion.
            // A background outbox worker may have handled the response.
            let mut state = cell.state.lock().await;
            let rec = cell.rec();
            if rec.seq != previous + 1
                || !crate::log::ensure_tree(&self.inner, &cell, &mut state).await?
            {
                return Err(changed());
            }
            let tree = &state.tree.as_ref().ok_or(Error::KeyUnavailable)?.state;
            for &id in nodes {
                let entry = tree.record(id).await.map_err(terr)?.ok_or_else(changed)?;
                if !entry.deleted || entry.meta.get(FIELD) != Some(&receipt) {
                    return Err(changed());
                }
            }
            head = rec.head;
        }
        Ok(())
    }
}
