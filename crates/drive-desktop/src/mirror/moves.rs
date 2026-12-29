//! Three-way merge of names and folders. An item's position is its parent's
//! ID and its own name, so moving a folder never looks like moving everything
//! inside it. Compare the last agreed position with the disk and with Drive.
//!
//! A pass applies at most one step and then reads both sides again. Each step
//! frees a name or puts one item in its final place. An occupied name is only
//! waited for when its occupant can still leave, so a rename chain finishes
//! in dependency order and a real collision is reported instead of retried.
use super::*;
use crate::disk::{child, transit_name};

/// Where the bases that left their recorded path are now. None is missing.
#[derive(Default)]
pub(super) struct Places {
    strays: BTreeMap<NodeId, Option<String>>,
    owners: BTreeMap<String, NodeId>,
}

impl Places {
    /// Follow file IDs, with two exceptions. A new file under the original
    /// name is an atomic save, even if the editor kept the previous file as
    /// a backup. A file moved over another one is an edit of the file it
    /// replaced. Its own item is then missing and goes through the usual
    /// deletion checks.
    pub(super) fn find(
        bases: &BTreeMap<NodeId, Base>,
        base_paths: &BTreeMap<String, NodeId>,
        cloud: &Cloud,
        scan: &Scan,
    ) -> Self {
        let settled = |b: &&Base| {
            scan.files
                .get(&b.path)
                .is_some_and(|s| s.file_id() == b.stamp.file_id())
        };
        let mut strays: Vec<_> = bases.values().filter(|b| !settled(b)).collect();
        if strays.is_empty() {
            return Self::default();
        }
        // Parents first. Only folders can change where another item belongs.
        strays.sort_by_key(|b| (!b.stamp.folder, b.path.matches('/').count()));
        let paths: BTreeMap<_, _> = scan.files.iter().map(|(p, s)| (s.file_id(), p)).collect();
        let mut owned: BTreeMap<_, _> = bases
            .values()
            .filter(settled)
            .map(|b| (b.stamp.file_id(), b.id))
            .collect();
        for b in &strays {
            owned.entry(b.stamp.file_id()).or_insert(b.id);
        }
        let mut out: BTreeMap<NodeId, Option<String>> = BTreeMap::new();
        let mut taken = BTreeSet::new();
        let mut homes = BTreeMap::new();
        let mut home_of = BTreeMap::new();
        let mut movers = Vec::new();
        for b in strays {
            let id = b.stamp.file_id();
            let home = match base_paths.get(parent(&b.path)).map(|dir| out.get(dir)) {
                None | Some(None) => Some(b.path.clone()),
                Some(Some(dir)) => dir.as_ref().map(|dir| child(dir, leaf(&b.path))),
            };
            // Something here that no known item claims.
            let fresh = home
                .as_ref()
                .and_then(|h| scan.files.get(h).map(|s| (h, s)))
                .filter(|(h, s)| !owned.contains_key(&s.file_id()) && !taken.contains(*h));
            let found = paths.get(&id).filter(|_| owned[&id] == b.id);
            let place = match (found, fresh) {
                (Some(_), Some((h, s))) if !b.stamp.folder && !s.folder => Some(h.clone()),
                (Some(&path), _) => {
                    if !b.stamp.folder && home.as_ref() != Some(path) {
                        movers.push(b.id);
                    }
                    Some(path.clone())
                }
                (None, Some((h, _))) => Some(h.clone()),
                (None, None) => None,
            };
            taken.extend(place.clone());
            if let Some(home) = home.filter(|_| !b.stamp.folder) {
                homes.insert(home.clone(), b.id);
                home_of.insert(b.id, home);
            }
            out.insert(b.id, place);
        }
        let mut owners: BTreeMap<_, _> = out
            .iter()
            .filter_map(|(id, path)| Some((path.clone()?, *id)))
            .collect();
        let stationary = |id: &NodeId| {
            cloud.items.get(id).is_some_and(|r| {
                r.available
                    && r.selected
                    && !r.folder()
                    && leaf(&r.path) == leaf(&bases[id].path)
                    && cloud.parent_row(base_paths, &bases[id].path) == Some(r.parent)
            })
        };
        // Each round takes one mover out of consideration.
        while let Some(id) = movers.pop() {
            let Some(path) = out[&id].clone() else {
                continue;
            };
            let Some(&replaced) = homes.get(&path) else {
                continue;
            };
            if replaced == id || out[&replaced].is_some() || !stationary(&replaced) {
                continue;
            }
            owners.insert(path.clone(), replaced);
            out.insert(replaced, Some(path));
            out.insert(id, None);
            // Another file may have been moved to the name this one left.
            movers.extend(home_of.get(&id).and_then(|home| owners.get(home)));
        }
        Self {
            strays: out,
            owners,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Both sides made the same move.
    Agreed,
    Local,
    Remote,
    Both,
    /// Moved in Drive and missing here.
    Lost,
}

/// Why an item can't move yet.
#[derive(Clone)]
enum Hold {
    /// Another item leaves this name first.
    Name(NodeId),
    /// The destination is still inside the item that moves there.
    Nested(NodeId),
    /// The occupant is gone from Drive. Its local copy has to be put away.
    Retire,
    /// The occupant is missing here. Its deletion has to be settled first.
    Deletion,
    /// The parent folder is created or adopted later in this pass.
    Folder,
    Stuck(String),
}

enum Step {
    /// New recorded paths. Those a person moved are also logged.
    Settle {
        rows: Vec<(NodeId, String)>,
        moved: BTreeSet<NodeId>,
    },
    Push {
        id: NodeId,
        dest: NodeId,
        name: String,
        path: String,
    },
    Pull {
        id: NodeId,
        to: String,
        path: String,
    },
    Forget(NodeId),
    Retire,
}

impl Cloud {
    /// The item recorded for the parent folder of a base.
    fn parent_row(&self, rows: &BTreeMap<String, NodeId>, path: &str) -> Option<NodeId> {
        match parent(path) {
            "" => self.folders.get("").copied(),
            dir => rows.get(dir).copied(),
        }
    }
}

impl Pass {
    pub(super) fn place(&self, id: NodeId) -> Option<&str> {
        match self.places.strays.get(&id) {
            Some(path) => path.as_deref(),
            None => self.bases.get(&id).map(|b| b.path.as_str()),
        }
    }
    fn owner(&self, path: &str) -> Option<NodeId> {
        self.places.owners.get(path).copied().or_else(|| {
            self.base_paths
                .get(path)
                .copied()
                .filter(|id| !self.places.strays.contains_key(id))
        })
    }
    fn root(&self) -> NodeId {
        self.cloud.folders[""]
    }
    fn local_parent(&self, path: &str) -> Option<NodeId> {
        match parent(path) {
            "" => Some(self.root()),
            dir => self.owner(dir),
        }
    }
    /// Still under the same folder and name here, even if the folder moved.
    pub(super) fn stayed(&self, b: &Base) -> bool {
        self.place(b.id).is_some_and(|at| {
            at == b.path
                || leaf(at) == leaf(&b.path)
                    && self.local_parent(at).is_some_and(|dir| {
                        self.cloud.parent_row(&self.base_paths, &b.path) == Some(dir)
                    })
        })
    }
    /// No longer mirrored, and free to be put away or forgotten.
    fn gone(&self, id: NodeId) -> bool {
        !self.cloud.items.get(&id).is_some_and(|r| r.selected) && !self.held(&self.bases[&id].path)
    }
    fn change(&self, b: &Base) -> Option<Change> {
        let r = self.cloud.items.get(&b.id)?;
        if !r.available || !r.selected {
            return None;
        }
        let remote = r.path != b.path
            && (leaf(&r.path) != leaf(&b.path)
                || self.cloud.parent_row(&self.base_paths, &b.path) != Some(r.parent));
        let Some(at) = self.place(b.id) else {
            return (remote && !self.scan.blocked(&b.path)).then_some(Change::Lost);
        };
        match (!self.stayed(b), remote) {
            (false, false) => None,
            (true, false) => Some(Change::Local),
            (false, true) => Some(Change::Remote),
            (true, true)
                if at == r.path
                    || leaf(at) == leaf(&r.path) && self.local_parent(at) == Some(r.parent) =>
            {
                Some(Change::Agreed)
            }
            (true, true) => Some(Change::Both),
        }
    }
    /// The recorded path of an item once it is `name` in `dir`.
    fn row(&self, dir: NodeId, name: &str) -> Option<String> {
        if dir == self.root() {
            return Some(name.to_owned());
        }
        self.bases.get(&dir).map(|b| child(&b.path, name))
    }
}

struct Planner<'a> {
    p: &'a Pass,
    root: &'a Root,
    refused: &'a BTreeMap<NodeId, String>,
    retire: bool,
    moved: BTreeMap<NodeId, Change>,
    /// Case and normalization variants share one Finder name.
    remote: BTreeMap<(NodeId, String), NodeId>,
    local: BTreeMap<String, &'a str>,
}

type Checked = std::result::Result<Step, Hold>;

impl<'a> Planner<'a> {
    fn new(
        p: &'a Pass,
        root: &'a Root,
        refused: &'a BTreeMap<NodeId, String>,
        retire: bool,
    ) -> Option<Self> {
        let moved: BTreeMap<_, _> = p
            .bases
            .values()
            .filter_map(|b| Some((b.id, p.change(b)?)))
            .collect();
        if moved.is_empty() {
            return None;
        }
        Some(Self {
            p,
            root,
            refused,
            retire,
            moved,
            remote: p
                .cloud
                .items
                .values()
                .map(|r| ((r.parent, fold(leaf(&r.path))), r.id))
                .collect(),
            local: p
                .scan
                .files
                .keys()
                .map(|path| (fold(path), path.as_str()))
                .collect(),
        })
    }

    fn plan(&self) -> (Option<Step>, Vec<(NodeId, Hold)>) {
        if let Some(step) = self.settle() {
            return (Some(step), vec![]);
        }
        let mut order: Vec<_> = self.moved.keys().copied().collect();
        order.sort_by_key(|id| self.p.bases[id].path.matches('/').count());
        let mut holds = Vec::new();
        for &id in &order {
            match self.check(id) {
                Some(Ok(step)) => return (Some(step), vec![]),
                Some(Err(hold)) => holds.push((id, hold)),
                None => {}
            }
        }
        // Drop the record of a missing item only after everything that left
        // it has moved, so those files keep their merge base.
        if let Some(&id) = order.iter().find(|id| self.moved[id] == Change::Lost) {
            return (Some(Step::Forget(id)), vec![]);
        }
        if self.retire && holds.iter().any(|(_, h)| matches!(h, Hold::Retire)) {
            return (Some(Step::Retire), vec![]);
        }
        (self.break_cycle(&holds), holds)
    }

    /// Record the moves that need no work on either side. Do all of them in
    /// one transaction, so two items can trade names.
    fn settle(&self) -> Option<Step> {
        let mut set: BTreeMap<NodeId, (NodeId, &str)> = BTreeMap::new();
        for (&id, &change) in &self.moved {
            let r = &self.p.cloud.items[&id];
            let theirs = leaf(&r.path);
            // An interrupted cycle continues from its temporary name.
            if change == Change::Agreed || change != Change::Local && self.in_transit(id, theirs) {
                set.insert(id, (r.parent, theirs));
            } else if let Some(at) = self.p.place(id).filter(|at| self.in_transit(id, leaf(at)))
                && change != Change::Remote
                && let Some(dir) = self.p.local_parent(at)
            {
                set.insert(id, (dir, leaf(at)));
            }
        }
        while !set.is_empty() {
            match self.layout(&set) {
                Ok(rows) => {
                    let moved = set
                        .into_keys()
                        .filter(|id| self.moved[id] == Change::Agreed)
                        .collect();
                    return Some(Step::Settle { rows, moved });
                }
                Err(blocked) => {
                    let before = set.len();
                    set.retain(|id, _| !blocked.contains(id));
                    if set.len() == before {
                        return None;
                    }
                }
            }
        }
        None
    }

    /// Every recorded path after `set` is applied, or the members of `set`
    /// that would take a path another record still needs.
    fn layout(
        &self,
        set: &BTreeMap<NodeId, (NodeId, &str)>,
    ) -> std::result::Result<Vec<(NodeId, String)>, BTreeSet<NodeId>> {
        let p = self.p;
        let up = |id: NodeId| match set.get(&id) {
            Some(&(dir, _)) => Some(dir).filter(|&dir| dir != p.root()),
            None => p.base_paths.get(parent(&p.bases[&id].path)).copied(),
        };
        let mut paths: BTreeMap<NodeId, String> = BTreeMap::new();
        let mut taken: BTreeMap<String, NodeId> = BTreeMap::new();
        for &id in p.bases.keys() {
            if paths.contains_key(&id) {
                continue; // Already placed as the parent of another item.
            }
            let mut chain = vec![id];
            while let Some(dir) = up(chain[chain.len() - 1]).filter(|dir| !paths.contains_key(dir))
            {
                if chain.len() > 256 || !p.bases.contains_key(&dir) {
                    return Err(chain
                        .into_iter()
                        .filter(|id| set.contains_key(id))
                        .collect());
                }
                chain.push(dir);
            }
            for id in chain.into_iter().rev() {
                let old = &p.bases[&id].path;
                let name = set.get(&id).map_or(leaf(old), |v| v.1);
                let path = match up(id) {
                    Some(dir) => child(&paths[&dir], name),
                    None if set.contains_key(&id) => name.to_owned(),
                    None => old.clone(),
                };
                if let Some(other) = taken.insert(path.clone(), id) {
                    let mut blocked = BTreeSet::new();
                    for mut at in [id, other] {
                        loop {
                            if set.contains_key(&at) {
                                blocked.insert(at);
                            }
                            let Some(dir) = up(at) else { break };
                            at = dir;
                        }
                    }
                    return Err(blocked);
                }
                paths.insert(id, path);
            }
        }
        paths.retain(|id, path| p.bases[id].path != *path);
        Ok(paths.into_iter().collect())
    }

    fn check(&self, id: NodeId) -> Option<Checked> {
        if let Some(reason) = self.refused.get(&id) {
            return Some(Err(Hold::Stuck(reason.clone())));
        }
        match self.moved[&id] {
            Change::Local => Some(self.push(id, None)),
            Change::Remote => Some(self.pull(id, None)),
            Change::Both => Some(Err(Hold::Stuck(MOVED.into()))),
            Change::Agreed => {
                let r = &self.p.cloud.items[&id];
                Some(Err(match self.p.row(r.parent, leaf(&r.path)) {
                    Some(path) => self.record(id, &path).err().unwrap_or(Hold::Folder),
                    None => Hold::Folder,
                }))
            }
            Change::Lost => None,
        }
    }

    /// Two records can never share a path.
    fn record(&self, id: NodeId, path: &str) -> std::result::Result<(), Hold> {
        match self.p.base_paths.get(path) {
            Some(&other) if other != id => Err(match self.moved.get(&other) {
                Some(Change::Both) => Hold::Stuck(COLLISION.into()),
                Some(_) => Hold::Name(other),
                None if self.p.gone(other) => Hold::Retire,
                None => Hold::Stuck(COLLISION.into()),
            }),
            _ => Ok(()),
        }
    }

    /// Apply a Finder move to Drive.
    fn push(&self, id: NodeId, transit: Option<&str>) -> Checked {
        let p = self.p;
        let at = p.place(id).ok_or(Hold::Folder)?;
        let name = transit.unwrap_or(leaf(at));
        if p.cloud.items[&id].document() && !documents::is_document_name(name) {
            return Err(Hold::Stuck(
                "Keep the .txt extension when renaming a collaborative document.".into(),
            ));
        }
        if p.scan.blocked(at) {
            return Err(Hold::Stuck(UNSUPPORTED.into()));
        }
        // A new parent is created in the additions pass.
        let dest = p.local_parent(at).ok_or(Hold::Folder)?;
        let mut dir = dest;
        let mut leaving = None;
        while dir != p.root() {
            if dir == id {
                return Err(leaving.map_or_else(|| Hold::Stuck(COLLISION.into()), Hold::Nested));
            }
            let Some(r) = p
                .cloud
                .items
                .get(&dir)
                .filter(|r| r.folder() && r.available && r.selected)
            else {
                return Err(Hold::Folder);
            };
            if self.moved.get(&dir) == Some(&Change::Local) {
                leaving = Some(dir);
            }
            dir = r.parent;
        }
        let path = p.row(dest, name).ok_or(Hold::Folder)?;
        if let Some(&other) = self.remote.get(&(dest, fold(name)))
            && other != id
        {
            return Err(match self.moved.get(&other) {
                Some(Change::Local) => Hold::Name(other),
                None if p.bases.contains_key(&other) && p.place(other).is_none() => Hold::Deletion,
                _ => Hold::Stuck(COLLISION.into()),
            });
        }
        self.record(id, &path)?;
        Ok(Step::Push {
            id,
            dest,
            name: name.to_owned(),
            path,
        })
    }

    /// Apply a move in Drive to the local copy.
    fn pull(&self, id: NodeId, transit: Option<&str>) -> Checked {
        let p = self.p;
        let r = &p.cloud.items[&id];
        let at = p.place(id).ok_or(Hold::Folder)?;
        let name = transit.unwrap_or(leaf(&r.path));
        if p.scan.blocked(at) {
            return Err(Hold::Stuck(UNSUPPORTED.into()));
        }
        if p.scan.files[at].folder != p.bases[&id].stamp.folder {
            return Err(Hold::Stuck(COLLISION.into()));
        }
        let dir = if r.parent == p.root() {
            ""
        } else {
            p.bases
                .get(&r.parent)
                .and_then(|b| p.place(b.id))
                .filter(|dir| p.scan.files.get(*dir).is_some_and(|s| s.folder))
                .ok_or(Hold::Folder)?
        };
        if under(dir, at) {
            let mut part = dir;
            let mut leaving = None;
            while part != at {
                leaving = p
                    .owner(part)
                    .filter(|id| self.moved.get(id) == Some(&Change::Remote))
                    .or(leaving);
                part = parent(part);
            }
            return Err(leaving.map_or_else(|| Hold::Stuck(COLLISION.into()), Hold::Nested));
        }
        let to = child(dir, name);
        if p.scan.blocked(&to) {
            return Err(Hold::Stuck(COLLISION.into()));
        }
        if let Some(&occupied) = self.local.get(&fold(&to))
            && occupied != at
        {
            return Err(match p.owner(occupied) {
                Some(other) if self.moved.get(&other) == Some(&Change::Remote) => Hold::Name(other),
                Some(other) if p.gone(other) => Hold::Retire,
                _ => Hold::Stuck(COLLISION.into()),
            });
        }
        let path = p.row(r.parent, name).ok_or(Hold::Folder)?;
        self.record(id, &path)?;
        Ok(Step::Pull { id, to, path })
    }

    fn in_transit(&self, id: NodeId, name: &str) -> bool {
        transit_name(name, &self.root.binding.tag(id.as_bytes())) == name
    }

    /// Items that wait for each other can't trade names directly. Park one in
    /// its new folder under a name that only this mirror recognizes, so an
    /// interruption here or in Drive resumes instead of looking like a move.
    fn break_cycle(&self, holds: &[(NodeId, Hold)]) -> Option<Step> {
        let next: BTreeMap<_, _> = holds
            .iter()
            .filter_map(|(id, hold)| match hold {
                Hold::Name(other) | Hold::Nested(other) => Some((*id, *other)),
                _ => None,
            })
            .collect();
        let mut done = BTreeSet::new();
        for (start, _) in holds {
            let mut trail = Vec::new();
            let mut at = *start;
            while done.insert(at) {
                trail.push(at);
                match next.get(&at) {
                    Some(&other) => at = other,
                    None => break,
                }
            }
            let Some(first) = trail.iter().position(|id| *id == at) else {
                continue;
            };
            if !next.contains_key(&at) {
                continue;
            }
            for &id in &trail[first..] {
                if !holds
                    .iter()
                    .any(|(held, hold)| *held == id && matches!(hold, Hold::Name(_)))
                {
                    continue;
                }
                let tag = self.root.binding.tag(id.as_bytes());
                let r = &self.p.cloud.items[&id];
                let step = match self.moved[&id] {
                    Change::Local => {
                        let at = self.p.place(id)?;
                        if self.p.local_parent(at) == Some(r.parent)
                            && self.in_transit(id, leaf(&r.path))
                        {
                            continue;
                        }
                        self.push(id, Some(&transit_name(leaf(at), &tag)))
                    }
                    Change::Remote => {
                        let at = self.p.place(id)?;
                        if self.p.local_parent(at) == Some(r.parent)
                            && self.in_transit(id, leaf(at))
                        {
                            continue;
                        }
                        self.pull(id, Some(&transit_name(leaf(&r.path), &tag)))
                    }
                    _ => continue,
                };
                if let Ok(step) = step {
                    return Some(step);
                }
            }
        }
        None
    }
}

impl Mirror {
    pub(super) async fn moves(&self, p: &mut Pass) -> Result<bool> {
        // One item that can't move must not stop the others.
        let mut refused = BTreeMap::new();
        let mut retire = true;
        let holds = loop {
            let plan = Planner::new(p, &self.root, &refused, retire).map(|planner| planner.plan());
            let Some((step, holds)) = plan else {
                return Ok(false);
            };
            let (id, reason) = match step {
                None => break holds,
                Some(Step::Settle { rows, moved }) => {
                    self.db.settle(&p.bases, &rows, &moved)?;
                    return Ok(true);
                }
                Some(Step::Forget(id)) => {
                    // A deletion can't follow the item to its new parent.
                    let path = &p.bases[&id].path;
                    self.db.remove(&p.subtree(path), "", path, "")?;
                    return Ok(true);
                }
                Some(Step::Retire) => {
                    if self.removed(p)? {
                        return Ok(true);
                    }
                    retire = false;
                    continue;
                }
                Some(Step::Push {
                    id,
                    dest,
                    name,
                    path,
                }) => match self.push(p, id, dest, &name).await {
                    Ok(()) => {
                        let action = self.action(id, &name, "moved");
                        self.db
                            .rebase(&p.bases, &p.bases[&id].path, &path, action)?;
                        return Ok(true);
                    }
                    Err(Error::Sync(fsync_client::Error::InvalidArgument(reason))) => (id, reason),
                    Err(e) => return Err(e),
                },
                Some(Step::Pull { id, to, path }) => {
                    let at = p.place(id).ok_or(Error::Changed)?;
                    match protected(self.root.rename(at, &to, p.scan.files[at])) {
                        Ok(None) => (id, PROTECTED.to_owned()),
                        Ok(Some(_)) => {
                            let action = self.action(id, leaf(&to), "receivedMove");
                            self.db
                                .rebase(&p.bases, &p.bases[&id].path, &path, action)?;
                            return Ok(true);
                        }
                        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            (id, COLLISION.to_owned())
                        }
                        Err(Error::Message(reason)) => (id, reason),
                        Err(e) => return Err(e),
                    }
                }
            };
            refused.insert(id, reason);
        };
        for (id, hold) in holds {
            let base = p.bases[&id].path.clone();
            let target = p.cloud.items[&id].path.clone();
            let at = p.place(id).unwrap_or(&base).to_owned();
            let reason = match hold {
                Hold::Folder => {
                    p.parked.push(at.clone());
                    None
                }
                Hold::Deletion => {
                    // Keep the occupant's own path open for that decision.
                    p.skip.insert(base);
                    p.late.extend([at, target]);
                    continue;
                }
                Hold::Stuck(reason) => Some(reason),
                Hold::Name(_) | Hold::Nested(_) | Hold::Retire => Some(COLLISION.to_owned()),
            };
            if let Some(reason) = reason {
                p.out.warn(&at, &reason);
                if p.stuck_remote(id) {
                    p.out.warn(&target, &reason);
                }
            }
            p.skip.extend([base, at, target]);
        }
        Ok(false)
    }

    /// Both halves of a cycle are one move to the person reading Activity.
    fn action(&self, id: NodeId, name: &str, action: &'static str) -> &'static str {
        if transit_name(name, &self.root.binding.tag(id.as_bytes())) == name {
            ""
        } else {
            action
        }
    }

    async fn push(&self, p: &Pass, id: NodeId, dest: NodeId, name: &str) -> Result<()> {
        let at = p.place(id).ok_or(Error::Changed)?;
        self.check()?;
        self.root.unchanged(at, p.scan.files[at])?;
        if dest == ROOT && !p.profile.selection.includes(id) {
            // Select it first. An interruption must not release the copy that
            // was just moved to the top level.
            let mut latest = self.db.profile()?.ok_or(Error::Detached)?;
            latest.selection.include(id);
            self.db.configure(&latest)?;
        }
        if node(&self.space, id)
            .await?
            .relocate_if_current(dest, name, &p.cloud.listing)
            .await?
        {
            Ok(())
        } else {
            Err(Error::Changed)
        }
    }
}

impl Pass {
    fn stuck_remote(&self, id: NodeId) -> bool {
        self.change(&self.bases[&id]) == Some(Change::Remote)
    }
}
