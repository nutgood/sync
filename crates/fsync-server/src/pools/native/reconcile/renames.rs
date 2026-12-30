//! Recognize an item under a new name, and settle on one spelling of a name
//! with volumes that ignore case.
use super::*;

/// Every item of an earlier receipt that now has exactly one other path.
/// Returns the new path first, in order. An inode number which could have
/// been reused needs more evidence. Otherwise a new item would take over the
/// history of a deleted one, which would then never appear in Trash.
pub(super) fn matching(previous: &History, disk: &Snapshot) -> Vec<(String, String)> {
    let mut missing = BTreeMap::new();
    let mut appeared = BTreeMap::new();
    for (path, prior) in previous {
        let ext = &prior.external;
        if !disk.contains_key(path) && !ext.identity.is_empty() {
            missing
                .entry((ext.folder, ext.identity.as_str()))
                .or_insert_with(Vec::new)
                .push(path.as_str());
        }
    }
    for (path, ext) in disk {
        if missing.contains_key(&(ext.folder, ext.identity.as_str()))
            && !previous.contains_key(path)
        {
            appeared
                .entry((ext.folder, ext.identity.as_str()))
                .or_insert_with(Vec::new)
                .push(path.as_str());
        }
    }
    // Size and time say nothing about a folder. One of its files has to be
    // inside the new one. Without any files there is no history to mix up.
    let kept = |old: &str, new: &str| {
        let inside = format!("{old}/");
        let mut files = previous
            .range(inside.clone()..)
            .take_while(|(path, _)| path.starts_with(&inside))
            .map(|(_, prior)| &prior.external)
            .filter(|ext| !ext.folder)
            .peekable();
        files.peek().is_none()
            || files.any(|ext| {
                appeared
                    .get(&(false, ext.identity.as_str()))
                    .into_iter()
                    .flatten()
                    .any(|path| tree::below(path, new).is_some() && disk[*path].follows(ext))
            })
    };
    let mut moves = vec![];
    for (key, old) in &missing {
        if let [old] = old.as_slice()
            && let Some([new]) = appeared.get(key).map(Vec::as_slice)
        {
            let (prior, ext) = (&previous[*old].external, &disk[*new]);
            if ext.follows(prior) || ext.folder && kept(old, new) {
                moves.push(((*new).to_owned(), (*old).to_owned()));
            }
        }
    }
    moves.sort();
    moves
}

/// Only a unique stage identity can follow a write to another name.
/// The caller also verifies the digest before accepting its receipt.
pub(super) fn moved_exports(
    intents: &[Writing],
    previous: &History,
    disk: &Snapshot,
) -> BTreeMap<String, String> {
    let missing: History = intents
        .iter()
        .filter(|i| !disk.contains_key(&i.path))
        .filter_map(|i| Some((i.path.clone(), i.receipt(i.staged.clone()?))))
        .collect();
    if missing.is_empty() {
        return BTreeMap::new();
    }
    matching(&missing, disk)
        .into_iter()
        .filter(|(new, _)| !previous.contains_key(new))
        .map(|(new, old)| (old, new))
        .collect()
}

impl Pass<'_> {
    /// Some volumes already find an item under the new name it was given in
    /// Sync, so it can't be published beside its earlier copy. Rename that
    /// copy in place. Leave two items which were created independently
    /// alone. Their names collide until someone renames one of them.
    /// Returns whether anything changed on the volume.
    pub(super) async fn respell(&mut self) -> Checked<bool> {
        let wanted: Vec<_> = self
            .view
            .live
            .iter()
            .filter(|(path, _)| {
                !self.disk.contains_key(*path) && !self.previous.contains_key(*path)
            })
            .map(|(path, item)| (path.clone(), item.id, item.kind == NodeKind::Folder))
            .collect();
        if wanted.is_empty() {
            return Ok(false);
        }
        // Names by identity. They stay valid while folders above change.
        let listed: BTreeMap<_, _> = self
            .disk
            .iter()
            .filter(|(path, _)| !self.view.live.contains_key(*path))
            .map(|(path, ext)| {
                let name = path.rsplit('/').next().unwrap_or(path);
                (ext.identity.clone(), name.to_owned())
            })
            .collect();
        if listed.is_empty() {
            return Ok(false);
        }
        let places: BTreeMap<_, _> = wanted.iter().map(|(path, id, _)| (*id, path)).collect();
        // Items which were also renamed outside have no receipt there yet.
        let renamed: BTreeMap<_, _> = self
            .previous
            .iter()
            .filter(|(path, _)| !self.disk.contains_key(*path))
            .map(|(_, prior)| (prior.node, prior.external.clone()))
            .collect();
        let mut changed = false;
        for (path, id, folder) in &wanted {
            let (parent, _) = tree::parts(path)?;
            if self.disk.contains_key(path)
                || !parent.is_empty() && !self.disk.contains_key(parent)
                || self.covers(path)
            {
                continue;
            }
            let found = match self.tree.occupant(path).await {
                Ok(Some(found)) => found,
                Ok(None) => continue,
                // The export below reports it.
                Err(e) if e.local() => continue,
                Err(e) => return Err(e),
            };
            let Some(name) = listed.get(&found) else {
                continue;
            };
            let old = tree::child(parent, name)?;
            let Some(ext) = self
                .disk
                .get(&old)
                .filter(|ext| ext.identity == found && ext.folder == *folder)
                .cloned()
            else {
                continue;
            };
            if self.view.live.contains_key(&old) || self.covers(&old) {
                continue;
            }
            let ours = match self.previous.get(&old).map(|prior| prior.node) {
                Some(node) if node != *id => match places.get(&node) {
                    // The item itself may be waiting for another spelling.
                    Some(other) if tree::parts(other)?.0 == parent => {
                        self.tree.occupant(other).await? != Some(found)
                    }
                    _ => true,
                },
                Some(_) => true,
                None => *folder || renamed.get(id).is_some_and(|prior| ext.follows(prior)),
            };
            if !ours {
                continue;
            }
            self.lease.fence().await?;
            match self.tree.respell(&old, path, &ext).await {
                Ok(revision) => {
                    self.rekey(&old, path, &ext, revision).await?;
                    changed = true;
                }
                Err(e) => {
                    self.isolate(path, e).await?;
                    self.blocked.insert(old, None);
                }
            }
        }
        Ok(changed)
    }

    /// Everything known about a path now applies to its new spelling. An
    /// outside edit that was already pending stays visible as one.
    async fn rekey(
        &mut self,
        old: &str,
        new: &str,
        before: &Revision,
        after: Revision,
    ) -> Checked<()> {
        tree::relocate(&mut self.disk, old, new);
        self.disk.insert(new.to_owned(), after.clone());
        self.blocked.relocate(old, new);
        self.unsettled = std::mem::take(&mut self.unsettled)
            .into_iter()
            .map(|path| match tree::below(&path, old) {
                Some(rest) => format!("{new}{rest}"),
                None => path,
            })
            .collect();
        let mut moved = vec![];
        for path in tree::relocate(&mut self.previous, old, new) {
            let now = format!("{new}{}", &path[old.len()..]);
            let Some(receipt) = self.previous.get_mut(&now) else {
                continue;
            };
            receipt.path = now;
            if path == old && receipt.external == *before {
                receipt.external = after.clone();
            }
            moved.push((path, receipt.clone()));
        }
        for group in moved.chunks(256) {
            self.lease.rename_group(group).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
