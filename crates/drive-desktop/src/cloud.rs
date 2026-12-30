//! One complete, immutable directory walk. A missing page is an error, never
//! evidence of a deletion. Stop at shared space boundaries.
use crate::{
    Error, Result,
    disk::{child, fold, parent, usable},
    index::{Base, Location, Selection},
    message,
};
use fsync_client::{
    AccountStatus, Directory, MetaValue, Node, NodeId, NodeInfo, NodeKind, Space, SpaceStatus,
    Sync, VersionId,
};
use fsync_tree::ROOT;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub fn star_field(sync: &Sync) -> Result<String> {
    let AccountStatus::Ready { account_id, .. } = sync.device_status() else {
        return Err(message("Sign in again."));
    };
    Ok(format!("drive.star.{account_id}"))
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: NodeId,
    pub top: NodeId,
    pub parent: NodeId,
    pub path: String,
    pub kind: &'static str,
    pub size: u64,
    pub modified: Option<i64>,
    pub version: Option<VersionId>,
    pub conflict: bool,
    pub starred: bool,
    pub available: bool,
    pub local: bool,
    pub selected: bool,
    pub linked: bool,
    /// The visible root of a mounted space. Never bind these IDs to the
    /// home mirror or a linked local folder.
    pub share: Option<NodeId>,
    pub read_only: bool,
    /// A separate, owned top-level space, projected after mirror reconciliation.
    pub space_root: bool,
    pub confidentiality: fsync_client::Confidentiality,
    #[serde(skip)]
    pub mount: Option<fsync_client::SpaceId>,
    #[serde(skip)]
    pub content_type: Option<String>,
}
impl Item {
    pub fn folder(&self) -> bool {
        self.kind == "folder"
    }
    pub fn file(&self) -> bool {
        self.kind == "file"
    }
    pub fn document(&self) -> bool {
        self.kind == "document"
    }
    /// The local copy was last recorded at this exact revision.
    pub fn recorded(&self, b: &Base) -> bool {
        self.id == b.id
            && self.path == b.path
            && b.stamp.folder == self.folder()
            && self.document() == b.frontier.is_some()
            && self.version == b.version
    }
    /// Recorded, with no competing version that could still be lost.
    pub fn matches(&self, b: &Base) -> bool {
        self.recorded(b) && !self.conflict
    }
}
pub struct Cloud {
    pub listing: Directory,
    pub items: BTreeMap<NodeId, Item>,
    pub paths: BTreeMap<String, NodeId>,
    pub blocked: BTreeSet<String>,
    pub folders: BTreeMap<String, NodeId>,
}

pub fn require_ready(space: &Space) -> Result<()> {
    match space.status() {
        SpaceStatus::Ok => Ok(()),
        SpaceStatus::UnsupportedEngine => Err(fsync_client::Error::UnsupportedEngine.into()),
        SpaceStatus::Faulted(_) => Err(message(
            "Verification failed. Drive has stopped syncing this space.",
        )),
        SpaceStatus::KeyUnavailable => Err(fsync_client::Error::KeyUnavailable.into()),
        _ => Err(message(
            "Drive is waiting for the latest verified folder information.",
        )),
    }
}
pub async fn node(space: &Space, id: NodeId) -> Result<Node> {
    space.node_by_id(id).await?.ok_or(Error::Changed)
}
impl Cloud {
    pub async fn read(
        sync: &Sync,
        space: &Space,
        selection: &Selection,
        bases: &BTreeMap<NodeId, Base>,
    ) -> Result<Self> {
        Self::read_at(sync, space, selection, bases, None).await
    }
    pub async fn read_at(
        sync: &Sync,
        space: &Space,
        selection: &Selection,
        bases: &BTreeMap<NodeId, Base>,
        location: Option<&Location>,
    ) -> Result<Self> {
        require_ready(space)?;
        let confidentiality = space.confidentiality()?;
        let listing = space.directory().await?;
        let mut single = None;
        let mut start = ROOT;
        if let Some(loc) = location {
            let mut root = listing.entry(loc.id).await?;
            if root.moved_out {
                return Err(message(
                    "The linked item was shared, so it no longer syncs with this location. Use the shared item from Drive in Finder’s Locations, or stop syncing here. The original is still on this Mac.",
                ));
            }
            if root.deleted || root.parent != Some(ROOT) {
                return Err(message(
                    "The linked item moved or was trashed in Drive. Return it to My drive to resume. The original is still on this Mac.",
                ));
            }
            if let Some(name) = &loc.binding.only {
                if root.kind != NodeKind::File {
                    return Err(Error::Detached);
                }
                // A rename on Drive must not expand a single-file grant.
                root.name = name.clone();
                single = Some(root);
            } else {
                if root.kind != NodeKind::Folder {
                    return Err(Error::Detached);
                }
                start = loc.id;
            }
        }
        let star = star_field(sync)?;
        let mut items = BTreeMap::new();
        let mut paths = BTreeMap::new();
        let mut blocked = BTreeSet::new();
        let mut folders = BTreeMap::from([(String::new(), start)]);
        let mut todo = VecDeque::from([(start, String::new(), start, true, 0)]);
        while let Some((dir, folder, top, eligible, depth)) = todo.pop_front() {
            if depth > 128 {
                return Err(message("A folder is nested more than 128 levels deep."));
            }
            let mut children = Vec::<NodeInfo>::new();
            let mut names = BTreeMap::<String, usize>::new();
            loop {
                if let Some(file) = single.take() {
                    children.push(file);
                    break;
                }
                let after = children.last().map(|i| (i.name.as_str(), i.id));
                let page = listing.children(dir, after, 512).await?;
                let count = page.len();
                children.extend(page);
                if count < 512 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            crate::documents::project_children(&mut children);
            for row in &children {
                *names.entry(fold(&row.name)).or_default() += 1;
            }
            for row in children {
                let path = child(&folder, &row.name);
                let top = if dir == start { row.id } else { top };
                let kind = match row.kind {
                    NodeKind::File => "file",
                    NodeKind::Folder => "folder",
                    NodeKind::Document => "document",
                    NodeKind::Mount => "shared",
                    _ => "other",
                };
                let safe = eligible
                    && (usable(&row.name)
                        || location.is_some_and(|l| {
                            l.id == row.id && l.binding.only.as_ref() == Some(&row.name)
                        }))
                    && names[&fold(&row.name)] == 1
                    && path.len() <= crate::disk::MAX_PATH_BYTES;
                let available = safe
                    && (kind == "folder"
                        || kind == "file" && row.version.is_some()
                        || kind == "document" && row.document_revision.is_some());
                let selected = selection.includes(top);
                if !available {
                    blocked.insert(path.clone());
                }
                if kind == "folder" {
                    if available && selected {
                        folders.insert(path.clone(), row.id);
                    }
                    todo.push_back((row.id, path.clone(), top, available, depth + 1));
                }
                if paths.insert(path.clone(), row.id).is_some() {
                    blocked.insert(path.clone());
                }
                let entry = Item {
                    id: row.id,
                    top,
                    parent: dir,
                    local: bases.get(&row.id).is_some_and(|b| b.path == path),
                    path,
                    kind,
                    available,
                    selected,
                    linked: false,
                    share: None,
                    read_only: false,
                    space_root: false,
                    confidentiality,
                    mount: row.mount,
                    size: row
                        .size
                        .or_else(|| {
                            bases
                                .get(&row.id)
                                .filter(|base| {
                                    base.frontier.is_some()
                                        && base.version == row.document_revision.map(VersionId)
                                })
                                .map(|base| base.stamp.len)
                        })
                        .unwrap_or(0),
                    modified: row.mtime_ms,
                    version: row.document_revision.map(VersionId).or(row.version),
                    conflict: row.conflict,
                    starred: row.meta.get(&star) == Some(&MetaValue::Bool(true)),
                    content_type: row.media_type,
                };
                if items.insert(row.id, entry).is_some() {
                    return Err(message("A Drive item was listed twice. Sync is paused."));
                }
            }
            tokio::task::yield_now().await;
        }
        require_ready(space)?;
        Ok(Self {
            listing,
            items,
            paths,
            blocked,
            folders,
        })
    }
    pub fn at(&self, path: &str) -> Option<&Item> {
        self.paths.get(path).and_then(|id| self.items.get(id))
    }
    pub fn blocked(&self, path: &str) -> bool {
        let mut p = path;
        while !p.is_empty() {
            if self.blocked.contains(p) {
                return true;
            }
            p = parent(p);
        }
        false
    }
}
