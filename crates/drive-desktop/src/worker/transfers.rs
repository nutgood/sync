//! Interactive transfers run alongside the Finder mirror. Never hold the
//! command loop while waiting for file bytes, so pause and cancel still work.
use super::*;
use crate::disk::{child, fold, import_file, leaf};
use fsync_client::{VersionId, VersionKind};
use fsync_client_native::{FileMode, save_file};
use std::cell::Cell;

impl Worker {
    pub(super) fn cancel_transfer(&self) -> bool {
        self.transfer
            .as_ref()
            .is_some_and(|job| job.transfer.cancel())
    }

    fn can_transfer(&self) -> Result<()> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync to transfer files."));
        }
        if self.transfer.is_some() {
            return Err(message("Wait for the current transfer or cancel it first."));
        }
        Ok(())
    }

    fn transfer(
        &mut self,
        id: u64,
        job: TransferJob,
        work: impl Future<Output = std::result::Result<Value, fsync_client::Error>> + 'static,
    ) {
        let tx = self.tx.clone();
        let handle = job.transfer.clone();
        self.transfer = Some(job);
        tokio::task::spawn_local(async move {
            let result = match handle.run(work).await {
                Ok(value) => Ok(value),
                Err(fsync_client::Error::Host(fsync_client::HostError::Cancelled)) => {
                    Ok(json!({"cancelled":true}))
                }
                Err(e) => Err(Error::Sync(e)),
            };
            let _ = tx.send(Notice::Transferred(id, result));
        });
    }

    pub(super) fn copy_entry(
        &mut self,
        id: u64,
        node: NodeId,
        version: VersionId,
        parent: NodeId,
        name: String,
        mode: fsync_client::Confidentiality,
    ) -> Result<()> {
        self.can_transfer()?;
        let item = self
            .items
            .iter()
            .find(|i| {
                i.id == node
                    && i.available
                    && i.version == Some(version)
                    && (i.file() || i.document())
            })
            .ok_or(Error::Changed)?;
        let document = item.document();
        let name = name.trim().to_string();
        if !crate::disk::usable(&name) || (document && !crate::documents::is_document_name(&name)) {
            return Err(message(
                "Choose a valid filename. Keep .txt for collaborative documents.",
            ));
        }
        // Destination choices are owned roots only. Child spaces may have a
        // different set of readers, even when the confidentiality matches.
        let path = if parent == fsync_tree::ROOT {
            name.clone()
        } else {
            let dest = self
                .items
                .iter()
                .find(|i| i.id == parent && i.space_root && i.folder() && !i.read_only)
                .ok_or(Error::Changed)?;
            child(&dest.path, &name)
        };
        let folded = fold(&name);
        if self
            .items
            .iter()
            .any(|i| i.parent == parent && fold(leaf(&i.path)) == folded)
        {
            return Err(message(
                "An item with this name already exists in that space.",
            ));
        }
        let from = self.target(node, false)?;
        let to = self.target(parent, true)?;
        let size = item.size;
        let job = TransferJob {
            upload: true,
            path,
            total: Rc::new(Cell::new(size)),
            transfer: self.session()?.transfer(),
        };
        let net = self.network.clone();
        self.transfer(id, job, async move {
            // The copy enters the outbox last, so a failed one left nothing.
            let new_id = net
                .resumable(async || {
                    let source = get_node(&from.space, from.node).await?;
                    let folder = get_node(&to.space, to.node).await?;
                    if document {
                        let source = source.document().await?;
                        let copy = source.copy_to(version.0, &folder, &name, mode).await?;
                        Ok(copy.node().id())
                    } else {
                        let copy = source.copy_file_to(version, &folder, &name, mode).await?;
                        Ok(copy.id())
                    }
                })
                .await?;
            Ok(json!({"node":to.visible(new_id),"bytes":size}))
        });
        Ok(())
    }

    pub(super) fn upload(&mut self, id: u64, parent: NodeId, source: PathBuf) -> Result<()> {
        self.can_transfer()?;
        // The picker supplied one source. Never enumerate its containing
        // directory or pin the remote folder to make that file available.
        let folder = if parent == fsync_tree::ROOT {
            ""
        } else {
            &self
                .items
                .iter()
                .find(|i| i.id == parent && i.folder() && i.available)
                .ok_or(Error::Changed)?
                .path
        };
        let (name, stamp, source) = import_file(&source, &self.data)?;
        let folded = fold(&name);
        if self
            .items
            .iter()
            .any(|i| i.parent == parent && fold(leaf(&i.path)) == folded)
        {
            return Err(message(
                "An item with this name already exists in the folder.",
            ));
        }
        let target = self.target(parent, true)?;
        let path = child(folder, &name);
        let opts = crate::mirror::options(&path, stamp, None);
        let job = TransferJob {
            upload: true,
            path,
            total: Rc::new(Cell::new(stamp.len)),
            transfer: self.session()?.transfer(),
        };
        let net = self.network.clone();
        self.transfer(id, job, async move {
            let dir = net
                .resumable(async || get_node(&target.space, target.node).await)
                .await?;
            let file = dir.create_file_streaming(&name, source, opts).await?;
            Ok(json!({"node":target.visible(file.id()), "bytes":stamp.len}))
        });
        Ok(())
    }

    pub(super) fn download(
        &mut self,
        id: u64,
        node: NodeId,
        destination: PathBuf,
        version: Option<VersionId>,
    ) -> Result<()> {
        self.can_transfer()?;
        let parent = destination
            .parent()
            .ok_or(Error::Detached)?
            .canonicalize()?;
        if !destination.is_absolute() || parent.starts_with(self.data.canonicalize()?) {
            return Err(message(
                "Choose a new filename outside Drive’s application data.",
            ));
        }
        if destination.try_exists()? {
            return Err(message(
                "A file already exists there. Choose a new name for your copy.",
            ));
        }
        let item = self
            .items
            .iter()
            .find(|i| i.id == node && (i.file() || i.document()))
            .ok_or(Error::Changed)?;
        let target = self.target(node, false)?;
        let document = item.document();
        let total = Rc::new(Cell::new(item.size));
        let job = TransferJob {
            upload: false,
            path: item.path.clone(),
            transfer: self.session()?.transfer(),
            total: total.clone(),
        };
        let net = self.network.clone();
        self.transfer(id, job, async move {
            if document {
                if version.is_some() {
                    return Err(fsync_client::Error::VersionGone);
                }
                let content = net
                    .resumable(async || {
                        let n = get_node(&target.space, target.node).await?;
                        n.document().await?.read().await
                    })
                    .await?;
                let bytes =
                    fsync_client_native::save_document(&content, destination, FileMode::CreateNew)
                        .await?;
                return Ok(json!({"bytes":bytes}));
            }
            let stream = net
                .resumable(async || {
                    let n = get_node(&target.space, target.node).await?;
                    if let Some(v) = version {
                        let view = n.at(v).await?;
                        if let VersionKind::Content { size, .. } = &view.info.kind {
                            total.set(*size);
                        }
                        return Ok(view.read(None));
                    }
                    let (metadata, stream) = n.read_snapshot().await?;
                    total.set(metadata.size.unwrap_or(0));
                    Ok(stream)
                })
                .await?;
            // Keep what has arrived. The rest follows when sync resumes.
            let saved = save_file(stream, destination, FileMode::CreateNew);
            let bytes = client::patient(saved).await?;
            Ok(json!({"bytes":bytes}))
        });
        Ok(())
    }
}

async fn get_node(
    space: &Space,
    id: NodeId,
) -> std::result::Result<fsync_client::Node, fsync_client::Error> {
    space
        .node_by_id(id)
        .await?
        .ok_or(fsync_client::Error::NotFound)
}
