//! Try the ownership and sharing rules of a tree before Sync accepts it.
//! Every trial applies the real attributes to a private item on the same
//! mount. Existing files and folders are only read.
use super::*;
use crate::filesystem::attributes::{self, Creation};
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;

pub(super) const PROBE: &str = "probe";

/// Remove a private staging item, whichever kind it is.
pub(super) fn discard(stage: &File, name: &str) -> Checked<()> {
    match paths::current(stage, name) {
        Err(Fault::Missing) => return Ok(()),
        Ok(Some(s)) if s.kind == Kind::Folder => {
            fs::unlinkat(stage, name, AtFlags::REMOVEDIR).map_err(|_| Failure::Unavailable)?;
        }
        Err(e) => return Err(e.into()),
        Ok(_) => paths::unlink(stage, name)?,
    }
    stage.sync_all()?;
    Ok(())
}

/// SMB servers keep access rules which this client cannot read. A folder
/// made in its final place inherits them. One moved out of staging does not.
pub(super) fn in_place(parent: &File) -> Checked<bool> {
    Ok(crate::pools::mount_kind(parent)? == Mount::Smb)
}

/// Apply the attributes of the replaced item or of the parent folder, and
/// say which of the two requirements the server could not meet.
pub(super) fn inherit(item: &File, parent: &File, old: Option<&File>) -> Checked<()> {
    attributes::inherit_from(None, item, parent, old).map_err(|e| {
        if !matches!(e, Fault::Bad(_)) && !e.permission() {
            return e.into();
        }
        let kept = (|| {
            let own = item.metadata()?;
            let model = old.unwrap_or(parent).metadata()?;
            let group = old.is_some() || model.mode() & 0o2000 != 0;
            Ok::<_, std::io::Error>(
                (old.is_none() || own.uid() == model.uid()) && (!group || own.gid() == model.gid()),
            )
        })();
        match kept {
            Ok(true) => Failure::Permissions,
            Ok(false) => Failure::Ownership,
            Err(_) => Failure::Unavailable,
        }
    })
}

fn readable(e: Fault) -> Failure {
    if e.permission() {
        Failure::Permissions
    } else {
        e.into()
    }
}

/// One trial covers all items with equal attributes, so that a review does
/// not have to write to the mount for every file of a large library.
pub(super) struct Audit<'a> {
    stage: &'a File,
    files: HashSet<(u32, u32, u32)>,
    folders: HashSet<Creation>,
}

impl<'a> Audit<'a> {
    pub fn new(stage: &'a File) -> Self {
        Self {
            stage,
            files: HashSet::new(),
            folders: HashSet::new(),
        }
    }

    fn attempt(&self, folder: bool, parent: &File, old: Option<&File>) -> Checked<()> {
        discard(self.stage, PROBE)?;
        let probe = if folder {
            paths::create_dir(self.stage, PROBE)?
        } else {
            paths::exclusive(self.stage, PROBE)?
        };
        let result = inherit(&probe, parent, old);
        drop(probe);
        discard(self.stage, PROBE)?;
        result
    }

    /// Can new items be created here with the access this folder calls for?
    pub fn folder(&mut self, dir: &File) -> Checked<()> {
        fs::accessat(
            dir,
            ".",
            fs::Access::READ_OK | fs::Access::WRITE_OK | fs::Access::EXEC_OK,
            AtFlags::EACCESS,
        )
        .map_err(|e| readable(e.into()))?;
        let rules = attributes::creation(dir).map_err(readable)?;
        if self.folders.contains(&rules) {
            return Ok(());
        }
        self.attempt(false, dir, None)?;
        if !in_place(dir)? {
            self.attempt(true, dir, None)?;
        }
        self.folders.insert(rules);
        Ok(())
    }

    /// Could a new version of this file keep its owner, group and access?
    pub fn file(&mut self, dir: &File, name: &str, stamp: &Stamp) -> Checked<()> {
        let md = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(Fault::from)?;
        let kind = (md.st_uid, md.st_gid, md.st_mode);
        if self.files.contains(&kind) {
            return Ok(());
        }
        let old = paths::regular(dir, name, stamp).map_err(readable)?;
        self.attempt(false, dir, Some(&old))?;
        self.files.insert(kind);
        Ok(())
    }
}

/// Setup on the host can name the item. The review in Drive cannot, as
/// server paths are not shown there. Entries which cannot be synced are
/// left for that review.
pub(super) fn audit(root: &File, stage: &File) -> Result<(), (String, Failure)> {
    let mut audit = Audit::new(stage);
    let mut todo = vec![String::new()];
    while let Some(folder) = todo.pop() {
        let fail = |e| (format!("./{folder}"), e);
        let dir = match open(root, &folder) {
            Ok(dir) => dir,
            Err(Fault::Missing | Fault::Conflict | Fault::Bad(_)) => continue,
            Err(e) => return Err(fail(readable(e))),
        };
        audit.folder(&dir).map_err(fail)?;
        for name in paths::list(&dir).map_err(|e| fail(readable(e)))?.0 {
            if names::metadata(&name) || folder.is_empty() && name == mount::STAGING {
                continue;
            }
            let Ok(path) = tree::child(&folder, &name) else {
                continue;
            };
            let result = match paths::current(&dir, &name) {
                Ok(Some(s)) if s.kind == Kind::File => audit.file(&dir, &name, &s),
                Ok(Some(_)) => {
                    todo.push(path);
                    continue;
                }
                Ok(None) | Err(Fault::Missing) => continue,
                Err(e) => Err(readable(e)),
            };
            match result {
                Ok(()) | Err(Failure::Changed) => {}
                Err(e) => return Err((format!("./{path}"), e)),
            }
        }
    }
    Ok(())
}

fn open(root: &File, path: &str) -> Result<File, Fault> {
    let mut dir = root.try_clone()?;
    for name in path.split('/').filter(|s| !s.is_empty()) {
        dir = paths::dir(&dir, name)?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::super::tests::data;
    use super::*;
    use std::fs::{self as disk, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};

    fn mode(path: &Path, bits: u32) {
        disk::set_permissions(path, Permissions::from_mode(bits)).unwrap();
    }

    fn import(disk: &Disk, root: &Path) -> Checked<Files> {
        Files::open(
            disk.clone(),
            [5; 16],
            Known::First(0),
            Some((root.to_str().unwrap(), Some(Mount::Local))),
            tempfile::tempdir().unwrap(),
        )
    }

    #[test]
    fn an_item_which_cannot_be_replaced_stops_setup_and_review() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("team");
        disk::create_dir_all(root.join("Reports")).unwrap();
        disk::write(root.join("Reports/tool"), "data").unwrap();
        mode(&root.join("Reports/tool"), 0o4750);
        let refused = prepare_native_source(&root, "local")
            .unwrap_err()
            .to_string();
        assert!(refused.contains("./Reports/tool"), "{refused}");
        assert!(refused.contains(Failure::Permissions.reason()), "{refused}");
        // A second attempt checks again instead of finding a marker.
        assert!(!root.join(mount::STAGING).exists());
        assert!(prepare_native_source(&root, "local").is_err());
        mode(&root.join("Reports/tool"), 0o640);
        prepare_native_source(&root, "local").unwrap();

        // The review also covers changes made since then.
        mode(&root.join("Reports/tool"), 0o4750);
        let private = tempfile::tempdir().unwrap();
        let pool = Disk::disposable(private.path().into());
        let files = import(&pool, &root).unwrap();
        assert_eq!(files.scan(), Err(Failure::Permissions));
        drop(files);
        mode(&root.join("Reports/tool"), 0o640);
        // An interrupted trial must not prevent another review.
        disk::write(root.join(mount::STAGING).join(PROBE), "").unwrap();
        let files = import(&pool, &root).unwrap();
        assert_eq!(files.scan().unwrap().len(), 2);
        assert_eq!(paths::list(&files.stage).unwrap().0, ["space.id"]);
        assert_eq!(disk::read(root.join("Reports/tool")).unwrap(), b"data");
    }

    /// Needs root, or a user namespace with several mapped IDs:
    /// `unshare --map-auto --map-root-user cargo test foreign_owner`.
    #[test]
    fn foreign_owner_is_refused_without_the_right_to_keep_it() {
        const SYNC: u32 = 1001;
        const OTHER: u32 = 1002;
        const TEAM: u32 = 1003;
        if !rustix::process::geteuid().is_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        mode(temp.path(), 0o755);
        let root = temp.path().join("team");
        let private = temp.path().join("private");
        for dir in [&root, &private] {
            disk::create_dir(dir).unwrap();
        }
        chown(&private, Some(SYNC), Some(SYNC)).unwrap();
        disk::write(root.join("theirs"), "original").unwrap();
        chown(root.join("theirs"), Some(OTHER), Some(TEAM)).unwrap();
        mode(&root.join("theirs"), 0o660);
        chown(&root, Some(OTHER), Some(TEAM)).unwrap();
        mode(&root, 0o2770);

        // Root can keep every owner, so setup and publication both work.
        prepare_native_source(&root, "local").unwrap();
        let pool = temp.path().join("root-pool");
        disk::create_dir(&pool).unwrap();
        let files = import(&Disk::disposable(pool), &root).unwrap();
        let seen = files.scan().unwrap();
        let digest = *blake3::hash(b"original").as_bytes();
        let next = data("edited");
        files
            .change("theirs", Some((&seen["theirs"], digest)), Some(&next))
            .unwrap();
        files.mkdir("Plans").unwrap();
        let md = disk::metadata(root.join("theirs")).unwrap();
        assert_eq!(
            (md.uid(), md.gid(), md.mode() & 0o7777),
            (OTHER, TEAM, 0o660)
        );
        let md = disk::metadata(root.join("Plans")).unwrap();
        assert_eq!((md.gid(), md.mode() & 0o7777), (TEAM, 0o2770));
        drop(files);
        disk::remove_dir_all(root.join(mount::STAGING)).unwrap();

        // Credentials are per thread in Linux. This is the usual service
        // account: a group member who owns none of the files.
        std::thread::spawn(move || {
            use rustix::thread::{set_thread_groups, set_thread_res_gid, set_thread_res_uid};
            let (user, group) = (fs::Uid::from_raw(SYNC), fs::Gid::from_raw(SYNC));
            set_thread_groups(&[fs::Gid::from_raw(TEAM)]).unwrap();
            set_thread_res_gid(group, group, group).unwrap();
            set_thread_res_uid(user, user, user).unwrap();
            let refused = prepare_native_source(&root, "local")
                .unwrap_err()
                .to_string();
            assert!(refused.contains("./theirs"), "{refused}");
            assert!(refused.contains(Failure::Ownership.reason()), "{refused}");
            assert_eq!(disk::read(root.join("theirs")).unwrap(), b"edited");
            disk::rename(root.join("theirs"), root.join(".DS_Store")).unwrap();
            prepare_native_source(&root, "local").unwrap();
            disk::rename(root.join(".DS_Store"), root.join("theirs")).unwrap();
            let files = import(&Disk::disposable(private), &root).unwrap();
            assert_eq!(files.scan(), Err(Failure::Ownership));
            // A file added after the import is refused by name only.
            let seen = files.scan().unwrap();
            let old = (&seen["theirs"], next.digest);
            assert_eq!(
                files.change("theirs", Some(old), Some(&data("again"))),
                Err(Failure::Ownership)
            );
            assert_eq!(disk::read(root.join("theirs")).unwrap(), b"edited");
        })
        .join()
        .unwrap();
    }
}
