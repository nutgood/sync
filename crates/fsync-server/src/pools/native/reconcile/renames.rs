//! Recognize an item under a new name.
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
        if !previous.contains_key(path) && !ext.identity.is_empty() {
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

#[cfg(test)]
mod tests;
