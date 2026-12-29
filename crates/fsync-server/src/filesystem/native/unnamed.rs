//! Entries which exist on the volume but have no usable Sync path. They
//! are only reported. Their names are never opened, changed or removed.
use super::*;
use rustix::fs::{ResolveFlags, StatxFlags};
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;

/// The identity recorded in receipts. Works for hard links as well, so a
/// rename to an unsupported entry can be told apart from a deletion.
pub(super) fn identity(dir: &File, name: &OsStr) -> Option<String> {
    let file: File = fs::openat2(
        dir,
        name,
        OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .ok()?
    .into();
    let md = fs::statx(
        &file,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::BASIC_STATS | StatxFlags::BTIME,
    )
    .ok()?;
    let birth = md.stx_btime;
    Some(format!("{}:{}:{}", md.stx_ino, birth.tv_sec, birth.tv_nsec))
}

fn readable(name: &CStr) -> String {
    match name.to_str() {
        Ok(name) => name.to_owned(),
        Err(_) => name.to_bytes().escape_ascii().to_string(),
    }
}

/// The names skipped by an ordinary directory listing.
pub(super) fn list(dir: &File) -> Checked<Vec<(String, Option<String>)>> {
    let mut found = Vec::new();
    for entry in fs::Dir::read_from(dir).map_err(Fault::from)? {
        let entry = entry.map_err(Fault::from)?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..")
            || name.to_str().is_ok_and(fsync_proto::filesystem::valid_name)
        {
            continue;
        }
        let identity = identity(dir, OsStr::from_bytes(name.to_bytes()));
        found.push((readable(name), identity));
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as disk;

    #[test]
    fn a_bad_entry_is_reported_beside_usable_files() {
        let temp = tempfile::tempdir().unwrap();
        let files = Files::open(
            Disk::disposable(temp.path().to_owned()),
            [9; 16],
            Known::First(0),
            None,
            tempfile::tempdir().unwrap(),
        )
        .unwrap();
        let root = temp
            .path()
            .join("spaces")
            .join(hex::encode([9; 16]))
            .join("files");
        disk::create_dir(root.join("docs")).unwrap();
        for name in ["docs/ok.txt", "docs/one", "docs/moved"] {
            disk::write(root.join(name), name).unwrap();
        }
        let before = files.list(None).unwrap();
        assert!(before.is_complete());
        disk::rename(root.join("docs/moved"), root.join("docs/a\\b\n")).unwrap();
        disk::write(root.join("docs").join(OsStr::from_bytes(b"\xff")), "").unwrap();
        disk::hard_link(root.join("docs/one"), root.join("docs/two")).unwrap();
        std::os::unix::fs::symlink("ok.txt", root.join("docs/link")).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("docs/pipe"))
                .status()
                .unwrap()
                .success()
        );
        let found = files.list(None).unwrap();
        assert_eq!(
            found.files.keys().collect::<Vec<_>>(),
            ["docs", "docs/ok.txt"]
        );
        assert!(found.unsettled.is_empty());
        assert_eq!(
            found.problems.issues().collect::<Vec<_>>(),
            [
                ("docs/a\\b\\n", Failure::Name),
                ("docs/link", Failure::Unsupported),
                ("docs/one", Failure::Unsupported),
                ("docs/pipe", Failure::Unsupported),
                ("docs/two", Failure::Unsupported),
                ("docs/\\xff", Failure::Name),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_iter()
            .collect::<Vec<_>>()
        );
        // The renamed and the linked file are known to still exist.
        for name in ["docs/moved", "docs/one"] {
            assert!(found.unnamed.contains(&before.files[name].identity));
        }
        assert_eq!(files.scan(), Err(Failure::Incomplete));
    }

    #[test]
    fn a_failed_change_never_replaces_an_unfinished_journal() {
        let temp = tempfile::tempdir().unwrap();
        let files = Files::open(
            Disk::disposable(temp.path().to_owned()),
            [9; 16],
            Known::First(0),
            None,
            tempfile::tempdir().unwrap(),
        )
        .unwrap();
        let data = Staged::from_reader(temp.path(), &mut b"data".as_slice()).unwrap();
        let a = files.change("a", None, Some(&data)).unwrap().unwrap();
        disk::write(
            temp.path()
                .join("spaces")
                .join(hex::encode([9; 16]))
                .join("publication/intent"),
            "unfinished",
        )
        .unwrap();
        assert!(files.change("a", Some((&a, data.digest)), None).is_err());
        assert!(files.recover().is_err());
        assert_eq!(files.read("a", &a).unwrap().digest, data.digest);
    }
}
