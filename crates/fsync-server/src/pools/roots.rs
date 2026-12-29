//! Startup checks of configured directories. A mistake in the settings stops
//! the server. A missing mount does not, since it says nothing about the other
//! pools. The same checks then run before the directory is first used.
use super::config::Mount;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering, mpsc};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);
const PARALLEL: usize = 32;

#[derive(Clone)]
pub(super) struct Root {
    pub path: PathBuf,
    /// The private pool and the mount type of an imported directory.
    pub import: Option<(PathBuf, Option<Mount>)>,
}

#[derive(Clone)]
pub(super) enum Found {
    /// Includes the volume identity of a prepared source.
    Ready(Option<String>),
    Unavailable,
    Invalid,
}

/// Imported directories by configured path.
#[derive(Default)]
pub(super) struct Checked {
    pub unavailable: BTreeSet<PathBuf>,
    pub volumes: BTreeMap<String, PathBuf>,
}

impl Checked {
    /// A bind mount could otherwise give two publishers the same stage.
    pub fn accept(&mut self, path: &std::path::Path, volume: Option<String>) -> bool {
        if let Some(id) = volume
            && self
                .volumes
                .entry(id)
                .or_insert_with(|| path.to_owned())
                .as_path()
                != path
        {
            return false;
        }
        self.unavailable.remove(path);
        true
    }
}

impl Root {
    pub fn inspect(&self) -> Found {
        let path = &self.path;
        // Overlap was ruled out by comparing paths. Keep that conclusive even
        // for a link whose target only appears later.
        if path
            .ancestors()
            .any(|p| p.symlink_metadata().is_ok_and(|m| m.is_symlink()))
        {
            return Found::Invalid;
        }
        match path.symlink_metadata() {
            Ok(m) if !m.is_dir() => return Found::Invalid,
            Ok(_) => {}
            Err(_) => return Found::Unavailable,
        }
        match path.canonicalize() {
            Ok(real) if real != *path => return Found::Invalid,
            Ok(_) => {}
            Err(_) => return Found::Unavailable,
        }
        let Some((private, mount)) = &self.import else {
            return Found::Ready(None);
        };
        // An unmounted share leaves an ordinary empty directory behind. It has
        // the wrong mount type and no volume marker.
        match crate::filesystem::native::check_source(private, path, *mount) {
            Ok(volume) => Found::Ready(volume),
            Err(_) => Found::Unavailable,
        }
    }
}

/// Mounts can block instead of failing. Such a thread is left behind, and its
/// directory counts as unavailable.
pub(super) fn inspect(roots: Vec<Root>) -> Vec<Found> {
    let mut found = vec![Found::Unavailable; roots.len()];
    let workers = roots.len().min(PARALLEL);
    let roots = Arc::new(roots);
    let next = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    for _ in 0..workers {
        let (roots, next, tx) = (roots.clone(), next.clone(), tx.clone());
        let thread = std::thread::Builder::new().name("storage-roots".into());
        let started = thread.spawn(move || {
            while let Some((i, root)) = {
                let i = next.fetch_add(1, Ordering::Relaxed);
                roots.get(i).map(|root| (i, root))
            } {
                if tx.send((i, root.inspect())).is_err() {
                    break;
                }
            }
        });
        if started.is_err() {
            break;
        }
    }
    drop(tx);
    let deadline = Instant::now() + LIMIT;
    while let Ok((i, result)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        found[i] = result;
    }
    found
}
