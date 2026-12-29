//! Finder uses the already signed-in worker. It can request metadata,
//! version-bound byte streams and edits, never a session or replica key.
use crate::{Error, Result, cloud, disk, documents, documents::TextFault, mirror};
use fsync_client::{NodeId, ProtoErrorCode, Space, Sync, Transfer, VersionId, document::Frontier};
use fsync_client_native::{FileMode, save_document, save_file};
use fsync_tree::ROOT;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
};
use tokio::sync::Mutex;

mod catalog;
mod saves;
use catalog::{Catalog, Record};
use saves::{Request, Saved, Saves};

/// Compare an unexplained repeat with the current content up to this size.
const COMPARE: u64 = 16 * 1024 * 1024;

const SETTLE: usize = 4;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Query {
    Anchor,
    Page {
        parent: Option<NodeId>,
        cursor: Option<String>,
    },
    Changes {
        parent: Option<NodeId>,
        anchor: String,
    },
    Item {
        node: NodeId,
    },
    Pin {
        nodes: Vec<NodeId>,
        on: bool,
    },
    Fetch {
        node: NodeId,
        version: Option<VersionId>,
    },
    Create {
        parent: NodeId,
        name: String,
        folder: bool,
    },
    Write {
        node: NodeId,
        #[serde(rename = "metadata")]
        _metadata: Option<String>,
        version: VersionId,
    },
    Move {
        node: NodeId,
        metadata: String,
        parent: NodeId,
        name: String,
    },
    Delete {
        node: NodeId,
        metadata: String,
    },
}
impl Query {
    pub fn changes_tree(&self) -> bool {
        matches!(
            self,
            Self::Create { .. } | Self::Write { .. } | Self::Move { .. } | Self::Delete { .. }
        )
    }
    pub fn transfers_bytes(&self) -> bool {
        matches!(
            self,
            Self::Fetch { .. } | Self::Create { folder: false, .. } | Self::Write { .. }
        )
    }
}

pub(crate) fn fault(name: &str) -> Value {
    json!({"fault":name})
}
pub(crate) fn failure(e: &Error) -> Value {
    use fsync_client::Error as E;
    fault(match e {
        Error::Changed | Error::Sync(E::VersionGone) => "stale",
        Error::Sync(E::InvalidArgument(s)) if s.contains("changed") => "stale",
        Error::Sync(E::InvalidArgument(_)) => "collision",
        Error::Sync(E::NotFound) => "missing",
        Error::Sync(E::Host(fsync_client::HostError::Cancelled)) => "cancelled",
        Error::Sync(E::QuotaExceeded) => "quota",
        Error::Sync(e) if e.code() == Some(&ProtoErrorCode::QuotaExceeded) => "quota",
        Error::Text(TextFault::Encoding) => "encoding",
        Error::Text(TextFault::Size) => "size",
        Error::Sync(E::NoAccount | E::KeyUnavailable) => "account",
        _ => "unavailable",
    })
}

#[derive(Clone)]
pub(crate) struct Finder {
    catalog: Rc<Mutex<Catalog>>,
    saves: Rc<Saves>,
    // One document save at a time, so a repeat waits for the first outcome.
    documents: Rc<Mutex<()>>,
    data: PathBuf,
    sync: Sync,
    space: Space,
    #[cfg(test)]
    interrupt: tests::Interrupt,
}
impl Finder {
    pub fn open(data: &Path, sync: Sync, space: Space) -> Result<Self> {
        Ok(Self {
            catalog: Rc::new(Mutex::new(Catalog::open(data)?)),
            saves: Rc::new(Saves::open(data)?),
            documents: Rc::default(),
            data: data.to_owned(),
            sync,
            space,
            #[cfg(test)]
            interrupt: Default::default(),
        })
    }

    /// Describe a change that is already saved. A later failure must not make
    /// Finder repeat it, so fall back to what is known about the item.
    async fn committed(&self, id: NodeId, version: Option<VersionId>, known: Record) -> Value {
        let current = self.listed(id).await;
        match current {
            Ok(Some(item)) => {
                let refetch = version.is_some() && item.version != version;
                json!({"item":item,"refetch":refetch})
            }
            // Another device removed it in the meantime.
            Ok(None) => fault("missing"),
            Err(_) => json!({"item":known,"refetch":version.is_none() || known.version != version}),
        }
    }

    /// Look up an item after changing it. The change is already stored, so a
    /// tree that keeps moving is worth another look before giving up.
    async fn listed(&self, id: NodeId) -> Result<Option<Record>> {
        #[cfg(test)]
        self.interrupted("stored").await;
        let mut catalog = self.catalog.lock().await;
        let mut last = Ok(());
        for _ in 0..SETTLE {
            last = catalog.refresh(&self.sync, &self.space).await;
            if last.is_ok() {
                return catalog.entry(id);
            }
        }
        last.and(Ok(None))
    }

    /// Report a merged edit. It cannot fail any more: Finder would keep a
    /// conflict copy of text that Drive already has. If the result cannot be
    /// read back, have Finder download it instead.
    async fn saved_document(
        &self,
        before: Record,
        target: &fsync_client::Node,
        file: &str,
        saved: &Frontier,
    ) -> Value {
        let id = before.id;
        let mut item = before;
        let mut size = file.len();
        for _ in 0..SETTLE {
            match self.listed(id).await {
                Ok(Some(current)) => item = current,
                Ok(None) => return fault("missing"),
                Err(_) => break,
            }
            #[cfg(test)]
            self.interrupted("listed").await;
            let Ok((version, content)) = documents::latest(target).await else {
                break;
            };
            if item.version != Some(version) {
                continue;
            }
            let merged = content.text();
            size = merged.len();
            if merged != file {
                break;
            }
            if self
                .catalog
                .lock()
                .await
                .remember(id, version, &content.frontier)
                .is_err()
            {
                break;
            }
            item.size = size as u64;
            return json!({"item":item,"refetch":false});
        }
        // This Mac still holds the text it sent. A further save before the
        // download must be compared with that text, not with the merged one.
        if let Some(version) = item.version {
            let _ = self.catalog.lock().await.remember(id, version, saved);
        }
        item.size = size as u64;
        json!({"item":item,"refetch":true})
    }

    async fn write_document(
        &self,
        item: Record,
        version: VersionId,
        target: fsync_client::Node,
        base: Option<Frontier>,
        file: String,
    ) -> Result<Value> {
        let id = item.id;
        let request = Request::Write(id, version);
        let hash: [u8; 32] = blake3::hash(file.as_bytes()).into();
        let _saving = self.documents.lock().await;
        let saved = match self.saves.find(request, &hash)? {
            // Read that revision to see that nobody cancelled the edit.
            Some(Saved::Document(frontier)) => {
                match target.document().await?.read_at(&frontier).await {
                    Ok(_) => Some(frontier),
                    Err(fsync_client::Error::VersionGone) => None,
                    Err(e) => return Err(e.into()),
                }
            }
            Some(_) => {
                // Drive stopped during this save. Repeat it only if nothing
                // was added since, or its text could appear twice.
                let content = target.document().await?.read().await?;
                if content.text() != file && base.as_ref() != Some(&content.frontier) {
                    return Ok(fault("stale"));
                }
                (content.text() == file).then_some(content.frontier)
            }
            None => None,
        };
        let saved = if let Some(frontier) = saved {
            frontier
        } else {
            let original = match base {
                Some(frontier) => frontier,
                None if item.version == Some(version) => {
                    documents::read(&target, version).await?.frontier
                }
                None => return Ok(fault("stale")),
            };
            self.saves.record(request, &hash, &Saved::Started)?;
            match documents::save(&target, &original, &file).await {
                Ok(frontier) => {
                    // The marker above still prevents a second insertion if
                    // this record can't be written.
                    let _ = self
                        .saves
                        .record(request, &hash, &Saved::Document(frontier.clone()));
                    frontier
                }
                Err(e) => {
                    self.saves.forget(request, &hash)?;
                    if let Error::Sync(fsync_client::Error::InvalidArgument(reason)) = &e {
                        // A merge can exceed the text limit, lose the opened
                        // revision or still wait for its sharing settings.
                        return Ok(fault(if reason.contains("limit") {
                            "size"
                        } else if reason.contains("revision") {
                            "stale"
                        } else {
                            "unavailable"
                        }));
                    }
                    return Err(e);
                }
            }
        };
        Ok(self.saved_document(item, &target, &file, &saved).await)
    }

    /// The content already in Drive is what this request wants to save.
    async fn same_content(&self, item: &Record, size: u64, hash: &[u8; 32]) -> Result<bool> {
        if item.document || item.folder || item.size != size || size > COMPARE {
            return Ok(false);
        }
        let source = self
            .catalog
            .lock()
            .await
            .target(&self.space, item.id, false)?;
        let (record, mut stream) = cloud::node(&source.space, source.node)
            .await?
            .read_snapshot()
            .await?;
        Ok(record.version == item.version
            && blake3::hash(&stream.read_to_end().await?).as_bytes() == hash)
    }

    /// The version an earlier, identical write from this base created.
    async fn repeated_write(
        &self,
        item: &Record,
        base: VersionId,
        path: &Path,
    ) -> Result<Option<VersionId>> {
        let (stamp, hash) = disk::hash_import(path, &self.data).await?;
        if let Some(Saved::File(version)) = self.saves.find(Request::Write(item.id, base), &hash)? {
            if item.version == Some(version) {
                return Ok(Some(version));
            }
            let source = self
                .catalog
                .lock()
                .await
                .target(&self.space, item.id, false)?;
            let versions = cloud::node(&source.space, source.node)
                .await?
                .versions()
                .await?;
            if versions.iter().any(|v| v.id == version) {
                return Ok(Some(version));
            }
        }
        let same = self.same_content(item, stamp.len, &hash).await;
        Ok(item.version.filter(|_| same.unwrap_or(false)))
    }

    /// The item an earlier, identical request created in this place.
    async fn repeated_create(
        &self,
        parent: NodeId,
        name: &str,
        path: Option<&Path>,
    ) -> Result<Option<(Record, Option<VersionId>)>> {
        let file = match path {
            Some(path) => Some(disk::hash_import(path, &self.data).await?),
            None => None,
        };
        let hash = file.map_or([0; 32], |f| f.1);
        let Some(current) = self.catalog.lock().await.named(parent, name)? else {
            return Ok(None);
        };
        let request = Request::Create(parent, name, path.is_none());
        if let Some(Saved::Created(id, version)) = self.saves.find(request, &hash)?
            && id == current.id
        {
            return Ok(Some((current, version)));
        }
        if let Some((stamp, hash)) = file
            && self
                .same_content(&current, stamp.len, &hash)
                .await
                .unwrap_or(false)
        {
            let version = current.version;
            return Ok(Some((current, version)));
        }
        Ok(None)
    }

    pub async fn run(
        &self,
        query: Query,
        path: Option<PathBuf>,
        transfer: Transfer,
    ) -> Result<Value> {
        use Query::*;
        if query.transfers_bytes() != path.is_some() {
            return Ok(fault("invalid"));
        }
        let mut catalog = self.catalog.lock().await;
        catalog.refresh(&self.sync, &self.space).await?;
        let space = &self.space;
        // Serialize snapshot validation only. A large Finder operation must
        // never stall enumeration, browsing or another independent download.
        match query {
            Anchor => catalog.current(),
            Page { parent, cursor } => catalog.list(parent, cursor.as_deref()),
            Changes { parent, anchor } => catalog.changes(parent, &anchor),
            Item { node } => Ok(catalog
                .entry(node)?
                .map_or_else(|| fault("missing"), |v| json!({"item":v}))),
            Pin { nodes, on } => {
                if nodes.is_empty() || nodes.len() > 4096 || nodes.contains(&ROOT) {
                    return Ok(fault("invalid"));
                }
                for id in &nodes {
                    if catalog.entry(*id)?.is_none() {
                        return Ok(fault("missing"));
                    }
                }
                catalog.pin(&nodes, on)?;
                catalog.refresh(&self.sync, space).await?;
                catalog.current()
            }
            Create {
                parent,
                name,
                folder,
            } => {
                if !disk::usable(&name) {
                    return Ok(fault("invalid"));
                }
                let Some(dir) = catalog.entry(parent)? else {
                    return Ok(fault("missing"));
                };
                if !dir.folder || dir.read_only {
                    return Ok(fault("readonly"));
                }
                if catalog.collision(parent, &name, None)? {
                    drop(catalog);
                    return Ok(
                        match self.repeated_create(parent, &name, path.as_deref()).await? {
                            Some((item, version)) => self.committed(item.id, version, item).await,
                            None => fault("collision"),
                        },
                    );
                }
                let location = catalog.target(space, parent, true)?;
                drop(catalog);
                let target = cloud::node(&location.space, location.node).await?;
                let mut known = Record {
                    id: ROOT,
                    parent,
                    name: name.clone(),
                    folder,
                    pinned: dir.pinned,
                    ..Record::root()
                };
                let mut hash = [0; 32];
                if folder {
                    let node = transfer.run(target.create_folder(&name)).await?;
                    known.id = location.visible(node.id());
                } else {
                    let (stamp, source, digest) =
                        disk::import_hashed(&path.ok_or(Error::Changed)?, &self.data)?;
                    let options = mirror::options(&name, stamp, None);
                    known.modified = options.mtime_ms.and_then(|ms| ms.try_into().ok());
                    let (node, version) = transfer
                        .run(target.create_file_streaming_with_version(&name, source, options))
                        .await?;
                    known.id = location.visible(node.id());
                    known.size = stamp.len;
                    known.version = Some(version);
                    hash = digest.value().unwrap_or(hash);
                }
                // Losing this record only affects a repeated request.
                let _ = self.saves.record(
                    Request::Create(parent, &name, folder),
                    &hash,
                    &Saved::Created(known.id, known.version),
                );
                return Ok(self.committed(known.id, known.version, known).await);
            }
            Fetch { node, version } => {
                let Some(item) = catalog.entry(node)? else {
                    return Ok(fault("missing"));
                };
                if item.folder || item.version.is_none() {
                    return Ok(fault("invalid"));
                }
                if version.is_some() && version != item.version {
                    return Ok(fault("stale"));
                }
                let source = catalog.target(space, node, false)?;
                drop(catalog);
                if item.document {
                    let target = cloud::node(&source.space, source.node).await?;
                    let revision = item.version.ok_or(Error::Changed)?;
                    let content = documents::read(&target, revision).await?;
                    self.catalog
                        .lock()
                        .await
                        .remember(node, revision, &content.frontier)?;
                    let bytes = transfer
                        .run(save_document(
                            &content,
                            path.ok_or(Error::Changed)?,
                            FileMode::CreateNew,
                        ))
                        .await?;
                    let mut item = item;
                    item.size = bytes;
                    return Ok(json!({"item": item, "bytes": bytes}));
                }
                let (record, stream) = cloud::node(&source.space, source.node)
                    .await?
                    .read_snapshot()
                    .await?;
                if record.version != item.version {
                    return Ok(fault("stale"));
                }
                let bytes = transfer
                    .run(save_file(
                        stream,
                        path.ok_or(Error::Changed)?,
                        FileMode::CreateNew,
                    ))
                    .await?;
                return Ok(json!({"item":item,"bytes":bytes}));
            }
            Write { node, version, .. } => {
                let Some(item) = catalog.entry(node)? else {
                    return Ok(fault("missing"));
                };
                if item.folder || item.read_only {
                    return Ok(fault("readonly"));
                }
                if item.document {
                    let location = catalog.target(space, node, true)?;
                    let base = catalog.base(node, version)?;
                    drop(catalog);
                    let file = documents::load(&path.ok_or(Error::Changed)?, &self.data)?;
                    let target = cloud::node(&location.space, location.node).await?;
                    return self.write_document(item, version, target, base, file).await;
                }
                let path = path.ok_or(Error::Changed)?;
                // Content is bound to the observed version. Moving, renaming
                // or pinning the same node leaves that version untouched.
                if item.version != Some(version) {
                    drop(catalog);
                    return Ok(match self.repeated_write(&item, version, &path).await? {
                        Some(saved) => self.committed(node, Some(saved), item).await,
                        None => fault("stale"),
                    });
                }
                let location = catalog.target(space, node, true)?;
                drop(catalog);
                let (stamp, source, digest) = disk::import_hashed(&path, &self.data)?;
                let target = cloud::node(&location.space, location.node).await?;
                let opts = mirror::options(
                    &item.name,
                    stamp,
                    location
                        .space
                        .directory()
                        .await?
                        .entry(location.node)
                        .await?
                        .media_type,
                );
                let modified = opts.mtime_ms.and_then(|ms| ms.try_into().ok());
                let saved = transfer
                    .run(target.write_if_current(version, source, opts))
                    .await?;
                if let Ok(hash) = digest.value() {
                    // Losing this record only affects a repeated request.
                    let _ = self.saves.record(
                        Request::Write(node, version),
                        &hash,
                        &Saved::File(saved),
                    );
                }
                let known = Record {
                    size: stamp.len,
                    modified,
                    version: Some(saved),
                    ..item
                };
                return Ok(self.committed(node, Some(saved), known).await);
            }
            Move {
                node,
                metadata,
                parent,
                name,
            } => {
                let Some(current) = catalog.entry(node)? else {
                    return Ok(fault("missing"));
                };
                let Some(dest) = catalog.entry(parent)? else {
                    return Ok(fault("missing"));
                };
                if node == ROOT || current.read_only || !dest.folder || dest.read_only {
                    return Ok(fault("readonly"));
                }
                if !disk::usable(&name) || current.document && !documents::is_document_name(&name) {
                    return Ok(fault("invalid"));
                }
                if current.metadata != metadata {
                    // An earlier reply may have been lost after the move.
                    return Ok(if current.parent == parent && current.name == name {
                        json!({"item":current})
                    } else {
                        fault("stale")
                    });
                }
                if catalog.collision(parent, &name, Some(node))? {
                    return Ok(fault("collision"));
                }
                let source = catalog.target(space, node, true)?;
                let destination = catalog.target(space, parent, true)?;
                if source.anchor() || !source.same_branch(&destination) {
                    return Ok(fault("readonly"));
                }
                let listing = catalog.snapshot(node)?;
                drop(catalog);
                let target = cloud::node(&source.space, source.node).await?;
                if !transfer
                    .run(target.relocate_if_current(destination.node, &name, &listing))
                    .await?
                {
                    return Ok(fault("stale"));
                }
                let known = Record {
                    parent,
                    name,
                    ..current
                };
                return Ok(self.committed(node, None, known).await);
            }
            Delete { node, metadata } => {
                let Some(current) = catalog.entry(node)? else {
                    return Ok(json!({}));
                };
                if node == ROOT || current.read_only {
                    return Ok(fault("readonly"));
                }
                if current.metadata != metadata {
                    return Ok(fault("stale"));
                }
                let source = catalog.target(space, node, true)?;
                if source.anchor() {
                    return Ok(fault("readonly"));
                }
                let listing = catalog.snapshot(node)?;
                drop(catalog);
                if !transfer
                    .run(source.space.trash_if_current(&listing, &[source.node]))
                    .await?
                {
                    return Ok(fault("stale"));
                }
                Ok(json!({}))
            }
        }
    }
}

#[cfg(test)]
mod repeat_tests;
#[cfg(test)]
mod tests;
