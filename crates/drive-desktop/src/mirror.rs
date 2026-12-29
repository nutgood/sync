//! Reconcile a complete local scan against a single verified cloud snapshot
//! and the most recent known pair of revisions. IDs, not paths, survive moves.
//! Interrupted operations never advance a base until one side is durable.
use crate::{
    Error, Result,
    cloud::{self, Cloud, Item, node},
    disk::{Root, Scan, Stamp, fold, leaf, parent, under},
    documents,
    index::{Base, Index, Profile},
    message,
};
use fsync_client::{NodeId, PutOptions, Role, Space, Sync, Transfer, VersionId};
use fsync_tree::ROOT;
use serde::Serialize;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Review {
    pub token: String,
    pub paths: Vec<String>,
    pub count: usize,
    pub location: Option<NodeId>,
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Issue {
    pub path: String,
    pub reason: String,
}

#[derive(Default)]
pub struct Outcome {
    pub items: Vec<Item>,
    pub mounts: crate::mounts::Mounts,
    pub listing: Option<fsync_client::Directory>,
    pub issues: Vec<Issue>,
    pub review: Option<Review>,
    pub more: bool,
    pub waiting: bool,
    pub verified: usize,
    pub locations: BTreeMap<NodeId, String>,
}
impl Outcome {
    fn warn(&mut self, path: &str, reason: &str) {
        if self.issues.len() < 100 && !self.issues.iter().any(|i| i.path == path) {
            self.issues.push(Issue {
                path: path.into(),
                reason: reason.into(),
            });
        }
    }
}

#[derive(Default, Clone, Serialize, PartialEq, Eq)]
pub struct Progress {
    pub direction: &'static str,
    pub path: String,
    pub bytes: u64,
    pub total: u64,
}
/// The exact revisions a person agreed to delete in one location.
type Approved = BTreeMap<NodeId, (String, Option<VersionId>)>;
#[derive(Default)]
pub struct Control {
    pub stop: Cell<bool>,
    active: RefCell<Option<(Progress, Option<Transfer>)>>,
    bytes: Cell<u64>,
    missing: RefCell<Option<(String, Instant)>>,
    pub choice: RefCell<Option<(String, bool)>>,
    pub choice_location: Cell<Option<NodeId>>,
    approved: RefCell<BTreeMap<Option<NodeId>, Approved>>,
    cut: Cell<bool>,
    wake: tokio::sync::Notify,
}
impl Control {
    /// End the current pass soon, even in the middle of a download that is
    /// waiting for sync to resume. A pause alone keeps such a download.
    pub fn interrupt(&self) {
        self.stop.set(true);
        self.cut.set(true);
        self.wake.notify_waiters();
    }
    pub fn begin(&self) {
        self.stop.set(false);
        self.cut.set(false);
    }
    async fn interrupted(&self) {
        while !self.cut.get() {
            self.wake.notified().await;
        }
    }
    fn start(&self, path: &str, total: u64, transfer: Option<Transfer>) {
        self.bytes.set(0);
        self.active.replace(Some((
            Progress {
                direction: if transfer.is_some() {
                    "upload"
                } else {
                    "download"
                },
                path: path.into(),
                total,
                bytes: 0,
            },
            transfer,
        )));
    }
    /// Forget every pending deletion decision for a location.
    pub fn withdraw(&self, location: Option<NodeId>) {
        if self.choice_location.get() == location {
            self.choice.take();
        }
        self.approved.borrow_mut().remove(&location);
    }
    pub fn progress(&self) -> Option<Progress> {
        let state = self.active.borrow();
        let (activity, tx) = state.as_ref()?;
        let bytes = tx
            .as_ref()
            .map_or(self.bytes.get(), |x| x.progress().prepared_bytes);
        Some(Progress {
            bytes,
            ..activity.clone()
        })
    }
}

pub struct Mirror {
    pub root: Arc<Root>,
    pub db: Rc<Index>,
    pub sync: Sync,
    pub space: Space,
    pub control: Rc<Control>,
}

struct Pass {
    profile: Profile,
    bases: BTreeMap<NodeId, Base>,
    base_paths: BTreeMap<String, NodeId>,
    cloud: Cloud,
    scan: Scan,
    places: Places,
    out: Outcome,
    skip: BTreeSet<String>,
    /// Names whose previous owner has to be deleted before they are reused.
    late: Vec<String>,
    /// Moves that wait for a folder this pass still has to add.
    parked: Vec<String>,
}
// Start at "name/" so siblings like "name.txt" cannot terminate the walk
// early. Reading a subtree must not scan every other file in the account.
fn descendants<'a, T>(
    entries: &'a BTreeMap<String, T>,
    path: &str,
) -> impl Iterator<Item = (&'a String, &'a T)> + use<'a, T> {
    let prefix = format!("{path}/");
    entries
        .range(prefix.clone()..)
        .take_while(move |(key, _)| key.starts_with(&prefix))
}

impl Pass {
    fn blocked(&self, path: &str) -> bool {
        self.cloud.blocked(path) || self.held(path)
    }
    /// The local side can't be read, or an earlier step left it alone.
    fn held(&self, path: &str) -> bool {
        if self.scan.blocked(path) {
            return true;
        }
        let mut p = path;
        while !p.is_empty() {
            if self.skip.contains(p) {
                return true;
            }
            p = parent(p);
        }
        false
    }
    fn skip(&mut self, path: &str, reason: &str) {
        self.skip.insert(path.to_string());
        self.out.warn(path, reason);
    }
    fn subtree(&self, path: &str) -> Vec<NodeId> {
        self.base_paths
            .get(path)
            .copied()
            .into_iter()
            .chain(descendants(&self.base_paths, path).map(|(_, &id)| id))
            .collect()
    }
    /// The copy at `at` is exactly what was last recorded. It may be in a
    /// folder that has moved.
    fn untouched(&self, base: &Base, at: &str) -> bool {
        if !self
            .scan
            .files
            .get(at)
            .is_some_and(|s| s.matches(base.stamp))
        {
            return false;
        }
        if !base.stamp.folder {
            return true;
        }
        let prefix = format!("{at}/");
        !self
            .scan
            .blocked
            .range(prefix.clone()..)
            .next()
            .is_some_and(|path| path.starts_with(&prefix))
            && descendants(&self.scan.files, at).all(|(path, stamp)| {
                self.base_paths
                    .get(&format!("{}{}", base.path, &path[at.len()..]))
                    .is_some_and(|id| stamp.matches(self.bases[id].stamp))
            })
    }
    fn current(&self, base: &Base) -> bool {
        if !self
            .cloud
            .items
            .get(&base.id)
            .is_some_and(|r| r.matches(base))
        {
            return false;
        }
        if !base.stamp.folder {
            return true;
        }
        let mut expected = descendants(&self.base_paths, &base.path);
        for (path, id) in descendants(&self.cloud.paths, &base.path) {
            if expected.next() != Some((path, id)) {
                return false;
            }
            let item = &self.cloud.items[id];
            if !item.available || !item.selected || !item.matches(&self.bases[id]) {
                return false;
            }
        }
        expected.next().is_none()
    }
}
const COLLISION: &str = "Another item has this name. Rename one of them to resume sync.";
const UNSUPPORTED: &str = "Can’t mirror this name or link safely. Rename it or use a regular file.";
const UNREADABLE: &str = "Drive can’t read this item. Check its permissions to resume sync.";
const PROTECTED: &str =
    "Drive can’t change this item or its folder. Check the permissions to resume sync.";
const MOVED: &str = "The same item moved in two places. Rename the local copy or move it back.";
const SHARED: &str = if cfg!(target_os = "ios") {
    "This item was shared, so this offline copy no longer syncs. Open the shared item in Drive."
} else {
    "This item was shared, so this copy no longer syncs. Use the shared item from Drive in Finder’s Locations. To sync this copy separately, rename it."
};
const PARKED: &str =
    "This item can’t move in Drive until its new folder syncs. Check the folder’s name.";
const CONFLICT: &str = "Both copies changed. Drive kept the local changes in a conflict copy.";

/// Permissions on one item. Every other item can still sync.
fn protected<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::Io(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

impl Mirror {
    pub async fn run(&self) -> Result<Outcome> {
        let result = self.reconcile().await;
        self.control.active.take();
        result
    }
    fn check(&self) -> Result<()> {
        if self.control.stop.get() {
            return Err(Error::Changed);
        }
        cloud::require_ready(&self.space)?;
        self.root.check()
    }
    async fn reconcile(&self) -> Result<Outcome> {
        self.check()?;
        let profile = self.db.profile()?.ok_or(Error::Detached)?;
        if profile.binding.as_ref() != Some(&self.root.binding)
            || profile.space != Some(self.space.id())
        {
            return Err(Error::Detached);
        }
        let info = self.space.verified_info()?;
        if info.role != Role::Owner
            || info.namespace != crate::client::NAMESPACE
            || info.parent.is_some()
        {
            return Err(message("Choose your personal My drive space."));
        }
        let mut bases = self.db.bases()?;
        let (cloud, scan) = tokio::try_join!(
            Cloud::read_at(
                &self.sync,
                &self.space,
                &profile.selection,
                &bases,
                self.db.location()
            ),
            self.root.scan()
        )?;
        let base_paths = self.unique(&mut bases, &cloud, &scan)?;
        let mut p = Pass {
            places: Places::find(&bases, &base_paths, &cloud, &scan),
            profile,
            bases,
            base_paths,
            cloud,
            scan,
            out: Outcome::default(),
            skip: BTreeSet::new(),
            late: Vec::new(),
            parked: Vec::new(),
        };
        // First, so that a long list of other issues can't hide it.
        self.shared(&mut p).await?;
        for path in &p.scan.blocked {
            let unreadable = p.scan.unreadable.contains(path);
            p.out
                .warn(path, if unreadable { UNREADABLE } else { UNSUPPORTED })
        }
        for item in p.cloud.items.values() {
            if !item.available && (item.file() || item.folder()) && item.selected {
                p.out.warn(&item.path, UNSUPPORTED)
            }
            if item.conflict {
                p.out.warn(
                    &item.path,
                    "Open Version History to compare these edits and choose one to keep.",
                )
            }
        }
        self.check()?;
        if self.moves(&mut p).await? || self.removed(&mut p)? || self.deletions(&mut p).await? {
            p.out.more = true;
        } else {
            p.skip.extend(std::mem::take(&mut p.late));
            self.downloads_and_edits(&mut p).await?;
            self.additions(&mut p).await?;
            if !p.out.more && !p.out.waiting && p.out.review.is_none() {
                for path in &p.parked {
                    p.out.warn(path, PARKED);
                }
            }
        }
        p.out.listing = Some(p.cloud.listing);
        p.out.items = p.cloud.items.into_values().collect();
        p.out.items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(p.out)
    }

    /// Every record needs its own path. Older versions could leave two behind
    /// when a name was reused. Keep the one that matches both sides. An item
    /// without a record is compared by content again, so nothing is lost.
    fn unique(
        &self,
        bases: &mut BTreeMap<NodeId, Base>,
        cloud: &Cloud,
        scan: &Scan,
    ) -> Result<BTreeMap<String, NodeId>> {
        let mut paths: BTreeMap<String, NodeId> = BTreeMap::new();
        let mut extra = Vec::new();
        for b in bases.values() {
            let rank = |b: &Base| {
                let item = cloud.items.get(&b.id);
                (
                    item.is_some_and(|r| r.selected),
                    item.is_some_and(|r| r.path == b.path),
                    scan.files
                        .get(&b.path)
                        .is_some_and(|s| s.file_id() == b.stamp.file_id()),
                )
            };
            match paths.get(&b.path) {
                Some(kept) if rank(&bases[kept]) >= rank(b) => extra.push(b.id),
                _ => extra.extend(paths.insert(b.path.clone(), b.id)),
            }
        }
        if !extra.is_empty() {
            self.db.remove(&extra, "", "", "")?;
            bases.retain(|id, _| !extra.contains(id));
        }
        Ok(paths)
    }

    /// Sharing moves an item to its own space, which this mirror doesn't
    /// include. That is not a deletion. Leave the local copy where it is and
    /// keep reporting it until the person renames, moves or removes it.
    async fn shared(&self, p: &mut Pass) -> Result<()> {
        let mut found = Vec::new();
        for (path, id) in &p.base_paths {
            let missing = |id| !p.cloud.items.contains_key(id);
            if !missing(id) || p.base_paths.get(parent(path)).is_some_and(missing) {
                continue;
            }
            let moved = match p.cloud.listing.entry(*id).await {
                Ok(record) => record.moved_out,
                Err(fsync_client::Error::NotFound) => false,
                Err(e) => return Err(e.into()),
            };
            if (moved || p.cloud.at(path).is_some_and(|r| r.mount.is_some()))
                && p.stayed(&p.bases[id])
            {
                found.push((path.clone(), *id));
            }
        }
        for (path, id) in found {
            let at = p.place(id).unwrap_or(&path).to_owned();
            p.skip(&at, SHARED);
            p.skip.insert(path);
        }
        Ok(())
    }

    // Files removed remotely and folders released from the offline selection
    // are kept recoverable outside the scanned tree. Never unlink user data.
    fn removed(&self, p: &mut Pass) -> Result<bool> {
        let mut order: Vec<_> = p
            .bases
            .values()
            .filter(|b| !p.cloud.items.get(&b.id).is_some_and(|r| r.selected))
            .collect();
        order.sort_by_key(|b| b.path.matches('/').count());
        let mut changed = false;
        for b in order {
            // Whatever now has this name belongs to another item if this one
            // moved away. Only its record is left to remove.
            let at = p
                .place(b.id)
                .filter(|_| p.stayed(b))
                .unwrap_or(&b.path)
                .to_owned();
            if p.held(&b.path) || p.held(&at) {
                continue;
            }
            let releasing = p.cloud.items.contains_key(&b.id);
            let ids = if b.stamp.folder {
                p.subtree(&b.path)
            } else {
                vec![b.id]
            };
            if p.stayed(b) {
                let stamp = p.scan.files[&at];
                if !p.untouched(b, &at) {
                    if releasing {
                        p.out.warn(&at,"This device has changes. Keep this folder offline and finish syncing before releasing it.");
                        p.skip.extend([b.path.clone(), at]);
                        continue;
                    }
                    let Some(name) = protected(self.root.preserve_conflict(&at, stamp))? else {
                        p.out.warn(&at, PROTECTED);
                        p.skip.extend([b.path.clone(), at]);
                        continue;
                    };
                    self.db.remove(&ids, "conflict", &name, &at)?;
                    p.out.warn(&name, CONFLICT);
                } else {
                    let Some(file) = protected(self.root.recover(&at, stamp))? else {
                        p.out.warn(&at, PROTECTED);
                        p.skip.extend([b.path.clone(), at]);
                        continue;
                    };
                    self.db.remove(
                        &ids,
                        if releasing { "released" } else { "removed" },
                        &at,
                        &file,
                    )?;
                }
            } else {
                self.db.remove(&ids, "", &b.path, "")?;
            }
            p.skip.extend([b.path.clone(), at]);
            changed = true;
        }
        Ok(changed)
    }

    async fn deletions(&self, p: &mut Pass) -> Result<bool> {
        let location = self.db.location().map(|l| l.id);
        // An item that was renamed and can't be read is still here.
        let hidden: Vec<_> = p
            .bases
            .values()
            .filter(|b| p.place(b.id).is_none() && p.scan.hides(b.stamp))
            .map(|b| b.path.clone())
            .collect();
        p.skip.extend(hidden);
        let mut missing: Vec<_> = p
            .bases
            .values()
            .filter(|b| {
                p.place(b.id).is_none()
                    && !p.blocked(&b.path)
                    && p.cloud
                        .items
                        .get(&b.id)
                        .is_some_and(|r| r.selected && r.available && r.path == b.path)
            })
            .cloned()
            .collect();
        missing.sort_by(|a, b| a.path.cmp(&b.path));
        let mut roots = vec![];
        for b in missing {
            if p.blocked(&b.path) {
                continue;
            }
            let tree = if b.stamp.folder {
                p.subtree(&b.path)
            } else {
                vec![b.id]
            };
            if !p.current(&b) {
                // A child changed, appeared or moved while this folder was
                // gone. Restore it here instead of discarding the new data.
                self.db.remove(
                    &tree,
                    "restored",
                    &b.path,
                    "Drive changed while this item was missing.",
                )?;
                return Ok(true);
            }
            if !self.root.vacated(&b.path, b.stamp)? {
                return Err(Error::Changed);
            }
            p.skip.insert(b.path.clone());
            roots.push((b, tree));
        }

        // An approval covers the reviewed revisions and nothing else. Keep it
        // while they are deleted in several batches. A file that came back or
        // changed in the meantime needs a new decision.
        let revision = |id: &NodeId| {
            let b = &p.bases[id];
            (b.path.clone(), b.version)
        };
        let mut approved = self
            .control
            .approved
            .borrow_mut()
            .remove(&location)
            .unwrap_or_default();
        let present: BTreeSet<_> = roots.iter().flat_map(|(_, tree)| tree).copied().collect();
        approved.retain(|id, seen| present.contains(id) && *seen == revision(id));
        let (mut ready, rest): (Vec<_>, Vec<_>) = roots
            .into_iter()
            .partition(|(_, tree)| tree.iter().all(|id| approved.contains_key(id)));

        let ids: Vec<_> = rest.iter().flat_map(|(_, tree)| tree).copied().collect();
        let mut key = blake3::Hasher::new();
        if let Some(id) = location {
            key.update(id.as_bytes());
        }
        for id in &ids {
            let (path, version) = revision(id);
            key.update(id.as_bytes())
                .update(path.as_bytes())
                .update(&[0]);
            if let Some(v) = version {
                key.update(v.as_bytes());
            }
        }
        let token = key.finalize().to_hex().to_string();
        let decision = if location == self.control.choice_location.get() {
            self.control
                .choice
                .take()
                .filter(|v| !rest.is_empty() && v.0 == token)
                .map(|v| v.1)
        } else {
            None
        };
        let needs_review = p.profile.ask_before_delete
            || ids.len() >= 5
            || rest.iter().any(|(b, _)| b.stamp.folder)
            || (p.bases.len() >= 4 && ids.len() * 2 >= p.bases.len());
        if decision == Some(true) {
            approved.extend(ids.iter().map(|id| (*id, revision(id))));
        }
        if !approved.is_empty() {
            self.control
                .approved
                .borrow_mut()
                .insert(location, approved);
        }
        if rest.is_empty() {
            if location.is_none() {
                self.control.missing.take();
            }
        } else if decision == Some(false) {
            self.db
                .remove(&ids, "restored", &rest[0].0.path, "Kept in Drive.")?;
            self.control.missing.take();
            return Ok(true);
        } else if decision == Some(true) {
            ready.extend(rest);
        } else if needs_review {
            p.out.review = Some(Review {
                token,
                paths: rest.iter().take(10).map(|(b, _)| b.path.clone()).collect(),
                count: ids.len(),
                location,
            });
        } else {
            let mut missing = self.control.missing.borrow_mut();
            if missing.as_ref().is_none_or(|v| v.0 != token) {
                *missing = Some((token, Instant::now()));
            }
            if missing.as_ref().unwrap().1.elapsed() < Duration::from_secs(3) {
                p.out.waiting = true;
            } else {
                ready.extend(rest);
            }
        }
        if ready.is_empty() {
            return Ok(false);
        }
        if !self.sync.status().online || self.sync.status().pending_batches > 0 {
            p.out.waiting = true;
            return Ok(false);
        }
        // Catch up after sleep/offline time, then compare the exact snapshot
        // again under the SDK's write lock. Never permanently empty Trash.
        self.space.flush().await?;
        self.check()?;
        ready.truncate(64);
        for (b, _) in &ready {
            if !self.root.vacated(&b.path, b.stamp)? {
                return Err(Error::Changed);
            }
        }
        let nodes: Vec<_> = ready.iter().map(|(b, _)| b.id).collect();
        if !self
            .space
            .trash_if_current(&p.cloud.listing, &nodes)
            .await?
        {
            return Err(Error::Changed);
        }
        let moved: Vec<_> = ready.iter().flat_map(|(_, tree)| tree).copied().collect();
        self.db.remove(
            &moved,
            "trashed",
            &ready[0].0.path,
            &format!("{} items", moved.len()),
        )?;
        self.control.missing.take();
        Ok(true)
    }

    async fn downloads_and_edits(&self, p: &mut Pass) -> Result<()> {
        for (path, id) in &p.cloud.paths {
            if self.control.stop.get() {
                return Err(Error::Changed);
            }
            let remote = &p.cloud.items[id];
            if !remote.available || !remote.selected || p.blocked(path) {
                continue;
            }
            let baseline = p.bases.get(id);
            if baseline.is_some_and(|b| b.path != *path) {
                continue;
            }
            let local = p.scan.files.get(path).copied();
            if let Some(local) = local
                && remote.folder() != local.folder
            {
                p.out.warn(path, COLLISION);
                p.skip.insert(path.clone());
                continue;
            }
            if remote.folder() {
                if baseline.is_none() || local.is_none_or(|s| !s.matches(baseline.unwrap().stamp)) {
                    let stamp = match local {
                        Some(s) => s,
                        None => match protected(self.root.mkdir(path))? {
                            Some(stamp) => stamp,
                            None => {
                                p.out.warn(path, PROTECTED);
                                p.skip.insert(path.clone());
                                continue;
                            }
                        },
                    };
                    self.db.record(
                        &Base {
                            id: *id,
                            path: path.clone(),
                            stamp,
                            version: None,
                            hash: None,
                            frontier: None,
                        },
                        "",
                    )?;
                    p.out.more = true;
                }
                p.out.verified += 1;
                continue;
            }
            if let (Some(b), Some(s)) = (baseline, local)
                && s == b.stamp
                && remote.recorded(b)
            {
                // Competing versions stay on this item until someone picks
                // one. There is nothing left to do for the local copy.
                p.out.verified += 1;
                continue;
            }
            self.check()?;
            match self.file_change(remote, baseline, local).await {
                Ok(notice) => {
                    if let Some(name) = notice {
                        p.out.warn(&name, CONFLICT)
                    }
                    p.out.more = true;
                }
                Err(Error::Changed) => return Err(Error::Changed),
                Err(Error::Detached) => return Err(Error::Detached),
                Err(e) => {
                    p.out.warn(path, &e.public());
                    p.skip.insert(path.clone());
                }
            }
            self.control.active.take();
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    /// A text editor owns only the visible body. Reuse the exact CRDT
    /// frontier whose text we published, even when another device edited
    /// the document while this Mac was offline.
    async fn document_change(
        &self,
        remote: &Item,
        base: Option<&Base>,
        local: Option<Stamp>,
    ) -> Result<Option<String>> {
        let path = &remote.path;
        let target = node(&self.space, remote.id).await?;
        let content = documents::read(&target, remote.version.ok_or(Error::Changed)?).await?;
        let visible = content.text();
        let hash: [u8; 32] = blake3::hash(visible.as_bytes()).into();
        let mut conflict = None;
        let mut replace = local;

        if let Some(stamp) = local {
            let same_file = base.is_some_and(|b| b.stamp == stamp);
            let digest = if same_file {
                base.and_then(|b| b.hash)
            } else {
                Some(self.root.digest(path, stamp).await?)
            };
            if digest == Some(hash) {
                // A formatting-only change updates the basis without
                // rewriting the user's file or reporting a transfer.
                self.root.unchanged(path, stamp)?;
                self.db.record(
                    &Base {
                        id: remote.id,
                        path: path.clone(),
                        stamp,
                        version: remote.version,
                        hash: digest,
                        frontier: Some(content.frontier),
                    },
                    "",
                )?;
                return Ok(None);
            }
            if base.is_none_or(|b| b.hash != digest || b.frontier.is_none()) {
                if let Some(original) = base.and_then(|b| b.frontier.as_ref()) {
                    let (text, saved_hash) = self.root.text(path, stamp)?;
                    self.check()?;
                    self.root.unchanged(path, stamp)?;
                    match documents::save(&target, original, &text).await {
                        Ok(frontier) => {
                            // Persist the local branch before publishing any
                            // concurrent web changes on the next pass. A
                            // second save must never replay the first edit.
                            self.db.record(
                                &Base {
                                    id: remote.id,
                                    path: path.clone(),
                                    stamp,
                                    version: None,
                                    hash: Some(saved_hash),
                                    frontier: Some(frontier),
                                },
                                "upload",
                            )?;
                            return Ok(None);
                        }
                        Err(Error::Changed) => {} // The original history expired.
                        Err(error) => return Err(error),
                    }
                }
                // No common ancestor. Preserve the local bytes separately.
                self.check()?;
                let name = self.root.preserve_conflict(path, stamp)?;
                self.db.remove(&[remote.id], "conflict", &name, path)?;
                conflict = Some(name);
                replace = None;
            }
        }
        let tmp = self.root.stage_text(&visible).await?;
        self.check()?;
        let stamp = tmp.publish(path, replace)?;
        self.db.record(
            &Base {
                id: remote.id,
                path: path.clone(),
                stamp,
                version: remote.version,
                hash: Some(hash),
                frontier: Some(content.frontier),
            },
            "download",
        )?;
        Ok(conflict)
    }

    async fn file_change(
        &self,
        remote: &Item,
        base: Option<&Base>,
        local: Option<Stamp>,
    ) -> Result<Option<String>> {
        let path = &remote.path;
        if remote.document() {
            return self.document_change(remote, base, local).await;
        }
        let local_hash = match local {
            Some(s) if base.is_some_and(|b| b.stamp == s) => base.and_then(|b| b.hash),
            Some(s) if base.is_none_or(|b| s.len == b.stamp.len || remote.version != b.version) => {
                Some(self.root.digest(path, s).await?)
            }
            _ => None,
        };
        let changed =
            local.is_some() && base.is_none_or(|b| local_hash.is_none() || local_hash != b.hash);
        if let (Some(b), Some(stamp)) = (base, local)
            && b.version == remote.version
        {
            if !changed {
                self.db.record(&Base { stamp, ..b.clone() }, "")?;
                return Ok(None);
            }
            if !remote.conflict {
                let expected = b.version.ok_or(Error::Changed)?;
                let target = node(&self.space, b.id).await?;
                let (source, hash) = self.root.upload(path, stamp)?;
                let tx = self.sync.transfer();
                self.control.start(path, stamp.len, Some(tx.clone()));
                let opts = options(path, stamp, remote.content_type.clone());
                let v = tx
                    .run(target.write_if_current(expected, source, opts))
                    .await?;
                self.db.record(
                    &Base {
                        stamp,
                        version: Some(v),
                        hash: Some(hash.value()?),
                        ..b.clone()
                    },
                    "upload",
                )?;
                return Ok(None);
            }
        }
        let target = node(&self.space, remote.id).await?;
        // An edit already staged offline is the local baseline, even if it
        // later loses the ordering of two concurrent writes. Keep that head
        // in Finder too, without resolving either version in the protocol.
        let separate_head = if remote.conflict
            && !changed
            && local.is_some()
            && let Some(version) = base.and_then(|b| b.version)
            && Some(version) != remote.version
        {
            target
                .conflicts()
                .await?
                .iter()
                .any(|head| head.id == version)
        } else {
            false
        };
        let (record, stream) = target.read_snapshot().await?;
        if record.version != remote.version {
            return Err(Error::Changed);
        }
        self.control.start(path, remote.size, None);
        let fetch = self
            .root
            .fetch(stream, record.mtime_ms, &self.control.bytes);
        let tmp = tokio::select! {
            biased;
            () = self.control.interrupted() => return Err(Error::Changed),
            tmp = fetch => tmp?,
        };
        let hash = tmp.hash;
        self.check()?;
        let mut conflict = None;
        let stamp = if let Some(s) = local
            && local_hash == Some(hash)
        {
            // Reopening after a crash between durable commits on the two sides.
            self.root.unchanged(path, s)?;
            s
        } else {
            let prior = if let Some(s) = local
                && (changed || separate_head)
            {
                let name = self.root.preserve_conflict(path, s)?;
                self.db.remove(&[remote.id], "conflict", &name, path)?;
                conflict = Some(name);
                None
            } else {
                local
            };
            tmp.publish(path, prior)?
        };
        self.db.record(
            &Base {
                id: remote.id,
                path: path.clone(),
                stamp,
                version: remote.version,
                hash: Some(hash),
                frontier: None,
            },
            "download",
        )?;
        Ok(conflict)
    }

    async fn additions(&self, p: &mut Pass) -> Result<()> {
        let mut names: BTreeSet<_> = p.cloud.paths.keys().map(|s| fold(s)).collect();
        for (path, &stamp) in &p.scan.files {
            if self.control.stop.get() {
                return Err(Error::Changed);
            }
            if p.blocked(path) || p.base_paths.contains_key(path) {
                continue;
            }
            if let Some(existing) = p.cloud.at(path) {
                if !existing.selected {
                    p.out.warn(
                        path,
                        "This item is online only. Keep it offline to merge local changes.",
                    );
                    p.skip.insert(path.clone());
                }
                continue;
            }
            if !names.insert(fold(path)) {
                p.out.warn(path, COLLISION);
                p.skip.insert(path.clone());
                continue;
            }
            let Some(&folder) = p.cloud.folders.get(parent(path)) else {
                continue;
            };
            self.check()?;
            let result = self.add_local(folder, path, stamp).await;
            self.control.active.take();
            match result {
                Ok(base) => {
                    if stamp.folder {
                        p.cloud.folders.insert(path.clone(), base.id);
                    }
                    if folder == ROOT && !p.profile.selection.includes(base.id) {
                        // Pause and deletion preferences can change while
                        // the upload is streaming. Keep those changes.
                        let mut latest = self.db.profile()?.ok_or(Error::Detached)?;
                        latest.selection.include(base.id);
                        self.db.configure(&latest)?;
                        p.profile = latest;
                    }
                    self.db
                        .record(&base, if stamp.folder { "created" } else { "upload" })?;
                    p.out.more = true;
                }
                Err(Error::Changed) => return Err(Error::Changed),
                Err(Error::Detached) => return Err(Error::Detached),
                Err(e) => {
                    p.out.warn(path, &e.public());
                    p.skip.insert(path.clone());
                }
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }
    async fn add_local(&self, folder: NodeId, path: &str, stamp: Stamp) -> Result<Base> {
        let target = node(&self.space, folder).await?;
        self.root.unchanged(path, stamp)?;
        let (id, version, hash) = if stamp.folder {
            (target.create_folder(leaf(path)).await?.id(), None, None)
        } else {
            let (source, hash) = self.root.upload(path, stamp)?;
            let tx = self.sync.transfer();
            self.control.start(path, stamp.len, Some(tx.clone()));
            let (created, version) = tx
                .run(target.create_file_streaming_with_version(
                    leaf(path),
                    source,
                    options(path, stamp, None),
                ))
                .await?;
            (created.id(), Some(version), Some(hash.value()?))
        };
        Ok(Base {
            id,
            path: path.to_owned(),
            stamp,
            version,
            hash,
            frontier: None,
        })
    }
}

mod moves;
use moves::Places;

pub(crate) fn options(path: &str, stamp: Stamp, media: Option<String>) -> PutOptions {
    let media_type = media.or_else(|| {
        let t = match leaf(path).rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "txt" => "text/plain",
            "md" => "text/markdown",
            "csv" => "text/csv",
            "json" => "application/json",
            "pdf" => "application/pdf",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "heic" => "image/heic",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "avif" => "image/avif",
            "svg" => "image/svg+xml",
            "m4a" => "audio/mp4",
            "mp3" => "audio/mpeg",
            "flac" => "audio/flac",
            "wav" => "audio/wav",
            "mp4" | "m4v" => "video/mp4",
            "mov" => "video/quicktime",
            "webm" => "video/webm",
            "zip" => "application/zip",
            "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "odt" => "application/vnd.oasis.opendocument.text",
            "ods" => "application/vnd.oasis.opendocument.spreadsheet",
            "odp" => "application/vnd.oasis.opendocument.presentation",
            _ => return None,
        };
        Some(t.to_owned())
    });
    PutOptions {
        media_type,
        mtime_ms: Some(stamp.modified_ms()),
        ..Default::default()
    }
}

#[cfg(test)]
pub(crate) mod tests;
