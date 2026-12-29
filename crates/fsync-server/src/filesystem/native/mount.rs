//! A source may be the entire export, on a different filesystem from
//! the private pool. Only replacement bytes must be on the same mount
//! as the files. Journals, object history and publisher keys stay private.
use super::*;
use crate::StoreError;
use crate::pools::mount_kind;
use std::os::unix::fs::MetadataExt;

pub(super) const STAGING: &str = ".sync-staging";

fn private_stage(root: &File) -> Checked<File> {
    let dir = paths::dir(root, STAGING).map_err(|_| Failure::Identity)?;
    let metadata = dir.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o777 != 0o700 {
        return Err(Failure::Identity);
    }
    Ok(dir)
}

/// Initialize only a new, explicitly selected staging directory, as
/// the Sync service user. Never repurpose an existing directory or file.
/// This runs locally on the host and has no HTTP counterpart.
pub fn prepare_native_source(path: &Path, medium: &str) -> Result<(), StoreError> {
    let bad = |msg: &str| StoreError::Backend(format!("native source: {msg}"));
    let expected = match medium {
        "local" => Mount::Local,
        "nfs" => Mount::Nfs,
        "smb" => Mount::Smb,
        _ => return Err(bad("expected local, nfs or smb")),
    };
    if !path.is_absolute()
        || path.parent().is_none()
        || path.canonicalize().as_deref().ok() != Some(path)
    {
        return Err(bad(
            "select an existing absolute directory without symlinks",
        ));
    }
    let root = paths::root(path).map_err(|_| bad("cannot open the selected directory"))?;
    if mount_kind(&root).ok() != Some(expected) {
        return Err(bad("filesystem does not match the requested mount type"));
    }
    // A retry after a successful setup must not change the marker.
    if attached(&root, expected).is_ok() {
        return Ok(());
    }
    let marker = token().map_err(|_| bad("could not generate volume marker"))?;
    fs::mkdirat(&root, STAGING, Mode::RWXU).map_err(|_| bad(
        "cannot create .sync-staging. Use an empty, unused name and check write access. Existing files were left in place."
    ))?;
    root.sync_all()
        .map_err(|_| bad("could not sync the directory"))?;
    let stage = private_stage(&root)
        .map_err(|_| bad("the service user must own .sync-staging with mode 0700"))?;
    paths::write_marker(&stage, &marker).map_err(|_| bad("could not save the volume marker"))?;
    attached(&root, expected).map_err(|_| bad("could not verify the volume marker"))?;
    if let Err((item, failure)) = access::audit(&root, &stage) {
        // Everything in here was created above. Remove it, so that the next
        // attempt checks the tree again instead of accepting the marker.
        let _ = paths::unlink(&stage, "space.id");
        drop(stage);
        let _ = fs::unlinkat(&root, STAGING, AtFlags::REMOVEDIR);
        return Err(bad(&format!("{item}: {}", failure.reason())));
    }
    Ok(())
}

/// Bind the import to both directories and a random volume marker. A
/// disconnected mount can expose another directory at the very same path.
pub(super) fn attached(root: &File, expected: Mount) -> Checked<(File, String)> {
    if mount_kind(root)? != expected {
        return Err(Failure::Identity);
    }
    let dir = private_stage(root)?;
    let marker = paths::read_marker(&dir).map_err(|_| Failure::Identity)?;
    if !super::super::error::valid_token(&marker) {
        return Err(Failure::Identity);
    }
    let identity = format!(
        "mounted:{}:{}:{marker}",
        Stamp::require(root)?.identity,
        Stamp::require(&dir)?.identity
    );
    Ok((dir, identity))
}

/// A prepared source can be selected by mistake as a normal sibling,
/// or nested inside another import. Never publish its staging files.
pub(super) fn reject_marker(dir: &File) -> Checked<()> {
    // A damaged or unreadable marker still identifies a private area.
    // Only a confirmed absence lets a normal directory with this name pass.
    paths::absent(dir, "space.id").map_err(|_| Failure::Identity)
}

/// Reject a second spelling of the private directory, including aliases
/// on a case-insensitive share.
pub(super) fn public_entry(stage: &File, candidate: &File) -> Checked<()> {
    let a = stage.metadata()?;
    let b = candidate.metadata()?;
    if a.ino() == b.ino() && a.dev() == b.dev() {
        return Err(Failure::Identity);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self as disk, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn open(disk: &Disk, root: &Path, known: Option<&str>) -> Checked<Files> {
        Files::open(
            disk.clone(),
            [1; 16],
            Known::new(known, 0),
            Some((root.to_str().unwrap(), Some(Mount::Local))),
            tempfile::tempdir().unwrap(),
        )
    }

    #[test]
    fn setup_does_not_adopt_a_preexisting_directory_or_cross_a_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        disk::create_dir(&root).unwrap();
        let stage = root.join(STAGING);
        assert!(prepare_native_source(&root, "nfs").is_err());
        assert!(!stage.exists());
        let alias = temp.path().join("alias");
        symlink(&root, &alias).unwrap();
        assert!(prepare_native_source(&alias, "local").is_err());
        assert!(!stage.exists());
        symlink(temp.path(), &stage).unwrap();
        assert!(prepare_native_source(&root, "local").is_err());
        assert!(!temp.path().join("space.id").exists());
        disk::remove_file(&stage).unwrap();
        disk::create_dir(&stage).unwrap();
        disk::write(stage.join("incoming"), b"user data").unwrap();
        assert!(prepare_native_source(&root, "local").is_err());
        assert_eq!(disk::read(stage.join("incoming")).unwrap(), b"user data");
        assert!(!stage.join("space.id").exists());
    }

    #[test]
    fn prepared_source_cannot_be_imported_as_a_sibling_or_nested_tree() {
        let private = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("media");
        disk::create_dir(&root).unwrap();
        prepare_native_source(&root, "local").unwrap();
        assert!(check_source(private.path(), &root, None).is_err());
        assert!(check_source(private.path(), &root.join(STAGING), None).is_err());
        assert!(check_source(private.path(), &root, Some(Mount::Local)).is_ok());
        let disk = Disk::disposable(private.path().into());
        let files = Files::open(
            disk,
            [3; 16],
            Known::First(0),
            Some((tree.path().to_str().unwrap(), None)),
            tempfile::tempdir().unwrap(),
        )
        .unwrap();
        assert_eq!(files.scan(), Err(Failure::Identity));
        let marker = root.join(STAGING).join("space.id");
        disk::write(&marker, "truncated").unwrap();
        assert!(check_source(private.path(), &root, None).is_err());
        assert_eq!(files.scan(), Err(Failure::Identity));
        disk::remove_file(&marker).unwrap();
        symlink("/unavailable", &marker).unwrap();
        assert_eq!(files.scan(), Err(Failure::Identity));
    }

    #[test]
    fn a_missing_or_replaced_mount_cannot_be_treated_as_an_empty_source() {
        let private = tempfile::tempdir().unwrap();
        let disk = Disk::disposable(private.path().into());
        let tree = tempfile::tempdir().unwrap();
        let path = tree.path().join("export");
        let original = tree.path().join("original");
        disk::create_dir(&path).unwrap();
        disk::write(path.join("keep"), "data").unwrap();
        prepare_native_source(&path, "local").unwrap();
        let files = open(&disk, &path, None).unwrap();
        let identity = files.identity.clone();
        assert_eq!(files.scan().unwrap().len(), 1);
        disk::rename(&path, &original).unwrap();
        // Unmounting can expose a perfectly usable but empty directory.
        disk::create_dir(&path).unwrap();
        assert_eq!(files.scan(), Err(Failure::Identity));
        assert_eq!(files.confirm_missing("keep"), Err(Failure::Identity));
        assert!(files.mkdir("wrong").is_err());
        assert!(!path.join("wrong").exists());
        prepare_native_source(&path, "local").unwrap();
        assert_eq!(files.scan(), Err(Failure::Identity));
        drop(files);
        assert!(matches!(
            open(&disk, &path, Some(&identity)),
            Err(Failure::Identity)
        ));
        disk::rename(&path, tree.path().join("other")).unwrap();
        disk::rename(&original, &path).unwrap();
        let files = open(&disk, &path, Some(&identity)).unwrap();
        assert_eq!(files.scan().unwrap().len(), 1);
        assert_eq!(disk::read(path.join("keep")).unwrap(), b"data");
    }

    #[test]
    fn the_staging_directory_is_private_and_root_identity_survives_restart() {
        let temp = tempfile::tempdir().unwrap();
        let disk = Disk::disposable(temp.path().into());
        let source = tempfile::tempdir().unwrap();
        let path = source.path();
        let stage = path.join(STAGING);
        let marker = stage.join("space.id");
        prepare_native_source(path, "local").unwrap();
        let original = disk::read(&marker).unwrap();
        prepare_native_source(path, "local").unwrap();
        assert_eq!(disk::read(&marker).unwrap(), original);
        assert_eq!(disk::metadata(&stage).unwrap().mode() & 0o777, 0o700);
        let files = open(&disk, path, None).unwrap();
        assert!(files.scan().unwrap().is_empty());
        let data = Staged::from_reader(files.scratch.path(), &mut &b"First"[..]).unwrap();
        for reserved in [
            ".sync-staging",
            ".sync-staging/space.id",
            ".SYNC-staginG/secret",
        ] {
            assert!(files.change(reserved, None, Some(&data)).is_err());
            assert!(files.mkdir(reserved).is_err());
            assert!(files.confirm_missing(reserved).is_err());
        }
        let receipt = files.change("Note", None, Some(&data)).unwrap().unwrap();
        let next = Staged::from_reader(files.scratch.path(), &mut &b"Edited"[..]).unwrap();
        let updated = files
            .change("Note", Some((&receipt, data.digest)), Some(&next))
            .unwrap()
            .unwrap();
        assert_eq!(disk::read(path.join("Note")).unwrap(), b"Edited");
        assert_eq!(files.scan().unwrap().len(), 1);
        let id = files.identity.clone();
        let displaced = token().unwrap();
        files
            .journal(&Intent {
                path: "Note".into(),
                displaced: displaced.clone(),
                original: next.digest,
                replacement: Some(data.digest),
                parent: None,
            })
            .unwrap();
        paths::park(&files.root, "Note", &files.stage, &displaced).unwrap();
        assert!(stage.join(&displaced).is_file());
        assert!(!stage.join("intent").exists());
        drop(files);
        // A restart must recover the interrupted rename using the private
        // journal, without publishing any of the staging directory.
        let files = open(&disk, path, Some(&id)).unwrap();
        assert_eq!(disk::read(path.join("Note")).unwrap(), b"Edited");
        assert_eq!(files.scan().unwrap().len(), 1);
        assert!(!stage.join(&displaced).exists());
        disk::set_permissions(&stage, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(files.scan(), Err(Failure::Identity));
        disk::set_permissions(&stage, Permissions::from_mode(0o700)).unwrap();
        disk::write(&marker, token().unwrap()).unwrap();
        assert_eq!(files.scan(), Err(Failure::Identity));
        assert!(
            files
                .change("Note", Some((&updated, next.digest)), None)
                .is_err()
        );
        drop(files);
        assert!(matches!(
            open(&disk, path, Some(&id)),
            Err(Failure::Identity)
        ));
        assert_eq!(disk::read(path.join("Note")).unwrap(), b"Edited");
        disk::write(&marker, original).unwrap();
        disk::write(stage.join("unexpected"), b"preserve").unwrap();
        assert!(matches!(
            open(&disk, path, Some(&id)),
            Err(Failure::Identity)
        ));
        assert!(stage.join("unexpected").exists());
        disk::remove_file(stage.join("unexpected")).unwrap();
        let files = open(&disk, path, Some(&id)).unwrap();
        disk::rename(&stage, path.join("detached")).unwrap();
        assert!(files.scan().is_err());
        assert!(files.confirm_missing("lost").is_err());
        assert!(files.change("New", None, Some(&data)).is_err());
        assert!(!path.join("New").exists());
    }
}
