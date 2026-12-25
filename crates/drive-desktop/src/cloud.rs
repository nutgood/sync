//! One complete, immutable directory walk. A missing page is an error, never
//! evidence of a deletion. Stop at shared space boundaries and native docs.
use crate::{
    Error, Result,
    disk::{child, fold, parent, usable},
    index::{Base, Selection},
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
    let AccountStatus::Ready { account_id, .. } = sync.account_status() else {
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
    pub fn matches(&self, b: &Base) -> bool {
        self.id == b.id
            && self.path == b.path
            && b.stamp.folder == self.folder()
            && self.version == b.version
            && !self.conflict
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
        require_ready(space)?;
        let listing = space.directory().await?;
        let star = star_field(sync)?;
        let mut items = BTreeMap::new();
        let mut paths = BTreeMap::new();
        let mut blocked = BTreeSet::new();
        let mut folders = BTreeMap::from([(String::new(), ROOT)]);
        let mut todo = VecDeque::from([(ROOT, String::new(), ROOT, true, 0)]);
        while let Some((dir, folder, top, eligible, depth)) = todo.pop_front() {
            if depth > 128 {
                return Err(message("A folder is nested more than 128 levels deep."));
            }
            let mut children = Vec::<NodeInfo>::new();
            let mut names = BTreeMap::<String, usize>::new();
            loop {
                let after = children.last().map(|i| (i.name.as_str(), i.id));
                let page = listing.children(dir, after, 512).await?;
                let count = page.len();
                for it in page {
                    *names.entry(fold(&it.name)).or_default() += 1;
                    children.push(it);
                }
                if count < 512 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            for row in children {
                let path = child(&folder, &row.name);
                let top = if dir == ROOT { row.id } else { top };
                let kind = match row.kind {
                    NodeKind::File => "file",
                    NodeKind::Folder => "folder",
                    NodeKind::Document => "document",
                    NodeKind::Mount => "shared",
                    _ => "other",
                };
                let safe = eligible
                    && usable(&row.name)
                    && names[&fold(&row.name)] == 1
                    && path.len() <= 3000;
                let available =
                    safe && (kind == "folder" || kind == "file" && row.version.is_some());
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
                    size: row.size.unwrap_or(0),
                    modified: row.mtime_ms,
                    version: row.version,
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
