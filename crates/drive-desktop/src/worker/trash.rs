//! Bind permanent removal to the exact list previewed on this Mac. A new
//! deletion on another device is never swept into an existing confirmation.
use super::*;
use fsync_client::{NodeInfo, NodeKind};

fn snapshot(rows: &[NodeInfo]) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    for row in rows {
        hash.update(&serde_json::to_vec(&(
            row.id,
            &row.name,
            row.parent,
            row.version,
            row.mount,
        ))?);
    }
    Ok(hash.finalize().to_hex().to_string())
}

impl Worker {
    pub(super) async fn trash_items(&self) -> Result<Value> {
        self.phase_is(&["ready"])?;
        let rows = self.space()?.directory().await?.trash_roots().await?;
        let items: Vec<_> = rows.iter().map(|r| json!({
            "id":r.id,"name":r.name,"folder":r.kind==NodeKind::Folder, "shortcut":r.mount.is_some()
        })).collect();
        Ok(json!({"items":items, "snapshot":snapshot(&rows)?}))
    }

    fn require_trash_access(&self) -> Result<()> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync before deleting permanently."));
        }
        if self.scanning || self.transfer.is_some() {
            return Err(message("Let the current transfer finish, then try again."));
        }
        // The SDK permits a quota-blocked queue if it has no affected files.
        Ok(())
    }

    pub(super) async fn preview_trash(
        &mut self,
        node: Option<NodeId>,
        expected: &str,
    ) -> Result<Value> {
        self.trash_plan = None;
        self.require_trash_access()?;
        let space = self.space()?;
        let rows = space.directory().await?.trash_roots().await?;
        if snapshot(&rows)? != expected || node.is_some_and(|id| !rows.iter().any(|r| r.id == id)) {
            return Err(message(
                "Trash changed. Reload it and review the items again.",
            ));
        }
        let roots: Vec<_> = rows
            .into_iter()
            .filter(|r| node.is_none_or(|id| r.id == id))
            .map(|r| r.id)
            .collect();
        let plan = space.preview_trash(&roots).await?;
        let preview = json!({"confirmation":hex::encode(plan.id()), "count":plan.items(), "shortcuts":plan.shortcuts()});
        self.trash_plan = Some((plan, Instant::now()));
        Ok(json!({"deletion":preview}))
    }

    pub(super) async fn discard_trash(&mut self, confirmation: &str) -> Result<()> {
        let (plan, _) = self
            .trash_plan
            .take()
            .filter(|(plan, when)| {
                when.elapsed() < Duration::from_secs(300) && hex::encode(plan.id()) == confirmation
            })
            .ok_or_else(|| message("Review Trash again before deleting permanently."))?;
        self.require_trash_access()?;
        let result = self.space()?.discard_trash(plan).await;
        self.schedule(Duration::ZERO);
        // Even an incomplete deletion can free the space a write waits for.
        self.space_freed()?;
        result?;
        Ok(())
    }
}
