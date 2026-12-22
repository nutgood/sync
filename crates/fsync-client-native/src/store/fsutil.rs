//! Small filesystem helpers: private permissions and directory fsync (client.md C-19.3).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

/// Creates `path` (and missing parents) with mode 0700 on unix.
pub(crate) fn create_dir_all_private(path: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(path)
}

/// Creates one directory with mode 0700 on unix. `Ok(true)` if it was created,
/// `Ok(false)` if it already existed.
pub(crate) fn create_dir_private(path: &Path) -> io::Result<bool> {
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    match b.create(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// Open options with mode 0600 on unix for files that get created.
pub(crate) fn private_options() -> OpenOptions {
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Makes directory entry changes (create, rename) in `dir` durable. A no-op where
/// directories cannot be opened as files (Windows: NTFS journals metadata).
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Removes a file, treating `NotFound` as success.
pub(crate) fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
