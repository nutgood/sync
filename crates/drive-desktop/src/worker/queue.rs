//! Cancel queued writes that the server refuses, usually because the account
//! is full. They hold up every later change in their space. The queue can
//! hold the only copy of a file, so its content is saved locally first.
use super::*;
use crate::{
    disk::{Binding, Copy, Download},
    index::Base,
    mounts,
};
use fsync_client::{HostError, PendingItems, PendingWrite, ProtoErrorCode, SpaceId, VersionId};
use std::{collections::BTreeSet, sync::Arc};

/// A change kept only for recovery no longer blocks others, but this device
/// still has its content and can't sign out before someone takes it.
pub(super) fn cancellable(write: &PendingWrite) -> bool {
    write.state == "blocked"
}

fn gone() -> Error {
    message("This change is no longer blocked. Check the list again.")
}

fn discarded(result: std::result::Result<(), fsync_client::Error>) -> Result<()> {
    use fsync_client::Error as E;
    result.map_err(|e| match e {
        E::InvalidArgument(_) | E::NotFound => gone(),
        e => e.into(),
    })
}

/// The server may already have this one.
fn sent(row: &PendingItems) -> bool {
    row.write.state == "sent"
}

/// The chosen writes and every later one that builds on them. A file can't
/// be uploaded to a folder that was never created, nor an edit of a version
/// that never existed.
fn dependents(rows: &[PendingItems], chosen: &BTreeSet<u64>) -> Vec<PendingItems> {
    let mut created = BTreeSet::new();
    let mut edited = BTreeSet::new();
    let mut out: Vec<PendingItems> = Vec::new();
    for row in rows.iter().filter(|r| !r.write.recovery_only) {
        let depends = row.nodes.iter().any(|id| created.contains(id))
            || row.created.iter().any(|(_, dir)| created.contains(dir))
            || row.content.iter().any(|id| edited.contains(id));
        if depends || chosen.contains(&row.write.intent) {
            created.extend(row.created.iter().map(|(id, _)| *id));
            edited.extend(row.content.iter().copied());
            out.push(row.clone());
        }
    }
    out
}

/// One folder on this device that mirrors the home space.
struct Local {
    db: Rc<Index>,
    root: Option<Arc<Root>>,
    bases: BTreeMap<NodeId, Base>,
}
impl Local {
    /// The visible folder still holds exactly this version.
    fn holds(&self, (node, version): &(NodeId, VersionId)) -> bool {
        self.root.as_ref().is_some_and(|root| {
            self.bases.get(node).is_some_and(|base| {
                base.version == Some(*version) && root.unchanged(&base.path, base.stamp).is_ok()
            })
        })
    }

    /// As above for a document, whose edits have no file version.
    fn holds_text(&self, node: &NodeId, hash: &[u8; 32]) -> bool {
        self.root.as_ref().is_some_and(|root| {
            self.bases.get(node).is_some_and(|base| {
                base.hash == Some(*hash) && root.unchanged(&base.path, base.stamp).is_ok()
            })
        })
    }
}

/// Without its upload, an edited file no longer differs from the mirror's
/// records, and the next pass would replace it with the older version in
/// Drive. Move the edit to Recovered first. New files need no such care,
/// since the mirror keeps local files whose Drive item disappears.
fn keep_edits(locals: &[Local], plan: &[PendingItems]) -> Result<()> {
    let created: BTreeSet<_> = plan.iter().flat_map(|r| &r.created).map(|c| c.0).collect();
    let edited: BTreeSet<_> = plan
        .iter()
        .flat_map(|r| &r.content)
        .filter(|id| !created.contains(id))
        .collect();
    for local in locals {
        for base in edited.iter().filter_map(|id| local.bases.get(id)) {
            // An unmounted disk must be back first, or its edit would be lost.
            let root = local.root.as_ref().ok_or(Error::Detached)?;
            let (action, file) = if root.absent(&base.path)? {
                ("", String::new())
            } else {
                ("removed", root.recover(&base.path, base.stamp)?)
            };
            let detail = match local.db.location() {
                Some(location) if !file.is_empty() => format!("{}: {file}", location.name),
                _ => file,
            };
            local.db.remove(&[base.id], action, &base.path, &detail)?;
        }
    }
    Ok(())
}

/// Everything a cancellation needs to run beside other commands. Saving a
/// large file takes a while.
struct Cancellation {
    sync: Sync,
    db: Rc<Index>,
    intent: u64,
    home: Option<SpaceId>,
    /// The main folder. Its Recovered Files take whatever only the queue has.
    main: Option<Binding>,
    mirrors: Vec<(Rc<Index>, Binding)>,
    scopes: BTreeMap<SpaceId, NodeId>,
}

/// The visible IDs of items whose last change was dropped.
#[derive(Default)]
pub(super) struct Dropped {
    created: Vec<NodeId>,
    edited: Vec<NodeId>,
}

impl Cancellation {
    async fn run(self) -> Result<Dropped> {
        let writes = self.sync.pending_writes().await?;
        let (space, first) = writes
            .into_iter()
            .find(|(_, w)| w.intent == self.intent && cancellable(w))
            .ok_or_else(gone)?;
        // The mirror already moved on from a change kept only for recovery.
        let mut locals = Vec::new();
        if self.home == Some(space) && !first.recovery_only {
            for (db, binding) in &self.mirrors {
                locals.push(Local {
                    db: db.clone(),
                    root: Root::open(binding.clone()).ok(),
                    bases: db.bases()?,
                });
            }
        }
        // Another save can build on this one while its content is copied.
        let mut seen = BTreeSet::new();
        let mut copies = Vec::new();
        let plan = loop {
            let rows = self.sync.pending_items(space).await?;
            let plan = if first.recovery_only {
                let chosen = |r: &PendingItems| r.write.intent == self.intent;
                rows.into_iter().filter(chosen).collect()
            } else {
                dependents(&rows, &BTreeSet::from([self.intent]))
            };
            if plan.is_empty() || plan.iter().any(sent) {
                return Err(gone());
            }
            let mut complete = true;
            for row in &plan {
                if !seen.insert(row.write.intent) {
                    continue;
                }
                complete = false;
                let held = |v| locals.iter().any(|l| l.holds(v));
                if row.versions.is_empty() || !row.versions.iter().all(held) {
                    let mut saved = self.save(space, row).await?;
                    if row.versions.is_empty() {
                        saved.retain(|(_, file)| {
                            let held = |l: &Local, id| l.holds_text(id, &file.hash);
                            !row.content
                                .iter()
                                .any(|id| locals.iter().any(|l| held(l, id)))
                        });
                    }
                    copies.extend(saved);
                }
            }
            if complete {
                break plan;
            }
        };
        // Nothing left the queue so far. A failure from here on can only
        // leave an extra copy behind.
        keep_edits(&locals, &plan)?;
        for (name, file) in copies {
            let kept = file.recover(&name).map_err(unsaved)?;
            let _ = self.db.events(&[("removed", &name, 0, &kept)]);
        }
        let mut dropped = Dropped::default();
        let scope = (self.home != Some(space)).then(|| {
            let root = self.scopes.get(&space).copied();
            root.unwrap_or_else(|| mounts::root_id(space))
        });
        for row in plan.iter().rev() {
            discarded(
                self.sync
                    .discard_pending_write(space, row.write.intent)
                    .await,
            )?;
            for node in &row.nodes {
                let visible = scope.map_or(*node, |root| mounts::project(root, space, *node));
                // The history can't undo what already happened.
                let _ = self.db.upload_cancelled(&visible, row.write.created_ms);
                if row.created.iter().any(|(id, _)| id == node) {
                    dropped.created.push(visible);
                } else if row.content.contains(node) {
                    dropped.edited.push(visible);
                }
            }
        }
        Ok(dropped)
    }

    /// Copy the content of one write out of the queue. It isn't visible
    /// before all others were copied as well.
    async fn save(&self, space: SpaceId, row: &PendingItems) -> Result<Vec<(String, Download)>> {
        use fsync_client::Error as E;
        let intent = row.write.intent;
        // A person needs the text of a document, not its stored form.
        let text = match self.sync.pending_document(space, intent).await {
            Ok(content) => Some(content.text()),
            Err(E::NotFound) => None,
            Err(e) => return Err(e.into()),
        };
        let mut files: Vec<Copy> = Vec::new();
        let mut fault = None;
        let mut root = None;
        let named = self
            .sync
            .stream_pending_files(space, intent, async |index, bytes| {
                let write = async {
                    if index == files.len() {
                        if root.is_none() {
                            root = Some(self.recovered_files()?);
                        }
                        files.extend(root.as_ref().map(|r: &Arc<Root>| r.copy()).transpose()?);
                    }
                    let bytes = text.as_ref().map_or(bytes, |text| text.as_bytes());
                    files
                        .get_mut(index)
                        .ok_or(Error::Changed)?
                        .write(bytes)
                        .await
                };
                write.await.map_err(|e| {
                    fault = Some(e);
                    E::Host(HostError::Cancelled)
                })
            })
            .await;
        if let Some(e) = fault {
            return Err(unsaved(e));
        }
        let named = named.map_err(|e| match e {
            E::NotFound => gone(),
            e => e.into(),
        })?;
        let mut out = Vec::with_capacity(files.len());
        for ((name, _), file) in named.into_iter().zip(files) {
            let name = match name.strip_suffix(".document.json") {
                Some(name) if text.is_some() && crate::documents::is_document_name(name) => {
                    name.into()
                }
                Some(name) if text.is_some() => format!("{name}.txt"),
                _ => name,
            };
            let file = file.finish(row.write.created_ms).await.map_err(unsaved)?;
            out.push((name, file));
        }
        Ok(out)
    }

    fn recovered_files(&self) -> Result<Arc<Root>> {
        let binding = self.main.clone().ok_or_else(|| {
            message("Finish setting up the offline folder first. It keeps a copy of this change.")
        })?;
        Root::open(binding)
    }
}

/// Say that nothing was lost. The person can fix the disk and try again.
fn unsaved(e: Error) -> Error {
    match e {
        Error::Io(e) => message(format!(
            "Drive couldn’t save a copy to Recovered Files, so it kept the upload. Free up space on this device and try again. {e}"
        )),
        e => e,
    }
}

impl Worker {
    /// The main folder and every linked one.
    fn mirrors(&self) -> Result<Vec<(Rc<Index>, Binding)>> {
        let profile = self.profile()?;
        let mut out = Vec::new();
        if let Some(binding) = profile.binding {
            out.push((self.db.clone(), binding));
        }
        for loc in &profile.locations {
            out.push((self.db.scoped(loc), loc.binding.clone()));
        }
        Ok(out)
    }

    /// The reply follows once the content is safe and the queue is free.
    pub(super) fn cancel_upload(&mut self, id: u64, intent: u64) -> Result<()> {
        self.phase_is(&["ready", "folder"])?;
        self.session()?;
        self.cancels.push_back((id, intent));
        if self.scanning {
            // The mirror reads the same files. Stop it first.
            self.control.interrupt();
        } else {
            self.next_cancel()?;
        }
        Ok(())
    }

    pub(super) fn next_cancel(&mut self) -> Result<()> {
        if self.cancelling || self.scanning {
            return Ok(());
        }
        let Some((id, intent)) = self.cancels.pop_front() else {
            return Ok(());
        };
        let job = match self.cancellation(intent) {
            Ok(job) => job,
            Err(e) => return Ok(self.respond(id, Err(e))?),
        };
        self.cancelling = true;
        let tx = self.tx.clone();
        tokio::task::spawn_local(async move {
            let _ = tx.send(Notice::Cancelled(id, job.run().await));
        });
        Ok(())
    }

    fn cancellation(&self, intent: u64) -> Result<Cancellation> {
        self.phase_is(&["ready", "folder"])?;
        let anchors = self.items.iter().filter_map(|i| Some((i.mount?, i.id)));
        let mut scopes: BTreeMap<_, _> = anchors.collect();
        scopes.extend(self.mounts.scopes());
        Ok(Cancellation {
            sync: self.session()?.clone(),
            db: self.db.clone(),
            intent,
            home: self.home.as_ref().map(Space::id),
            main: self.profile()?.binding,
            mirrors: self.mirrors()?,
            scopes,
        })
    }

    pub(super) fn cancelled(&mut self, id: u64, result: Result<Dropped>) -> Result<()> {
        self.cancelling = false;
        self.schedule(Duration::ZERO);
        let reply = result.map(|dropped| {
            self.detail = None;
            // The next listing shows the state before the cancelled change.
            // Don't report that as somebody else's edit or removal.
            for (ids, action) in [(dropped.edited, "upload"), (dropped.created, "trashed")] {
                let at = Instant::now();
                self.recorded
                    .extend(ids.into_iter().map(|id| (id, (action, at))));
            }
            json!({})
        });
        self.next_cancel()?;
        self.emit_status(true)?;
        self.respond(id, reply)?;
        Ok(())
    }

    /// The mirror moves a deleted file to Trash once its upload finished. An
    /// upload that doesn't fit never does, so cancel it instead. The caller
    /// has checked that no deletion is waiting for a review.
    pub(super) async fn drop_removed_uploads(&mut self) -> Result<()> {
        let sync = self.session()?.clone();
        let home = self.space()?.id();
        let rows = sync.pending_items(home).await?;
        if !rows.iter().any(|r| {
            cancellable(&r.write) && r.write.blocked == Some(ProtoErrorCode::QuotaExceeded)
        }) {
            return Ok(());
        }
        // Only consider files that exist nowhere else.
        let new: BTreeSet<_> = rows
            .iter()
            .filter(|r| !sent(r) && !r.write.recovery_only)
            .flat_map(|r| &r.created)
            .map(|c| c.0)
            .collect();
        let confirmed = match &*self.control.choice.borrow() {
            Some((_, true)) => self.control.choice_location.get(),
            _ => None,
        };
        let mut missing = BTreeMap::new();
        for (db, binding) in self.mirrors()? {
            // Deletions in a linked folder always need a review.
            if db.location().is_some_and(|l| confirmed != Some(l.id)) {
                continue;
            }
            let Ok(root) = Root::open(binding) else {
                continue;
            };
            for base in db.bases()?.into_values().filter(|b| new.contains(&b.id)) {
                if root.absent(&base.path)? {
                    missing.insert(base.id, base.path);
                }
            }
        }
        let chosen = rows
            .iter()
            .filter(|r| r.nodes.iter().any(|id| missing.contains_key(id)))
            .map(|r| r.write.intent)
            .collect();
        let plan = dependents(&rows, &chosen);
        // Anything else here is still wanted. The person can cancel that.
        let only_missing = |r: &PendingItems| {
            !sent(r) && !r.other && r.nodes.iter().all(|id| missing.contains_key(id))
        };
        if plan.is_empty() || !plan.iter().all(only_missing) {
            self.vanished = None;
            return Ok(());
        }
        // An editor may be replacing the file right now.
        let key: Vec<_> = plan.iter().map(|r| r.write.intent).collect();
        match &self.vanished {
            Some((seen, since)) if *seen == key => {
                if since.elapsed() < Duration::from_secs(3) {
                    self.schedule(Duration::from_secs(1));
                    return Ok(());
                }
            }
            _ => {
                self.vanished = Some((key, Instant::now()));
                self.schedule(Duration::from_secs(1));
                return Ok(());
            }
        }
        self.vanished = None;
        self.schedule(Duration::ZERO);
        let mut marked = BTreeSet::new();
        for row in plan.iter().rev() {
            use fsync_client::Error as E;
            match sync.discard_pending_write(home, row.write.intent).await {
                Ok(()) => {}
                // It was sent after all. The usual deletion follows.
                Err(E::InvalidArgument(_) | E::NotFound) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
            for id in &row.nodes {
                if self.db.upload_cancelled(id, row.write.created_ms)? {
                    marked.insert(*id);
                }
            }
        }
        let cancelled: BTreeSet<_> = plan.iter().flat_map(|r| &r.nodes).collect();
        let events: Vec<_> = missing
            .iter()
            .filter(|(id, _)| cancelled.contains(id) && !marked.contains(id))
            .map(|(_, path)| ("cancelled", path.as_str(), 0, ""))
            .collect();
        self.db.events(&events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(intent: u64, created: &[(u8, u8)], content: &[u8]) -> PendingItems {
        let id = |n: u8| NodeId::from_bytes(&[n; 16]).unwrap();
        PendingItems {
            write: PendingWrite {
                intent,
                label: String::new(),
                state: "queued".into(),
                blocked: None,
                recovery_only: false,
                pending_bytes: 0,
                staged_files: 0,
                created_ms: 0,
            },
            created: created.iter().map(|(n, p)| (id(*n), id(*p))).collect(),
            content: content.iter().map(|n| id(*n)).collect(),
            versions: vec![],
            nodes: created
                .iter()
                .map(|(n, _)| id(*n))
                .chain(content.iter().map(|n| id(*n)))
                .collect(),
            other: false,
        }
    }

    #[test]
    fn later_writes_follow_the_folder_or_version_they_need() {
        let rows = [
            row(1, &[(10, 1)], &[]),
            row(2, &[(11, 10)], &[11]),
            row(3, &[], &[20]),
            row(4, &[], &[11]),
            row(5, &[(12, 1)], &[12]),
            row(6, &[], &[20]),
        ];
        let plan = |n: u64| -> Vec<u64> {
            dependents(&rows, &BTreeSet::from([n]))
                .iter()
                .map(|r| r.write.intent)
                .collect()
        };
        assert_eq!(plan(1), [1, 2, 4]);
        assert_eq!(plan(2), [2, 4]);
        assert_eq!(plan(3), [3, 6]);
        assert_eq!(plan(5), [5]);
    }
}
