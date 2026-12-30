//! Three-way reconciliation against the most recent durable publication
//! receipt. Input snapshots cover the whole tree before any inferred
//! deletion. Deletions from the projection come last, after new paths are
//! readable. A path which cannot be handled is set aside with everything
//! inside it, and no conclusion is drawn from it. The rest continues.
mod renames;

use super::*;
use fsync_client::{
    Directory, Node, NodeId, NodeInfo, NodeKind, PutOptions, Space as Replica, VersionId,
};
use fsync_proto::ErrorCode;
use receipts::{History, Receipt, Writing};
use std::collections::BTreeSet;
use tree::{Blocked, Checked, Digest, Failure, Listing, Revision, Snapshot, Staged, Tree};
use work::Lease;

struct View {
    root: NodeId,
    listing: Directory,
    /// The verified revision `live` was built from.
    seq: u64,
    live: BTreeMap<String, NodeInfo>,
    /// Items whose name cannot exist on the volume, or isn't unique.
    problems: Blocked,
    /// Live items without an external path, including all contents of a
    /// problem folder. An earlier copy on the volume must stay there.
    unplaced: BTreeSet<NodeId>,
    /// Names held by a document or a mounted space, which are not files.
    reserved: BTreeSet<String>,
    /// Folders that directly contain such an item, whatever its name.
    /// They can look empty on the volume while Drive still needs them.
    holders: BTreeSet<String>,
}

impl View {
    async fn load(space: &Replica, lease: &Lease) -> Checked<Self> {
        let root = space.node("/").await?.ok_or(Failure::Identity)?.id();
        let mut view = Self {
            root,
            listing: space.directory().await?,
            seq: space.verified_info()?.seq,
            live: BTreeMap::new(),
            problems: Blocked::default(),
            unplaced: BTreeSet::new(),
            reserved: BTreeSet::new(),
            holders: BTreeSet::new(),
        };
        let mut folders = vec![(root, Some(String::new()))];
        let mut seen = BTreeSet::from([root]);
        while let Some((parent, prefix)) = folders.pop() {
            let mut after = None::<(String, NodeId)>;
            loop {
                let rows = view
                    .listing
                    .children(parent, after.as_ref().map(|(n, id)| (n.as_str(), *id)), 256)
                    .await?;
                #[cfg(feature = "testing")]
                lease
                    .st
                    .pools
                    .view_rows
                    .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
                let done = rows.len() < 256;
                for row in rows {
                    after = Some((row.name.clone(), row.id));
                    if !seen.insert(row.id) {
                        return Err(Failure::Incomplete);
                    }
                    if row.kind == NodeKind::Mount && lease.import.is_some() {
                        // A previous release could split a folder out of an
                        // imported space. Its absence is not a NAS deletion.
                        return Err(Failure::ImportedMount);
                    }
                    if let Some(folder) = view.place(prefix.as_deref(), row) {
                        folders.push(folder);
                    }
                }
                if done {
                    break;
                }
            }
        }
        let (problems, unplaced) = (&view.problems, &mut view.unplaced);
        view.live.retain(|path, row| {
            let usable = !problems.covers(path);
            if !usable {
                unplaced.insert(row.id);
            }
            usable
        });
        Ok(view)
    }

    /// Returns a folder to descend into, even if it has no usable path.
    fn place(&mut self, prefix: Option<&str>, row: NodeInfo) -> Option<(NodeId, Option<String>)> {
        let path = prefix.map(|p| tree::child(p, &row.name).map_err(|_| tree::label(p, &row.name)));
        // Never traverse mounts with a parent's credentials.
        // Collaborative data stays in its own Sync records.
        if matches!(row.kind, NodeKind::Mount | NodeKind::Document) {
            self.holders.extend(prefix.map(str::to_owned));
            if let Some(Ok(path)) = path {
                self.reserved.insert(path);
            }
            return None;
        }
        let folder = row.kind == NodeKind::Folder;
        let id = row.id;
        let path = match path {
            Some(Ok(path)) if self.live.contains_key(&path) => {
                self.problems.insert(path, Some(Failure::Collision));
                None
            }
            Some(Ok(path)) if folder || row.kind == NodeKind::File && row.version.is_some() => {
                self.live.insert(path.clone(), row);
                Some(path)
            }
            Some(Ok(path)) => {
                self.problems.insert(path, Some(Failure::Unsupported));
                None
            }
            Some(Err(label)) => {
                self.problems.insert(label, Some(Failure::Name));
                None
            }
            None => None,
        };
        if path.is_none() {
            self.unplaced.insert(id);
        }
        folder.then_some((id, path))
    }

    /// The name is in use by something other than a file or folder.
    fn taken(&self, path: &str) -> bool {
        tree::ancestors(path).any(|p| self.reserved.contains(p))
    }

    /// Rename a whole subtree in memory. Declines if that could change
    /// which of its names are usable, so the caller has to load it again.
    fn relocate(&mut self, old: &str, new: &str) -> bool {
        let inside = format!("{old}/");
        if self.problems.below(old)
            || self.holders.contains(old)
            || self
                .holders
                .range(inside.clone()..)
                .next()
                .is_some_and(|p| p.starts_with(&inside))
        {
            return false;
        }
        let moved: Vec<_> = self
            .live
            .range(inside.clone()..)
            .take_while(|(p, _)| p.starts_with(&inside))
            .map(|(p, _)| (p.clone(), format!("{new}/{}", &p[inside.len()..])))
            .collect();
        if moved.iter().any(|(_, to)| tree::parts(to).is_err()) {
            return false;
        }
        self.live.remove(old);
        for (from, to) in moved {
            if let Some(row) = self.live.remove(&from) {
                self.live.insert(to, row);
            }
        }
        true
    }
}

impl Receipt {
    fn matches(&self, item: &NodeInfo) -> bool {
        self.node == item.id
            && self.version == item.version
            && self.external.folder == (item.kind == NodeKind::Folder)
    }
}

async fn node(space: &Replica, id: NodeId) -> Checked<Node> {
    space.node_by_id(id).await?.ok_or(Failure::Changed)
}

async fn read(tree: &Tree, space: &Replica, item: &NodeInfo) -> Checked<Staged> {
    let (actual, stream) = node(space, item.id).await?.read_snapshot().await?;
    if actual.version != item.version || item.version.is_none() {
        return Err(Failure::Changed);
    }
    Staged::download(tree.scratch(), stream).await
}

/// The SDK declined before queueing anything. A document or a concurrent
/// edit can own the destination without appearing in the external view.
fn refused(e: fsync_client::Error) -> Failure {
    match e {
        fsync_client::Error::InvalidArgument(_) => Failure::Collision,
        fsync_client::Error::NotFound => Failure::Changed,
        e => e.into(),
    }
}

fn unreadable(e: Failure) -> Failure {
    match e {
        Failure::Replica => Failure::Content,
        e => e,
    }
}

/// A single bad object must not look like a broken replica.
async fn content(tree: &Tree, space: &Replica, item: &NodeInfo) -> Checked<Staged> {
    read(tree, space, item).await.map_err(unreadable)
}

/// Where a path is after the nearest folder above it moved.
fn carried(moved: &BTreeMap<String, String>, path: &str) -> String {
    tree::ancestors(path)
        .skip(1)
        .find_map(|p| Some(format!("{}{}", moved.get(p)?, &path[p.len()..])))
        .unwrap_or_else(|| path.to_owned())
}

// Preserve the file type for editors. Include the original name in the
// tag, since two long names can shorten to the same stem and even have
// identical contents. A retry must find the same copy.
fn conflict_name(path: &str, digest: &Digest) -> Checked<String> {
    let (_, name) = tree::parts(path)?;
    let mut hash = blake3::Hasher::new_derive_key("sync external conflict name 1");
    hash.update(digest);
    hash.update(name.as_bytes());
    let tag = hex::encode(&hash.finalize().as_bytes()[..8]);
    let note = format!(" (external copy {tag})");
    let (stem, ext) = name
        .rfind('.')
        .filter(|&at| at != 0 && (2..=32).contains(&(name.len() - at)))
        .map_or((name, ""), |at| name.split_at(at));
    let room = (4096 - (path.len() - name.len())).min(255);
    let mut cut = room.saturating_sub(note.len() + ext.len()).min(stem.len());
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    if cut == 0 {
        return Err(Failure::Name);
    }
    Ok(format!("{}{note}{ext}", &stem[..cut]))
}

// A transfer can need multiple reservations once it reaches the
// smallest upload window. Small files can use the ordinary inline path.
pub(super) const CHECK_QUOTA_FROM: u64 = 1 << 20;

struct Pass<'a> {
    lease: &'a Lease,
    tree: Tree,
    space: Replica,
    disk: Snapshot,
    unsettled: BTreeSet<String>,
    unnamed: BTreeSet<String>,
    previous: History,
    view: View,
    blocked: Blocked,
    /// A refusal can rule out other new files in this scan. Edits may
    /// reuse chunks, so only the SDK can tell how much they need.
    room: Option<u64>,
    /// Smallest new file refused after accounting for the stored bytes.
    refused_from: Option<u64>,
    /// Another pass can make progress without any new outside change.
    recheck: bool,
}

impl Pass<'_> {
    fn covers(&self, path: &str) -> bool {
        self.blocked.covers(path) || self.view.problems.covers(path)
    }

    fn below(&self, path: &str) -> bool {
        self.blocked.below(path) || self.view.problems.below(path)
    }

    /// Set one item aside if the tree itself is still sound. Otherwise
    /// the failure says nothing about the item, so stop the pass.
    async fn isolate(&mut self, path: &str, why: Failure) -> Checked<()> {
        if !why.local() {
            return Err(why);
        }
        self.tree.check().await?;
        self.recheck |= !why.settled();
        self.blocked.insert(path, Some(why));
        Ok(())
    }

    /// Whether a name missing from the listing could still exist, or have
    /// been renamed to something which the listing cannot express.
    fn uncertain(&self, path: &str) -> bool {
        self.covers(path)
            || tree::ancestors(path)
                .take_while(|p| !self.disk.contains_key(*p))
                .any(|p| {
                    let parent = p.rsplit_once('/').map_or("", |(parent, _)| parent);
                    self.unsettled.contains(parent)
                        || self
                            .previous
                            .get(p)
                            .is_some_and(|r| self.unnamed.contains(&r.external.identity))
                })
    }

    async fn remember(
        &mut self,
        path: &str,
        node: NodeId,
        version: Option<VersionId>,
        external: Revision,
        digest: Digest,
    ) -> Checked<()> {
        let receipt = Receipt {
            path: path.into(),
            node,
            version,
            external,
            digest,
            missing: false,
        };
        if self.previous.get(path) != Some(&receipt) {
            self.lease.record(receipt.clone()).await?;
            self.previous.insert(path.to_owned(), receipt);
        }
        Ok(())
    }

    async fn set_missing(&mut self, path: &str, missing: bool) -> Checked<()> {
        if let Some(old) = self.previous.get(path)
            && old.missing != missing
        {
            let marked = Receipt {
                missing,
                ..old.clone()
            };
            self.lease.record(marked.clone()).await?;
            self.previous.insert(path.to_owned(), marked);
        }
        Ok(())
    }

    async fn flush(&mut self) -> Checked<()> {
        // Another device can hold the short write lease of the space, for
        // example while it saves a checkpoint. The queued write stays
        // valid, so a long import only has to wait for its turn.
        let mut turns = 6;
        let mut refused = false;
        while let Err(e) = self.space.flush().await {
            let fsync_client::Error::Server {
                code: ErrorCode::LeaseHeld | ErrorCode::RateLimited,
                problem,
            } = &e
            else {
                if self.withdraw().await? {
                    refused = true;
                    continue;
                }
                return Err(e.into());
            };
            if turns == 0 {
                return Err(e.into());
            }
            turns -= 1;
            let seconds = problem.retry_after.unwrap_or(1).clamp(1, 5);
            tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
            self.lease.fence().await?;
        }
        if !self.space.pending().await?.is_empty() {
            return Err(Failure::Replica);
        }
        if refused {
            return Err(Failure::Quota);
        }
        Ok(())
    }

    /// Cancel the write that the quota refused. It would hold up every later
    /// change. The volume and the receipts still describe it, so another
    /// pass finds it again. Writes behind it stay queued.
    async fn withdraw(&self) -> Checked<bool> {
        let queued = self.space.pending().await?;
        let Some(write) = queued.iter().find(|w| w.blocked.is_some()) else {
            return Ok(false);
        };
        if write.blocked != Some(ErrorCode::QuotaExceeded) {
            return Ok(false);
        }
        self.space.cancel_pending(write.intent).await?;
        Ok(true)
    }

    /// Wait for the queued operation, then bring the view up to date with
    /// it. The full tree is loaded only if someone else committed as well.
    /// Returns whether the view was extended in place.
    async fn committed(&mut self, changed: &[(&str, NodeId)]) -> Checked<bool> {
        if let Err(e) = self.flush().await {
            // The rest of the pass still needs the current tree.
            if e == Failure::Quota && self.space.verified_info()?.seq != self.view.seq {
                self.view = View::load(&self.space, self.lease).await?;
            }
            return Err(e);
        }
        let seq = self.space.verified_info()?.seq;
        if seq == self.view.seq + 1
            && let Some(rows) = self.reread(changed).await?
        {
            self.view.live.extend(rows);
            self.view.listing = self.space.directory().await?;
            self.view.seq = seq;
            return Ok(true);
        }
        self.view = View::load(&self.space, self.lease).await?;
        Ok(false)
    }

    async fn reread(&self, changed: &[(&str, NodeId)]) -> Checked<Option<Vec<(String, NodeInfo)>>> {
        let listing = self.space.directory().await?;
        let mut rows = Vec::with_capacity(changed.len());
        for (path, id) in changed {
            let row = match listing.entry(*id).await {
                Ok(row) => row,
                Err(fsync_client::Error::NotFound) => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            if row.deleted || row.moved_out || row.name != tree::parts(path)?.1 {
                return Ok(None);
            }
            rows.push(((*path).to_owned(), row));
        }
        Ok(Some(rows))
    }

    /// Match only unambiguous moves. Several keys with identical contents
    /// are ordinary independent files. They are never folded into one ID.
    async fn moves(&mut self) -> Checked<()> {
        // Folders come before their contents, which move along with them.
        let moves = renames::matching(&self.previous, &self.disk);
        let mut moved = BTreeMap::new();
        for (new, old) in moves {
            let now = carried(&moved, &old);
            if self.covers(&old) || self.covers(&now) || self.covers(&new) {
                continue;
            }
            match self.follow(&new, &old, &now).await {
                Ok(true) => {
                    moved.insert(old, new);
                }
                Ok(false) => {}
                Err(e) => {
                    // Importing one half would lose the item's history.
                    self.isolate(&new, e).await?;
                    self.blocked.insert(old, None);
                    self.blocked.insert(now, None);
                }
            }
        }
        self.carry(&moved).await
    }

    /// Items deleted or replaced inside a moved folder are not matched as
    /// moves. Keep their baselines, or a deleted file would come back.
    async fn carry(&mut self, moved: &BTreeMap<String, String>) -> Checked<()> {
        let mut carry = vec![];
        for (path, prior) in &self.previous {
            let now = carried(moved, path);
            if now != *path
                && !self.disk.contains_key(path)
                && !self.previous.contains_key(&now)
                && self.view.live.get(&now).is_some_and(|r| r.id == prior.node)
            {
                carry.push((path.clone(), now, prior.clone()));
            }
        }
        for (old, now, prior) in carry {
            self.remember(
                &now,
                prior.node,
                prior.version,
                prior.external,
                prior.digest,
            )
            .await?;
            self.lease.forget(&old).await?;
            self.previous.remove(&old);
        }
        Ok(())
    }

    /// `now` is where the item is in Sync, once folders above it moved.
    async fn follow(&mut self, new: &str, old: &str, now: &str) -> Checked<bool> {
        let prior = self.previous[old].clone();
        let ext = self.disk[new].clone();
        self.tree.confirm_renamed(old, new).await?;
        if self.view.live.get(now).is_some_and(|r| r.id == prior.node)
            && !self.view.live.contains_key(new)
        {
            if self.view.taken(new) {
                return Err(Failure::Collision);
            }
            let (parent, name) = tree::parts(new)?;
            // The destination can be a new folder as well.
            let parent = self.ensure_parent(parent).await?.id();
            self.lease.fence().await?;
            if !node(&self.space, prior.node)
                .await?
                .relocate_if_current(parent, name, &self.view.listing)
                .await
                .map_err(refused)?
            {
                return Err(Failure::Changed);
            }
            if self.committed(&[(new, prior.node)]).await? && !self.view.relocate(now, new) {
                self.view = View::load(&self.space, self.lease).await?;
            }
        }
        if self.view.live.get(new).is_some_and(|r| r.id == prior.node) {
            // Keep the old content token. A move and edit made between
            // two scans must generate both operations.
            self.remember(
                new,
                prior.node,
                prior.version,
                if ext.folder { ext } else { prior.external },
                prior.digest,
            )
            .await?;
            self.lease.forget(old).await?;
            self.previous.remove(old);
            return Ok(true);
        }
        Ok(false)
    }

    async fn ensure_parent(&mut self, path: &str) -> Checked<Node> {
        let mut id = self.view.root;
        let mut prefix = String::new();
        for part in path.split('/').filter(|s| !s.is_empty()) {
            prefix = tree::child(&prefix, part)?;
            if let Some(row) = self.view.live.get(&prefix) {
                if row.kind != NodeKind::Folder {
                    return Err(Failure::Collision);
                }
                id = row.id;
            } else {
                if self.view.taken(&prefix) {
                    return Err(Failure::Collision);
                }
                let ext = self
                    .disk
                    .get(&prefix)
                    .filter(|e| e.folder)
                    .ok_or(Failure::Changed)?
                    .clone();
                self.lease.fence().await?;
                id = node(&self.space, id)
                    .await?
                    .create_folder(part)
                    .await
                    .map_err(refused)?
                    .id();
                self.committed(&[(&prefix, id)]).await?;
                self.remember(&prefix, id, None, ext, [0; 32]).await?;
            }
        }
        node(&self.space, id).await
    }

    /// A creation that collided with a different creation has no common
    /// version. Save it separately under a repeatable name before publishing
    /// the Sync item over the shared name.
    async fn conflict_copy(&mut self, path: &str, bytes: &Staged) -> Checked<()> {
        let (parent, _) = tree::parts(path)?;
        let name = conflict_name(path, &bytes.digest)?;
        let dest = tree::child(parent, &name)?;
        if let Some(other) = self.view.live.get(&dest) {
            if other.kind != NodeKind::File
                || content(&self.tree, &self.space, other).await?.digest != bytes.digest
            {
                return Err(Failure::Collision);
            }
        } else {
            self.lease.fence().await?;
            let copy = self
                .ensure_parent(parent)
                .await?
                .create_file_streaming(&name, bytes.source().await?, Default::default())
                .await
                .map_err(refused)?;
            self.committed(&[(&dest, copy.id())]).await?;
        }
        Ok(())
    }

    // Once a write or preflight tells us how much space is left, use
    // that answer for small files too. A nearly full share can have
    // thousands of photos waiting for the same space.
    fn too_large(&self, bytes: u64) -> bool {
        self.room.is_some_and(|room| room == 0 || bytes > room)
            || self.refused_from.is_some_and(|limit| bytes >= limit)
    }

    async fn fits(&mut self, bytes: u64) -> Checked<bool> {
        if self.too_large(bytes) {
            return Ok(false);
        }
        if bytes < CHECK_QUOTA_FROM {
            return Ok(true);
        }
        let room = self.lease.import_room().await?;
        if bytes > room {
            self.room = Some(room);
            return Ok(false);
        }
        Ok(true)
    }

    /// Coalesce only genuinely new siblings. Replacements, moves and
    /// conflicts need their individual base revisions. Keep open files
    /// and SDK staging bounded even for a directory of very large files.
    fn siblings(&self, paths: &[String]) -> Checked<usize> {
        let parent = tree::parts(&paths[0])?.0;
        let mut remaining = 8 * 1024 * 1024;
        let mut count = 0;
        for path in paths.iter().take(64) {
            let ext = &self.disk[path];
            if ext.folder
                || ext.size > remaining
                || self.too_large(ext.size)
                || self.covers(path)
                || self.view.taken(path)
                || self.previous.contains_key(path)
                || self.view.live.contains_key(path)
                || tree::parts(path)?.0 != parent
            {
                break;
            }
            remaining -= ext.size;
            count += 1;
        }
        Ok(count)
    }

    async fn import_siblings(&mut self, paths: &[String]) -> Checked<()> {
        let total = paths.iter().map(|p| self.disk[p].size).sum();
        if total >= CHECK_QUOTA_FROM {
            if !self.fits(total).await? {
                for path in paths {
                    self.import_or_isolate(path).await?;
                }
                return Ok(());
            }
        } else {
            self.lease.fence().await?;
        }
        let folder = tree::parts(&paths[0])?.0;
        let parent = match self.ensure_parent(folder).await {
            Ok(parent) => parent,
            Err(e) if folder.is_empty() => return Err(e),
            Err(e) => return self.isolate(folder, e).await,
        };
        let mut files = Vec::with_capacity(paths.len());
        let mut snapshots = Vec::with_capacity(paths.len());
        for path in paths {
            let ext = self.disk[path].clone();
            let bytes = match self.tree.read(path, &ext).await {
                Ok(bytes) => bytes,
                Err(e) => {
                    self.isolate(path, e).await?;
                    continue;
                }
            };
            files.push((
                tree::parts(path)?.1.to_owned(),
                bytes.source().await?,
                PutOptions::default(),
            ));
            snapshots.push((path, ext, bytes.digest));
        }
        if files.is_empty() {
            return Ok(());
        }
        self.lease.fence().await?;
        let nodes = match parent.create_files_with_versions(files).await {
            Ok(nodes) => nodes,
            Err(e) => {
                let why = refused(e);
                if !why.local() {
                    return Err(why);
                }
                // One name was refused, so nothing was queued. Find it.
                for (path, ..) in snapshots {
                    self.import_or_isolate(path).await?;
                }
                return Ok(());
            }
        };
        let receipts: Vec<_> = nodes
            .into_iter()
            .zip(snapshots)
            .map(|((node, version), (path, external, digest))| Receipt {
                path: path.clone(),
                node: node.id(),
                version: Some(version),
                external,
                digest,
                missing: false,
            })
            .collect();
        let changed: Vec<_> = receipts.iter().map(|r| (r.path.as_str(), r.node)).collect();
        match self.committed(&changed).await {
            Ok(_) => {}
            Err(Failure::Quota) => {
                // Nothing of the group was saved. Some may fit by themselves.
                for receipt in receipts {
                    self.import_or_isolate(&receipt.path).await?;
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        self.lease.record_group(&receipts).await?;
        for receipt in receipts {
            self.previous.insert(receipt.path.clone(), receipt);
        }
        Ok(())
    }

    async fn import(&mut self) -> Checked<()> {
        let paths = self.disk.keys().cloned().collect::<Vec<_>>();
        let mut rest = paths.as_slice();
        while let Some((path, tail)) = rest.split_first() {
            if self.covers(path) {
                rest = tail;
                continue;
            }
            let count = self.siblings(rest)?;
            if count > 1 {
                self.import_siblings(&rest[..count]).await?;
                rest = &rest[count..];
                continue;
            }
            rest = tail;
            self.import_or_isolate(path).await?;
        }
        Ok(())
    }

    async fn import_or_isolate(&mut self, path: &str) -> Checked<()> {
        match self.import_item(path).await {
            Ok(()) => Ok(()),
            Err(e) => {
                if e == Failure::Quota && self.room != Some(0) {
                    self.room = Some(self.lease.import_room().await?);
                    let ext = &self.disk[path];
                    // A new file can fit before padding and its manifest,
                    // yet fail the actual charge. Don't read the next
                    // thousand files of that size to find out again.
                    // Only an individual new file can set this limit:
                    // edits may reuse chunks and a group may fit in part.
                    if !ext.folder && !self.previous.contains_key(path) && !self.view.taken(path) {
                        self.refused_from = Some(ext.size);
                    }
                }
                self.isolate(path, e).await
            }
        }
    }

    async fn import_item(&mut self, path: &str) -> Checked<()> {
        let ext = self.disk[path].clone();
        let prior = self.previous.get(path).cloned();
        // It exists, even if its new content can't be imported now. A later
        // deletion needs two scans of its own.
        self.set_missing(path, false).await?;
        if prior.as_ref().is_some_and(|old| old.external == ext) {
            return Ok(());
        }
        let remote = self.view.live.get(path).cloned();
        if remote
            .as_ref()
            .is_some_and(|r| (r.kind == NodeKind::Folder) != ext.folder)
            || remote.is_none() && self.view.taken(path)
        {
            return Err(Failure::Collision);
        }
        if ext.folder
            && let Some(folder) = &remote
        {
            return self.remember(path, folder.id, None, ext, [0; 32]).await;
        }
        if ext.folder {
            self.ensure_parent(path).await?;
            return Ok(());
        }
        // For a new file, avoid even copying it to scratch if it is
        // too large. An existing file may simply have a new timestamp,
        // or we may have committed it and lost the reply. Check those
        // digests first, even when no bytes remain in the quota.
        if prior.is_none() && remote.is_none() && !self.fits(ext.size).await? {
            self.blocked.insert(path, Some(Failure::Quota));
            self.recheck = true;
            return Ok(());
        }
        let bytes = self.tree.read(path, &ext).await?;
        if let Some(old) = &prior
            && old.digest == bytes.digest
        {
            return self
                .remember(path, old.node, old.version, ext, old.digest)
                .await;
        }
        self.lease.fence().await?;
        let (node_id, version) = if let Some(item) = remote {
            let source = node(&self.space, item.id).await?;
            // Covers a crash after the HTTP commit but before its receipt
            // and a new baseline after recovery from a paired backup.
            if content(&self.tree, &self.space, &item).await?.digest == bytes.digest {
                return self
                    .remember(path, item.id, item.version, ext, bytes.digest)
                    .await;
            }
            if item.conflict {
                for head in source.conflicts().await? {
                    if Some(head.author) == self.lease.writer
                        && head.is_head
                        && Staged::download(
                            self.tree.scratch(),
                            source.at(head.id).await?.read(None),
                        )
                        .await
                        .map_err(unreadable)?
                        .digest
                            == bytes.digest
                    {
                        return self
                            .remember(path, item.id, Some(head.id), ext, bytes.digest)
                            .await;
                    }
                }
            }
            if let Some(old) = &prior
                && old.node == item.id
                && let Some(base) = old.version
                && source.at(base).await.is_ok()
            {
                let opts = PutOptions {
                    media_type: item.media_type,
                    ..Default::default()
                };
                (
                    item.id,
                    Some(
                        source
                            .write_from_version(base, bytes.source().await?, opts)
                            .await?,
                    ),
                )
            } else {
                self.conflict_copy(path, &bytes).await?;
                // This copy is durable. A deliberately different baseline
                // ensures the current winner will be projected below.
                return self.remember(path, item.id, None, ext, bytes.digest).await;
            }
        } else {
            let (parent, name) = tree::parts(path)?;
            let folder = self.ensure_parent(parent).await?;
            let (created, v) = folder
                .create_file_streaming_with_version(name, bytes.source().await?, Default::default())
                .await
                .map_err(refused)?;
            (created.id(), Some(v))
        };
        self.committed(&[(path, node_id)]).await?;
        self.remember(path, node_id, version, ext, bytes.digest)
            .await
    }

    /// A new file can hide a whole Drive folder. Moving the folder to
    /// Trash is safe only when we last published every item still in it.
    fn unchanged_subtree(&self, path: &str) -> bool {
        let unchanged = |p: &str, row: &NodeInfo| {
            !row.conflict
                && !self.view.holders.contains(p)
                && self.previous.get(p).is_some_and(|old| {
                    old.matches(row) && !self.unnamed.contains(&old.external.identity)
                })
        };
        let prefix = format!("{path}/");
        unchanged(path, &self.view.live[path])
            && self
                .view
                .live
                .range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .all(|(p, row)| unchanged(p, row))
    }

    /// A different kind of item at the same external path means the old
    /// item disappeared. Confirm this just like an ordinary deletion, then
    /// let import create the new item with its own identity.
    async fn replacements(&mut self, mut markers: BTreeMap<String, String>) -> Checked<()> {
        let paths: Vec<_> = self
            .previous
            .iter()
            .filter_map(|(path, old)| {
                let ext = self.disk.get(path)?;
                let row = self.view.live.get(path)?;
                (ext.folder != old.external.folder && row.id == old.node)
                    .then(|| (path.clone(), old.missing, old.node))
            })
            .collect();
        let mut selected = vec![];
        for (path, seen, id) in paths {
            let marker = markers.remove(&path);
            if seen && marker.is_some() {
                self.lease.fence().await?;
            }
            let uncertain = self.covers(&path)
                || self.below(&path)
                || self.unsettled.contains("")
                || tree::ancestors(&path).any(|p| self.unsettled.contains(p));
            if uncertain || !self.unchanged_subtree(&path) {
                self.set_missing(&path, false).await?;
                self.blocked
                    .insert(path, (!uncertain).then_some(Failure::Collision));
            } else if let Err(e) = self
                .tree
                .confirm_replacement(&path, &self.disk[&path], marker.as_deref(), seen)
                .await
            {
                self.isolate(&path, e).await?;
                self.set_missing(&path, false).await?;
            } else if seen {
                selected.push((path, id));
            } else {
                self.set_missing(&path, true).await?;
                self.recheck = true;
                self.blocked.insert(path, None);
            }
        }
        // A folder renamed or removed in Drive no longer needs a marker.
        // In this case there is no folder to move to Trash. Still confirm
        // the file and both prefixes before removing anything.
        for (path, tag) in markers {
            if self.covers(&path)
                || self.below(&path)
                || self
                    .view
                    .live
                    .get(&path)
                    .is_some_and(|r| r.kind == NodeKind::Folder)
            {
                self.blocked.insert(path, Some(Failure::Collision));
                continue;
            }
            self.lease.fence().await?;
            if let Err(e) = self
                .tree
                .confirm_replacement(&path, &self.disk[&path], Some(&tag), true)
                .await
            {
                self.isolate(&path, e).await?;
            }
        }
        self.trash(selected).await
    }

    /// Drop only entries whose agreed versions are still current. A child
    /// created or edited in Sync keeps its containing directory alive, and
    /// so does a document or shared folder, which the volume never shows.
    /// Newly missing items wait for the next scan without holding up others.
    async fn deletions(&mut self) -> Checked<()> {
        let absent: Vec<_> = self
            .previous
            .iter()
            .filter(|(path, old)| {
                !self.disk.contains_key(*path)
                    && self
                        .view
                        .live
                        .get(*path)
                        .is_some_and(|r| old.matches(r) && !r.conflict)
            })
            .map(|(path, old)| (path.clone(), old.missing))
            .collect();
        let mut candidates = BTreeSet::new();
        let mut waiting = vec![];
        for (path, seen) in absent {
            if self.uncertain(&path) {
                self.blocked.insert(path.as_str(), None);
                self.recheck |= !self.unsettled.is_empty();
                // Only two conclusive scans in a row confirm a deletion.
                self.set_missing(&path, false).await?;
            } else if let Err(e) = self.tree.confirm_missing(&path).await {
                self.isolate(&path, e).await?;
                self.set_missing(&path, false).await?;
            } else if seen {
                candidates.insert(path);
            } else {
                self.set_missing(&path, true).await?;
                waiting.push(path);
            }
        }
        self.recheck |= !waiting.is_empty();
        for path in waiting {
            self.blocked.insert(path, None);
        }
        // Keep each folder which still has something in it. If those
        // contents are uncertain, don't create the folder again either.
        for path in self.view.live.keys() {
            if candidates.contains(path) {
                continue;
            }
            let pinned = self.blocked.covers(path);
            for folder in tree::ancestors(path).skip(1) {
                if candidates.remove(folder) && pinned {
                    self.blocked.insert(folder, None);
                }
            }
        }
        let held: Vec<_> = candidates
            .iter()
            .filter(|path| self.below(path))
            .cloned()
            .collect();
        for path in held {
            candidates.remove(&path);
            self.blocked.insert(path, None);
        }
        // The export creates these again. Anything else in them that is
        // missing was still deleted.
        for holder in &self.view.holders {
            for folder in tree::ancestors(holder) {
                candidates.remove(folder);
            }
        }
        let mut selected = vec![];
        for path in &candidates {
            let (parent, _) = tree::parts(path)?;
            if !candidates.contains(parent) {
                match self.tree.confirm_missing(path).await {
                    Ok(()) => selected.push((path.clone(), self.previous[path].node)),
                    Err(e) => self.isolate(path, e).await?,
                }
            }
        }
        self.trash(selected).await
    }

    async fn trash(&mut self, selected: Vec<(String, NodeId)>) -> Checked<()> {
        if !selected.is_empty() {
            self.lease.fence().await?;
            let nodes: Vec<_> = selected.iter().map(|(_, id)| *id).collect();
            if !self
                .space
                .trash_if_current(&self.view.listing, &nodes)
                .await?
            {
                return Err(Failure::Changed);
            }
            match self.flush().await {
                // Never recreate what someone deleted outside.
                Err(Failure::Quota) => {
                    for (path, _) in selected {
                        self.isolate(&path, Failure::Quota).await?;
                    }
                }
                result => result?,
            }
            self.view = View::load(&self.space, self.lease).await?;
        }
        Ok(())
    }

    /// An external write can succeed even if the server never sees its
    /// reply. Establish what landed before resolving names or importing
    /// changes, independently of the current Drive version and path.
    async fn recover_exports(&mut self, interrupted: Vec<Writing>) -> Checked<()> {
        let moved = renames::moved_exports(&interrupted, &self.previous, &self.disk);
        for intent in interrupted {
            let old = &intent.path;
            let path = moved.get(old).unwrap_or(old);
            if self.uncertain(path) || self.uncertain(old) {
                self.blocked.insert(path, None);
                self.blocked.insert(old, None);
                self.recheck = true;
                continue;
            }
            let external = self.find_export(&intent, path).await;
            match external {
                Ok(Some(external)) => {
                    // Establish the original path first. Ordinary rename
                    // handling moves it, even if we stop again in between.
                    let receipt = intent.receipt(external);
                    self.lease
                        .finish_exports(std::slice::from_ref(&receipt))
                        .await?;
                    self.previous.insert(intent.path, receipt);
                }
                Ok(None) => self.lease.abandon_export(old).await?,
                Err(e) => {
                    self.isolate(path, e).await?;
                    self.blocked.insert(old, None);
                    self.recheck = true;
                }
            }
        }
        Ok(())
    }

    async fn find_export(&self, intent: &Writing, path: &str) -> Checked<Option<Revision>> {
        let Some(ext) = self.disk.get(path) else {
            self.tree.confirm_missing(path).await?;
            return Ok(None);
        };
        // A refusal or crash before the atomic switch. If the intended
        // digest was already there, the version alone may have changed.
        if ext.folder
            || self
                .previous
                .get(path)
                .is_some_and(|r| &r.external == ext && r.digest != intent.digest)
        {
            return Ok(None);
        }
        if path != intent.path {
            self.tree.confirm_renamed(&intent.path, path).await?;
        }
        let bytes = self.tree.read(path, ext).await?;
        Ok((bytes.digest == intent.digest).then(|| ext.clone()))
    }

    async fn export_file(&self, path: &str) -> Checked<Receipt> {
        let item = &self.view.live[path];
        let expected = self
            .disk
            .get(path)
            .map(|v| {
                let r = self
                    .previous
                    .get(path)
                    .filter(|r| &r.external == v)
                    .ok_or(Failure::Changed)?;
                Ok::<_, Failure>((v, r.digest))
            })
            .transpose()?;
        #[cfg(target_os = "linux")]
        if expected.is_none()
            && let Tree::Disk(files) = &self.tree
        {
            files.check_file(path)?;
        }
        #[cfg(feature = "testing")]
        self.lease
            .st
            .pools
            .export_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = content(&self.tree, &self.space, item).await?;
        let version = item.version.ok_or(Failure::Changed)?;
        let record = |staged| {
            self.lease.begin_export(Writing {
                path: path.into(),
                node: item.id,
                version,
                digest: bytes.digest,
                staged,
            })
        };
        let external = self.tree.export(path, expected, &bytes, record).await?;
        #[cfg(feature = "testing")]
        self.lease.after_write().await?;
        Ok(Receipt {
            path: path.into(),
            node: item.id,
            version: item.version,
            external,
            digest: bytes.digest,
            missing: false,
        })
    }

    async fn export(&mut self) -> Checked<()> {
        let mut ready = vec![];
        let mut later = vec![];
        let mut replacing = BTreeSet::new();
        for (path, item) in &self.view.live {
            if let Some(old) = self.previous.get(path)
                && Some(&old.external) == self.disk.get(path)
            {
                if old.matches(item) && !old.missing {
                    continue;
                }
                if old.node != item.id && old.external.folder != (item.kind == NodeKind::Folder) {
                    replacing.insert(path.clone());
                }
            }
            if !replacing.is_empty() && tree::ancestors(path).any(|p| replacing.contains(p)) {
                later.push(path.clone());
            } else {
                ready.push(path.clone());
            }
        }
        // Finish ordinary moves first. Only a replacement and its own
        // children have to wait for the previous occupant to leave.
        self.export_paths(&ready).await?;
        let (before, after): (Vec<_>, Vec<_>) = self
            .previous
            .keys()
            .rev()
            .filter(|p| !self.view.live.contains_key(*p) || replacing.contains(*p))
            .cloned()
            .partition(|path| {
                !replacing.is_empty() && tree::ancestors(path).any(|p| replacing.contains(p))
            });
        if !before.is_empty() {
            // If a child changed independently, leave its whole folder
            // alone. Otherwise remove children before the folder itself.
            for path in replacing {
                if self.below(&path) {
                    self.blocked.insert(path, None);
                }
            }
            self.retire(before).await?;
            self.export_paths(&later).await?;
        }
        self.retire(after).await
    }

    async fn export_paths(&mut self, mut rest: &[String]) -> Checked<()> {
        while let Some((path, tail)) = rest.split_first() {
            if self.covers(path) {
                rest = tail;
                continue;
            }
            self.lease.fence().await?;
            let item = &self.view.live[path];
            if item.kind == NodeKind::Folder {
                rest = tail;
                let (id, version) = (item.id, item.version);
                let revision = match self.disk.get(path) {
                    Some(ext) if ext.folder => Ok(ext.clone()),
                    Some(_) => Err(Failure::Collision),
                    None => self.tree.mkdir(path).await,
                };
                match revision {
                    Ok(revision) => {
                        self.disk.insert(path.clone(), revision.clone());
                        self.remember(path, id, version, revision, [0; 32]).await?;
                    }
                    Err(e) => self.isolate(path, e).await?,
                }
                continue;
            }
            // Resolve directories in order. Overlap independent reads of
            // small files, with one anonymous stage per in-flight file.
            // Large or unknown sizes are always streamed alone.
            let count = rest
                .iter()
                .take(8)
                .take_while(|p| {
                    let file = &self.view.live[*p];
                    file.kind != NodeKind::Folder
                        && file.size.is_some_and(|n| n <= 1 << 20)
                        && !self.covers(p)
                })
                .count()
                .max(1);
            let (group, next) = rest.split_at(count);
            rest = next;
            let results =
                futures_util::future::join_all(group.iter().map(|p| self.export_file(p))).await;
            // Keep receipts for successful conditional writes even when a
            // sibling changed concurrently. The following scan reconciles
            // any writes that raced a crash before the durable receipt.
            let mut failed = vec![];
            let mut receipts = Vec::with_capacity(count);
            for (path, result) in group.iter().zip(results) {
                match result {
                    Ok(receipt) => receipts.push(receipt),
                    Err(e) => failed.push((path, e)),
                }
            }
            if !receipts.is_empty() {
                self.lease.finish_exports(&receipts).await?;
                for receipt in receipts {
                    self.disk
                        .insert(receipt.path.clone(), receipt.external.clone());
                    self.previous.insert(receipt.path.clone(), receipt);
                }
            }
            for (path, e) in failed {
                self.isolate(path, e).await?;
            }
        }
        Ok(())
    }

    /// Plan this before removing anything, since deleting a nested key
    /// can make several implicit S3 directories disappear at once.
    async fn keep_empty_folders(&mut self, stale: &[String]) -> Checked<()> {
        let mut parents = BTreeSet::new();
        for path in stale {
            let (parent, _) = tree::parts(path)?;
            if self
                .view
                .live
                .get(parent)
                .is_some_and(|item| item.kind == NodeKind::Folder)
                && self.disk.get(parent).is_some_and(|ext| ext.folder)
            {
                parents.insert(parent);
            }
        }
        for parent in parents {
            let prefix = format!("{parent}/");
            if self.covers(parent)
                || self
                    .view
                    .live
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(name, _)| name.starts_with(&prefix))
            {
                continue;
            }
            self.lease.fence().await?;
            let kept = match &self.tree {
                Tree::S3(store) => store.keep_folder(parent).await,
                #[cfg(target_os = "linux")]
                Tree::Disk(_) => return Ok(()),
            };
            if let Err(e) = kept {
                self.isolate(parent, e).await?;
            }
        }
        Ok(())
    }

    /// Remove paths that left the Sync tree. An item that moved keeps its
    /// old external copy until the new one is readable.
    async fn retire(&mut self, stale: Vec<String>) -> Checked<()> {
        if stale.is_empty() {
            return Ok(());
        }
        let mut kept = self.view.unplaced.clone();
        kept.extend(
            self.view
                .live
                .iter()
                .filter(|(path, _)| self.covers(path))
                .map(|(_, item)| item.id),
        );
        if matches!(self.tree, Tree::S3(_)) {
            self.keep_empty_folders(&stale).await?;
        }
        for path in stale {
            let old = &self.previous[&path];
            if kept.contains(&old.node) || self.uncertain(&path) || self.below(&path) {
                self.blocked.insert(path, None);
                continue;
            }
            if let Some(ext) = self.disk.get(&path) {
                let removed = if *ext == old.external {
                    self.lease.fence().await?;
                    self.tree
                        .change(&path, Some((ext, old.digest)), None)
                        .await
                        .map(drop)
                } else {
                    Err(Failure::Changed)
                };
                if let Err(e) = removed {
                    self.isolate(&path, e).await?;
                    continue;
                }
                self.disk.remove(&path);
                // A name can also be taken by one that differs only in case.
                self.recheck |= self
                    .blocked
                    .issues()
                    .any(|(_, why)| why == Failure::Collision);
            }
            self.lease.forget(&path).await?;
            self.previous.remove(&path);
        }
        Ok(())
    }

    fn issues(&self) -> Vec<(String, Failure)> {
        let mut found: BTreeMap<_, _> = self.view.problems.issues().collect();
        found.extend(self.blocked.issues());
        found.into_iter().map(|(p, e)| (p.to_owned(), e)).collect()
    }
}

/// What a pass established. Issues and waiting items never undo the
/// record of an earlier complete publication.
pub(super) struct Scan {
    /// The Sync revision this pass worked from.
    pub seq: Option<u64>,
    /// Saved only if an identical listing needs no further work.
    pub listing: Option<Digest>,
    /// Some live items are not visible, or a deletion is unconfirmed.
    pub waiting: bool,
    /// Nothing moved on either side. Keep the last reported outcome.
    pub unchanged: bool,
    pub issues: Vec<(String, Failure)>,
}

impl Scan {
    pub fn untracked(seq: Option<u64>) -> Self {
        Self {
            seq,
            listing: None,
            waiting: false,
            unchanged: false,
            issues: Vec::new(),
        }
    }
}

fn fingerprint(listing: &Listing) -> Checked<Digest> {
    let mut hash = blake3::Hasher::new_derive_key("sync verified external listing 1");
    serde_json::to_writer(&mut hash, &listing.files).map_err(|_| Failure::Unsupported)?;
    if !listing.markers.is_empty() {
        hash.update(b"markers");
        serde_json::to_writer(&mut hash, &listing.markers).map_err(|_| Failure::Unsupported)?;
    }
    if !listing.problems.is_empty() {
        let issues: Vec<_> = listing
            .problems
            .issues()
            .map(|(path, why)| (path, why.detail()))
            .collect();
        serde_json::to_writer(&mut hash, &(issues, &listing.unnamed))
            .map_err(|_| Failure::Unsupported)?;
    }
    Ok(*hash.finalize().as_bytes())
}

pub(super) async fn publish(lease: &Lease) -> Checked<Scan> {
    if lease.writer.is_none() {
        return protected::publish(lease).await;
    }
    let tree = Tree::open(lease).await?;
    let first = lease.listing(tree.list()).await?;
    if lease.pending.is_some() && !first.is_complete() {
        // The owner approved an exact listing. Never accept part of it.
        return Err(Failure::Incomplete);
    }
    lease.accept(&tree, &first.files).await?;
    // The mount guard, authenticated writer, full listing and signed
    // Sync head are all still checked. Skip only redundant replica work.
    if let Some((seq, saved)) = lease.last
        && first.unsettled.is_empty()
        && fingerprint(&first)? == saved
    {
        return Ok(Scan {
            listing: Some(saved),
            unchanged: true,
            ..Scan::untracked(Some(seq))
        });
    }
    let (previous, interrupted) = lease.history().await?;
    let space = replica::resume(lease).await?;
    let view = View::load(&space, lease).await?;
    let mut pass = Pass {
        lease,
        tree,
        space,
        disk: first.files,
        recheck: !first.unsettled.is_empty(),
        unsettled: first.unsettled,
        unnamed: first.unnamed,
        blocked: first.problems.clone(),
        room: None,
        refused_from: None,
        previous,
        view,
    };
    pass.recover_exports(interrupted).await?;
    pass.moves().await?;
    if pass.respell().await? {
        // The new names may match items which were renamed on both sides.
        pass.moves().await?;
    }
    pass.replacements(first.markers.clone()).await?;
    pass.import().await?;
    pass.deletions().await?;
    pass.export().await?;
    lease.fence().await?;
    let last = pass.tree.list().await?;
    // Outside writers may already have added or changed something else.
    // This revision is published once all of its own items are in place.
    let visible = pass.view.live.keys().all(|path| {
        pass.covers(path)
            || last
                .files
                .get(path)
                .is_some_and(|ext| pass.disk.get(path) == Some(ext))
    });
    let quiet = !pass.recheck
        && visible
        && last.unsettled.is_empty()
        // A private marker must stay when a file would replace a folder
        // containing a protected item or an unusable key. Either side
        // changing (including a listing problem) wakes the scan.
        && (last.markers.is_empty() || (last.markers == first.markers
            && last.markers.keys().all(|p| pass.blocked.collision(p) || last.problems.below(p))))
        && last.files == pass.disk
        && last.problems == first.problems;
    Ok(Scan {
        listing: if quiet {
            Some(fingerprint(&last)?)
        } else {
            None
        },
        waiting: !visible || !pass.blocked.is_empty() || !pass.view.problems.is_empty(),
        issues: pass.issues(),
        ..Scan::untracked(Some(pass.view.seq))
    })
}
