use super::*;
use fsync_client::{MetaValue, VersionKind};
use fsync_tree::ROOT;

impl Worker {
    pub(super) fn cancel_finder(&mut self) {
        for job in self.finder_jobs.values() {
            job.transfer.cancel();
        }
        // Keep the service itself. A document save may still be finishing,
        // and a repeated request has to wait for it.
    }
    pub(super) fn phase_is(&self, allowed: &[&str]) -> Result<()> {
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
                .any(|i| i.id == *id && i.parent == ROOT && i.available && i.share.is_none())
            {
                return Err(message(
                    "An item changed. Refresh the list and choose your folders again.",
                ));
            }
        }
        Ok(())
    }

    /// A folder check reads the settings and files that these commands
    /// change. While paused, it can be waiting for the rest of a download.
    pub(super) fn folder_is_free(&self) -> Result<()> {
        if self.scanning && self.suspended() {
            return Err(message(
                "Resume sync so that the current download can finish, then try again.",
            ));
        }
        if self.scanning || self.exporting.is_some() {
            return Err(message("Wait for the current folder check and try again."));
        }
        Ok(())
    }

    pub(super) fn require_idle(&self) -> Result<()> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync before organizing files."));
        }
        if self.scanning
            || self.exporting.is_some()
            || self.linking
            || self.refreshing
            || self.transfer.is_some()
            || self.session()?.status().pending_batches > 0
        {
            return Err(message("Let pending changes finish syncing and try again."));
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
        self.require_idle()?;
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
                "Choose a version in Version History before organizing this file.",
            ));
        }
        if item.share == Some(item.id) || item.read_only {
            return Err(message("Manage this shared folder in Drive on the web."));
        }
        Ok((
            item,
            self.mounts
                .snapshot(node, self.listing.as_ref().ok_or(Error::Changed)?),
        ))
    }

    // A file transfer must never stop the command or event loop. None means
    // completion will arrive asynchronously with the original request ID.
    pub(super) async fn handle(&mut self, id: u64, cmd: Command) -> Result<Option<Value>> {
        use Command::*;
        if self.key.is_none() && !matches!(cmd, Unlock { .. }) {
            return Err(message("Unlock Drive first."));
        }
        if self.linking
            && !matches!(
                cmd,
                CancelTransfer
                    | CancelRange { .. }
                    // Uploading a location can take hours. Finder's requests
                    // are independent jobs and must not wait for it.
                    | Finder { .. }
                    | CancelFinder { .. }
                    | CancelUpload { .. }
                    | Activity
                    | Library
                    | Changed
                    | Devices
            )
        {
            return Err(message("Wait for the current location check to finish."));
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
                self.refused = false;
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
                self.refused = false;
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
                let (url, attempt) = self.site()?.start(self.refused).await?;
                self.attempt = Some(attempt);
                return Ok(Some(json!({"url":url})));
            }
            FinishOidc { callback } => {
                self.phase_is(&["login"])?;
                let attempt = self
                    .attempt
                    .take()
                    .ok_or_else(|| message("Start sign-in from this device."))?;
                let login = attempt.complete(self.site()?, &callback).await;
                if matches!(login, Err(Error::Refused)) {
                    self.refused = true;
                }
                self.authenticated(login?).await?;
            }
            OpenReadable => self.open_readable().await?,
            UnlockSpaces => return Ok(Some(self.unlock_spaces().await?)),
            StorageStatus { node } => {
                self.inspect_storage(id, node, spaces::Inspection::Status)?;
                return Ok(None);
            }
            ReviewNative { node, space } => {
                self.inspect_storage(id, node, spaces::Inspection::Plan(space))?;
                return Ok(None);
            }
            ImportReview {
                node,
                space,
                command,
            } => {
                self.inspect_storage(id, node, spaces::Inspection::Review(space, command))?;
                return Ok(None);
            }
            EnableNative { node, space, plan } => {
                return Ok(Some(self.enable_native(node, space, plan).await?));
            }
            CancelUnlock => self.cancel_unlock().await?,
            ConfirmBackup { answers } => self.confirm_backup(answers).await?,
            CreateSpace {
                name,
                confidentiality,
            } => return Ok(Some(self.new_space(name, confidentiality).await?)),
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
            Devices => return Ok(Some(self.list_devices().await?)),
            CancelReset => {
                self.devices()?;
                self.session()?.recovery().cancel_reset().await?;
            }
            ApproveDevice { request } => self.approve_device(request).await?,
            DeclineDevice { enrollment } => self.devices()?.decline(&enrollment).await?,
            RemoveDevice { device, warned } => {
                return Ok(Some(self.remove_device(device, warned).await?));
            }
            Recover { key } => {
                let text = Zeroizing::new(key);
                self.phase_is(&["device"])?;
                let key = if text.lines().any(|s| s == "Verification groups") {
                    text.trim().lines().next().unwrap_or("")
                } else {
                    text.trim()
                };
                let sync = self.session()?;
                if let Err(e) = sync.recover(key.trim()).await
                    && !sync.holds_primary_key().await?
                {
                    return Err(e.into());
                }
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
                self.folder_is_free()?;
                let original = p.binding.as_ref().ok_or(Error::Detached)?;
                p.binding = Some(Root::locate(original, &path, &self.data)?);
                self.db.configure(&p)?;
                self.detail = None;
                self.schedule(Duration::ZERO);
            }
            PreviewLocation { path } => {
                self.preview_location(id, path)?;
                return Ok(None);
            }
            AddLocation { token, name } => {
                self.add_location(id, token, name)?;
                return Ok(None);
            }
            PauseLocation { node, on } => self.change_location(node, Some(on))?,
            StopLocation { node } => self.change_location(node, None)?,
            Select { mut selection } => {
                self.phase_is(&["ready"])?;
                let mut p = self.profile()?;
                for loc in &p.locations {
                    selection.set_included(loc.id, false);
                }
                self.validate_selection(&selection)?;
                self.folder_is_free()?;
                if self.transfer.is_some() || self.session()?.status().pending_batches > 0 {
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
                if on {
                    self.cancel_ranges()?;
                    self.cancel_finder();
                }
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
                self.control
                    .choice_location
                    .set(self.review.as_ref().and_then(|v| v.location));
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
            CancelFinder { ticket } => {
                if let Some(job) = self.finder_jobs.get(&ticket) {
                    job.transfer.cancel();
                }
            }
            Finder {
                ticket,
                query,
                file,
            } => {
                self.phase_is(&["ready"])?;
                if ticket.is_empty()
                    || ticket.len() > 64
                    || self.finder_jobs.contains_key(&ticket)
                    || self.finder_jobs.len() >= 64
                    || self.profile()?.paused
                {
                    return Ok(Some(json!({"finder":crate::finder::fault("unavailable")})));
                }
                let sync = self.session()?.clone();
                let space = self.space()?.clone();
                if self.finder.is_none() {
                    self.finder = match crate::finder::Finder::open(&self.data, sync.clone(), space)
                    {
                        Ok(finder) => Some(finder),
                        // Even the first request can fail for lack of local
                        // disk space. Return a Finder fault just as execute does.
                        Err(e) => return Ok(Some(json!({"finder": crate::finder::failure(&e)}))),
                    };
                }
                let finder = self.finder.clone().ok_or(Error::Detached)?;
                let transfer = sync.transfer();
                let job = activity::FinderJob::new(
                    &self.items,
                    &query,
                    file.as_deref(),
                    transfer.clone(),
                );
                self.finder_jobs.insert(ticket.clone(), job);
                let tx = self.tx.clone();
                tokio::task::spawn_local(async move {
                    let changes = query.changes_tree();
                    let result = finder.execute(query, file, transfer).await;
                    let _ = tx.send(Notice::Finder(id, ticket, changes, result));
                });
                return Ok(None);
            }
            Star { node, on } => {
                let (s, id) = self.mounts.star_target(self.space()?, node)?;
                let n = cloud::node(&s, id).await?;
                let key = cloud::star_field(self.session()?)?;
                if on {
                    n.meta().set(&key, MetaValue::Bool(true)).await?;
                } else {
                    n.meta().remove(&key).await?;
                }
                self.schedule(Duration::ZERO);
            }
            ReadRange {
                ticket,
                node,
                version,
                offset,
                length,
            } => {
                self.read_range(id, ticket, node, version, offset, length)?;
                return Ok(None);
            }
            CancelRange { ticket } => self.cancel_range(&ticket)?,
            OpenText { node, version } => return Ok(Some(self.open_text(node, version).await?)),
            SaveText { node, token, text } => self.save_text(node, token, text).await?,
            CreateDocument { parent, name } => {
                self.phase_is(&["ready"])?;
                if self.profile()?.paused {
                    return Err(message(
                        "Resume sync before creating a collaborative document.",
                    ));
                }
                let name = name.trim();
                let visible = if crate::documents::is_document_name(name) {
                    name.to_string()
                } else {
                    format!("{name}.txt")
                };
                if name.is_empty() || !crate::disk::usable(&visible) {
                    return Err(message("Choose a valid document name."));
                }
                let folded = crate::disk::fold(&visible);
                if self.items.iter().any(|i| {
                    i.parent == parent && crate::disk::fold(crate::disk::leaf(&i.path)) == folded
                }) {
                    return Err(message("This folder already has an item with that name."));
                }
                let target = self.target(parent, true)?;
                let dir = cloud::node(&target.space, target.node).await?;
                let doc = dir.create_document(&visible).await?;
                let id = target.visible(doc.node().id());
                if parent == ROOT {
                    let mut profile = self.profile()?;
                    profile.selection.include(id);
                    self.db.configure(&profile)?;
                }
                self.schedule(Duration::ZERO);
                return Ok(Some(json!({"node":id})));
            }
            CreateFolder { parent, name } => {
                self.phase_is(&["ready"])?;
                if !crate::disk::usable(&name) {
                    return Err(message("Choose a valid filename."));
                }
                let target = self.target(parent, true)?;
                let dir = cloud::node(&target.space, target.node).await?;
                let folder = dir.create_folder(&name).await?;
                if parent == ROOT {
                    let mut p = self.profile()?;
                    p.selection.include(folder.id());
                    self.db.configure(&p)?;
                }
                self.schedule(Duration::ZERO);
                return Ok(Some(json!({"node":target.visible(folder.id())})));
            }
            Relocate {
                node,
                revision,
                parent,
                name,
            } => {
                let (item, listing) = self.change_target(node, revision)?;
                if item.document() && !crate::documents::is_document_name(&name) {
                    return Err(message(
                        "Keep the .txt extension for collaborative documents.",
                    ));
                }
                let pin = (parent == ROOT && item.parent != ROOT).then_some(item.selected);
                if !crate::disk::usable(&name) {
                    return Err(message("Choose a valid filename."));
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
                let source = self.target(node, true)?;
                let destination = self.target(parent, true)?;
                if !source.same_branch(&destination) {
                    return Err(message("Move items within the same shared space."));
                }
                let n = cloud::node(&source.space, source.node).await?;
                if !n
                    .relocate_if_current(destination.node, &name, listing)
                    .await?
                {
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
                let target = self.target(node, true)?;
                if !target
                    .space
                    .trash_if_current(listing, &[target.node])
                    .await?
                {
                    return Err(Error::Changed);
                }
                self.schedule(Duration::ZERO);
            }
            CopyEntry {
                node,
                version,
                parent,
                name,
                confidentiality,
            } => {
                self.copy_entry(id, node, version, parent, name, confidentiality)?;
                return Ok(None);
            }
            Upload { parent, source } => {
                self.upload(id, parent, source)?;
                return Ok(None);
            }
            Download {
                node,
                destination,
                version,
            } => {
                self.download(id, node, destination, version)?;
                return Ok(None);
            }
            CancelTransfer => {
                return Ok(Some(
                    json!({"cancellationRequested": self.cancel_transfer()}),
                ));
            }
            CancelUpload { intent } => {
                self.cancel_upload(id, intent)?;
                return Ok(None);
            }
            History { node } => {
                let target = self.target(node, false)?;
                let n = cloud::node(&target.space, target.node).await?;
                let history: Vec<_> = n.versions().await?.into_iter().filter_map(|v| {
                    let VersionKind::Content { size, mtime_ms, name, .. } = v.kind else {
                        return None;
                    };
                    Some(json!({"id":v.id, "head":v.is_head, "size":size, "modified":mtime_ms, "name":name}))
                }).collect();
                return Ok(Some(json!({"versions":history})));
            }
            RestoreVersion {
                node,
                version,
                heads,
            } => {
                self.require_idle()?;
                if !self
                    .items
                    .iter()
                    .any(|i| i.id == node && i.available && i.file())
                {
                    return Err(Error::Changed);
                }
                let target = self.target(node, true)?;
                let n = cloud::node(&target.space, target.node).await?;
                let next = n.restore_if_heads(version, &heads).await?;
                self.schedule(Duration::ZERO);
                return Ok(Some(json!({"version":next})));
            }
            Trash => return Ok(Some(self.trash_items().await?)),
            PreviewTrash { node, snapshot } => {
                return Ok(Some(self.preview_trash(node, &snapshot).await?));
            }
            DiscardTrash { confirmation } => self.discard_trash(&confirmation).await?,
            Restore { node, name } => {
                self.phase_is(&["ready"])?;
                let item = cloud::node(self.space()?, node).await?;
                if let Some(name) = name {
                    if !crate::disk::usable(&name) {
                        return Err(message("Choose a valid filename."));
                    }
                    item.restore_from_trash_as(&name).await?;
                } else {
                    item.restore_from_trash().await?;
                }
                self.schedule(Duration::ZERO);
            }
            Disconnect { discard } => {
                if self.transfer.is_some() || !self.finder_jobs.is_empty() {
                    return Err(message(
                        "Finish or cancel your transfer before disconnecting.",
                    ));
                }
                if self.exporting.is_some() || !self.exports.is_empty() {
                    return Err(message(
                        "Drive is still saving a copy to Recovered Files. Wait for it to finish before disconnecting.",
                    ));
                }
                if self.stranded() {
                    if !discard {
                        match self.rescue(id).await? {
                            queue::Rescue::Unneeded => {}
                            queue::Rescue::Started => return Ok(None),
                            queue::Rescue::Unreadable(held) => return Ok(Some(held)),
                        }
                    }
                } else {
                    let paused = self.suspended();
                    let status = self.conn.as_ref().map(Sync::status).unwrap_or_default();
                    if !status.blocked.is_empty() {
                        return Err(message(
                            "Some changes couldn’t be sent. Resolve or cancel them in Activity before disconnecting.",
                        ));
                    }
                    if status.pending_batches > 0 && paused {
                        return Err(message(
                            "Resume sync so that pending changes can finish before disconnecting.",
                        ));
                    }
                    if status.pending_batches > 0 || self.scanning && !paused {
                        return Err(message(
                            "Wait for pending changes to finish before disconnecting.",
                        ));
                    }
                }
                self.sign_out().await?;
            }
        }
        Ok(Some(json!({})))
    }

    pub(super) async fn sign_out(&mut self) -> Result<()> {
        self.cancel_ranges()?;
        self.control.interrupt();
        // A paused download never ends by itself. Nothing is waiting
        // to be sent, and the partial copy is removed.
        if let Some(scan) = self.scan.take() {
            scan.abort();
        }
        if let Some(h) = self.pairing.take() {
            h.abort();
        }
        if let Some(sync) = self.conn.as_ref() {
            sync.shutdown();
            if !self.removed && matches!(sync.device_status(), AccountStatus::Ready { .. }) {
                self.network.pause(false);
                let _ = tokio::time::timeout(Duration::from_secs(5), sync.sign_out()).await;
            }
        }
        if let Some(grant) = self.creds.take() {
            self.site()?.logout(grant).await;
        }
        self.done = true;
        self.phase = "disconnected";
        self.unsaved = None;
        Ok(())
    }
}
