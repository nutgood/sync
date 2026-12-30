//! Some volumes find an entry under names which they don't list, for example
//! an SMB share that ignores case. There a missing name still resolves, and
//! renaming an entry to such a name does nothing. Decide this only from what
//! the volume answers. Its rules can differ from any table in here.
use super::*;
use std::{collections::BTreeMap, sync::Mutex};

/// On Linux, looking up a second spelling of an SMB directory can make
/// the client discard server file IDs for the entire mount. Test with a
/// private regular file. Only use the shortcut for ASCII case changes.
pub(super) struct Smb(Mutex<BTreeMap<String, Option<String>>>);

impl Smb {
    pub(super) fn detect(dir: &File, marker: &str) -> Checked<Option<Self>> {
        let actual = paths::current(dir, marker)?.ok_or(Failure::Identity)?;
        match paths::current(dir, &marker.to_ascii_uppercase()) {
            Ok(Some(other)) if actual.identity == other.identity => {
                Ok(Some(Self(Mutex::default())))
            }
            Ok(_) | Err(Fault::Missing) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    // A hint only. Confirm the exact spelling in this parent every time.
    // Most queries are about files, which need no extra directory read.
    pub(super) fn remember(&self, name: &str) -> Checked<()> {
        self.0
            .lock()
            .map_err(|_| Failure::Unavailable)?
            .entry(name.to_ascii_lowercase())
            .and_modify(|prior| {
                if prior.as_deref() != Some(name) {
                    *prior = None;
                }
            })
            .or_insert_with(|| Some(name.to_owned()));
        Ok(())
    }

    fn may_alias(&self, name: &str) -> Checked<bool> {
        let hints = self.0.lock().map_err(|_| Failure::Unavailable)?;
        Ok(hints
            .get(&name.to_ascii_lowercase())
            .is_some_and(|seen| seen.as_deref() != Some(name)))
    }
}

fn same(before: &Stamp, after: &Stamp) -> bool {
    if before.kind == Kind::Folder {
        before.matches_identity(after)
    } else {
        before.same_after_rename(after)
    }
}

/// The identity of an entry which the volume finds under `name` but lists
/// under another one. A name that only disappeared from the listing is not
/// enough. The entry which uses it has to be there as well.
fn listed_otherwise(dir: &File, name: &str) -> Checked<Option<String>> {
    let Ok(Some(found)) = paths::current(dir, name) else {
        return Ok(None);
    };
    let inode = found.identity.split(':').next().unwrap_or_default();
    let folded = name.to_lowercase();
    let mut listed = false;
    for entry in fs::Dir::read_from(dir).map_err(Fault::from)? {
        let entry = entry.map_err(Fault::from)?;
        let Ok(other) = entry.file_name().to_str() else {
            continue;
        };
        if other == name {
            return Ok(None);
        }
        // Avoid a lookup of every other entry in a large folder.
        listed = listed
            || (entry.ino().to_string() == inode || other.to_lowercase() == folded)
                && matches!(paths::current(dir, other), Ok(Some(s)) if s.identity == found.identity);
    }
    Ok(listed.then_some(found.identity))
}

impl Files {
    pub(super) fn smb_alias(&self, dir: &File, name: &str) -> Checked<Option<String>> {
        let Some(smb) = &self.smb else {
            return Ok(None);
        };
        if !smb.may_alias(name)? {
            return Ok(None);
        }
        let mut alias = None;
        for entry in fs::Dir::read_from(dir).map_err(Fault::from)? {
            let entry = entry.map_err(Fault::from)?;
            let Ok(other) = entry.file_name().to_str() else {
                continue;
            };
            if other == name {
                return Ok(None);
            }
            if other.eq_ignore_ascii_case(name) {
                if alias.is_some() {
                    return Err(Failure::Incomplete);
                }
                alias = Some(
                    paths::current(dir, other)?
                        .ok_or(Failure::Changed)?
                        .identity,
                );
            }
        }
        Ok(alias)
    }

    pub fn confirm_missing(&self, path: &str) -> Checked<()> {
        if self.absent(path)? {
            return Ok(());
        }
        let mut dir = self.root.try_clone()?;
        for name in path.split('/') {
            if listed_otherwise(&dir, name)?.is_some() {
                return self.mounted();
            }
            match self.child_dir(&dir, name) {
                Ok(next) => dir = next,
                Err(_) => break,
            }
        }
        Err(Failure::Incomplete)
    }

    /// The last listing had `new` and not `old`. If both lead to the same
    /// entry now, only its spelling changed. Files with several links are
    /// never listed, so they can't be mistaken for this.
    pub fn confirm_renamed(&self, old: &str, new: &str) -> Checked<()> {
        if self.absent(old)? {
            return Ok(());
        }
        if let Ok(Some(found)) = self.occupant(old)
            && self.occupant(new)? == Some(found)
        {
            return self.mounted();
        }
        self.confirm_missing(old)
    }

    /// The identity of whatever the volume finds under a path.
    pub fn occupant(&self, path: &str) -> Checked<Option<String>> {
        let (dir, name) = match self.parent(path) {
            Err(Failure::Changed) => return Ok(None),
            found => found?,
        };
        if let Some(id) = self.smb_alias(&dir, name)? {
            return Ok(Some(id));
        }
        match paths::current(&dir, name) {
            Err(Fault::Missing) => Ok(None),
            found => Ok(found?.map(|s| s.identity)),
        }
    }

    /// Say when a name can't be created because the volume uses it for an
    /// entry with another spelling. Trying again would not change that.
    pub(super) fn occupied(&self, path: &str, dir: &File, name: &str, why: Failure) -> Failure {
        if why != Failure::Changed {
            return why;
        }
        let Ok(Some(identity)) = self.smb_alias(dir, name).and_then(|found| match found {
            Some(_) => Ok(found),
            None => listed_otherwise(dir, name),
        }) else {
            return why;
        };
        // A folder kept for the files of other programs is hidden so far.
        // List it next time, so that both sides can agree on one name.
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        match self.names.reveal(parent, &identity) {
            Ok(true) => why,
            _ => Failure::Collision,
        }
    }

    /// Linux does nothing if both names of a rename lead to one entry. Take
    /// it through private staging. The journal returns it to its old name
    /// if the server stops in between.
    pub fn respell(&self, old: &str, new: &str, want: &Revision) -> Checked<Revision> {
        let (dir, from) = self.parent(old)?;
        self.check_path(new)?;
        let (parent, to) = tree::parts(new)?;
        if tree::parts(old)?.0 != parent || self.names.ignored(new)? {
            return Err(Failure::Collision);
        }
        let observed = paths::current(&dir, from)?.ok_or(Failure::Changed)?;
        if revision(&observed) != *want
            || self.occupant(new)?.as_deref() != Some(&observed.identity)
        {
            return Err(Failure::Changed);
        }
        let key = token()?;
        self.journal(&Intent {
            path: old.to_owned(),
            displaced: key.clone(),
            original: [0; 32],
            replacement: None,
            parent: Some(Stamp::require(&dir)?.identity),
        })?;
        paths::park(&dir, from, &self.stage, &key)?;
        self.stage.sync_all()?;
        dir.sync_all()?;
        let moved = paths::current(&self.stage, &key)?.ok_or(Failure::Changed)?;
        if !same(&observed, &moved) {
            return Err(Failure::Changed);
        }
        paths::move_exclusive(&self.stage, &key, &dir, to, &moved)?;
        dir.sync_all()?;
        self.stage.sync_all()?;
        let actual = paths::current(&dir, to)?.ok_or(Failure::Changed)?;
        if actual.kind == Kind::Folder
            && let Some(smb) = &self.smb
        {
            smb.remember(to)?;
        }
        self.names.relocate(old, new)?;
        self.clear()?;
        self.mounted()?;
        if !same(&moved, &actual) {
            return Err(Failure::Changed);
        }
        Ok(revision(&actual))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{data, fixture, reopen};
    use super::*;
    use crate::filesystem::emulated::{Emulated, emulate};
    use std::fs as disk;

    fn folding() -> (tempfile::TempDir, Emulated, PathBuf, Disk, Files) {
        let (temp, pool, files) = fixture();
        let volume = emulate(temp.path(), true, true).unwrap();
        let space = hex::encode([9; 16]);
        let root = temp.path().join("spaces").join(space).join("files");
        (temp, volume, root, pool, files)
    }

    fn list(f: &Files) -> Vec<String> {
        f.scan().unwrap().into_keys().collect()
    }

    #[test]
    fn smb_uses_the_spelling_still_present_in_this_directory() {
        let (_temp, volume, root, _, mut f) = folding();
        let private = File::open(root.parent().unwrap()).unwrap();
        f.smb = Smb::detect(&private, "publisher.lock").unwrap();
        assert!(f.smb.is_some());
        f.mkdir("photos").unwrap();
        f.mkdir("other").unwrap();
        let seen = f.scan().unwrap();
        let id = &seen["photos"].identity;
        assert_eq!(f.smb_alias(&f.root, "Photos").unwrap().as_ref(), Some(id));
        assert_eq!(f.smb_alias(&f.root, "photos").unwrap(), None);
        assert_eq!(
            f.smb_alias(&f.child_dir(&f.root, "other").unwrap(), "Photos")
                .unwrap(),
            None
        );
        f.respell("photos", "Photos", &seen["photos"]).unwrap();
        assert_eq!(f.smb_alias(&f.root, "photos").unwrap().as_ref(), Some(id));
        f.confirm_missing("photos/gone").unwrap();
        assert_eq!(f.confirm_missing("Photos"), Err(Failure::Incomplete));
        assert_eq!(f.mkdir("PHOTOS"), Err(Failure::Collision));
        drop(volume);
        assert!(Smb::detect(&private, "publisher.lock").unwrap().is_none());
        disk::create_dir(root.join("photos")).unwrap();
        assert_eq!(f.smb_alias(&f.root, "photos").unwrap(), None);
        assert_eq!(f.smb_alias(&f.root, "PHOTOS"), Err(Failure::Incomplete));
        assert_eq!(f.confirm_missing("photos"), Err(Failure::Incomplete));
    }

    #[test]
    fn a_missing_spelling_needs_the_entry_that_uses_the_name() {
        let (_temp, volume, root, _, f) = folding();
        f.mkdir("photos").unwrap();
        f.change("photos/a.jpg", None, Some(&data("a"))).unwrap();
        for path in ["photos", "photos/a.jpg"] {
            assert_eq!(f.confirm_missing(path), Err(Failure::Incomplete));
        }
        disk::rename(root.join("photos"), root.join("Photos")).unwrap();
        for path in ["photos", "photos/a.jpg", "photos/none", "none"] {
            f.confirm_missing(path).unwrap();
        }
        f.confirm_renamed("photos/a.jpg", "Photos/a.jpg").unwrap();
        for path in ["Photos", "Photos/a.jpg"] {
            assert_eq!(f.confirm_missing(path), Err(Failure::Incomplete));
            let other = "Photos/elsewhere";
            assert_eq!(f.confirm_renamed(path, other), Err(Failure::Incomplete));
        }
        // Nothing can be created over either of them, and trying again
        // would not help.
        assert_eq!(f.mkdir("PHOTOS"), Err(Failure::Collision));
        let b = data("b");
        assert_eq!(
            f.change("Photos/A.JPG", None, Some(&b)),
            Err(Failure::Collision)
        );
        assert_eq!(f.mkdir("Photos"), Err(Failure::Changed));
        assert_eq!(disk::read(root.join("Photos/a.jpg")).unwrap(), b"a");
        // The same names are independent on any other volume.
        drop(volume);
        f.mkdir("photos").unwrap();
        assert_eq!(list(&f), ["Photos", "Photos/a.jpg", "photos"]);
        assert_eq!(f.occupant("PHOTOS").unwrap(), None);
    }

    #[test]
    fn a_new_spelling_never_replaces_or_follows_another_entry() {
        let (_temp, _volume, root, _, f) = folding();
        let a = data("a");
        f.change("a.txt", None, Some(&a)).unwrap();
        f.change("b.txt", None, Some(&data("b"))).unwrap();
        f.mkdir("in").unwrap();
        let seen = f.scan().unwrap();
        for (new, why) in [
            ("b.txt", Failure::Changed),
            ("in/A.txt", Failure::Collision),
            ("none", Failure::Changed),
        ] {
            assert_eq!(f.respell("a.txt", new, &seen["a.txt"]), Err(why), "{new}");
        }
        // Edited after the listing.
        disk::write(root.join("a.txt"), "edited").unwrap();
        let stale = f.respell("a.txt", "A.txt", &seen["a.txt"]);
        assert_eq!(stale, Err(Failure::Changed));
        assert_eq!(list(&f), ["a.txt", "b.txt", "in"]);
        let next = f
            .respell("a.txt", "A.txt", &f.scan().unwrap()["a.txt"])
            .unwrap();
        assert_eq!(f.scan().unwrap()["A.txt"], next);
        assert_eq!(list(&f), ["A.txt", "b.txt", "in"]);
        assert_eq!(disk::read(root.join("A.txt")).unwrap(), b"edited");
        assert!(paths::list(&f.work).unwrap().0.is_empty());
    }

    #[test]
    fn an_interrupted_new_spelling_is_undone_or_finished() {
        for (folder, taken) in [(true, false), (false, false), (true, true), (false, true)] {
            let (_temp, _volume, root, pool, f) = folding();
            let name = if folder { "photos/a" } else { "photos" };
            if folder {
                f.mkdir("photos").unwrap();
            }
            f.change(name, None, Some(&data("a"))).unwrap();
            let key = token().unwrap();
            f.journal(&Intent {
                path: "photos".into(),
                displaced: key.clone(),
                original: [0; 32],
                replacement: None,
                parent: Some(Stamp::require(&f.root).unwrap().identity),
            })
            .unwrap();
            paths::park(&f.root, "photos", &f.stage, &key).unwrap();
            if taken {
                disk::write(root.join("PHOTOS"), "someone else").unwrap();
            }
            let f = reopen(pool, f);
            let back = if taken {
                let other = disk::read(root.join("PHOTOS")).unwrap();
                assert_eq!(other, b"someone else");
                format!("Recovered-{key}")
            } else {
                "photos".into()
            };
            let path = root.join(name.replacen("photos", &back, 1));
            assert_eq!(disk::read(path).unwrap(), b"a");
            assert!(paths::list(&f.work).unwrap().0.is_empty());
        }
    }

    #[test]
    fn folders_kept_for_other_programs_follow_a_new_spelling() {
        let (_temp, _volume, root, pool, f) = folding();
        f.mkdir("photos").unwrap();
        f.mkdir("photos/old").unwrap();
        disk::create_dir(root.join("photos/old/@eaDir")).unwrap();
        let seen = f.scan().unwrap();
        let old = Some((&seen["photos/old"], [0; 32]));
        f.change("photos/old", old, None).unwrap();
        assert_eq!(list(&f), ["photos"]);
        f.respell("photos", "Photos", &seen["photos"]).unwrap();
        let f = reopen(pool, f);
        assert_eq!(list(&f), ["Photos"]);
        // Hidden until someone needs the name, in whichever spelling.
        assert_eq!(f.mkdir("Photos/Old"), Err(Failure::Changed));
        assert_eq!(list(&f), ["Photos", "Photos/old"]);
        assert_eq!(f.mkdir("Photos/Old"), Err(Failure::Collision));
        assert!(root.join("Photos/old/@eaDir").exists());
    }
}
