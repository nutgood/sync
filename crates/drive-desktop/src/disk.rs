//! Finder paths are untrusted in both directions. Open one component at a
//! time under pinned directories. Never follow an alias out of the mirror,
//! truncate an existing destination or infer deletions from an incomplete scan.
use crate::{Error, Result, message, random};
use fsync_client::{ByteSource, HostError, LocalFuture, PutSource, ReadStream};
use rustix::fs::{self as at, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use unicode_normalization::UnicodeNormalization;

pub const MAX_PATH_BYTES: usize = 3000;
pub const PRIVATE: &str = ".drive-local";
const REMOVED: &str = "Recovered";
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);
const DIR_FLAGS: OFlags = FILE_FLAGS.union(OFlags::DIRECTORY);
const MODE: Mode = Mode::RWXU;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub path: PathBuf,
    inode: u64,
    marker: String,
    #[serde(default)]
    external: bool,
    #[serde(default)]
    pub only: Option<String>,
}
impl Binding {
    /// A stable mark for one item that no other mirror produces.
    pub fn tag(&self, id: &[u8]) -> String {
        let mut hash = blake3::Hasher::new();
        hash.update(self.marker.as_bytes()).update(id);
        hash.finalize().to_hex()[..8].to_owned()
    }
    fn private_name(&self) -> String {
        if self.external {
            format!(
                "{PRIVATE}-{}",
                self.marker.chars().take(12).collect::<String>()
            )
        } else {
            PRIVATE.into()
        }
    }
    pub fn selected_path(&self) -> PathBuf {
        self.only
            .as_ref()
            .map_or_else(|| self.path.clone(), |name| self.path.join(name))
    }
}

/// A read-only preview. A second inspection at confirmation must describe
/// the same tree, including the identities of the selected directory and file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub path: PathBuf,
    pub folder: bool,
    pub files: usize,
    pub folders: usize,
    pub skipped: usize,
    pub bytes: u64,
    #[serde(skip)]
    inode: u64,
    #[serde(skip)]
    dev: u64,
    #[serde(skip)]
    snapshot: [u8; 32],
}

pub fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
pub fn parent(path: &str) -> &str {
    path.rsplit_once('/').map(|v| v.0).unwrap_or("")
}
pub fn child(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}
pub fn under(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|suffix| suffix.starts_with('/'))
}
pub fn fold(name: &str) -> String {
    name.nfc().flat_map(char::to_lowercase).collect()
}
pub fn ignored(name: &str) -> bool {
    name.starts_with('.')
        || name.starts_with("~$")
        || name == "Icon\r"
        || name.ends_with(".crdownload")
        || name.ends_with(".download")
}
pub fn usable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !ignored(name)
        && !name.contains(['/', ':', '\\'])
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}
fn valid(path: &str) -> Result<()> {
    if path.len() > MAX_PATH_BYTES || !path.split('/').all(usable) {
        Err(message("This filename cannot be synced to Finder."))
    } else {
        Ok(())
    }
}
/// The picker may explicitly grant one dotfile. Never expand that exception
/// to a recursive scan or to a name supplied by another device.
fn explicit_name(name: &str) -> bool {
    name.len() <= 255
        && name != ".DS_Store"
        && !name.starts_with(PRIVATE)
        && usable(name.strip_prefix('.').unwrap_or(name))
}
fn dir_at(parent: &File, name: &str) -> Result<File> {
    Ok(at::openat(parent, name, DIR_FLAGS, Mode::empty())?.into())
}
fn create_at(parent: &File, name: &str) -> Result<File> {
    Ok(at::openat(
        parent,
        name,
        OFlags::WRONLY | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )?
    .into())
}
fn root_dir(path: &Path) -> Result<File> {
    Ok(at::open(path, DIR_FLAGS, Mode::empty())?.into())
}
fn list(dir: &File) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for item in Dir::read_from(dir)? {
        let entry = item?;
        let name = entry.file_name().to_str().map_err(|_| {
            message("Rename a non-Unicode item in the Drive folder before syncing.")
        })?;
        if !matches!(name, "." | "..") {
            names.push(name.to_owned())
        }
    }
    Ok(names)
}
fn read_at(dir: &File, name: &str) -> Result<File> {
    let f: File = at::openat(dir, name, FILE_FLAGS, Mode::empty())?.into();
    let meta = f.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::Changed);
    }
    Ok(f)
}

/// Open an explicit file-picker selection. Stream the original descriptor so
/// replacing the filename during a transfer cannot switch the source.
pub fn import_file(path: &Path, data: &Path) -> Result<(String, Stamp, PutSource)> {
    let (name, file, stamp) = open_import(path, data)?;
    let (source, _) = Upload::source(file, stamp);
    Ok((name, stamp, source))
}

/// As [`import_file`], with the digest of the bytes the transfer read.
pub fn import_hashed(path: &Path, data: &Path) -> Result<(Stamp, PutSource, Digest)> {
    let (_, file, stamp) = open_import(path, data)?;
    let (source, digest) = Upload::source(file, stamp);
    Ok((stamp, source, digest))
}

/// The digest of a selected file without transferring it.
pub async fn hash_import(path: &Path, data: &Path) -> Result<(Stamp, [u8; 32])> {
    let (_, file, stamp) = open_import(path, data)?;
    let hash = tokio::task::spawn_blocking(move || {
        let mut hash = blake3::Hasher::new();
        hash.update_reader(&file)?;
        if Stamp::read(&file.metadata()?) != stamp {
            return Err(Error::Changed);
        }
        Ok(hash.finalize().into())
    })
    .await??;
    Ok((stamp, hash))
}

pub fn open_import(path: &Path, data: &Path) -> Result<(String, File, Stamp)> {
    let invalid = || message("Choose a regular file outside Drive’s application data.");
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .filter(|n| usable(n))
        .ok_or_else(invalid)?;
    let parent = path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(invalid)?
        .canonicalize()?;
    if parent.starts_with(data.canonicalize()?) {
        return Err(invalid());
    }
    let file = read_at(&root_dir(&parent)?, name).map_err(|_| invalid())?;
    let stamp = Stamp::read(&file.metadata()?);
    Ok((name.to_owned(), file, stamp))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub folder: bool,
    pub inode: u64,
    pub len: u64,
    pub modified: (i64, i64),
    changed: (i64, i64),
    birth: Option<(u64, u32)>,
}
impl Stamp {
    pub(crate) fn read(meta: &Metadata) -> Self {
        Self {
            folder: meta.is_dir(),
            inode: meta.ino(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
            birth: meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|t| (t.as_secs(), t.subsec_nanos())),
        }
    }
    pub fn file_id(&self) -> (u64, bool, Option<(u64, u32)>) {
        (self.inode, self.folder, self.birth)
    }
    pub fn modified_ms(&self) -> u64 {
        self.modified.0.max(0) as u64 * 1000 + self.modified.1.max(0) as u64 / 1_000_000
    }
    // Directories change when their children do. Compare their identity only.
    pub fn matches(self, other: Self) -> bool {
        self == other || self.folder && self.file_id() == other.file_id()
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Scan {
    pub files: BTreeMap<String, Stamp>,
    pub blocked: BTreeSet<String>,
    /// Blocked because this account can't open them.
    pub unreadable: BTreeSet<String>,
    /// Inodes of unreadable items. One that was renamed isn't missing.
    hidden: BTreeSet<(u64, bool)>,
    pub skipped: usize,
}
impl Scan {
    pub fn hides(&self, stamp: Stamp) -> bool {
        self.hidden.contains(&(stamp.inode, stamp.folder))
    }
    fn unreadable(&mut self, path: &str) {
        self.files.remove(path);
        self.blocked.insert(path.to_owned());
        self.unreadable.insert(path.to_owned());
    }
    pub fn blocked(&self, path: &str) -> bool {
        let mut part = path;
        while !part.is_empty() {
            if self.blocked.contains(part) {
                return true;
            }
            part = parent(part);
        }
        false
    }
}

#[derive(Debug)]
pub struct Root {
    pub binding: Binding,
    dir: File,
    private: File,
    dev: u64,
}

impl Root {
    fn validate_location(path: &Path, data: &Path) -> Result<PathBuf> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(message("Choose a dedicated Drive folder."));
        }
        if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            return Err(Error::Detached);
        }
        let parent = path.parent().ok_or(Error::Detached)?.canonicalize()?;
        let path = parent.join(path.file_name().ok_or(Error::Detached)?);
        let data = data.canonicalize()?;
        if path.starts_with(&data) || data.starts_with(&path) {
            return Err(message("Choose a folder outside Drive’s application data."));
        }
        if parent
            .ancestors()
            .any(|p| p.join(PRIVATE).join("identity").exists())
        {
            return Err(message("Choose a folder outside other Drive folders."));
        }
        Ok(path)
    }
    pub fn locate(binding: &Binding, path: &Path, data: &Path) -> Result<Binding> {
        let candidate = Binding {
            path: Self::validate_location(path, data)?,
            ..binding.clone()
        };
        Self::open(candidate.clone())?;
        Ok(candidate)
    }
    pub fn create(path: &Path, data: &Path) -> Result<Arc<Self>> {
        let path = Self::validate_location(path, data)?;
        if !path.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&path)?
        }
        let dir = root_dir(&path)?;
        if list(&dir)?.iter().any(|s| s != ".DS_Store") {
            return Err(message(
                "Choose an empty folder. Drive won’t merge a pre-existing folder with your account.",
            ));
        }
        Self::initialize(path, dir, false, None)
    }
    fn initialize(
        path: PathBuf,
        dir: File,
        external: bool,
        only: Option<String>,
    ) -> Result<Arc<Self>> {
        let binding = Binding {
            path,
            inode: dir.metadata()?.ino(),
            marker: hex::encode(random::<24>()?),
            external,
            only,
        };
        let name = binding.private_name();
        at::mkdirat(&dir, name.as_str(), MODE)?;
        let private = dir_at(&dir, &name)?;
        at::mkdirat(&private, REMOVED, MODE)?;
        let mut f = create_at(&private, "identity")?;
        f.write_all(binding.marker.as_bytes())?;
        f.sync_all()?;
        private.sync_all()?;
        dir.sync_all()?;
        Self::open(binding)
    }
    pub fn inspect_location(path: &Path, data: &Path, others: &[Binding]) -> Result<Candidate> {
        let path = Self::validate_location(path, data)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| explicit_name(n))
            .ok_or_else(|| message("Choose a regular file or folder."))?;
        // Resolve links in parent components and normalize case for volumes
        // where two spellings can select the same place.
        let normalized = fold(path.to_str().ok_or(Error::Detached)?);
        if normalized.contains("/library/cloudstorage/")
            || normalized.ends_with("/library/cloudstorage")
            || path
                .ancestors()
                .filter_map(Path::file_name)
                .any(|n| n.to_string_lossy().starts_with(PRIVATE))
            || others.iter().any(|b| {
                let other = fold(&b.selected_path().to_string_lossy());
                under(&normalized, &other) || under(&other, &normalized)
            })
        {
            return Err(message(
                "Choose a location outside other synced files and folders.",
            ));
        }
        let meta = path.symlink_metadata()?;
        let folder = meta.is_dir();
        if !folder && (!meta.is_file() || meta.nlink() != 1) {
            return Err(message(
                "Choose a regular file or folder. Links cannot be synced in place.",
            ));
        }
        let base = if folder {
            path.as_path()
        } else {
            path.parent().ok_or(Error::Detached)?
        };
        let dir = root_dir(base)?;
        let id = dir.metadata()?;
        let mut scan = Scan::default();
        if folder {
            if path.join(PRIVATE).join("identity").try_exists()? {
                return Err(Error::Detached);
            }
            Self::scan_dir(id.dev(), &dir, "", 0, &mut scan)?;
        } else {
            let file = read_at(&dir, name)?;
            if id.dev() != file.metadata()?.dev() {
                return Err(Error::Detached);
            }
            scan.files
                .insert(name.into(), Stamp::read(&file.metadata()?));
        }
        let files = scan.files.values().filter(|s| !s.folder).count();
        let bytes = scan
            .files
            .values()
            .filter(|s| !s.folder)
            .map(|s| s.len)
            .sum();
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &scan)?;
        Ok(Candidate {
            path,
            folder,
            files,
            folders: scan.files.len() - files,
            skipped: scan.skipped + scan.blocked.len(),
            bytes,
            inode: id.ino(),
            dev: id.dev(),
            snapshot: hash.finalize().into(),
        })
    }
    pub fn bind_location(candidate: &Candidate) -> Result<Arc<Self>> {
        let mut path = candidate.path.clone();
        let mut only = None;
        if !candidate.folder {
            only = Some(
                path.file_name()
                    .and_then(|s| s.to_str())
                    .ok_or(Error::Detached)?
                    .to_owned(),
            );
            path.pop();
        }
        let dir = root_dir(&path)?;
        let meta = dir.metadata()?;
        if meta.dev() != candidate.dev || meta.ino() != candidate.inode {
            return Err(Error::Detached);
        }
        Self::initialize(path, dir, true, only)
    }
    pub fn open(binding: Binding) -> Result<Arc<Self>> {
        let dir = root_dir(&binding.path).map_err(|_| Error::Detached)?;
        let private = dir_at(&dir, &binding.private_name()).map_err(|_| Error::Detached)?;
        let dev = dir.metadata()?.dev();
        let result = Self {
            binding,
            dir,
            private,
            dev,
        };
        result.check()?;
        Ok(Arc::new(result))
    }
    pub fn check(&self) -> Result<()> {
        let actual = root_dir(&self.binding.path).map_err(|_| Error::Detached)?;
        let m = actual.metadata()?;
        if m.ino() != self.binding.inode || m.dev() != self.dev {
            return Err(Error::Detached);
        }
        let p = dir_at(&actual, &self.binding.private_name()).map_err(|_| Error::Detached)?;
        let pm = p.metadata()?;
        if pm.dev() != self.dev || pm.ino() != self.private.metadata()?.ino() {
            return Err(Error::Detached);
        }
        let mut b = vec![];
        let file = read_at(&p, "identity").map_err(|_| Error::Detached)?;
        file.take(128).read_to_end(&mut b)?;
        if b != self.binding.marker.as_bytes() {
            return Err(Error::Detached);
        }
        Ok(())
    }
    /// Drop only our own empty bookkeeping. A recovery file or an unexpected
    /// entry always keeps the private directory intact.
    pub fn release(&self) -> Result<()> {
        if !self.binding.external {
            return Err(Error::Detached);
        }
        self.check()?;
        let contents = list(&self.private)?;
        if contents.len() != 2
            || !contents.iter().any(|n| n == "identity")
            || !list(&dir_at(&self.private, REMOVED)?)?.is_empty()
        {
            return Ok(());
        }
        at::unlinkat(&self.private, REMOVED, AtFlags::REMOVEDIR)?;
        at::unlinkat(&self.private, "identity", AtFlags::empty())?;
        at::unlinkat(
            &self.dir,
            self.binding.private_name().as_str(),
            AtFlags::REMOVEDIR,
        )?;
        self.dir.sync_all()?;
        Ok(())
    }
    fn container(&self, path: &str) -> Result<File> {
        if let Some(name) = &self.binding.only {
            if path != name || !explicit_name(path) {
                return Err(Error::Detached);
            }
        } else {
            valid(path)?;
        }
        let mut f = self.dir.try_clone()?;
        for part in parent(path).split('/').filter(|v| !v.is_empty()) {
            f = dir_at(&f, part)?;
            if f.metadata()?.dev() != self.dev {
                return Err(Error::Detached);
            }
        }
        Ok(f)
    }
    fn file(&self, path: &str) -> Result<File> {
        let dir = self.container(path)?;
        let file = read_at(&dir, leaf(path))?;
        if file.metadata()?.dev() != self.dev {
            return Err(Error::Detached);
        }
        Ok(file)
    }
    fn stat(&self, path: &str) -> Result<Stamp> {
        let dir = self.container(path)?;
        let f: File = at::openat(&dir, leaf(path), FILE_FLAGS, Mode::empty())?.into();
        let m = f.metadata()?;
        if m.dev() != self.dev || !(m.is_dir() || m.is_file() && m.nlink() == 1) {
            return Err(Error::Changed);
        }
        Ok(Stamp::read(&m))
    }
    pub fn unchanged(&self, path: &str, expected: Stamp) -> Result<()> {
        if !self.stat(path)?.matches(expected) {
            return Err(Error::Changed);
        }
        Ok(())
    }
    pub fn absent(&self, path: &str) -> Result<bool> {
        match self.container(path) {
            Ok(dir) => match at::statat(&dir, leaf(path), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(false),
                Err(rustix::io::Errno::NOENT) => Ok(true),
                Err(e) => Err(e.into()),
            },
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e),
        }
    }
    /// The recorded item is no longer at this path, even if another one is.
    pub fn vacated(&self, path: &str, expected: Stamp) -> Result<bool> {
        Ok(self.absent(path)? || self.stat(path)?.file_id() != expected.file_id())
    }
    pub async fn scan(self: &Arc<Self>) -> Result<Scan> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            this.check()?;
            let mut scan = Scan::default();
            if let Some(name) = &this.binding.only {
                // Never enumerate a selected file's siblings. Editors can
                // replace a file atomically, but never substitute a directory.
                if !this.absent(name)? {
                    let file = this.file(name).map_err(|_| message("The selected file became a link or folder. Restore the file to resume sync."))?;
                    scan.files.insert(name.clone(), Stamp::read(&file.metadata()?));
                }
            } else {
                Self::scan_dir(this.dev, &this.dir, "", 0, &mut scan)?;
            }
            this.check()?;
            Ok(scan)
        })
        .await?
    }
    /// One item must not hide the rest of the folder. Report an item that
    /// can't be read. If it disappeared, the listing is out of date and the
    /// scan starts over. A shortage of system resources says nothing about
    /// this item, so it stops the scan.
    fn entry<T>(result: Result<T>) -> Result<Option<T>> {
        use rustix::io::Errno;
        let error = match result {
            Ok(value) => return Ok(Some(value)),
            Err(Error::Io(e)) => e,
            Err(e) => return Err(e),
        };
        match Errno::from_io_error(&error) {
            Some(Errno::NOENT | Errno::LOOP | Errno::NOTDIR | Errno::STALE) => Err(Error::Changed),
            Some(Errno::MFILE | Errno::NFILE | Errno::NOMEM | Errno::INTR) | None => {
                Err(error.into())
            }
            Some(_) => Ok(None),
        }
    }
    fn scan_dir(dev: u64, dir: &File, path: &str, depth: u32, scan: &mut Scan) -> Result<()> {
        if depth > 128 {
            return Err(message("Drive folders may be at most 128 levels deep."));
        }
        let mut names: BTreeMap<String, String> = BTreeMap::new();
        let before = Stamp::read(&dir.metadata()?);
        let entries = if depth == 0 {
            list(dir)?
        } else if let Some(entries) = Self::entry(list(dir))? {
            entries
        } else {
            scan.hidden.insert((before.inode, true));
            scan.unreadable(path);
            return Ok(());
        };
        if depth != 0
            && entries
                .iter()
                .any(|s| s == PRIVATE || s.starts_with(".drive-local-"))
        {
            scan.blocked.insert(path.into());
            return Ok(());
        }
        for name in entries {
            if ignored(&name) {
                scan.skipped += 1;
                continue;
            }
            let rel = child(path, &name);
            if let Some(previous) = names.insert(fold(&name), rel.clone()) {
                scan.blocked.insert(previous);
                scan.blocked.insert(rel);
                continue;
            }
            if !usable(&name) || rel.len() > MAX_PATH_BYTES {
                scan.blocked.insert(rel);
                continue;
            }
            let stat = at::statat(dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW);
            let Some(st) = Self::entry(stat.map_err(Error::from))? else {
                scan.unreadable(&rel);
                continue;
            };
            let kind = FileType::from_raw_mode(st.st_mode);
            if !matches!(kind, FileType::RegularFile | FileType::Directory) {
                scan.blocked.insert(rel);
                continue;
            }
            let file = at::openat(dir, name.as_str(), FILE_FLAGS, Mode::empty());
            let Some(f) = Self::entry(file.map(File::from).map_err(Error::from))? else {
                scan.hidden.insert((st.st_ino, kind == FileType::Directory));
                scan.unreadable(&rel);
                continue;
            };
            let m = f.metadata()?;
            if m.dev() != dev || !(m.is_dir() || m.is_file() && m.nlink() == 1) {
                scan.blocked.insert(rel);
                continue;
            }
            let stamp = Stamp::read(&m);
            scan.files.insert(rel.clone(), stamp);
            if stamp.folder {
                Self::scan_dir(dev, &f, &rel, depth + 1, scan)?;
            }
        }
        if Stamp::read(&dir.metadata()?) != before {
            return Err(Error::Changed);
        }
        Ok(())
    }
    pub fn mkdir(&self, path: &str) -> Result<Stamp> {
        self.check()?;
        let dir = self.container(path)?;
        at::mkdirat(&dir, leaf(path), MODE)?;
        dir.sync_all()?;
        self.stat(path)
    }
    pub fn rename(&self, from: &str, to: &str, expected: Stamp) -> Result<Stamp> {
        self.check()?;
        let old = self.container(from)?;
        let new = self.container(to)?;
        self.unchanged(from, expected)?;
        at::renameat_with(&old, leaf(from), &new, leaf(to), RenameFlags::NOREPLACE)?;
        old.sync_all()?;
        new.sync_all()?;
        let now = self.stat(to)?;
        if expected.file_id() != now.file_id() {
            return Err(Error::Changed);
        }
        Ok(now)
    }
    pub fn preserve_conflict(&self, path: &str, stamp: Stamp) -> Result<String> {
        let suffix = hex::encode(random::<4>()?);
        let name = conflict_name(leaf(path).trim_start_matches('.'), &suffix);
        let renamed = child(parent(path), &name);
        if self.binding.only.is_some() {
            self.check()?;
            self.unchanged(path, stamp)?;
            // A conflict copy is always a fresh sibling, never a destination
            // chosen by a remote node. It is outside the single-file selection.
            at::renameat_with(
                &self.dir,
                path,
                &self.dir,
                name.as_str(),
                RenameFlags::NOREPLACE,
            )?;
            self.dir.sync_all()?;
        } else {
            self.rename(path, &renamed, stamp)?;
        }
        Ok(renamed)
    }
    pub fn recover(&self, path: &str, expected: Stamp) -> Result<String> {
        self.check()?;
        let dir = self.container(path)?;
        let removed = dir_at(&self.private, REMOVED)?;
        self.unchanged(path, expected)?;
        let name = recovered_name(leaf(path))?;
        at::renameat_with(
            &dir,
            leaf(path),
            &removed,
            name.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        removed.sync_all()?;
        dir.sync_all()?;
        Ok(name)
    }
    pub fn upload(&self, path: &str, stamp: Stamp) -> Result<(PutSource, Digest)> {
        let file = self.file(path)?;
        if Stamp::read(&file.metadata()?) != stamp {
            return Err(Error::Changed);
        }
        Ok(Upload::source(file, stamp))
    }
    pub async fn digest(&self, path: &str, stamp: Stamp) -> Result<[u8; 32]> {
        let file = self.file(path)?;
        tokio::task::spawn_blocking(move || {
            if Stamp::read(&file.metadata()?) != stamp {
                return Err(Error::Changed);
            }
            let mut hash = blake3::Hasher::new();
            hash.update_reader(&file)?;
            if Stamp::read(&file.metadata()?) != stamp {
                return Err(Error::Changed);
            }
            Ok(hash.finalize().into())
        })
        .await?
    }
    pub fn text(&self, path: &str, stamp: Stamp) -> Result<(String, [u8; 32])> {
        let file = self.file(path)?;
        if Stamp::read(&file.metadata()?) != stamp {
            return Err(Error::Changed);
        }
        crate::documents::read_text(file, stamp)
    }
    /// Collect bytes that may exist nowhere else. They count as recovered
    /// only after [`Download::recover`]. An unfinished copy is removed.
    pub fn copy(self: &Arc<Self>) -> Result<Copy> {
        let (file, staged) = self.partial()?;
        Ok(Copy {
            file,
            staged,
            hash: blake3::Hasher::new(),
        })
    }
    fn partial(self: &Arc<Self>) -> Result<(tokio::fs::File, Download)> {
        self.check()?;
        let name = format!("partial-{}", hex::encode(random::<16>()?));
        let f = tokio::fs::File::from_std(create_at(&self.private, &name)?);
        let tmp = Download {
            root: self.clone(),
            name,
            hash: [0; 32],
            discard: true,
        };
        Ok((f, tmp))
    }
    pub async fn stage_text(self: &Arc<Self>, text: &str) -> Result<Download> {
        let (mut f, mut tmp) = self.partial()?;
        f.write_all(text.as_bytes()).await?;
        f.flush().await?;
        f.sync_all().await?;
        tmp.hash = blake3::hash(text.as_bytes()).into();
        Ok(tmp)
    }
    pub async fn fetch(
        self: &Arc<Self>,
        mut stream: ReadStream,
        mtime: Option<i64>,
        progress: &Cell<u64>,
    ) -> Result<Download> {
        let (mut f, mut tmp) = self.partial()?;
        let mut digest = blake3::Hasher::new();
        while let Some(part) = crate::client::patient(stream.next()).await {
            let bytes = part?;
            digest.update(&bytes);
            f.write_all(&bytes).await?;
            progress.set(progress.get() + bytes.len() as u64);
        }
        f.flush().await?;
        let f = f.into_std().await;
        if let Some(t) = mtime
            .and_then(|v| u64::try_from(v).ok())
            .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
        {
            let _ = f.set_modified(t);
        }
        f.sync_all()?;
        tmp.hash = digest.finalize().into();
        Ok(tmp)
    }
}

/// A new name in Recovered Files. It always ends with the original one.
fn recovered_name(name: &str) -> Result<String> {
    let name = name.replace(|c: char| c == '/' || c.is_control(), "_");
    Ok(format!(
        "{} {}",
        hex::encode(random::<6>()?),
        clip(&name, 225)
    ))
}

fn clip(name: &str, n: usize) -> &str {
    {
        let mut i = n.min(name.len());
        while !name.is_char_boundary(i) {
            i -= 1;
        }
        &name[..i]
    }
}
fn annotated(name: &str, note: &str) -> String {
    let (stem, suffix) = name
        .rsplit_once('.')
        .filter(|(_, s)| s.len() < 20)
        .map(|(a, b)| (a, format!(".{b}")))
        .unwrap_or((name, String::new()));
    format!("{} ({note}){suffix}", clip(stem, 200))
}
pub fn conflict_name(name: &str, id: &str) -> String {
    let platform = if cfg!(target_os = "ios") {
        "iOS"
    } else {
        "Mac"
    };
    annotated(name, &format!("{platform} conflict {id}"))
}
/// A temporary name for an item that trades places with another one. Applying
/// it again returns the same name.
pub fn transit_name(name: &str, tag: &str) -> String {
    let note = format!("moving {tag}");
    if name.contains(&format!("({note})")) {
        name.to_owned()
    } else {
        annotated(name, &note)
    }
}

pub struct Download {
    root: Arc<Root>,
    name: String,
    pub hash: [u8; 32],
    discard: bool,
}
impl Drop for Download {
    fn drop(&mut self) {
        if self.discard {
            let _ = at::unlinkat(&self.root.private, self.name.as_str(), AtFlags::empty());
        }
    }
}
impl Download {
    pub fn publish(self, path: &str, previous: Option<Stamp>) -> Result<Stamp> {
        self.publish_with(path, previous, || {})
    }

    fn publish_with(
        mut self,
        path: &str,
        previous: Option<Stamp>,
        after_swap: impl FnOnce(),
    ) -> Result<Stamp> {
        let root = &self.root;
        root.check()?;
        let dir = root.container(path)?;
        // Keep a descriptor to the bytes we hashed. Another app can atomically
        // replace the destination as soon as rename returns, even before the
        // directory sync. Its inode must never become our download baseline.
        let staged = read_at(&root.private, &self.name)?;
        let before = Stamp::read(&staged.metadata()?);
        let flags = if let Some(old) = previous {
            root.unchanged(path, old)?;
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        at::renameat_with(&root.private, self.name.as_str(), &dir, leaf(path), flags)?;
        // After an exchange the old directory entry belongs to the user.
        // Retain it if the source changed in the final rename window.
        self.discard = false;
        after_swap();
        let installed = Stamp::read(&staged.metadata()?);
        dir.sync_all()?;
        if let Some(old) = previous {
            let prior = read_at(&root.private, &self.name)?;
            let stamp = Stamp::read(&prior.metadata()?);
            if stamp.file_id() != old.file_id()
                || stamp.modified != old.modified
                || stamp.len != old.len
            {
                let recovered = dir_at(&root.private, REMOVED)?;
                at::renameat_with(
                    &root.private,
                    self.name.as_str(),
                    recovered,
                    recovered_name(leaf(path))?.as_str(),
                    RenameFlags::NOREPLACE,
                )?;
                return Err(Error::Changed);
            }
            self.discard = true;
        }
        // Rename can legitimately change ctime. If the editor wrote in
        // place, retain the earlier stamp so the next scan hashes its edit.
        Ok(
            if installed.len == before.len && installed.modified == before.modified {
                installed
            } else {
                before
            },
        )
    }
}

/// A copy of unsent content on its way to Recovered Files.
pub struct Copy {
    file: tokio::fs::File,
    staged: Download,
    hash: blake3::Hasher,
}
impl Copy {
    pub async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.hash.update(bytes);
        self.file.write_all(bytes).await?;
        Ok(())
    }
    /// Store the bytes durably, dated to when they were saved.
    pub async fn finish(mut self, saved_ms: u64) -> Result<Download> {
        self.file.flush().await?;
        let file = self.file.into_std().await;
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_millis(saved_ms));
        tokio::task::spawn_blocking(move || file.sync_all()).await??;
        self.staged.hash = self.hash.finalize().into();
        Ok(self.staged)
    }
}
impl Download {
    /// Move finished bytes to Recovered Files. Returns their name there.
    pub fn recover(mut self, name: &str) -> Result<String> {
        let root = &self.root;
        root.check()?;
        let folder = dir_at(&root.private, REMOVED)?;
        let name = recovered_name(name)?;
        at::renameat_with(
            &root.private,
            self.name.as_str(),
            &folder,
            name.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        self.discard = false;
        folder.sync_all()?;
        root.private.sync_all()?;
        Ok(name)
    }
}

#[derive(Clone, Default)]
pub struct Digest(Rc<Cell<Option<[u8; 32]>>>);
impl Digest {
    pub fn value(&self) -> Result<[u8; 32]> {
        self.0.get().ok_or(Error::Changed)
    }
}
struct Upload {
    file: tokio::fs::File,
    stamp: Stamp,
    bytes: u64,
    hash: blake3::Hasher,
    digest: Digest,
}
impl Upload {
    fn source(file: File, stamp: Stamp) -> (PutSource, Digest) {
        let digest = Digest::default();
        let source = Self {
            file: tokio::fs::File::from_std(file),
            stamp,
            bytes: 0,
            hash: blake3::Hasher::new(),
            digest: digest.clone(),
        };
        (PutSource::reader(source), digest)
    }
}
impl ByteSource for Upload {
    fn size_hint(&self) -> Option<u64> {
        Some(self.stamp.len.saturating_sub(self.bytes))
    }
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> LocalFuture<'a, std::result::Result<usize, HostError>> {
        Box::pin(async move {
            let io = |_: io::Error| HostError::Other("Drive couldn't read the file.".into());
            let n = self.file.read(buf).await.map_err(io)?;
            self.bytes += n as u64;
            self.hash.update(&buf[..n]);
            if self.bytes > self.stamp.len {
                return Err(HostError::Other("File grew while syncing".into()));
            }
            if n == 0 && !buf.is_empty() {
                if self.bytes != self.stamp.len
                    || Stamp::read(&self.file.metadata().await.map_err(io)?) != self.stamp
                {
                    return Err(HostError::Other("File changed while syncing".into()));
                }
                self.digest.0.set(Some(self.hash.finalize().into()));
            }
            Ok(n)
        })
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn an_editor_save_during_publication_never_becomes_the_download_stamp() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("Data");
        fs::create_dir(&data).unwrap();
        let path = temp.path().join("Drive");
        let drive = Root::create(&path, &data).unwrap();
        for (name, replace) in [("First.txt", true), ("Second.txt", false)] {
            let target = path.join(name);
            for old in [None, Some("before")] {
                let previous = old.map(|text| {
                    fs::write(&target, text).unwrap();
                    drive.stat(name).unwrap()
                });
                let staged = drive.stage_text("incoming").await.unwrap();
                let saved = staged
                    .publish_with(name, previous, || {
                        if replace {
                            let next = temp.path().join("editor.tmp");
                            // Identical length and timestamp. Only the identity changed.
                            fs::write(&next, "revision").unwrap();
                            let time = fs::metadata(&target).unwrap().modified().unwrap();
                            File::options()
                                .write(true)
                                .open(&next)
                                .unwrap()
                                .set_modified(time)
                                .unwrap();
                            fs::rename(next, &target).unwrap();
                        } else {
                            fs::write(&target, "incoming!").unwrap();
                        }
                    })
                    .unwrap();
                assert_eq!(saved.len, 8);
                let current = drive.stat(name).unwrap();
                assert!(!saved.matches(current));
                assert_eq!(
                    fs::read_to_string(&target).unwrap(),
                    if replace { "revision" } else { "incoming!" }
                );
            }
        }
    }

    #[tokio::test]
    async fn files_that_disappear_during_a_scan_only_restart_it() {
        use rustix::io::Errno;
        let failed = |e: Errno| Root::entry::<()>(Err(e.into()));
        assert!(matches!(failed(Errno::NOENT), Err(Error::Changed)));
        assert!(matches!(failed(Errno::ACCESS), Ok(None)));
        assert!(matches!(failed(Errno::IO), Ok(None)));
        assert!(matches!(failed(Errno::MFILE), Err(Error::Io(_))));

        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("Data");
        fs::create_dir(&data).unwrap();
        let path = temp.path().join("Drive");
        let drive = Root::create(&path, &data).unwrap();
        fs::write(path.join("kept"), b"kept").unwrap();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = done.clone();
        let editor = std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for i in 0..20 {
                    fs::write(path.join(format!("tmp{i}")), b"").unwrap();
                }
                for i in 0..20 {
                    fs::remove_file(path.join(format!("tmp{i}"))).unwrap();
                }
            }
        });
        for _ in 0..300 {
            match drive.scan().await {
                Ok(scan) => assert!(scan.files.contains_key("kept") && scan.blocked.is_empty()),
                Err(e) => assert!(matches!(e, Error::Changed), "{e}"),
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        editor.join().unwrap();
    }

    #[tokio::test]
    async fn never_follows_links_or_adopts_a_replaced_root() {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir().unwrap();
        let data = t.path().join("Data");
        fs::create_dir(&data).unwrap();
        let path = t.path().join("Drive");
        let drive = Root::create(&path, &data).unwrap();
        fs::write(data.join("private"), b"private").unwrap();
        symlink(&data, path.join("alias")).unwrap();
        fs::hard_link(data.join("private"), path.join("link")).unwrap();
        let scan = drive.scan().await.unwrap();
        assert!(scan.files.is_empty());
        assert!(scan.blocked("alias/child"));
        assert!(scan.blocked("link"));
        assert!(drive.file("alias/private").is_err());
        assert!(drive.file("../Data/private").is_err());
        assert!(drive.mkdir("alias/test").is_err());
        fs::rename(&path, t.path().join("old")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(drive.scan().await, Err(Error::Detached)));
        assert!(Root::open(drive.binding.clone()).is_err());
    }
    #[test]
    fn require_empty_folder_and_never_overwrite_a_move() {
        let t = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = t.path().join("Drive");
        let drive = Root::create(&path, data.path()).unwrap();
        assert!(Root::create(&path.join("Nested"), data.path()).is_err());
        fs::write(path.join("a"), b"A").unwrap();
        fs::write(path.join("b"), b"B").unwrap();
        assert!(Root::create(&path, data.path()).is_err());
        let a = drive.stat("a").unwrap();
        assert!(drive.rename("a", "b", a).is_err());
        assert_eq!(fs::read(path.join("b")).unwrap(), b"B");
        assert!(drive.file("a/../b").is_err());
    }
    #[test]
    fn locate_only_accepts_the_original_moved_directory() {
        let t = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = t.path().join("Drive");
        let original = Root::create(&path, data.path()).unwrap();
        let moved = t.path().join("My Drive");
        fs::rename(&path, &moved).unwrap();
        let other = Root::create(&path, data.path()).unwrap();
        assert!(Root::locate(&original.binding, &path, data.path()).is_err());
        assert!(Root::locate(&other.binding, &moved, data.path()).is_err());
        let found = Root::locate(&original.binding, &moved, data.path()).unwrap();
        assert_eq!(found.path, moved.canonicalize().unwrap());
        assert_eq!(found.marker, original.binding.marker);
    }
}
