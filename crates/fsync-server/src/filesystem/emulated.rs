//! Test volumes with the traits of other filesystems, on ordinary local
//! storage. Names below a registered directory resolve without regard to
//! case, or its items have no creation time, as on some SMB and NFS mounts.
//! Never part of a release build.
use std::borrow::Cow;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

struct Volume {
    root: PathBuf,
    folds: bool,
    births: bool,
}

static VOLUMES: Mutex<Vec<Volume>> = Mutex::new(Vec::new());

fn volumes() -> MutexGuard<'static, Vec<Volume>> {
    VOLUMES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ends the emulation when dropped.
pub struct Emulated(PathBuf);

impl Drop for Emulated {
    fn drop(&mut self) {
        volumes().retain(|v| v.root != self.0);
    }
}

/// Everything below `root` ignores case, or lacks creation times.
pub fn emulate(root: &Path, folds: bool, births: bool) -> std::io::Result<Emulated> {
    let root = root.canonicalize()?;
    volumes().push(Volume {
        root: root.clone(),
        folds,
        births,
    });
    Ok(Emulated(root))
}

fn on(file: &File, trait_of: impl Fn(&Volume) -> bool) -> Option<PathBuf> {
    let volumes = volumes();
    if volumes.is_empty() {
        return None;
    }
    let path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    volumes
        .iter()
        .any(|v| trait_of(v) && path.starts_with(&v.root))
        .then_some(path)
}

/// The spelling under which the volume stores a name.
pub(super) fn stored<'a>(parent: &File, name: &'a str) -> Cow<'a, str> {
    let entries = on(parent, |v| v.folds).and_then(|dir| std::fs::read_dir(dir).ok());
    let folded = name.to_lowercase();
    let mut found = None;
    for entry in entries.into_iter().flatten().flatten() {
        if let Ok(other) = entry.file_name().into_string() {
            if other == name {
                return Cow::Borrowed(name);
            }
            if other.to_lowercase() == folded {
                found = Some(other);
            }
        }
    }
    found.map_or(Cow::Borrowed(name), Cow::Owned)
}

pub(super) fn has_birth(file: &File) -> bool {
    on(file, |v| !v.births).is_none()
}
