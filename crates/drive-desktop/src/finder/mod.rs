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
#[cfg(test)]
mod tests;
use catalog::{Catalog, Record};

/// Other devices can keep changing the tree while an edit is reported back.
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
            data: data.to_owned(),
            sync,
            space,
            #[cfg(test)]
            interrupt: Default::default(),
        })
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
        let result = match query {
            Anchor => return catalog.current(),
            Page { parent, cursor } => return catalog.list(parent, cursor.as_deref()),
            Changes { parent, anchor } => return catalog.changes(parent, &anchor),
            Item { node } => {
                return Ok(catalog
                    .entry(node)?
                    .map_or_else(|| fault("missing"), |v| json!({"item":v})));
            }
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
                return catalog.current();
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
                    return Ok(fault("collision"));
                }
                let location = catalog.target(space, parent, true)?;
                drop(catalog);
                let target = cloud::node(&location.space, location.node).await?;
                let created = if folder {
                    transfer.run(target.create_folder(&name)).await?.id()
                } else {
                    let (_, stamp, source) =
                        disk::import_file(&path.ok_or(Error::Changed)?, &self.data)?;
                    transfer
                        .run(target.create_file_streaming(
                            &name,
                            source,
                            mirror::options(&name, stamp, None),
                        ))
                        .await?
                        .id()
                };
                location.visible(created)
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
                    let original = match base {
                        Some(frontier) => frontier,
                        None if item.version == Some(version) => {
                            documents::read(&target, version).await?.frontier
                        }
                        None => return Ok(fault("stale")),
                    };
                    let saved = match documents::save(&target, &original, &file).await {
                        // Never blame the filename. The merged document can be
                        // too large, lack the opened revision, or still wait
                        // for its current sharing settings.
                        Err(Error::Sync(fsync_client::Error::InvalidArgument(reason))) => {
                            return Ok(fault(if reason.contains("limit") {
                                "size"
                            } else if reason.contains("revision") {
                                "stale"
                            } else {
                                "unavailable"
                            }));
                        }
                        result => result?,
                    };
                    return Ok(self.saved_document(item, &target, &file, &saved).await);
                }
                // Content is bound to the observed version. Moving, renaming
                // or pinning the same node leaves that version untouched.
                if item.version != Some(version) {
                    return Ok(fault("stale"));
                }
                let location = catalog.target(space, node, true)?;
                drop(catalog);
                let (_, stamp, source) =
                    disk::import_file(&path.ok_or(Error::Changed)?, &self.data)?;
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
                let version = transfer
                    .run(target.write_if_current(version, source, opts))
                    .await?;
                return Ok(match self.listed(node).await {
                    Ok(Some(current)) => {
                        json!({"item":current, "refetch":current.version != Some(version)})
                    }
                    Ok(None) => fault("missing"),
                    // The edit is stored. Describe it, or Finder would send
                    // the same edit again and keep it as a conflict copy.
                    Err(_) => {
                        let current = Record {
                            version: Some(version),
                            size: stamp.len,
                            ..item
                        };
                        json!({"item":current, "refetch":false})
                    }
                });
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
                    return Ok(fault("stale"));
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
                node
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
                return Ok(json!({}));
            }
        };
        Ok(self
            .listed(result)
            .await?
            .map_or_else(|| fault("missing"), |r| json!({"item":r})))
    }
}
