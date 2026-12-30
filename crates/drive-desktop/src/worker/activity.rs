//! Merge completed File Provider requests, explicit transfers and changes
//! to online-only entries into the mirror's local, bounded journal.
use super::*;
use crate::{
    disk::{child, leaf},
    finder::Query,
    mirror::Progress,
};
use fsync_tree::ROOT;
use std::path::Path;

pub(super) struct FinderJob {
    pub transfer: fsync_client::Transfer,
    kind: &'static str,
    path: String,
    total: u64,
    node: Option<NodeId>,
}

impl FinderJob {
    pub fn new(
        items: &[Item],
        query: &Query,
        file: Option<&Path>,
        transfer: fsync_client::Transfer,
    ) -> Self {
        let lookup = |id| items.iter().find(|v| v.id == id);
        let path = |id| lookup(id).map(|v| v.path.clone()).unwrap_or_default();
        let mut job = Self {
            transfer,
            kind: "",
            path: String::new(),
            total: 0,
            node: None,
        };
        match query {
            Query::Fetch { node, .. } => {
                job.kind = "download";
                if let Some(item) = lookup(*node) {
                    job.path = item.path.clone();
                    job.total = item.size;
                }
            }
            Query::Write { node, .. } => {
                job.kind = "upload";
                job.path = path(*node);
            }
            Query::Create {
                parent,
                name,
                folder,
                ..
            } => {
                job.kind = if *folder { "created" } else { "upload" };
                job.path = child(&path(*parent), name);
            }
            Query::Move { parent, name, .. } => {
                job.kind = "moved";
                job.path = child(&path(*parent), name);
            }
            Query::Delete { node, .. } => {
                job.node = Some(*node);
                job.kind = "trashed";
                job.path = path(*node);
            }
            Query::Pin { nodes, on } if !nodes.is_empty() => {
                job.kind = if *on { "pinned" } else { "unpinned" };
                job.path = if nodes.len() == 1 {
                    path(nodes[0])
                } else {
                    format!("{} items", nodes.len())
                };
            }
            _ => {}
        }
        if job.kind == "upload" {
            job.total = file
                .and_then(|p| p.symlink_metadata().ok())
                .map_or(0, |m| m.len());
        }
        job
    }

    pub fn progress(&self) -> Option<Progress> {
        let p = self.transfer.progress();
        let bytes = match self.kind {
            "download" => p.delivered_bytes,
            "upload" => p.prepared_bytes,
            _ => return None,
        };
        Some(Progress {
            direction: self.kind,
            path: self.path.clone(),
            bytes,
            total: self.total,
        })
    }
}

impl Worker {
    pub(super) fn finder_completed(&mut self, job: FinderJob, reply: &Value) {
        if job.kind.is_empty() || reply.get("fault").is_some() {
            return;
        }
        let path = if job.path.is_empty() {
            reply["item"]["name"].as_str().unwrap_or_default()
        } else {
            &job.path
        };
        let bytes = reply["bytes"].as_u64().unwrap_or(job.total);
        let node = job
            .node
            .or_else(|| serde_json::from_value(reply["item"]["id"].clone()).ok());
        self.completed(job.kind, path, bytes, "Finder", node);
    }

    pub(super) fn completed(
        &mut self,
        kind: &'static str,
        path: &str,
        bytes: u64,
        detail: &str,
        node: Option<NodeId>,
    ) {
        if path.is_empty() || self.phase != "ready" || self.removed || self.creds.requested.get() {
            return;
        }
        if let Some(id) = node
            && matches!(kind, "upload" | "created" | "moved" | "trashed")
        {
            self.recorded.insert(id, (kind, Instant::now()));
        }
        // These operations have already committed. Never prompt a second
        // write because the independent history couldn't be saved.
        if let Err(e) = self
            .db
            .event(kind, path, bytes, detail, node.as_ref())
            .and_then(|()| self.activity())
        {
            self.detail = Some(e.public());
        }
    }

    /// A metadata refresh is not a download. The first full listing is a
    /// baseline, and changing the offline selection isn't a remote edit.
    pub(super) fn online_changes(&mut self, next: &[Item]) {
        if self.listing.is_none() || self.phase != "ready" {
            return;
        }
        self.recorded
            .retain(|_, (_, at)| at.elapsed() < Duration::from_secs(90));
        let mut previous: BTreeMap<_, _> = self.items.iter().map(|i| (i.id, i)).collect();
        let mut changes = std::collections::VecDeque::new();
        let mut add = |kind, path| {
            if changes.len() == 100 {
                changes.pop_front();
            }
            changes.push_back((kind, path, 0, ""));
        };
        for item in next {
            let old = previous.remove(&item.id);
            if item.id == ROOT || !item.available {
                continue;
            }
            if let Some(old) = old
                && old.starred != item.starred
            {
                add(
                    if item.starred { "starred" } else { "unstarred" },
                    item.path.as_str(),
                );
            }
            let kind = match old {
                None => "added",
                Some(old) if !old.available => continue,
                Some(old) if item.parent != old.parent || leaf(&item.path) != leaf(&old.path) => {
                    "receivedMove"
                }
                Some(old) if item.version != old.version => "updated",
                _ => continue,
            };
            let recorded = self.recorded.remove(&item.id);
            if item.selected
                || item.linked
                || recorded.is_some_and(|(action, _)| {
                    matches!(
                        (action, kind),
                        ("upload", "added" | "updated")
                            | ("created", "added")
                            | ("moved", "receivedMove")
                    )
                })
            {
                continue;
            }
            add(kind, item.path.as_str());
        }
        for item in previous.into_values() {
            if item.id != ROOT
                && item.available
                && !item.selected
                && !item.linked
                && !matches!(self.recorded.remove(&item.id), Some(("trashed", _)))
            {
                add("noLongerVisible", item.path.as_str());
            }
        }
        if changes.is_empty() {
            return;
        }
        if let Err(error) = self.db.events(changes.make_contiguous()) {
            self.detail = Some(error.public());
        }
    }
}
