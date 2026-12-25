use super::*;
use fsync_client::{MetaValue, VersionKind};
use fsync_client_native::{FileMode, save_file};
use fsync_tree::ROOT;

impl Worker {
    fn phase_is(&self, allowed: &[&str]) -> Result<()> {
        if !allowed.contains(&self.phase) {
            return Err(message("This action is no longer available."));
        }
        Ok(())
    }
    fn validate_selection(&self, selection: &Selection) -> Result<()> {
        let current = self.db.profile()?.map(|p| p.selection).unwrap_or_default();
        for id in selection.exceptions.difference(&current.exceptions) {
            if !self
                .items
                .iter()
                .any(|i| i.id == *id && i.parent == ROOT && i.available)
            {
                return Err(message(
                    "An item changed. Refresh the list and choose your folders again.",
                ));
            }
        }
        Ok(())
    }

    // Bind destructive operations to what the person saw on screen and
    // what the SDK still sees under its write lock. Both can independently
    // advance between opening a sheet and confirming it.
    fn change_target(
        &self,
        node: NodeId,
        revision: u64,
    ) -> Result<(&Item, &fsync_client::Directory)> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync before organizing files."));
        }
        if self.scanning || self.refreshing || self.session()?.status().pending_batches > 0 {
            return Err(message("Let pending changes finish syncing and try again."));
        }
        if self.revision != revision {
            return Err(Error::Changed);
        }
        let item = self
            .items
            .iter()
            .find(|item| item.id == node && item.available)
            .ok_or(Error::Changed)?;
        if item.conflict {
            return Err(message(
                "Resolve the version conflict in Drive on the web first.",
            ));
        }
        Ok((item, self.listing.as_ref().ok_or(Error::Changed)?))
    }

    pub(super) fn cancel_download(&self) {
        if let Some(job) = &self.download {
            job.transfer.cancel();
        }
    }

    // A long export must never stop the command or event loop. None means
    // completion will arrive asynchronously with the original request ID.
    pub(super) async fn handle(&mut self, id: u64, cmd: Command) -> Result<Option<Value>> {
        use Command::*;
        if self.key.is_none() && !matches!(cmd, Unlock { .. }) {
            return Err(message("Unlock Drive first."));
        }
        match cmd {
            Unlock { key, label } => self.unlock(Zeroizing::new(key), label).await?,
            Inspect { drive, api } => {
                self.phase_is(&["server", "login"])?;
                if self.db.profile()?.is_some() {
                    return Err(message(
                        "Disconnect the current account before switching servers.",
                    ));
                }
                self.site = Some(Site::discover(&drive, api.as_deref()).await?);
                self.phase = "login";
                self.detail = None;
            }
            Back => {
                self.phase_is(&["login"])?;
                if self.db.profile()?.is_some() {
                    return Err(message("This device is already paired."));
                }
                self.site = None;
                self.attempt = None;
                self.phase = "server";
            }
            Password { username, password } => {
                self.phase_is(&["login"])?;
                let login = self
                    .site()?
                    .login(&username, Zeroizing::new(password))
                    .await?;
                self.authenticated(login).await?;
            }
            BeginOidc => {
                self.phase_is(&["login"])?;
                let (url, attempt) = self.site()?.start().await?;
                self.attempt = Some(attempt);
                return Ok(Some(json!({"url":url})));
            }
            FinishOidc { callback } => {
                self.phase_is(&["login"])?;
                let attempt = self
                    .attempt
                    .take()
                    .ok_or_else(|| message("Start sign-in from this Mac."))?;
                let login = attempt.complete(self.site()?, &callback).await?;
                self.authenticated(login).await?;
            }
            Pair => {
                self.phase_is(&["device"])?;
                self.session()?
                    .request_enrollment(KeyChoice::Primary)
                    .await?;
                self.detail = None;
                self.wait_for_approval()?;
            }
            CancelPair => {
                self.phase_is(&["pairing"])?;
                self.session()?.cancel_enrollment().await?;
                if let Some(task) = self.pairing.take() {
                    task.abort();
                }
                self.phase = "device";
                self.detail = None;
            }
            Recover { key } => {
                let text = Zeroizing::new(key);
                self.phase_is(&["device"])?;
                let key = if text.lines().any(|s| s == "Verification groups") {
                    text.trim().lines().next().unwrap_or("")
                } else {
                    text.trim()
                };
                self.session()?.recover(key.trim()).await?;
                self.approved().await?;
            }
            Configure { path, selection } => {
                self.phase_is(&["folder"])?;
                let mut p = self.profile()?;
                if p.binding.is_some() {
                    return Err(Error::Detached);
                }
                self.validate_selection(&selection)?;
                let root = Root::create(&path, &self.data)?;
                p.binding = Some(root.binding.clone());
                p.selection = selection;
                self.db.configure(&p)?;
                self.phase = "ready";
                self.detail = None;
                self.schedule(Duration::ZERO);
            }
            Locate { path } => {
                self.phase_is(&["ready"])?;
                let mut p = self.profile()?;
                if self.scanning {
                    return Err(message("Wait for the current folder check and try again."));
                }
                let original = p.binding.as_ref().ok_or(Error::Detached)?;
                p.binding = Some(Root::locate(original, &path, &self.data)?);
                self.db.configure(&p)?;
                self.detail = None;
                self.schedule(Duration::ZERO);
            }
            Select { selection } => {
                self.phase_is(&["ready"])?;
                self.validate_selection(&selection)?;
                let mut p = self.profile()?;
                if self.scanning || self.session()?.status().pending_batches > 0 {
                    return Err(message(
                        "Wait until the current changes finish syncing, then try again.",
                    ));
                }
                p.selection = selection;
                self.db.configure(&p)?;
                self.schedule(Duration::ZERO);
            }
            Pause { on } => {
                self.phase_is(&["ready"])?;
                let mut p = self.profile()?;
                p.paused = on;
                self.db.configure(&p)?;
                self.control.stop.set(on);
                self.network.pause(on);
                if !on {
                    self.detail = None;
                    self.schedule(Duration::ZERO);
                    self.refresh(false)?;
                }
            }
            AskBeforeDelete { on } => {
                let mut p = self.profile()?;
                p.ask_before_delete = on;
                self.db.configure(&p)?;
                self.schedule(Duration::ZERO);
            }
            Decide { token, trash } => {
                self.phase_is(&["ready"])?;
                if self.review.as_ref().is_none_or(|v| v.token != token) {
                    return Err(message(
                        "The list of removed files changed. Review it again.",
                    ));
                }
                self.control.choice.replace(Some((token, trash)));
                self.review = None;
                self.schedule(Duration::ZERO);
            }
            Retry | Refresh => {
                self.detail = None;
                if self.phase == "opening" {
                    self.open().await?;
                    self.activate().await?;
                } else {
                    self.space()?;
                    self.schedule(Duration::ZERO);
                    self.refresh(matches!(cmd, Retry))?;
                }
            }
            Changed => {
                if self.phase == "ready" {
                    self.schedule(Duration::from_millis(700))
                }
            }
            Activity => self.activity()?,
            ClearActivity => {
                self.db.clear_activity()?;
                self.activity()?;
            }
            Library => {
                self.space()?;
                self.library()?
            }
            Star { node, on } => {
                let s = self.space()?;
                let n = cloud::node(s, node).await?;
                let key = cloud::star_field(self.session()?)?;
                if on {
                    n.meta().set(&key, MetaValue::Bool(true)).await?;
                } else {
                    n.meta().remove(&key).await?;
                }
                self.schedule(Duration::ZERO);
            }
            CreateFolder { parent, name } => {
                self.phase_is(&["ready"])?;
                if !crate::disk::usable(&name) {
                    return Err(message("Choose a filename Finder can display."));
                }
                let s = self.space()?;
                let dir = cloud::node(s, parent).await?;
                let folder = dir.create_folder(&name).await?;
                if parent == ROOT {
                    let mut p = self.profile()?;
                    p.selection.include(folder.id());
                    self.db.configure(&p)?;
                }
                self.schedule(Duration::ZERO);
                return Ok(Some(json!({"node":folder.id()})));
            }
            Relocate {
                node,
                revision,
                parent,
                name,
            } => {
                let (item, listing) = self.change_target(node, revision)?;
                let pin = (parent == ROOT && item.parent != ROOT).then_some(item.selected);
                if !crate::disk::usable(&name) {
                    return Err(message("Choose a filename Finder can display."));
                }
                if parent != ROOT
                    && !self
                        .items
                        .iter()
                        .any(|i| i.id == parent && i.folder() && i.available)
                {
                    return Err(Error::Changed);
                }
                if self.items.iter().any(|i| {
                    i.parent == parent
                        && i.id != node
                        && crate::disk::fold(crate::disk::leaf(&i.path)) == crate::disk::fold(&name)
                }) {
                    return Err(message(
                        "An item with this name already exists in the folder.",
                    ));
                }
                let n = cloud::node(self.space()?, node).await?;
                if !n.relocate_if_current(parent, &name, listing).await? {
                    return Err(Error::Changed);
                }
                if let Some(on) = pin {
                    let mut profile = self.profile()?;
                    profile.selection.set_included(node, on);
                    self.db.configure(&profile)?;
                }
                self.schedule(Duration::ZERO);
            }
            MoveToTrash { node, revision } => {
                let (_, listing) = self.change_target(node, revision)?;
                if !self.space()?.trash_if_current(listing, &[node]).await? {
                    return Err(Error::Changed);
                }
                self.schedule(Duration::ZERO);
            }
            Download {
                node,
                destination,
                version,
            } => {
                self.phase_is(&["ready"])?;
                if self.profile()?.paused {
                    return Err(message("Resume sync to download a copy."));
                }
                if self.download.is_some() {
                    return Err(message("Wait for the current download or cancel it first."));
                }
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
                    .find(|i| i.id == node && i.file())
                    .ok_or(Error::Changed)?;
                let space = self.space()?.clone();
                let transfer = self.session()?.transfer();
                let tx = self.tx.clone();
                let total = Rc::new(std::cell::Cell::new(item.size));
                self.download = Some(DownloadJob {
                    path: item.path.clone(),
                    transfer: transfer.clone(),
                    total: total.clone(),
                });
                tokio::task::spawn_local(async move {
                    let result = transfer
                        .run(async {
                            let n = space
                                .node_by_id(node)
                                .await?
                                .ok_or(fsync_client::Error::NotFound)?;
                            let stream = if let Some(v) = version {
                                let view = n.at(v).await?;
                                if let VersionKind::Content { size, .. } = &view.info.kind {
                                    total.set(*size);
                                }
                                view.read(None)
                            } else {
                                let (metadata, stream) = n.read_snapshot().await?;
                                total.set(metadata.size.unwrap_or(0));
                                stream
                            };
                            save_file(stream, destination, FileMode::CreateNew).await
                        })
                        .await;
                    let result = match result {
                        Ok(bytes) => Ok(json!({"bytes":bytes})),
                        Err(fsync_client::Error::Host(fsync_client::HostError::Cancelled)) => {
                            Ok(json!({"cancelled":true}))
                        }
                        Err(e) => Err(Error::Sync(e)),
                    };
                    let _ = tx.send(Notice::Downloaded(id, result));
                });
                return Ok(None);
            }
            CancelDownload => self.cancel_download(),
            History { node } => {
                let n = cloud::node(self.space()?, node).await?;
                let history:Vec<_>=n.versions().await?.into_iter().filter_map(|v|{
                    let VersionKind::Content{size,mtime_ms,name,..}=v.kind else{return None};
                    Some(json!({"id":v.id,"head":v.is_head,"size":size,"modified":mtime_ms,"name":name}))
                }).collect();
                return Ok(Some(json!({"versions":history})));
            }
            Trash => {
                let dir = self.space()?.directory().await?;
                let mut last = None;
                let mut rows = Vec::new();
                loop {
                    let page = dir.records(last, 512).await?;
                    let done = page.len() < 512;
                    for item in page {
                        last = Some(item.id);
                        if item.deleted && !item.moved_out && !item.name.is_empty() {
                            rows.push(json!({"id":item.id,"name":item.name,"folder":item.kind==fsync_client::NodeKind::Folder}));
                        }
                    }
                    if done {
                        break;
                    }
                }
                return Ok(Some(json!({"items":rows})));
            }
            Restore { node } => {
                self.phase_is(&["ready"])?;
                let item = cloud::node(self.space()?, node).await?;
                item.restore_from_trash().await?;
                self.schedule(Duration::ZERO);
            }
            Disconnect => {
                if self.download.is_some() {
                    return Err(message(
                        "Finish or cancel your download before disconnecting.",
                    ));
                }
                if !self.removed
                    && (self.scanning
                        || self
                            .conn
                            .as_ref()
                            .is_some_and(|s| s.status().pending_batches > 0))
                {
                    return Err(message(
                        "Wait for pending changes before disconnecting. Your Finder files stay on this Mac.",
                    ));
                }
                self.control.stop.set(true);
                if let Some(h) = self.pairing.take() {
                    h.abort();
                }
                if let Some(sync) = self.conn.as_ref() {
                    sync.shutdown();
                    if !self.removed && matches!(sync.account_status(), AccountStatus::Ready { .. })
                    {
                        self.network.pause(false);
                        let _ = tokio::time::timeout(Duration::from_secs(5), sync.sign_out()).await;
                    }
                }
                if let Some(grant) = self.creds.take() {
                    self.site()?.logout(grant).await;
                }
                self.done = true;
                self.phase = "disconnected";
            }
        }
        Ok(Some(json!({})))
    }
}
