//! FD-relative filesystem operations. Absolute paths are used only for the
//! operator's configured directories. Never follow an entry in the library
//! out of that tree or across a nested mount, including during a rescan.
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::error::{Fault, Result, TOO_MANY, valid_token};
use fsync_proto::filesystem::{Kind, MAX_SIZE, valid_name};
use rustix::fs::{self, AtFlags, Mode, OFlags, ResolveFlags, StatxFlags};
use rustix::io::Errno;

#[cfg(any(test, feature = "testing"))]
use super::emulated::{has_birth, stored};
#[cfg(not(any(test, feature = "testing")))]
fn stored<'a>(_: &File, name: &'a str) -> std::borrow::Cow<'a, str> {
    name.into()
}

const SAFE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_XDEV);
const FLAGS: OFlags = OFlags::CLOEXEC.union(OFlags::NOFOLLOW);

/// A physical identity plus an observation of its contents. Birth time
/// distinguishes reused inode numbers when the filesystem supplies it.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Stamp {
    pub kind: Kind,
    pub identity: String,
    pub size: u64,
    pub modified: i64,
    pub change: String,
    pub mode: u32,
}
impl Stamp {
    /// Some servers start reporting creation times after a filesystem or
    /// client upgrade. Only accept a gain in precision, never a lost or
    /// changed timestamp once one was learned.
    pub fn matches_identity(&self, observed: &Stamp) -> bool {
        self.kind == observed.kind && self.matches_id(&observed.identity)
    }
    pub fn matches_id(&self, observed: &str) -> bool {
        self.identity == observed
            || self.identity.strip_suffix(":0:0").is_some_and(|inode| {
                observed
                    .split_once(':')
                    .is_some_and(|(current, _)| current == inode)
            })
    }
    pub fn without_birth(&self) -> String {
        format!(
            "{}:0:0",
            self.identity.split(':').next().unwrap_or_default()
        )
    }
    pub fn inspect(file: &File) -> Result<Option<Self>> {
        Self::read(file, AtFlags::empty())
    }
    fn read(file: &File, sync: AtFlags) -> Result<Option<Self>> {
        Self::read_links(file, sync, 1)
    }
    fn read_links(file: &File, sync: AtFlags, links: u32) -> Result<Option<Self>> {
        let md = fs::statx(
            file,
            "",
            AtFlags::EMPTY_PATH | sync,
            StatxFlags::BASIC_STATS | StatxFlags::BTIME,
        )?;
        let kind = match fs::FileType::from_raw_mode(md.stx_mode.into()) {
            fs::FileType::Directory => Kind::Folder,
            fs::FileType::RegularFile if md.stx_nlink == links && md.stx_size <= MAX_SIZE => {
                Kind::File
            }
            _ => return Ok(None),
        };
        let mtime = md.stx_mtime;
        let ctime = md.stx_ctime;
        Ok(Some(Self {
            kind,
            identity: identity_of(file, &md),
            size: if kind == Kind::File { md.stx_size } else { 0 },
            modified: mtime
                .tv_sec
                .saturating_mul(1000)
                .saturating_add((mtime.tv_nsec / 1_000_000).into()),
            change: format!(
                "{}:{}:{}:{}",
                mtime.tv_sec, mtime.tv_nsec, ctime.tv_sec, ctime.tv_nsec
            ),
            mode: u32::from(md.stx_mode) & 0o777,
        }))
    }
    pub fn require(file: &File) -> Result<Self> {
        // Confirm reads and history copies against the backing server on
        // network filesystems, even if the local attribute cache is warm.
        Self::read(file, AtFlags::STATX_FORCE_SYNC)?.ok_or(Fault::Conflict)
    }
}

pub(super) fn root(path: &Path) -> Result<File> {
    Ok(fs::openat2(
        fs::CWD,
        path,
        OFlags::DIRECTORY | OFlags::RDONLY | FLAGS,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )?
    .into())
}

pub(super) struct FileLock(File);

impl FileLock {
    pub(super) fn acquire(file: File) -> std::result::Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }

    #[cfg(test)]
    pub(super) fn inherited_descriptor(&self) -> File {
        self.0.try_clone().unwrap()
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // A child spawned on another thread can hold a duplicate until exec.
        // Release the lock now. If this fails, the last close still releases it.
        let _ = self.0.unlock();
    }
}

pub(super) fn lock(path: &Path) -> Result<FileLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(false)
        .create(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .mode(0o600)
        .open(path)?;
    if !file.metadata()?.is_file() || file.metadata()?.nlink() != 1 {
        return Err(Fault::Bad("invalid lock file"));
    }
    FileLock::acquire(file)
        .map_err(|_| Fault::Bad("filesystem space is already locked or locking is unavailable"))
}

pub(super) fn name(value: &str) -> Result<()> {
    if valid_name(value) {
        Ok(())
    } else {
        Err(Fault::Bad("Expected a single ordinary file name."))
    }
}

fn within(parent: &File, path: &str, flags: OFlags) -> Result<File> {
    name(path)?;
    let path = stored(parent, path);
    Ok(fs::openat2(parent, &*path, flags | FLAGS, Mode::empty(), SAFE)?.into())
}
pub(super) fn dir(parent: &File, path: &str) -> Result<File> {
    within(parent, path, OFlags::DIRECTORY | OFlags::RDONLY)
}

/// Get metadata without opening a device, FIFO or socket for I/O.
pub(super) fn inspect(parent: &File, path: &str) -> Result<Option<Stamp>> {
    match within(parent, path, OFlags::PATH) {
        Ok(file) => Stamp::inspect(&file),
        Err(Fault::Conflict | Fault::Bad(_)) => Ok(None),
        Err(e) => Err(e),
    }
}
/// Refresh metadata for mutation/recovery decisions even on a client
/// with a warm NFS attribute cache. Directory scans use the cheaper inspect.
pub(super) fn current(parent: &File, path: &str) -> Result<Option<Stamp>> {
    retry_stale_lookup(|| match within(parent, path, OFlags::PATH) {
        Ok(file) => Stamp::read(&file, AtFlags::STATX_FORCE_SYNC),
        Err(Fault::Conflict | Fault::Bad(_)) => Ok(None),
        Err(e) => Err(e),
    })
}

// A peer can replace a file while SMB still caches its old handle.
// Reopen the name once so the caller can compare the new identity.
// A stale mount must still return an error, never a missing entry.
fn retry_stale_lookup(mut lookup: impl FnMut() -> Result<Option<Stamp>>) -> Result<Option<Stamp>> {
    match lookup() {
        Err(Fault::Io(e)) if e.kind() == std::io::ErrorKind::StaleNetworkFileHandle => lookup(),
        other => other,
    }
}

#[test]
fn only_a_stale_handle_reopens_the_name_once() {
    let dir = tempfile::tempdir().unwrap();
    let parent = root(dir.path()).unwrap();
    let expected = Stamp::require(&parent).unwrap();
    let mut replies = [Err(Errno::STALE.into()), Ok(Some(expected.clone()))].into_iter();
    assert_eq!(
        retry_stale_lookup(|| replies.next().unwrap()).unwrap(),
        Some(expected)
    );

    for (error, attempts) in [(Errno::STALE, 2), (Errno::IO, 1), (Errno::ACCESS, 1)] {
        let mut calls = 0;
        let result = retry_stale_lookup(|| {
            calls += 1;
            Err(error.into())
        });
        assert!(
            matches!(result, Err(Fault::Io(e)) if e.raw_os_error() == Some(error.raw_os_error()))
        );
        assert_eq!(calls, attempts);
    }
}

/// On Linux a second spelling of an SMB directory can disable server file
/// IDs across the mount. Detect aliases using a private regular file.
pub(super) fn ascii_aliases(dir: &File, marker: &str) -> Result<bool> {
    let actual = current(dir, marker)?.ok_or(Fault::Conflict)?;
    match current(dir, &marker.to_ascii_uppercase()) {
        Ok(Some(other)) => Ok(actual.identity == other.identity),
        Ok(None) | Err(Fault::Missing) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether nothing at this name can be an ordinary file or folder: it is
/// missing, or a symlink or special file on the same mount. A file with
/// several links can be part of an unfinished save, and a nested mount
/// covers whatever is below it.
pub(super) fn vacated(parent: &File, path: &str) -> Result<bool> {
    match within(parent, path, OFlags::PATH) {
        Ok(file) => {
            let kind = file.metadata()?.file_type();
            Ok(!kind.is_file() && !kind.is_dir())
        }
        Err(Fault::Missing) => Ok(true),
        Err(Fault::Conflict | Fault::Bad(_)) => Ok(false),
        Err(e) => Err(e),
    }
}
pub(super) fn regular(parent: &File, path: &str, expected: &Stamp) -> Result<File> {
    if expected.kind != Kind::File {
        return Err(Fault::Conflict);
    }
    let file = within(
        parent,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
    )?;
    if Stamp::require(&file)? != *expected {
        return Err(Fault::Conflict);
    }
    Ok(file)
}
pub(super) fn exclusive(parent: &File, name: &str) -> Result<File> {
    Ok(fs::openat2(
        parent,
        &*stored(parent, name),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | FLAGS,
        Mode::RUSR | Mode::WUSR,
        SAFE,
    )?
    .into())
}

pub(super) fn absent(parent: &File, path: &str) -> Result<()> {
    match within(parent, path, OFlags::PATH) {
        Err(Fault::Missing) => Ok(()),
        Ok(_) => Err(Fault::Conflict),
        Err(e) => Err(e),
    }
}

const MAX_ENTRIES: usize = 250_000;
pub(super) fn list(parent: &File) -> Result<(Vec<String>, u64)> {
    list_up_to(parent, MAX_ENTRIES)
}
pub(super) fn list_up_to(parent: &File, limit: usize) -> Result<(Vec<String>, u64)> {
    let mut names = Vec::new();
    let mut skipped = 0;
    for ent in fs::Dir::read_from(parent)? {
        let ent = ent?;
        let Ok(n) = ent.file_name().to_str() else {
            skipped += 1;
            continue;
        };
        if n == "." || n == ".." {
            continue;
        }
        if !valid_name(n) {
            skipped += 1;
            continue;
        }
        if names.len() >= limit {
            return Err(Fault::Bad(TOO_MANY));
        }
        names.push(n.to_owned());
    }
    names.sort();
    Ok((names, skipped))
}

pub(super) struct Dirs {
    pub root: File,
    pub state: File,
    pub objects: File,
    pub work: File,
    pub trash: File,
    _lock: FileLock,
}

impl Dirs {
    pub fn open(export: &Path, state: &Path) -> Result<Self> {
        let root = root(export)?;
        let private = self::root(state)?;
        let mount = |f: &File| fs::statx(f, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID);
        if root.metadata()?.dev() != private.metadata()?.dev()
            || mount(&root)?.stx_mnt_id != mount(&private)?.stx_mnt_id
        {
            return Err(Fault::Bad(
                "root and state must be separate directories on the same mount",
            ));
        }
        let lease = lock(&state.join("writer.lock"))?;
        let directory = |n: &str| -> Result<File> {
            match fs::mkdirat(&private, n, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
            dir(&private, n)
        };
        let objects = directory("objects")?;
        let work = directory("work")?;
        let trash = directory("trash")?;
        private.sync_all()?;
        Ok(Self {
            root,
            state: private,
            objects,
            work,
            trash,
            _lock: lease,
        })
    }

    pub fn check(&self, export: &Path, state: &Path) -> Result<()> {
        for (handle, path) in [(&self.root, export), (&self.state, state)] {
            let known = handle.metadata()?;
            let opened = root(path).map_err(|_| Fault::Offline)?;
            let current = opened.metadata()?;
            let mount = |f: &File| fs::statx(f, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID);
            if known.dev() != current.dev()
                || known.ino() != current.ino()
                || mount(handle)?.stx_mnt_id != mount(&opened)?.stx_mnt_id
            {
                return Err(Fault::Offline);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn snapshot(&self, source: &File, expected: &Stamp) -> Result<String> {
        let id = super::error::token()?;
        snapshot(&self.objects, &id, source, expected)?;
        Ok(id)
    }

    pub fn object(&self, id: &str) -> Result<File> {
        if !valid_token(id) {
            return Err(Fault::State("invalid history key"));
        }
        let file = within(&self.objects, id, OFlags::RDONLY | OFlags::NONBLOCK)?;
        if Stamp::require(&file)?.kind != Kind::File {
            return Err(Fault::State("invalid history file"));
        }
        Ok(file)
    }
}

pub(super) fn copy_exact(source: &File, output: &File, size: u64) -> Result<()> {
    if fs::ioctl_ficlone(output, source).is_err() {
        // File::try_clone shares the cursor, so use positional reads. Never
        // grow a snapshot indefinitely if an outside app keeps appending.
        use std::os::unix::fs::FileExt;
        let mut offset = 0;
        let mut buf = vec![0; usize::try_from(size.min(1024 * 1024)).unwrap()];
        while offset < size {
            let n = (size - offset).min(buf.len() as u64) as usize;
            source.read_exact_at(&mut buf[..n], offset)?;
            output.write_all_at(&buf[..n], offset)?;
            offset += n as u64;
        }
    }
    if output.metadata()?.len() != size {
        return Err(Fault::Conflict);
    }
    Ok(())
}
pub(super) fn unlink(parent: &File, path: &str) -> Result<()> {
    name(path)?;
    match fs::unlinkat(parent, path, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn write_marker(state: &File, marker: &str) -> Result<()> {
    let mut file = exclusive(state, "space.id")?;
    file.write_all(marker.as_bytes())?;
    file.sync_all()?;
    state.sync_all()?;
    Ok(())
}
pub(super) fn read_marker(state: &File) -> Result<String> {
    let file = within(state, "space.id", OFlags::RDONLY | OFlags::NONBLOCK)?;
    let stamp = Stamp::require(&file)?;
    if stamp.kind != Kind::File || stamp.size > 512 {
        return Err(Fault::State("invalid state marker"));
    }
    let mut text = String::new();
    file.take(513).read_to_string(&mut text)?;
    Ok(text)
}

pub(super) fn staged(work: &File, key: &str, write: bool) -> Result<File> {
    if !valid_token(key) {
        return Err(Fault::Missing);
    }
    let flags = if write { OFlags::RDWR } else { OFlags::RDONLY };
    let file = within(work, key, flags | OFlags::NONBLOCK)?;
    if Stamp::require(&file)?.kind != Kind::File {
        return Err(Fault::State("invalid upload"));
    }
    Ok(file)
}

pub(super) fn create_dir(parent: &File, path: &str) -> Result<File> {
    name(path)?;
    fs::mkdirat(parent, &*stored(parent, path), Mode::RWXU)?;
    parent.sync_all()?;
    dir(parent, path)
}

fn unsupported(e: Errno) -> bool {
    matches!(e, Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS)
}

pub(super) fn exchange(a: &File, old: &str, b: &File, new: &str) -> Result<bool> {
    name(old)?;
    name(new)?;
    match fs::renameat_with(a, old, b, new, fs::RenameFlags::EXCHANGE) {
        Ok(()) => Ok(true),
        Err(e) if unsupported(e) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Only the single library writer has access to this destination. Ordinary
/// rename into a fresh private name works even on an NFS client that would
/// leave a temporary second link while a reader holds an open descriptor.
pub(super) fn park(a: &File, old: &str, private: &File, key: &str) -> Result<()> {
    name(old)?;
    if !valid_token(key) {
        return Err(Fault::State("invalid private move key"));
    }
    absent(private, key)?;
    fs::renameat(a, old, private, key)?;
    Ok(())
}

pub(super) fn move_exclusive(a: &File, old: &str, b: &File, new: &str, want: &Stamp) -> Result<()> {
    name(old)?;
    name(new)?;
    let new = &*stored(b, new);
    match fs::renameat_with(a, old, b, new, fs::RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(e) if unsupported(e) => portable_move(a, old, b, new, want),
        Err(e) => Err(e.into()),
    }
}

/// Some NFS implementations have neither EXCHANGE nor NOREPLACE. Link and
/// unlink a regular file, never copy over the destination. For a directory
/// reserve an empty destination first. POSIX rename refuses to overwrite
/// a nonempty directory, a file or a symlink with a directory.
pub(super) fn portable_move(a: &File, old: &str, b: &File, new: &str, want: &Stamp) -> Result<()> {
    name(old)?;
    name(new)?;
    match want.kind {
        Kind::File => {
            fs::linkat(a, old, b, new, AtFlags::empty())?;
            finish_link(a, old, b, new, want)?;
            if !published(a, old, b, new, want)?
                .0
                .is_some_and(|s| want.matches_identity(&s))
            {
                return Err(Fault::Conflict);
            }
        }
        Kind::Folder => {
            fs::mkdirat(b, new, Mode::RWXU)?;
            if let Err(e) = fs::renameat(a, old, b, new) {
                let _ = fs::unlinkat(b, new, AtFlags::REMOVEDIR);
                return Err(e.into());
            }
        }
    }
    Ok(())
}

/// Linux can turn an NFS unlink into a hidden .nfs name while the
/// source is open. Only recognize this condition for a move whose
/// original name has disappeared and whose destination is the recorded
/// inode. This exception is for publication receipts, never for reads.
pub(super) fn published(
    a: &File,
    old: &str,
    b: &File,
    new: &str,
    want: &Stamp,
) -> Result<(Option<Stamp>, bool)> {
    let got = match current(b, new) {
        Ok(v) => v,
        Err(Fault::Missing) => return Ok((None, false)),
        Err(err) => return Err(err),
    };
    if got.is_some() || want.kind != Kind::File || !matches!(absent(a, old), Ok(())) {
        return Ok((got, false));
    }
    let extra = draining(b, new, want)?;
    if extra.is_some() {
        return Ok((extra, true));
    }
    // The reader may have closed between the two stat calls.
    match current(b, new) {
        Ok(v) => Ok((v, false)),
        Err(Fault::Missing) => Ok((None, false)),
        Err(err) => Err(err),
    }
}
pub(super) fn draining(dir: &File, name: &str, want: &Stamp) -> Result<Option<Stamp>> {
    if fs::fstatfs(dir)?.f_type != fs::NFS_SUPER_MAGIC {
        return Ok(None);
    }
    let file = match within(dir, name, OFlags::PATH) {
        Ok(f) => f,
        Err(Fault::Missing | Fault::Conflict | Fault::Bad(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Stamp::read_links(&file, AtFlags::STATX_FORCE_SYNC, 2)?
        .filter(|got| want.matches_identity(got) && got.kind == Kind::File))
}

/// A server interruption may have occurred between linkat and unlinkat.
/// Require the two links to be exactly the intended file.
pub(super) fn finish_link(a: &File, old: &str, b: &File, new: &str, want: &Stamp) -> Result<()> {
    if want.kind != Kind::File {
        return Ok(());
    }
    let meta = |p: &File, n: &str| -> Result<Option<File>> {
        match within(p, n, OFlags::PATH) {
            Ok(f) if f.metadata()?.is_file() && f.metadata()?.nlink() == 2 => Ok(Some(f)),
            Ok(_) | Err(Fault::Missing | Fault::Conflict | Fault::Bad(_)) => Ok(None),
            Err(e) => Err(e),
        }
    };
    if let Some(first) = meta(a, old)?
        && let Some(second) = meta(b, new)?
    {
        let left = first.metadata()?;
        let right = second.metadata()?;
        if left.dev() == right.dev()
            && left.ino() == right.ino()
            && want.matches_id(&identity(&first)?)
        {
            b.sync_all()?;
            drop(first);
            drop(second);
            if let Err(e) = fs::unlinkat(a, old, AtFlags::empty()) {
                // A read-only source directory may still permit linkat
                // into a writable destination. Roll back precisely the
                // second name we created before abandoning the move.
                if matches!(e, Errno::ACCESS | Errno::PERM | Errno::ROFS)
                    && let Some(source) = meta(a, old)?
                    && let Some(target) = meta(b, new)?
                    && want.matches_id(&identity(&source)?)
                    && want.matches_id(&identity(&target)?)
                    && source.metadata()?.dev() == target.metadata()?.dev()
                {
                    drop(source);
                    drop(target);
                    fs::unlinkat(b, new, AtFlags::empty())?;
                    b.sync_all()?;
                }
                return Err(e.into());
            }
            a.sync_all()?;
        }
    }
    Ok(())
}

/// A portable move may leave a second link in a private directory
/// after a crash. If the public parent moved, keep the surviving public
/// name and remove only our private alias of the intended inode.
pub(super) fn release_link(dir: &File, key: &str, want: &Stamp) -> Result<()> {
    if !valid_token(key) {
        return Err(Fault::State("invalid move key"));
    }
    if want.kind == Kind::File {
        let file = match within(dir, key, OFlags::PATH) {
            Ok(f) => f,
            Err(Fault::Missing | Fault::Bad(_) | Fault::Conflict) => return Ok(()),
            Err(e) => return Err(e),
        };
        let md = file.metadata()?;
        if md.is_file() && md.nlink() == 2 && want.matches_id(&identity(&file)?) {
            unlink(dir, key)?;
            dir.sync_all()?;
        }
    }
    Ok(())
}

fn identity(f: &File) -> Result<String> {
    let flags = StatxFlags::BASIC_STATS | StatxFlags::BTIME;
    let md = fs::statx(f, "", AtFlags::EMPTY_PATH, flags)?;
    Ok(identity_of(f, &md))
}

/// An inode number and its creation time, or zeros if that is unknown.
pub(super) fn identity_of(_file: &File, md: &fs::Statx) -> String {
    let birth = md.stx_btime;
    #[cfg(any(test, feature = "testing"))]
    if !has_birth(_file) {
        return format!("{}:0:0", md.stx_ino);
    }
    format!("{}:{}:{}", md.stx_ino, birth.tv_sec, birth.tv_nsec)
}

/// Work allowed while holding the library lock. Always admit a first batch
/// so that a very slow mount makes progress too.
pub(super) struct Budget {
    left: usize,
    until: std::time::Instant,
}
impl Budget {
    const BATCH: usize = 16;
    pub fn new(entries: usize, time: std::time::Duration) -> Self {
        Self {
            left: entries,
            until: std::time::Instant::now() + time,
        }
    }
    pub fn spent(&self) -> bool {
        self.left == 0
    }
    fn take(&mut self) {
        self.left = self.left.saturating_sub(1);
        if self.left.is_multiple_of(Self::BATCH) && std::time::Instant::now() >= self.until {
            self.left = 0;
        }
    }
}

pub(super) fn remove_tree(parent: &File, key: &str) -> Result<()> {
    let mut unlimited = Budget {
        left: usize::MAX,
        until: std::time::Instant::now() + std::time::Duration::from_secs(86_400),
    };
    prune_tree(parent, key, &mut unlimited).map(|_| ())
}

/// Only descend through validated directory handles in private storage.
/// Unknown entries are retained for the operator rather than followed.
/// Returns false if entries remain once the budget is spent. Every call
/// starts from the top, so a restart needs no record of the position.
pub(super) fn prune_tree(parent: &File, key: &str, budget: &mut Budget) -> Result<bool> {
    fn remove(parent: &File, key: &str, depth: u16, budget: &mut Budget) -> Result<bool> {
        if depth > 256 {
            return Err(Fault::State("private tree is too deep"));
        }
        if budget.spent() {
            return Ok(false);
        }
        match inspect(parent, key) {
            Err(Fault::Missing) => Ok(true),
            Err(e) => Err(e),
            Ok(None) => Err(Fault::State("unexpected entry in private tree")),
            Ok(Some(stamp)) if stamp.kind == Kind::File => {
                unlink(parent, key)?;
                budget.take();
                Ok(true)
            }
            Ok(Some(_)) => {
                let child = dir(parent, key)?;
                // Do not enumerate a huge directory again for each batch.
                let (entries, more) = some_names(&child, budget.left)?;
                for name in entries {
                    if !remove(&child, &name, depth + 1, budget)? {
                        return Ok(false);
                    }
                }
                if more {
                    return Ok(false);
                }
                fs::unlinkat(parent, key, AtFlags::REMOVEDIR)?;
                budget.take();
                Ok(true)
            }
        }
    }
    if !valid_token(key) {
        return Err(Fault::State("invalid private key"));
    }
    remove(parent, key, 0, budget)
}

fn some_names(parent: &File, limit: usize) -> Result<(Vec<String>, bool)> {
    let mut names = Vec::new();
    for entry in fs::Dir::read_from(parent)? {
        let entry = entry?;
        match entry.file_name().to_str() {
            Ok("." | "..") => continue,
            Ok(n) if valid_name(n) => {
                if names.len() >= limit {
                    return Ok((names, true));
                }
                names.push(n.to_owned());
            }
            _ => return Err(Fault::State("unexpected names in private tree")),
        }
    }
    Ok((names, false))
}

/// A different inode from the original, even on reflink-capable volumes.
pub(super) fn snapshot(objects: &File, id: &str, source: &File, expected: &Stamp) -> Result<()> {
    if !valid_token(id) {
        return Err(Fault::State("invalid history key"));
    }
    let out = exclusive(objects, id)?;
    let result = (|| {
        copy_exact(source, &out, expected.size)?;
        if Stamp::require(source)? != *expected {
            return Err(Fault::Conflict);
        }
        out.sync_all()?;
        objects.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlink(objects, id);
    }
    result
}

pub(super) fn same_bytes(file: &File, snapshot: &File, stamp: &Stamp) -> Result<bool> {
    use std::os::unix::fs::FileExt;
    let mut a = vec![0; stamp.size.min(256 * 1024) as usize];
    let mut b = vec![0; a.len()];
    let mut pos = 0;
    while pos < stamp.size {
        let len = (stamp.size - pos).min(a.len() as u64) as usize;
        file.read_exact_at(&mut a[..len], pos)?;
        snapshot.read_exact_at(&mut b[..len], pos)?;
        if a[..len] != b[..len] {
            return Ok(false);
        }
        pos += len as u64;
    }
    if Stamp::require(file)? != *stamp {
        return Err(Fault::Conflict);
    }
    Ok(true)
}

/// Check a private name without following a link. The distinction between
/// an unsupported entry and a missing one matters when reversing a race.
pub(super) fn private_exists(dir: &File, key: &str) -> Result<bool> {
    if !valid_token(key) {
        return Err(Fault::State("invalid private key"));
    }
    match fs::statat(dir, key, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Put a concurrently replaced entry back as-is. Never follow a symlink
/// or open a device for I/O. If a different file already occupies the
/// public name, do not touch either name.
pub(super) fn put_back(private: &File, key: &str, dir: &File, original: &str) -> Result<()> {
    name(original)?;
    if !valid_token(key) {
        return Err(Fault::State("invalid private key"));
    }
    let original = &*stored(dir, original);
    match fs::renameat_with(private, key, dir, original, fs::RenameFlags::NOREPLACE) {
        Ok(()) => {}
        Err(e) if unsupported(e) || e == Errno::EXIST => {
            let before = fs::statat(private, key, AtFlags::SYMLINK_NOFOLLOW)?;
            if fs::FileType::from_raw_mode(before.st_mode) == fs::FileType::Directory {
                if e == Errno::EXIST {
                    return Err(Fault::Conflict);
                }
                let stamp = current(private, key)?.ok_or(Fault::Conflict)?;
                portable_move(private, key, dir, original, &stamp)?;
            } else {
                if e != Errno::EXIST {
                    match fs::linkat(private, key, dir, original, AtFlags::empty()) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                let visible = fs::statat(dir, original, AtFlags::SYMLINK_NOFOLLOW)?;
                if before.st_dev != visible.st_dev
                    || before.st_ino != visible.st_ino
                    || visible.st_nlink < 2
                {
                    return Err(Fault::Conflict);
                }
                dir.sync_all()?;
                unlink(private, key)?;
            }
        }
        Err(e) => return Err(e.into()),
    }
    dir.sync_all()?;
    private.sync_all()?;
    Ok(())
}

/// Verify a no-clobber publication route on the actual mounted volume.
/// This uses only fresh, journaled names under the private work directory.
pub(super) fn probe_move(work: &File, source: &str, target: &str) -> Result<Option<u32>> {
    let file = exclusive(work, source)?;
    let stamp = Stamp::require(&file)?;
    let uid = file.metadata()?.uid();
    drop(file);
    let link_uid = match fs::renameat_with(work, source, work, target, fs::RenameFlags::NOREPLACE) {
        Ok(()) => None,
        Err(e) if unsupported(e) => {
            portable_move(work, source, work, target, &stamp)?;
            Some(uid)
        }
        Err(e) => return Err(e.into()),
    };
    unlink(work, target)?;
    work.sync_all()?;
    Ok(link_uid)
}

pub(super) fn may_link(parent: &File, name: &str, uid: u32) -> Result<bool> {
    let file = within(parent, name, OFlags::PATH)?;
    let md = file.metadata()?;
    if md.uid() == uid {
        return Ok(true);
    }
    if md.mode() & 0o6000 != 0 {
        return Ok(false);
    }
    match fs::accessat(
        parent,
        name,
        fs::Access::READ_OK | fs::Access::WRITE_OK,
        AtFlags::EACCESS | AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(()) => Ok(true),
        Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => Ok(false),
        Err(e) => Err(e.into()),
    }
}
