//! Cancel queued writes that the server refuses, usually because the account
//! is full. They hold up every later change in their space.
use super::*;
use fsync_client::{PendingItems, PendingWrite, ProtoErrorCode};
use std::collections::BTreeSet;

pub(super) fn cancellable(write: &PendingWrite) -> bool {
    write.state == "blocked" && !write.recovery_only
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

impl Worker {
    /// The main folder and every linked one.
    fn mirrors(&self) -> Result<Vec<(Rc<Index>, crate::disk::Binding)>> {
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

    pub(super) async fn cancel_upload(&mut self, intent: u64) -> Result<()> {
        self.phase_is(&["ready", "folder"])?;
        let gone = || message("This change is no longer blocked. Check the list again.");
        let sync = self.session()?.clone();
        let writes = sync.pending_writes().await?;
        let (space, _) = writes
            .iter()
            .find(|(_, w)| w.intent == intent && cancellable(w))
            .ok_or_else(gone)?;
        let rows = sync.pending_items(*space).await?;
        let plan = dependents(&rows, &BTreeSet::from([intent]));
        if plan.is_empty() || plan.iter().any(sent) {
            return Err(gone());
        }
        if self.home.as_ref().is_some_and(|home| home.id() == *space) {
            self.keep_edits(&plan)?;
        }
        self.schedule(Duration::ZERO);
        for row in plan.iter().rev() {
            sync.discard_pending_write(*space, row.write.intent).await?;
        }
        self.detail = None;
        Ok(())
    }

    /// Without its upload, an edited file no longer differs from the mirror's
    /// records, and the next pass would replace it with the older version in
    /// Drive. Move the edit to Recovered first. New files need no such care,
    /// since the mirror keeps local files whose Drive item disappears.
    fn keep_edits(&self, plan: &[PendingItems]) -> Result<()> {
        let created: BTreeSet<_> = plan.iter().flat_map(|r| &r.created).map(|c| c.0).collect();
        let edited: BTreeSet<_> = plan
            .iter()
            .flat_map(|r| &r.content)
            .filter(|id| !created.contains(id))
            .collect();
        if edited.is_empty() {
            return Ok(());
        }
        for (db, binding) in self.mirrors()? {
            let bases = db.bases()?;
            let mut rows = bases.values().filter(|b| edited.contains(&b.id)).peekable();
            if rows.peek().is_none() {
                continue;
            }
            // An unmounted disk must be back first, or its edit would be lost.
            let root = Root::open(binding)?;
            for base in rows {
                let (action, file) = if root.absent(&base.path)? {
                    ("", String::new())
                } else {
                    ("removed", root.recover(&base.path, base.stamp)?)
                };
                db.remove(&[base.id], action, &base.path, &file)?;
            }
        }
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
        for row in plan.iter().rev() {
            use fsync_client::Error as E;
            match sync.discard_pending_write(home, row.write.intent).await {
                Ok(()) => {}
                // It was sent after all. The usual deletion follows.
                Err(E::InvalidArgument(_) | E::NotFound) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
        let cancelled: BTreeSet<_> = plan.iter().flat_map(|r| &r.nodes).collect();
        let events: Vec<_> = missing
            .iter()
            .filter(|(id, _)| cancelled.contains(id))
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
