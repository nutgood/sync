//! Three-way reconciliation against the most recent durable publication
//! receipt. Input snapshots are complete before any inferred deletion.
//! Deletions from the projection come last, after new paths are readable.
use super::*;
use fsync_client::{
    Directory, Node, NodeId, NodeInfo, NodeKind, PutOptions, Space as Replica, VersionId,
};
use receipts::{History, Receipt};
use std::collections::BTreeSet;
use tree::{Checked, Digest, Failure, Revision, Snapshot, Staged, Tree};
use work::Lease;

struct View {
    root: NodeId,
    listing: Directory,
    live: BTreeMap<String, NodeInfo>,
}

impl View {
    async fn load(space: &Replica, imported: bool) -> Checked<Self> {
        let root = space.node("/").await?.ok_or(Failure::Identity)?.id();
        let listing = space.directory().await?;
        let mut folders = vec![(root, String::new())];
        let mut live = BTreeMap::new();
        let mut seen = BTreeSet::from([root]);
        while let Some((parent, prefix)) = folders.pop() {
            let mut after = None::<(String, NodeId)>;
            loop {
                let rows = listing
                    .children(parent, after.as_ref().map(|(n, id)| (n.as_str(), *id)), 256)
                    .await?;
                let done = rows.len() < 256;
                for row in rows {
                    after = Some((row.name.clone(), row.id));
                    if !seen.insert(row.id) {
                        return Err(Failure::Incomplete);
                    }
                    let path = tree::child(&prefix, &row.name)?;
                    match row.kind {
                        NodeKind::Folder => folders.push((row.id, path.clone())),
                        NodeKind::File if row.version.is_some() => {}
                        // Never traverse mounts with a parent's credentials.
                        // Collaborative data stays in its own Sync records.
                        // A previous release could split a folder out of an
                        // imported space. Its absence is not a NAS deletion.
                        NodeKind::Mount if imported => return Err(Failure::ImportedMount),
                        NodeKind::Mount | NodeKind::Document => continue,
                        _ => return Err(Failure::Unsupported),
                    }
                    if live.insert(path, row).is_some() {
                        return Err(Failure::Collision);
                    }
                }
                if done {
                    break;
                }
            }
        }
        Ok(Self {
            root,
            listing,
            live,
        })
    }

    fn parent(&self, path: &str) -> Option<NodeId> {
        if path.is_empty() {
            Some(self.root)
        } else {
            self.live
                .get(path)
                .filter(|i| i.kind == NodeKind::Folder)
                .map(|i| i.id)
        }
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

struct Pass<'a> {
    lease: &'a Lease,
    tree: Tree,
    space: Replica,
    disk: Snapshot,
    previous: History,
    view: View,
}

impl Pass<'_> {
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

    async fn refresh(&mut self) -> Checked<()> {
        self.space.flush().await?;
        if !self.space.pending().await?.is_empty() {
            return Err(Failure::Replica);
        }
        self.view = View::load(&self.space, self.lease.import.is_some()).await?;
        Ok(())
    }

    /// Match only unambiguous moves. Several keys with identical contents
    /// are ordinary independent files. They are never folded into one ID.
    async fn moves(&mut self) -> Checked<()> {
        let mut missing = BTreeMap::new();
        let mut appeared = BTreeMap::new();
        for (path, prior) in &self.previous {
            if !self.disk.contains_key(path) && !prior.external.identity.is_empty() {
                missing
                    .entry((prior.external.folder, prior.external.identity.clone()))
                    .or_insert_with(Vec::new)
                    .push(path.clone());
            }
        }
        for (path, ext) in &self.disk {
            if !self.previous.contains_key(path) && !ext.identity.is_empty() {
                appeared
                    .entry((ext.folder, ext.identity.clone()))
                    .or_insert_with(Vec::new)
                    .push(path.clone());
            }
        }
        let mut moves = vec![];
        for (key, old) in missing {
            if let [old] = old.as_slice()
                && let Some([new]) = appeared.get(&key).map(Vec::as_slice)
            {
                moves.push((new.clone(), old.clone()));
            }
        }
        moves.sort();
        for (new, old) in moves {
            let prior = self.previous[&old].clone();
            let ext = self.disk[&new].clone();
            self.tree.confirm_missing(&old).await?;
            if self.view.live.get(&old).is_some_and(|r| r.id == prior.node)
                && !self.view.live.contains_key(&new)
            {
                let (parent, name) = tree::parts(&new)?;
                let Some(parent) = self.view.parent(parent) else {
                    continue;
                };
                self.lease.fence().await?;
                if !node(&self.space, prior.node)
                    .await?
                    .relocate_if_current(parent, name, &self.view.listing)
                    .await?
                {
                    return Err(Failure::Changed);
                }
                self.refresh().await?;
            }
            if self.view.live.get(&new).is_some_and(|r| r.id == prior.node) {
                // Keep the old content token. A move and edit made between
                // two scans must generate both operations.
                self.remember(
                    &new,
                    prior.node,
                    prior.version,
                    if ext.folder { ext } else { prior.external },
                    prior.digest,
                )
                .await?;
                self.lease.forget(&old).await?;
                self.previous.remove(&old);
            }
        }
        Ok(())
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
                let ext = self
                    .disk
                    .get(&prefix)
                    .filter(|e| e.folder)
                    .ok_or(Failure::Changed)?
                    .clone();
                self.lease.fence().await?;
                id = node(&self.space, id).await?.create_folder(part).await?.id();
                self.refresh().await?;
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
        let name = format!("External copy {}", hex::encode(&bytes.digest[..12]));
        let dest = tree::child(parent, &name)?;
        if let Some(other) = self.view.live.get(&dest) {
            if other.kind != NodeKind::File
                || read(&self.tree, &self.space, other).await?.digest != bytes.digest
            {
                return Err(Failure::Collision);
            }
        } else {
            self.lease.fence().await?;
            self.ensure_parent(parent)
                .await?
                .create_file_streaming(&name, bytes.source().await?, Default::default())
                .await?;
            self.refresh().await?;
        }
        Ok(())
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
        self.lease.fence().await?;
        let parent = self.ensure_parent(tree::parts(&paths[0])?.0).await?;
        let mut files = Vec::with_capacity(paths.len());
        let mut snapshots = Vec::with_capacity(paths.len());
        for path in paths {
            let ext = self.disk[path].clone();
            let bytes = self.tree.read(path, &ext).await?;
            files.push((
                tree::parts(path)?.1.to_owned(),
                bytes.source().await?,
                PutOptions::default(),
            ));
            snapshots.push((path, ext, bytes.digest));
        }
        self.lease.fence().await?;
        let nodes = parent.create_files_with_versions(files).await?;
        self.refresh().await?;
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
            let count = self.siblings(rest)?;
            if count > 1 {
                self.import_siblings(&rest[..count]).await?;
                rest = &rest[count..];
                continue;
            }
            rest = tail;
            let path = path.clone();
            let ext = self.disk[&path].clone();
            let prior = self.previous.get(&path).cloned();
            if let Some(old) = &prior
                && old.external == ext
            {
                if old.missing {
                    self.remember(&path, old.node, old.version, ext, old.digest)
                        .await?;
                }
                continue;
            }
            let remote = self.view.live.get(&path).cloned();
            if remote
                .as_ref()
                .is_some_and(|r| (r.kind == NodeKind::Folder) != ext.folder)
            {
                return Err(Failure::Collision);
            }
            if ext.folder {
                if let Some(folder) = remote {
                    self.remember(&path, folder.id, None, ext, [0; 32]).await?;
                } else {
                    self.ensure_parent(&path).await?;
                }
                continue;
            }
            let bytes = self.tree.read(&path, &ext).await?;
            if let Some(old) = &prior
                && old.digest == bytes.digest
            {
                self.remember(&path, old.node, old.version, ext, old.digest)
                    .await?;
                continue;
            }
            self.lease.fence().await?;
            let (node_id, version) = if let Some(item) = remote {
                let source = node(&self.space, item.id).await?;
                // Covers a crash after the HTTP commit but before its receipt
                // and a new baseline after recovery from a paired backup.
                if read(&self.tree, &self.space, &item).await?.digest == bytes.digest {
                    self.remember(&path, item.id, item.version, ext, bytes.digest)
                        .await?;
                    continue;
                }
                if item.conflict {
                    let mut imported = None;
                    for head in source.conflicts().await? {
                        if Some(head.author) == self.lease.writer
                            && head.is_head
                            && Staged::download(
                                self.tree.scratch(),
                                source.at(head.id).await?.read(None),
                            )
                            .await?
                            .digest
                                == bytes.digest
                        {
                            imported = Some(head.id);
                            break;
                        }
                    }
                    if let Some(version) = imported {
                        self.remember(&path, item.id, Some(version), ext, bytes.digest)
                            .await?;
                        continue;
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
                    self.conflict_copy(&path, &bytes).await?;
                    // This copy is durable. A deliberately different baseline
                    // ensures the current winner will be projected below.
                    (item.id, None)
                }
            } else {
                let (parent, name) = tree::parts(&path)?;
                let folder = self.ensure_parent(parent).await?;
                let (created, v) = folder
                    .create_file_streaming_with_version(
                        name,
                        bytes.source().await?,
                        Default::default(),
                    )
                    .await?;
                (created.id(), Some(v))
            };
            self.refresh().await?;
            self.remember(&path, node_id, version, ext, bytes.digest)
                .await?;
        }
        Ok(())
    }

    /// Drop only entries whose agreed versions are still current. A child
    /// created or edited in Sync keeps its containing directory alive.
    async fn deletions(&mut self) -> Checked<bool> {
        let mut candidates = BTreeSet::new();
        let mut waiting = false;
        for (path, old) in &self.previous {
            if !self.disk.contains_key(path)
                && self
                    .view
                    .live
                    .get(path)
                    .is_some_and(|r| old.matches(r) && !r.conflict)
            {
                self.tree.confirm_missing(path).await?;
                if !old.missing {
                    let mut marked = old.clone();
                    marked.missing = true;
                    self.lease.record(marked).await?;
                    waiting = true;
                }
                candidates.insert(path.clone());
            }
        }
        if waiting {
            return Ok(true);
        }
        if candidates.is_empty() {
            return Ok(false);
        }
        for path in self.view.live.keys() {
            if candidates.contains(path) {
                continue;
            }
            let mut ancestor = path.as_str();
            while let Some((parent, _)) = ancestor.rsplit_once('/') {
                candidates.remove(parent);
                ancestor = parent;
            }
        }
        let mut selected = vec![];
        for path in &candidates {
            let (parent, _) = tree::parts(path)?;
            if !candidates.contains(parent) {
                self.tree.confirm_missing(path).await?;
                selected.push(self.previous[path].node);
            }
        }
        if !selected.is_empty() {
            self.lease.fence().await?;
            if !self
                .space
                .trash_if_current(&self.view.listing, &selected)
                .await?
            {
                return Err(Failure::Changed);
            }
            self.refresh().await?;
        }
        Ok(false)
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
        let bytes = read(&self.tree, &self.space, item).await?;
        self.lease.fence().await?;
        let external = self
            .tree
            .change(path, expected, Some(&bytes))
            .await?
            .ok_or(Failure::Changed)?;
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
        let paths: Vec<_> = self
            .view
            .live
            .iter()
            .filter_map(|(path, item)| {
                if let Some(old) = self.previous.get(path)
                    && old.matches(item)
                    && Some(&old.external) == self.disk.get(path)
                    && !old.missing
                {
                    return None;
                }
                Some(path.clone())
            })
            .collect();
        let mut rest = paths.as_slice();
        while let Some((path, tail)) = rest.split_first() {
            self.lease.fence().await?;
            let item = &self.view.live[path];
            if item.kind == NodeKind::Folder {
                let revision = match self.disk.get(path) {
                    Some(ext) if ext.folder => ext.clone(),
                    Some(_) => return Err(Failure::Collision),
                    None => self.tree.mkdir(path).await?,
                };
                self.disk.insert(path.clone(), revision.clone());
                self.remember(path, item.id, item.version, revision, [0; 32])
                    .await?;
                rest = tail;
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
                    file.kind != NodeKind::Folder && file.size.is_some_and(|n| n <= 1 << 20)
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
            let mut error = None;
            let mut receipts = Vec::with_capacity(count);
            for result in results {
                match result {
                    Ok(receipt) => receipts.push(receipt),
                    Err(e) => {
                        error.get_or_insert(e);
                    }
                }
            }
            if !receipts.is_empty() {
                self.lease.record_group(&receipts).await?;
                for receipt in receipts {
                    self.disk
                        .insert(receipt.path.clone(), receipt.external.clone());
                    self.previous.insert(receipt.path.clone(), receipt);
                }
            }
            if let Some(e) = error {
                return Err(e);
            }
        }
        for (path, old) in self.previous.iter().rev() {
            if self.view.live.contains_key(path) {
                continue;
            }
            if let Some(ext) = self.disk.get(path) {
                if *ext != old.external {
                    return Err(Failure::Changed);
                }
                self.lease.fence().await?;
                self.tree
                    .change(path, Some((ext, old.digest)), None)
                    .await?;
                self.disk.remove(path);
            }
            self.lease.forget(path).await?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Scan {
    pub seq: Option<u64>,
    pub listing: Option<Digest>,
}

impl Scan {
    pub fn untracked(seq: Option<u64>) -> Self {
        Self { seq, listing: None }
    }
    fn complete(seq: u64, listing: Digest) -> Self {
        Self {
            seq: Some(seq),
            listing: Some(listing),
        }
    }
}

fn fingerprint(disk: &Snapshot) -> Checked<Digest> {
    let mut hash = blake3::Hasher::new_derive_key("sync verified external listing 1");
    serde_json::to_writer(&mut hash, disk).map_err(|_| Failure::Unsupported)?;
    Ok(*hash.finalize().as_bytes())
}

pub(super) async fn publish(lease: &Lease) -> Checked<Scan> {
    if lease.writer.is_none() {
        return protected::publish(lease).await.map(Scan::untracked);
    }
    let tree = Tree::open(lease).await?;
    let disk = lease.listing(tree.scan()).await?;
    lease.accept(&tree, &disk).await?;
    // The mount guard, authenticated writer, full listing and signed
    // Sync head are all still checked. Skip only redundant replica work.
    if let Some((seq, saved)) = lease.last
        && fingerprint(&disk)? == saved
    {
        return Ok(Scan::complete(seq, saved));
    }
    let previous = lease.history().await?;
    let space = replica::resume(lease).await?;
    let view = View::load(&space, lease.import.is_some()).await?;
    let mut pass = Pass {
        lease,
        tree,
        space,
        disk,
        previous,
        view,
    };
    pass.moves().await?;
    pass.import().await?;
    if pass.deletions().await? {
        return Ok(Scan::untracked(None));
    }
    pass.export().await?;
    lease.fence().await?;
    if pass.tree.scan().await? != pass.disk {
        return Err(Failure::Changed);
    }
    Ok(Scan::complete(
        pass.space.verified_info()?.seq,
        fingerprint(&pass.disk)?,
    ))
}
