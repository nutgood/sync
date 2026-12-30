//! Cancel queued writes that the server refuses, usually because the account
//! is full. They hold up every later change in their space. The queue can
//! hold the only copy of a file, so its content is saved locally first. The
//! same goes for everything still queued when this device disconnects without
//! being able to send it.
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
/// Drive. That pass also moves new files to Recovered, but it may never run
/// while sync is paused. Move both before the queue forgets them. `folder`
/// tells whether a new file is safe where it is if it can't be moved now.
fn keep_local(locals: &[Local], plan: &[PendingItems], folder: bool) -> Result<()> {
    let created: BTreeSet<_> = plan.iter().flat_map(|r| &r.created).map(|c| c.0).collect();
    let content: BTreeSet<_> = plan.iter().flat_map(|r| &r.content).collect();
    for local in locals {
        for base in content.iter().filter_map(|id| local.bases.get(id)) {
            let moved = match &local.root {
                Some(root) if root.absent(&base.path)? => Ok(None),
                Some(root) => root.recover(&base.path, base.stamp).map(Some),
                // An unmounted disk must be back first, or its edit would be lost.
                None => Err(Error::Detached),
            };
            let (action, file) = match moved {
                Ok(Some(file)) => ("removed", file),
                Ok(None) => ("", String::new()),
                // It was edited or locked since, or its disk is away. The
                // queued version was copied, and the mirror keeps this one.
                Err(_) if folder && created.contains(&base.id) => continue,
                Err(e) => return Err(e),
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

/// Copying a large file takes a while, so it runs beside other commands.
/// Only one runs at a time.
pub(super) struct Export {
    /// The requests waiting for it. A repeated one gets the same answer.
    replies: Vec<u64>,
    task: Task,
}
#[derive(Clone, Copy, PartialEq)]
enum Task {
    Cancel(u64),
    /// Save everything this device may never send before it disconnects.
    Rescue,
}

struct Exporter {
    sync: Sync,
    db: Rc<Index>,
    home: Option<SpaceId>,
    /// The main folder. Its Recovered Files take whatever only the queue has.
    main: Option<Binding>,
    mirrors: Vec<(Rc<Index>, Binding)>,
    scopes: BTreeMap<SpaceId, NodeId>,
    /// The visible folder outlives the account on this device.
    folder: bool,
}

/// What a disconnect has to tell the person first.
#[derive(Default)]
pub(super) struct Rescued {
    saved: usize,
    failed: usize,
    reason: Option<String>,
}

pub(super) enum Rescue {
    Unneeded,
    /// The reply follows.
    Started,
    Unreadable(Value),
}

/// The app shows this instead of signing out. Without a number of failed
/// copies, Drive couldn't even read the queue.
fn held(saved: usize, failed: usize, reason: Option<String>) -> Value {
    json!({"held":{"saved":saved,"failed":failed,"reason":reason}})
}

/// The visible IDs of items whose last change was dropped.
#[derive(Default)]
pub(super) struct Dropped {
    created: Vec<NodeId>,
    edited: Vec<NodeId>,
}

impl Exporter {
    fn locals(&self) -> Result<Vec<Local>> {
        let mirrors = self.mirrors.iter();
        mirrors
            .map(|(db, binding)| {
                Ok(Local {
                    db: db.clone(),
                    root: Root::open(binding.clone()).ok(),
                    bases: db.bases()?,
                })
            })
            .collect()
    }

    async fn cancel(self, intent: u64) -> Result<Dropped> {
        let writes = self.sync.pending_writes().await?;
        let (space, first) = writes
            .into_iter()
            .find(|(_, w)| w.intent == intent && cancellable(w))
            .ok_or_else(gone)?;
        // The mirror already moved on from a change kept only for recovery.
        let locals = if self.home == Some(space) && !first.recovery_only {
            self.locals()?
        } else {
            Vec::new()
        };
        // Another save can build on this one while its content is copied.
        let mut seen = BTreeSet::new();
        let mut copies = Vec::new();
        let plan = loop {
            let rows = self.sync.pending_items(space).await?;
            let plan = if first.recovery_only {
                let chosen = |r: &PendingItems| r.write.intent == intent;
                rows.into_iter().filter(chosen).collect()
            } else {
                dependents(&rows, &BTreeSet::from([intent]))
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
                copies.extend(self.missing(space, row, &locals).await?);
            }
            if complete {
                break plan;
            }
        };
        // Nothing left the queue so far. A failure from here on can only
        // leave an extra copy behind.
        keep_local(&locals, &plan, self.folder)?;
        self.publish(copies)?;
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

    /// Copy what no local folder holds.
    async fn missing(
        &self,
        space: SpaceId,
        row: &PendingItems,
        locals: &[Local],
    ) -> Result<Vec<(String, Download)>> {
        let held = |v| locals.iter().any(|l| l.holds(v));
        if !row.versions.is_empty() && row.versions.iter().all(held) {
            return Ok(Vec::new());
        }
        let mut saved = self.save(space, row).await?;
        if row.versions.is_empty() {
            saved.retain(|(_, file)| {
                let held = |l: &Local, id| l.holds_text(id, &file.hash);
                !row.content
                    .iter()
                    .any(|id| locals.iter().any(|l| held(l, id)))
            });
        }
        Ok(saved)
    }

    fn publish(&self, copies: Vec<(String, Download)>) -> Result<()> {
        for (name, file) in copies {
            let kept = file.recover(&name).map_err(unsaved)?;
            let _ = self.db.events(&[("removed", &name, 0, &kept)]);
        }
        Ok(())
    }

    /// Copy every write that wasn't copied before. The queue stays as it is,
    /// so signing in again can still send it.
    async fn rescue(self) -> Result<Rescued> {
        let kept = self.db.kept()?;
        let locals = if self.folder {
            self.locals()?
        } else {
            Vec::new()
        };
        let writes = self.sync.pending_writes().await?;
        let spaces: BTreeSet<_> = writes.into_iter().map(|(space, _)| space).collect();
        let mut out = Rescued::default();
        for space in spaces {
            let locals = if self.home == Some(space) {
                &locals[..]
            } else {
                &[]
            };
            for row in self.sync.pending_items(space).await? {
                let intent = row.write.intent;
                if kept.contains(&intent) {
                    continue;
                }
                // A failed copy must not keep the others from being saved.
                let saved = async {
                    let copies = self.missing(space, &row, locals).await?;
                    if copies.is_empty() {
                        return Ok::<_, Error>(false);
                    }
                    self.publish(copies)?;
                    self.db.keep(intent)?;
                    Ok(true)
                };
                match saved.await {
                    Ok(saved) => out.saved += usize::from(saved),
                    Err(e) => {
                        let rows = self.sync.pending_items(space).await?;
                        if rows.iter().any(|r| r.write.intent == intent) {
                            out.failed += 1;
                            out.reason.get_or_insert(e.public());
                        }
                    }
                }
            }
        }
        Ok(out)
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
            "Drive couldn’t save a copy to Recovered Files, so it kept the change in its queue. Free up space on this device and try again. {e}"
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
        self.export(id, Task::Cancel(intent))
    }

    fn export(&mut self, id: u64, task: Task) -> Result<()> {
        let mut known = self.exporting.iter_mut().chain(&mut self.exports);
        if let Some(export) = known.find(|e| e.task == task) {
            export.replies.push(id);
            return Ok(());
        }
        self.exports.push_back(Export {
            replies: vec![id],
            task,
        });
        if self.scanning {
            // The mirror reads the same files. Stop it first.
            self.control.interrupt();
        }
        self.next_export()
    }

    pub(super) fn next_export(&mut self) -> Result<()> {
        while self.exporting.is_none() && !self.scanning {
            let Some(export) = self.exports.pop_front() else {
                break;
            };
            let allowed = match export.task {
                Task::Cancel(_) => self.phase_is(&["ready", "folder"]),
                Task::Rescue => Ok(()),
            };
            let job = match allowed.and_then(|()| self.exporter()) {
                Ok(job) => job,
                Err(e) => {
                    self.answer(export, Err(e))?;
                    continue;
                }
            };
            let task = export.task;
            self.exporting = Some(export);
            let tx = self.tx.clone();
            tokio::task::spawn_local(async move {
                let _ = tx.send(match task {
                    Task::Cancel(intent) => Notice::Cancelled(job.cancel(intent).await),
                    Task::Rescue => Notice::Rescued(job.rescue().await),
                });
            });
        }
        Ok(())
    }

    fn answer(&self, export: Export, reply: Result<Value>) -> Result<()> {
        let reply = reply.map_err(|e| self.explain(&e));
        for id in export.replies {
            self.respond(id, reply.clone().map_err(message))?;
        }
        Ok(())
    }

    fn exporter(&self) -> Result<Exporter> {
        let profile = self.profile()?;
        let anchors = self.items.iter().filter_map(|i| Some((i.mount?, i.id)));
        let mut scopes: BTreeMap<_, _> = anchors.collect();
        scopes.extend(self.mounts.scopes());
        Ok(Exporter {
            sync: self.session()?.clone(),
            db: self.db.clone(),
            home: self.home.as_ref().map(Space::id).or(profile.space),
            main: profile.binding,
            mirrors: self.mirrors()?,
            scopes,
            folder: self.keeps_folder,
        })
    }

    /// The blocked writes being cancelled, for the app to show.
    pub(super) fn cancelling(&self) -> Vec<u64> {
        let exports = self.exporting.iter().chain(&self.exports);
        exports
            .filter_map(|e| match e.task {
                Task::Cancel(intent) => Some(intent),
                Task::Rescue => None,
            })
            .collect()
    }

    pub(super) fn cancelled(&mut self, result: Result<Dropped>) -> Result<()> {
        let export = self.exporting.take();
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
        self.next_export()?;
        self.emit_status(true)?;
        export.map_or(Ok(()), |export| self.answer(export, reply))
    }

    /// This device can't send its queue, now or perhaps ever. Another device
    /// removed it, it lacks the key, or nobody is signed in.
    pub(super) fn stranded(&self) -> bool {
        self.removed || !matches!(self.phase, "ready" | "folder")
    }

    /// A copy can finish after sign-in. Only report writes at risk if
    /// this device still cannot send them.
    pub(super) async fn refresh_unsaved(&mut self) {
        self.unsaved = match &self.conn {
            Some(sync) if !self.done && self.stranded() => {
                if sync.status().pending_batches > 0 {
                    self.unsaved().await.ok()
                } else {
                    Some(0)
                }
            }
            _ => None,
        };
    }

    /// The queued writes that would be lost with this device's data.
    pub(super) async fn unsaved(&self) -> Result<usize> {
        let Some(sync) = &self.conn else {
            return Ok(0);
        };
        let writes = sync.pending_writes().await?;
        let kept = self.db.kept()?;
        Ok(writes
            .iter()
            .filter(|(_, w)| !kept.contains(&w.intent))
            .count())
    }

    /// Before a disconnect that can't wait for the queue.
    pub(super) async fn rescue(&mut self, id: u64) -> Result<Rescue> {
        if self.phase == "opening"
            && let Err(e) = self.open().await
        {
            // The queue is in there. Don't sign out as if it were empty.
            return Ok(Rescue::Unreadable(held(0, 0, Some(e.public()))));
        }
        match self.unsaved().await {
            Ok(0) => Ok(Rescue::Unneeded),
            Ok(_) => {
                self.export(id, Task::Rescue)?;
                Ok(Rescue::Started)
            }
            Err(e) => Ok(Rescue::Unreadable(held(0, 0, Some(e.public())))),
        }
    }

    pub(super) async fn rescued(&mut self, result: Result<Rescued>) -> Result<()> {
        let export = self.exporting.take();
        let reply = match result {
            Ok(out) if out.saved == 0 && out.failed == 0 => {
                if self.stranded() {
                    // Nothing was lost, so finish what the person asked for.
                    self.sign_out().await.map(|()| json!({}))
                } else {
                    Err(message("Drive is connected again. Check Activity first."))
                }
            }
            Ok(out) => Ok(held(out.saved, out.failed, out.reason)),
            Err(e) => Ok(held(0, 0, Some(e.public()))),
        };
        self.refresh_unsaved().await;
        self.next_export()?;
        self.emit_status(true)?;
        export.map_or(Ok(()), |export| self.answer(export, reply))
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
