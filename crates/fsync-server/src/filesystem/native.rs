//! Native spaces reuse the same descriptor-relative filesystem primitives
//! as server libraries. The authoritative catalogue and history are now the
//! Sync replica. A small private intent bridges the two renames on NFS.
mod mount;
use super::{
    error::{Fault, token},
    paths::{self, Stamp},
};
use crate::pools::Mount;
use crate::pools::native::tree::{
    self, Checked, Digest, Disk, Failure, Revision, Snapshot, Staged,
};
use fsync_proto::filesystem::Kind;
pub use mount::prepare_native_source;
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
};

impl From<Fault> for Failure {
    fn from(e: Fault) -> Failure {
        match e {
            Fault::Conflict | Fault::Missing => Failure::Changed,
            Fault::Bad(_) => Failure::Unsupported,
            _ => Failure::Unavailable,
        }
    }
}

fn revision(stamp: &Stamp) -> Revision {
    let folder = stamp.kind == Kind::Folder;
    Revision {
        folder,
        size: stamp.size,
        identity: stamp.identity.clone(),
        tag: if folder {
            String::new()
        } else {
            format!("{}:{}", stamp.change, stamp.mode)
        },
        version: None,
    }
}

fn subdir(parent: &File, name: &str, initialize: bool) -> Checked<File> {
    match paths::dir(parent, name) {
        Ok(f) => Ok(f),
        Err(Fault::Missing) if initialize => Ok(paths::create_dir(parent, name)?),
        _ => Err(Failure::Identity),
    }
}

fn same_mount(private: &File, public: &File) -> Checked<()> {
    let mount = |file: &File| {
        fs::statx(file, "", AtFlags::EMPTY_PATH, fs::StatxFlags::MNT_ID)
            .map_err(|_| Failure::Identity)
    };
    let a = mount(private)?;
    let b = mount(public)?;
    if a.stx_mask & b.stx_mask & fs::StatxFlags::MNT_ID.bits() == 0 || a.stx_mnt_id != b.stx_mnt_id
    {
        return Err(Failure::Identity);
    }
    Ok(())
}

/// Return the prepared volume identity so configuration can reject
/// bind mounts which would otherwise give two publishers the same stage.
pub(crate) fn check_source(
    private: &Path,
    public: &Path,
    medium: Option<Mount>,
) -> Checked<Option<String>> {
    let root = paths::root(public)?;
    if public
        .file_name()
        .is_some_and(|s| s.eq_ignore_ascii_case(mount::STAGING))
    {
        mount::reject_marker(&root)?;
    }
    match medium {
        Some(medium) => mount::attached(&root, medium).map(|(_, id)| Some(id)),
        None => {
            same_mount(&paths::root(private)?, &root)?;
            if let Ok(stage) = paths::dir(&root, mount::STAGING) {
                mount::reject_marker(&stage)?;
            }
            Ok(None)
        }
    }
}

fn public_root(
    dir: &File,
    source: Option<&Path>,
    medium: Option<Mount>,
    create: bool,
) -> Checked<File> {
    if let Some(source) = source {
        let root = paths::root(source).map_err(|_| Failure::Identity)?;
        if medium.is_none() {
            same_mount(dir, &root)?;
        }
        Ok(root)
    } else {
        subdir(dir, "files", create)
    }
}

fn digest(file: &File) -> Checked<Digest> {
    let mut hash = blake3::Hasher::new();
    hash.update_reader(file)?;
    Ok(*hash.finalize().as_bytes())
}

/// Stored in the private sibling of files/, never inside it.
#[derive(Serialize, Deserialize)]
struct Intent {
    path: String,
    displaced: String,
    original: Digest,
    replacement: Option<Digest>,
}

/// A restore check must not initialize a missing directory or replay a
/// publication journal against a different directory.
enum Open<'a> {
    First,
    Attached(&'a str),
    VerifyRestore,
}

pub(crate) struct Files {
    pub scratch: tempfile::TempDir,
    disk: Disk,
    space: [u8; 16],
    root: File,
    source: Option<PathBuf>,
    work: File,
    stage: File,
    medium: Option<Mount>,
    _guard: File,
    pub identity: String,
}

impl Files {
    pub fn open(
        disk: Disk,
        space: [u8; 16],
        known: Option<&str>,
        source: Option<(&str, Option<Mount>)>,
        scratch: tempfile::TempDir,
    ) -> Checked<Self> {
        Self::open_mode(
            disk,
            space,
            known.map_or(Open::First, Open::Attached),
            source,
            scratch,
        )
    }

    pub(crate) fn verify_restore(
        disk: Disk,
        space: [u8; 16],
        source: Option<(&str, Option<Mount>)>,
        scratch: tempfile::TempDir,
    ) -> Checked<Self> {
        Self::open_mode(disk, space, Open::VerifyRestore, source, scratch)
    }

    fn open_mode(
        disk: Disk,
        space: [u8; 16],
        mode: Open<'_>,
        source: Option<(&str, Option<Mount>)>,
        scratch: tempfile::TempDir,
    ) -> Checked<Self> {
        let initialize = matches!(mode, Open::First);
        let dir = disk
            .native_root(&space, initialize)
            .map_err(|_| Failure::Identity)?;
        let guard: File = fs::openat(
            &dir,
            "publisher.lock",
            OFlags::RDWR
                | OFlags::CLOEXEC
                | OFlags::NOFOLLOW
                | if initialize {
                    OFlags::CREATE
                } else {
                    OFlags::empty()
                },
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| Failure::Unavailable)?
        .into();
        guard.try_lock().map_err(|_| Failure::Lease)?;
        let medium = source.and_then(|(_, m)| m);
        let source = source.map(|(path, _)| PathBuf::from(path));
        let root = public_root(&dir, source.as_deref(), medium, initialize)?;
        let work = subdir(&dir, "publication", initialize)?;
        let (stage, identity) = match medium {
            Some(m) => mount::attached(&root, m)?,
            None => (work.try_clone()?, Stamp::require(&root)?.identity),
        };
        if matches!(mode, Open::Attached(s) if s != identity) {
            return Err(Failure::Identity);
        }
        // Only reviewed imports may start with existing files. Never
        // replay an intent from an earlier placement into another tree.
        if !matches!(mode, Open::Attached(_))
            && (paths::list(&work)? != (Vec::new(), 0)
                || initialize && source.is_none() && paths::list(&root)? != (Vec::new(), 0))
        {
            return Err(Failure::Identity);
        }
        let files = Self {
            stage,
            medium,
            scratch,
            disk,
            space,
            root,
            source,
            work,
            _guard: guard,
            identity,
        };
        if matches!(mode, Open::Attached(_)) {
            files.recover()?;
        }
        if medium.is_some() && paths::list(&files.stage)? != (vec!["space.id".into()], 0) {
            // Never import or discard an unexpected staging entry.
            return Err(Failure::Identity);
        }
        Ok(files)
    }

    fn mounted(&self) -> Checked<()> {
        let dir = self
            .disk
            .native_root(&self.space, false)
            .map_err(|_| Failure::Identity)?;
        let actual = public_root(&dir, self.source.as_deref(), self.medium, false)?;
        let work = subdir(&dir, "publication", false)?;
        let identity = if let Some(m) = self.medium {
            same_mount(&actual, &self.root)?;
            mount::attached(&actual, m)?.1
        } else {
            Stamp::require(&actual)?.identity
        };
        if identity != self.identity
            || !Stamp::require(&work)?.matches_identity(&Stamp::require(&self.work)?)
        {
            return Err(Failure::Identity);
        }
        Ok(())
    }

    fn check_path(&self, path: &str) -> Checked<()> {
        if self.medium.is_some()
            && path
                .split('/')
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case(mount::STAGING))
        {
            return Err(Failure::Unsupported);
        }
        Ok(())
    }

    fn child_dir(&self, parent: &File, name: &str) -> Checked<File> {
        let dir = paths::dir(parent, name)?;
        if name.eq_ignore_ascii_case(mount::STAGING) {
            mount::reject_marker(&dir)?;
        }
        if self.medium.is_some() {
            mount::public_entry(&self.stage, &dir)?;
        }
        Ok(dir)
    }

    fn parent<'a>(&self, path: &'a str) -> Checked<(File, &'a str)> {
        self.mounted()?;
        self.check_path(path)?;
        let (parent, name) = tree::parts(path)?;
        let mut dir = self.root.try_clone()?;
        for component in parent.split('/').filter(|s| !s.is_empty()) {
            dir = self.child_dir(&dir, component)?;
        }
        Ok((dir, name))
    }

    pub fn scan(&self) -> Checked<Snapshot> {
        self.mounted()?;
        let mut result = Snapshot::new();
        let mut todo = vec![String::new()];
        while let Some(folder) = todo.pop() {
            let dir = if folder.is_empty() {
                self.root.try_clone()?
            } else {
                let (parent, name) = self.parent(&folder)?;
                self.child_dir(&parent, name)?
            };
            let before = Stamp::require(&dir)?;
            let (names, skipped) = paths::list(&dir)?;
            if skipped != 0 {
                return Err(Failure::Incomplete);
            }
            for name in names {
                if self.medium.is_some() && folder.is_empty() && name == mount::STAGING {
                    continue;
                }
                let path = tree::child(&folder, &name)?;
                self.check_path(&path)?;
                let stamp = paths::current(&dir, &name)?.ok_or(Failure::Incomplete)?;
                if stamp.kind == Kind::Folder {
                    todo.push(path.clone());
                }
                if result.insert(path, revision(&stamp)).is_some() {
                    return Err(Failure::Incomplete);
                }
            }
            if Stamp::require(&dir)? != before {
                return Err(Failure::Changed);
            }
        }
        self.mounted()?;
        Ok(result)
    }

    /// A listing is only a candidate set. Confirm each absence through a
    /// second lookup. A missing ancestor also confirms a missing descendant.
    pub fn confirm_missing(&self, path: &str) -> Checked<()> {
        self.mounted()?;
        self.check_path(path)?;
        tree::parts(path)?;
        let mut dir = self.root.try_clone()?;
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            match paths::current(&dir, name) {
                Err(Fault::Missing) => {
                    paths::absent(&dir, name)?;
                    return self.mounted();
                }
                Ok(Some(s)) if s.kind == Kind::Folder && parts.peek().is_some() => {
                    dir = self.child_dir(&dir, name)?;
                }
                _ => return Err(Failure::Incomplete),
            }
        }
        Err(Failure::Incomplete)
    }

    pub fn read(&self, path: &str, expected: &Revision) -> Checked<Staged> {
        let (dir, name) = self.parent(path)?;
        let stamp = paths::current(&dir, name)?.ok_or(Failure::Changed)?;
        if revision(&stamp) != *expected {
            return Err(Failure::Changed);
        }
        let mut f = paths::regular(&dir, name, &stamp)?;
        let staged = Staged::from_reader(self.scratch.path(), &mut f)?;
        if stamp != Stamp::require(&f)?
            || paths::current(&dir, name)?.as_ref() != Some(&stamp)
            || staged.size != stamp.size
        {
            return Err(Failure::Changed);
        }
        Ok(staged)
    }

    pub fn mkdir(&self, path: &str) -> Checked<Revision> {
        let (dir, name) = self.parent(path)?;
        let folder = paths::create_dir(&dir, name)?;
        Ok(revision(&Stamp::require(&folder)?))
    }

    fn journal(&self, intent: &Intent) -> Checked<()> {
        let mut f = paths::exclusive(&self.work, "preparing")?;
        f.write_all(&serde_json::to_vec(intent).map_err(|_| Failure::Unavailable)?)?;
        f.sync_all()?;
        drop(f);
        fs::renameat(&self.work, "preparing", &self.work, "intent")
            .map_err(|_| Failure::Unavailable)?;
        self.work.sync_all()?;
        Ok(())
    }

    fn clear(&self) -> Checked<()> {
        paths::unlink(&self.work, "intent")?;
        self.work.sync_all()?;
        Ok(())
    }

    fn recover(&self) -> Checked<()> {
        self.mounted()?;
        paths::unlink(&self.work, "preparing")?;
        // Only incoming contains our own bytes, which are durable in Sync.
        paths::unlink(&self.stage, "incoming")?;
        let stamp = match paths::current(&self.work, "intent") {
            Ok(Some(s)) => s,
            Err(Fault::Missing) => return Ok(()),
            _ => return Err(Failure::Identity),
        };
        let f = paths::regular(&self.work, "intent", &stamp)?;
        let pending: Intent =
            serde_json::from_reader(f.take(64 * 1024)).map_err(|_| Failure::Identity)?;
        let key = &pending.displaced;
        if !super::error::valid_token(key) {
            return Err(Failure::Identity);
        }
        let old = match paths::current(&self.stage, key) {
            Ok(Some(s)) => s,
            Err(Fault::Missing) => return self.clear(),
            _ => return Err(Failure::Identity),
        };
        let (dir, name) = self.parent(&pending.path)?;
        match paths::current(&dir, name) {
            Err(Fault::Missing) => paths::put_back(&self.stage, key, &dir, name)?,
            Ok(Some(current))
                if old.kind == Kind::File
                    && current.kind == Kind::File
                    && digest(&paths::regular(&self.stage, key, &old)?)? == pending.original
                    && Some(digest(&paths::regular(&dir, name, &current)?)?)
                        == pending.replacement =>
            {
                paths::unlink(&self.stage, key)?;
            }
            _ => {
                // A concurrent writer won the public name. Preserve its
                // displaced predecessor too. It will import on the next scan.
                paths::put_back(&self.stage, key, &dir, &format!("Recovered-{key}"))?;
            }
        }
        dir.sync_all()?;
        self.stage.sync_all()?;
        self.clear()
    }

    /// Before overwriting a name, move its current occupant to a private
    /// slot, then verify the actual displaced bytes. A competing create
    /// always wins the path. Recovery preserves both versions in that case.
    pub fn change(
        &self,
        path: &str,
        expected: Option<(&Revision, Digest)>,
        next: Option<&Staged>,
    ) -> Checked<Option<Revision>> {
        let (dir, name) = self.parent(path)?;
        let original = if let Some((want, _)) = expected {
            let observed = paths::current(&dir, name)?.ok_or(Failure::Changed)?;
            if revision(&observed) != *want {
                return Err(Failure::Changed);
            }
            if want.folder {
                if next.is_some() {
                    return Err(Failure::Changed);
                }
                // Never recursively unlink an external directory. Any new
                // or unobserved descendant prevents removal.
                fs::unlinkat(&dir, name, AtFlags::REMOVEDIR).map_err(|_| Failure::Changed)?;
                dir.sync_all()?;
                return Ok(None);
            }
            Some(observed)
        } else {
            paths::absent(&dir, name)?;
            None
        };

        let incoming = if let Some(data) = next {
            let existing = original
                .as_ref()
                .map(|stamp| paths::regular(&dir, name, stamp))
                .transpose()?;
            let mut stage = paths::exclusive(&self.stage, "incoming")?;
            if std::io::copy(&mut data.reader()?, &mut stage)? != data.size {
                return Err(Failure::Changed);
            }
            super::attributes::inherit_from(None, &stage, &dir, existing.as_ref())?;
            stage.sync_all()?;
            self.stage.sync_all()?;
            Some(Stamp::require(&stage)?)
        } else {
            None
        };

        let displaced = token()?;
        if let (Some((_, hash)), Some(original)) = (expected, original) {
            self.journal(&Intent {
                path: path.to_owned(),
                displaced: displaced.clone(),
                original: hash,
                replacement: next.map(|f| f.digest),
            })?;
            if paths::current(&dir, name)?.as_ref() != Some(&original) {
                return Err(Failure::Changed);
            }
            paths::park(&dir, name, &self.stage, &displaced)?;
            self.stage.sync_all()?;
            dir.sync_all()?;
            let moved = paths::current(&self.stage, &displaced)?.ok_or(Failure::Changed)?;
            if !moved.same_after_rename(&original)
                || digest(&paths::regular(&self.stage, &displaced, &moved)?)? != hash
            {
                self.recover()?;
                return Err(Failure::Changed);
            }
        }
        let after = if let Some(stamp) = incoming {
            if let Err(e) = paths::move_exclusive(&self.stage, "incoming", &dir, name, &stamp) {
                self.recover()?;
                return Err(e.into());
            }
            dir.sync_all()?;
            self.stage.sync_all()?;
            let actual = paths::current(&dir, name)?.ok_or(Failure::Changed)?;
            if !stamp.same_after_rename(&actual)
                || Some(digest(&paths::regular(&dir, name, &actual)?)?) != next.map(|v| v.digest)
            {
                self.recover()?;
                return Err(Failure::Changed);
            }
            Some(revision(&actual))
        } else {
            None
        };
        if expected.is_some() {
            paths::unlink(&self.stage, &displaced)?;
            self.stage.sync_all()?;
            self.clear()?;
        }
        self.mounted()?;
        Ok(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Disk, Files) {
        let temp = tempfile::tempdir().unwrap();
        let disk = Disk::disposable(temp.path().to_owned());
        let files = Files::open(
            disk.clone(),
            [9; 16],
            None,
            None,
            tempfile::tempdir().unwrap(),
        )
        .unwrap();
        (temp, disk, files)
    }

    fn data(text: &str) -> Staged {
        Staged::from_reader(&std::env::temp_dir(), &mut text.as_bytes()).unwrap()
    }

    #[test]
    fn external_writes_are_conditional_and_missing_mount_is_not_empty() {
        let (tmp, disk, f) = fixture();
        let folder = f.mkdir("Reports").unwrap();
        let path = "Reports/April.pdf";
        let data = data("PDF bytes");
        let stamp = f.change(path, None, Some(&data)).unwrap().unwrap();
        assert_eq!(f.scan().unwrap().len(), 2);
        assert_eq!(f.read(path, &stamp).unwrap().digest, data.digest);
        assert!(f.change(path, None, Some(&data)).is_err());
        assert!(f.change("Reports", Some((&folder, [0; 32])), None).is_err());
        assert!(f.confirm_missing(path).is_err());
        f.confirm_missing("Reports/June.pdf").unwrap();
        assert!(matches!(
            Files::open(
                disk.clone(),
                [9; 16],
                Some(&f.identity),
                None,
                tempfile::tempdir().unwrap()
            ),
            Err(Failure::Lease)
        ));
        let root = tmp
            .path()
            .join("spaces")
            .join(hex::encode([9; 16]))
            .join("files");
        std::fs::write(root.join(path), b"external version").unwrap();
        assert!(
            f.change(path, Some((&stamp, data.digest)), Some(&data))
                .is_err()
        );
        assert_eq!(std::fs::read(root.join(path)).unwrap(), b"external version");
        let observed = f.scan().unwrap()[path].clone();
        let actual = f.read(path, &observed).unwrap().digest;
        let stamp = f
            .change(path, Some((&observed, actual)), Some(&data))
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read(root.join(path)).unwrap(), b"PDF bytes");
        f.change(path, Some((&stamp, data.digest)), None).unwrap();
        f.change("Reports", Some((&folder, [0; 32])), None).unwrap();
        f.confirm_missing(path).unwrap();
        std::os::unix::fs::symlink(tmp.path(), root.join("bad")).unwrap();
        assert_eq!(f.scan(), Err(Failure::Incomplete));
        assert!(f.mkdir("bad/escaped").is_err());
        assert!(!tmp.path().join("escaped").exists());
        std::fs::rename(&root, root.with_file_name("detached")).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert_eq!(f.scan(), Err(Failure::Identity));
        let known = f.identity.clone();
        drop(f);
        assert!(matches!(
            Files::open(
                disk,
                [9; 16],
                Some(&known),
                None,
                tempfile::tempdir().unwrap()
            ),
            Err(Failure::Identity)
        ));
    }

    #[test]
    fn restart_mid_replacement_preserves_competing_writes() {
        for concurrent in [true, false] {
            let (_tmp, disk, f) = fixture();
            let data = data("original");
            f.change("Quarter", None, Some(&data)).unwrap();
            let displaced = token().unwrap();
            f.journal(&Intent {
                path: "Quarter".into(),
                displaced: displaced.clone(),
                original: data.digest,
                replacement: Some([1; 32]),
            })
            .unwrap();
            paths::park(&f.root, "Quarter", &f.work, &displaced).unwrap();
            if concurrent {
                paths::exclusive(&f.root, "Quarter")
                    .unwrap()
                    .write_all(b"external")
                    .unwrap();
            }
            let known = f.identity.clone();
            drop(f);
            let f = Files::open(
                disk,
                [9; 16],
                Some(&known),
                None,
                tempfile::tempdir().unwrap(),
            )
            .unwrap();
            let scan = f.scan().unwrap();
            let path = if concurrent {
                assert_eq!(scan.len(), 2);
                assert_eq!(
                    f.read("Quarter", &scan["Quarter"]).unwrap().digest,
                    *blake3::hash(b"external").as_bytes()
                );
                format!("Recovered-{displaced}")
            } else {
                "Quarter".to_string()
            };
            assert_eq!(f.read(&path, &scan[&path]).unwrap().digest, data.digest);
            assert!(paths::list(&f.work).unwrap().0.is_empty());
        }
    }
}
