//! Project verified child spaces into the UI and File Provider without
//! including them in the home mirror's upload, delete or move pass.
//!
//! A share keeps its parent's visible ID. Each descendant gets a stable,
//! space-qualified ID (the SDK only guarantees unique IDs within a space).
//! Commands resolve back to the original space and ID, never by path.
use crate::{
    Error, Result,
    cloud::{self, Cloud, Item},
    disk::{child, fold, usable},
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
    roots: BTreeSet<SpaceId>,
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

pub(crate) fn project(root: NodeId, space: SpaceId, node: NodeId) -> NodeId {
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

/// A top-level space has no shortcut node in the home directory. Use a stable
/// identity even when a home item claims the space's preferred display name.
pub fn root_id(space: SpaceId) -> NodeId {
    let mut hash = blake3::Hasher::new();
    hash.update(b"drive:owned-space:v1");
    hash.update(space.as_bytes());
    NodeId::from_bytes(&hash.finalize().as_bytes()[..16]).expect("16 bytes")
}

fn reserve_name(names: &mut BTreeSet<String>, proposed: &str) -> String {
    let base = if usable(proposed) { proposed } else { "Space" };
    if names.insert(fold(base)) {
        return base.to_owned();
    }
    for n in 1.. {
        let tag = if n == 1 {
            " (space)".to_owned()
        } else {
            format!(" (space {n})")
        };
        let mut stem = base;
        while stem.len() + tag.len() > 255 {
            stem = &stem[..stem.char_indices().next_back().expect("nonempty").0];
        }
        let candidate = format!("{stem}{tag}");
        if names.insert(fold(&candidate)) {
            return candidate;
        }
    }
    unreachable!()
}

// The SDK has already verified membership in every followed space.
// A personal permission can override a server grant. The same root
// must remain visible with either permission, including after a pause.
fn visible_roots<'a>(
    home: SpaceId,
    plaintext_only: bool,
    spaces: impl Iterator<Item = &'a fsync_client::SpaceInfo>,
) -> BTreeSet<SpaceId> {
    spaces
        .filter(|s| {
            s.space_id != home
                && s.parent.is_none()
                && s.namespace == crate::client::NAMESPACE
                && s.fault.is_none()
                && s.confidentiality.is_some_and(|c| {
                    !plaintext_only || c == fsync_client::Confidentiality::Plaintext
                })
        })
        .map(|s| s.space_id)
        .collect()
}

impl Mounts {
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty() && self.branches.is_empty() && self.missing.is_empty()
    }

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

    /// The visible root of every mounted space.
    pub fn scopes(&self) -> BTreeMap<SpaceId, NodeId> {
        self.routes
            .values()
            .filter(|(.., node)| *node == ROOT)
            .map(|&(sid, root, _)| (sid, root))
            .collect()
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
    pub async fn current(&self, sync: &Sync, home: &Space) -> Result<bool> {
        let followed = sync.followed_spaces()?;
        if self.roots != visible_roots(home.id(), sync.plaintext_only(), followed.iter())
            || followed.iter().any(|s| self.missing.contains(&s.space_id))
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
        let followed: BTreeMap<_, _> = sync
            .followed_spaces()?
            .into_iter()
            .map(|s| (s.space_id, s))
            .collect();
        let mut view = Self {
            roots: visible_roots(home.id(), sync.plaintext_only(), followed.values()),
            ..Default::default()
        };
        let mut names: BTreeSet<_> = items
            .iter()
            .filter(|i| i.parent == ROOT)
            .map(|i| fold(&i.path))
            .collect();
        let mut queue = VecDeque::new();
        for (index, item) in items.iter().enumerate() {
            if let Some(id) = item.mount {
                queue.push_back((Some(index), Some(home.id()), id, 1));
            }
        }
        // A new share must not rename a person's existing space when
        // both use the same display name. Resolve personal names first.
        let mut roots: Vec<_> = view.roots.iter().copied().collect();
        roots.sort_by_key(|id| followed[id].role != fsync_client::Role::Owner);
        for id in roots {
            queue.push_back((None, None, id, 1));
        }
        if queue.is_empty() {
            return Ok(view);
        }
        let mut occupied: BTreeSet<_> = items.iter().map(|i| i.id).collect();
        occupied.insert(ROOT);
        while let Some((index, parent, sid, depth)) = queue.pop_front() {
            if let Some(index) = index {
                let anchor = &mut items[index];
                anchor.local = false;
                anchor.selected = false;
                anchor.linked = false;
                anchor.read_only = true;
            }
            let Some(info) = followed.get(&sid) else {
                view.missing.insert(sid);
                continue;
            };
            // Only the verified parent can introduce this space into the tree.
            // Never follow an arbitrary reference to another account space.
            if info.parent != parent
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
            let confidentiality = space.confidentiality()?;
            let anchor = match index {
                Some(index) => &mut items[index],
                None => {
                    if kind != "folder" || !view.roots.contains(&sid) {
                        continue;
                    }
                    let id = root_id(sid);
                    if !occupied.insert(id) {
                        return Err(Error::Changed);
                    }
                    let name = reserve_name(&mut names, &entry.name);
                    items.push(Item {
                        id,
                        top: id,
                        parent: ROOT,
                        path: name,
                        kind,
                        local: false,
                        selected: false,
                        linked: false,
                        size: 0,
                        modified: None,
                        version: None,
                        conflict: false,
                        available: true,
                        read_only: !writable,
                        starred: entry.meta.get(&cloud::star_field(sync)?)
                            == Some(&fsync_client::MetaValue::Bool(true)),
                        confidentiality,
                        // Keep the owned-space flag for personal copy destinations.
                        // A writable share still belongs to its owner.
                        space_root: info.role == fsync_client::Role::Owner,
                        share: Some(id),
                        mount: None,
                        content_type: None,
                    });
                    items.last_mut().expect("inserted the space root")
                }
            };
            anchor.confidentiality = confidentiality;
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
            if let Some(parent) = parent {
                view.shortcuts
                    .insert(root, (parent, original.map_or(root, |(_, _, n)| n)));
            }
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
                    queue.push_back((Some(items.len()), Some(sid), nested, depth + 1));
                }
                view.routes.insert(item.id, (sid, root, node));
                items.push(item);
            }
        }
        crate::documents::project_mounts(items);
        items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_client::{AccountId, Confidentiality, Role, SpaceInfo};

    #[test]
    fn a_personal_role_keeps_the_same_server_root_visible() {
        let home = SpaceId([1; 16]);
        let team = SpaceId([2; 16]);
        let mut info = SpaceInfo {
            space_id: team,
            namespace: crate::client::NAMESPACE.into(),
            name: Some("Team".into()),
            owner: AccountId([4; 32]),
            parent: None,
            confidentiality: Some(Confidentiality::Plaintext),
            role: Role::Writer,
            via_server: true,
            checkpointer: false,
            seq: 2,
            keyring_n: 3,
            fault: None,
        };
        let roots = |info: &SpaceInfo| visible_roots(home, true, std::iter::once(info));
        assert_eq!(roots(&info), BTreeSet::from([team]));
        info.via_server = false;
        info.role = Role::Reader;
        assert_eq!(roots(&info), BTreeSet::from([team]));
        info.parent = Some(home);
        assert!(roots(&info).is_empty());
        info.parent = None;
        info.confidentiality = Some(Confidentiality::E2ee);
        assert!(roots(&info).is_empty());
        info.confidentiality = None;
        assert!(roots(&info).is_empty());
    }
}
