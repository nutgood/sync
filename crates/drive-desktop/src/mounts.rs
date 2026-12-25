//! Project verified child spaces into the UI and File Provider without
//! including them in the home mirror's upload, delete or move pass.
//!
//! A share keeps its parent's visible ID. Each descendant gets a stable,
//! space-qualified ID (the SDK only guarantees unique IDs within a space).
//! Commands resolve back to the original space and ID, never by path.
use crate::{
    Error, Result,
    cloud::{self, Cloud, Item},
    disk::child,
    message,
};
use fsync_client::{Directory, NodeId, NodeKind, Space, SpaceId, Sync};
use fsync_tree::ROOT;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

struct Branch {
    space: Space,
    directory: Directory,
    writable: bool,
}

#[derive(Default)]
pub(crate) struct Mounts {
    branches: BTreeMap<SpaceId, Branch>,
    routes: BTreeMap<NodeId, (SpaceId, NodeId, NodeId)>,
    missing: BTreeSet<SpaceId>,
    shortcuts: BTreeMap<NodeId, (SpaceId, NodeId)>,
}

pub(crate) struct Target {
    pub space: Space,
    pub node: NodeId,
    scope: Option<NodeId>,
}

impl Target {
    pub fn visible(&self, node: NodeId) -> NodeId {
        self.scope
            .map_or(node, |root| project(root, self.space.id(), node))
    }

    pub fn same_branch(&self, other: &Self) -> bool {
        self.scope == other.scope && self.space.id() == other.space.id()
    }

    pub fn anchor(&self) -> bool {
        self.node == ROOT && self.scope.is_some()
    }
}

fn project(root: NodeId, space: SpaceId, node: NodeId) -> NodeId {
    if node == ROOT {
        return root;
    }
    let mut hash = blake3::Hasher::new();
    hash.update(b"drive:mounted-item:v1");
    hash.update(root.as_bytes());
    hash.update(space.as_bytes());
    hash.update(node.as_bytes());
    NodeId::from_bytes(&hash.finalize().as_bytes()[..16]).expect("16 bytes")
}

impl Mounts {
    pub fn target(&self, home: &Space, id: NodeId, write: bool) -> Result<Target> {
        let Some(&(sid, root, node)) = self.routes.get(&id) else {
            return Ok(Target {
                space: home.clone(),
                node: id,
                scope: None,
            });
        };
        let branch = self.branches.get(&sid).ok_or(Error::Changed)?;
        cloud::require_ready(&branch.space)?;
        let info = branch.space.verified_info()?;
        if write && (!branch.writable || !info.role.can_write()) {
            return Err(message("You have read-only access to this shared item."));
        }
        Ok(Target {
            space: branch.space.clone(),
            node,
            scope: Some(root),
        })
    }

    // A star on a shortcut belongs to its parent, as in Drive on the web.
    pub fn star_target(&self, home: &Space, id: NodeId) -> Result<(Space, NodeId)> {
        if let Some(&(parent, node)) = self.shortcuts.get(&id) {
            if parent == home.id() {
                return Ok((home.clone(), node));
            }
            let branch = self.branches.get(&parent).ok_or(Error::Changed)?;
            if !branch.space.verified_info()?.role.can_write() {
                return Err(message("This shared folder is read-only."));
            }
            return Ok((branch.space.clone(), node));
        }
        let target = self.target(home, id, true)?;
        Ok((target.space, target.node))
    }

    pub fn snapshot<'a>(&'a self, id: NodeId, home: &'a Directory) -> &'a Directory {
        match self.routes.get(&id) {
            Some((sid, ..)) => &self.branches[sid].directory,
            None => home,
        }
    }

    /// Home and its mounted spaces have independent change streams.
    pub async fn current(&self, sync: &Sync) -> Result<bool> {
        if !self.missing.is_empty()
            && sync
                .followed_spaces()?
                .iter()
                .any(|s| self.missing.contains(&s.space_id))
        {
            return Ok(false);
        }
        for branch in self.branches.values() {
            if cloud::require_ready(&branch.space).is_err()
                || !branch
                    .space
                    .verified_info()
                    .is_ok_and(|s| s.role.can_write() == branch.writable)
                || !branch
                    .directory
                    .same_state(&branch.space.directory().await?)
                    .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub async fn expand(sync: &Sync, home: &Space, items: &mut Vec<Item>) -> Result<Self> {
        let mut view = Self::default();
        let mut queue = VecDeque::new();
        for (index, item) in items.iter().enumerate() {
            if let Some(id) = item.mount {
                queue.push_back((index, home.id(), id, 1));
            }
        }
        if queue.is_empty() {
            crate::documents::project(items);
            return Ok(view);
        }
        let mut occupied: BTreeSet<_> = items.iter().map(|i| i.id).collect();
        occupied.insert(ROOT);
        let followed: BTreeMap<_, _> = sync
            .followed_spaces()?
            .into_iter()
            .map(|s| (s.space_id, s))
            .collect();
        while let Some((index, parent, sid, depth)) = queue.pop_front() {
            let anchor = &mut items[index];
            anchor.local = false;
            anchor.selected = false;
            anchor.linked = false;
            anchor.read_only = true;
            let Some(info) = followed.get(&sid) else {
                view.missing.insert(sid);
                continue;
            };
            // Only the verified parent can introduce this space into the tree.
            // Never follow an arbitrary reference to another account space.
            if info.parent != Some(parent)
                || info.namespace != crate::client::NAMESPACE
                || sid == home.id()
                || depth > 64
                || view.branches.contains_key(&sid)
            {
                continue;
            }
            let space = sync.space_by_id(sid).await?;
            if cloud::require_ready(&space).is_err() || info.fault.is_some() {
                view.missing.insert(sid);
                continue;
            }
            let cloud = Cloud::read(sync, &space, &Default::default(), &BTreeMap::new()).await?;
            let entry = cloud.listing.entry(ROOT).await?;
            if entry.deleted || entry.moved_out {
                continue;
            }
            let kind = match entry.kind {
                NodeKind::Folder => "folder",
                NodeKind::File if entry.version.is_some() => "file",
                NodeKind::Document => "document",
                _ => continue,
            };
            let writable = info.role.can_write();
            let root = anchor.id;
            let path = anchor.path.clone();
            let top = anchor.top;
            anchor.share = Some(root);
            anchor.kind = kind;
            anchor.version = entry
                .document_revision
                .map(fsync_client::VersionId)
                .or(entry.version);
            anchor.available = kind != "document";
            anchor.read_only = !writable;
            anchor.conflict = entry.conflict;
            anchor.size = entry.size.unwrap_or(0);
            anchor.modified = entry.mtime_ms;
            anchor.content_type = entry.media_type;
            let original = view.routes.insert(root, (sid, root, ROOT));
            view.shortcuts
                .insert(root, (parent, original.map_or(root, |(_, _, n)| n)));
            view.branches.insert(
                sid,
                Branch {
                    space,
                    directory: cloud.listing,
                    writable,
                },
            );
            if kind != "folder" {
                continue;
            }
            for (node, mut item) in cloud.items {
                item.id = project(root, sid, node);
                if !occupied.insert(item.id) {
                    return Err(Error::Changed);
                }
                item.parent = project(root, sid, item.parent);
                item.path = child(&path, &item.path);
                item.top = top;
                item.share = Some(root);
                item.local = false;
                item.selected = false;
                item.read_only = !writable;
                if let Some(nested) = item.mount {
                    queue.push_back((items.len(), sid, nested, depth + 1));
                }
                view.routes.insert(item.id, (sid, root, node));
                items.push(item);
            }
        }
        crate::documents::project(items);
        items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(view)
    }
}
