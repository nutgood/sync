//! The boundary between Sync and an external file tree. All mutating
//! operations require the exact revision observed by a completed scan.
use super::*;
use std::collections::BTreeSet;
use std::io::{Read, Seek, Write};
use std::sync::{
    Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use std::{fs::File, path::Path};

pub(crate) type Snapshot = BTreeMap<String, Revision>;
pub(crate) type Digest = [u8; 32];
pub(crate) type Checked<T> = Result<T, Failure>;
#[cfg(target_os = "linux")]
pub(crate) use super::super::disk::Disk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Unavailable,
    Changed,
    Unsupported,
    Identity,
    Replica,
    Lease,
    Incomplete,
    Collision,
    Protection,
    ImportedMount,
    #[cfg(target_os = "linux")]
    Ownership,
    #[cfg(target_os = "linux")]
    Permissions,
    /// The host denied access to a specific path.
    #[cfg(target_os = "linux")]
    AccessDenied,
    /// This folder was deleted in Drive, but another program still uses it.
    #[cfg(target_os = "linux")]
    HiddenFiles,
    /// A name one side accepts and the other cannot hold.
    Name,
    /// The immutable Sync bytes of one item could not be read.
    Content,
    /// The owner's quota has no room for the content of one item.
    Quota,
    /// Progress could not be saved in the metadata store.
    Database,
    /// A failed replacement still owns the publication journal.
    #[cfg(target_os = "linux")]
    Interrupted,
    Stopped,
}

impl Failure {
    /// Whether the failure can belong to one path. Everything else casts
    /// doubt on the root, the lease or the replica and must end the pass.
    pub fn local(self) -> bool {
        // Once a tree is attached, the owner and access rules of an item
        // are only tried on its private staged copy. The permission audit
        // of a first listing never relies on this. See `Files::list`.
        #[cfg(target_os = "linux")]
        if matches!(
            self,
            Self::AccessDenied | Self::Ownership | Self::Permissions | Self::HiddenFiles
        ) {
            return true;
        }
        matches!(
            self,
            Self::Unavailable
                | Self::Changed
                | Self::Unsupported
                | Self::Incomplete
                | Self::Collision
                | Self::Protection
                | Self::Name
                | Self::Content
                | Self::Quota
        )
    }

    /// Expected to clear without anyone changing the item.
    pub fn transient(self) -> bool {
        matches!(self, Self::Changed | Self::Incomplete)
    }

    /// The outcome cannot differ until one of the two listings does.
    pub fn settled(self) -> bool {
        matches!(self, Self::Unsupported | Self::Name | Self::Collision)
    }

    /// Waits for a person, while every attempt copies the whole item.
    pub fn costly(self) -> bool {
        #[cfg(target_os = "linux")]
        if matches!(
            self,
            Self::Ownership | Self::Permissions | Self::HiddenFiles
        ) {
            return true;
        }
        self == Self::Quota
    }

    /// Advice for the owner or operator about a single path.
    pub(super) fn detail(self) -> &'static str {
        match self {
            Self::Unsupported => {
                "This item can't sync on this volume. Links, special files, nested mounts and items over a size limit stay where they are."
            }
            Self::Name => {
                "This name can't be used on both sides. Rename it without backslashes or control characters, using at most 255 bytes."
            }
            Self::Collision => "Another item already uses this path. Rename or move one of them.",
            Self::Unavailable => {
                "The server can't read or change this item. Check its owner, permissions and free space."
            }
            Self::Changed | Self::Incomplete => {
                "This item changed during the check or its name is in use. Sync will try again."
            }
            Self::Content => {
                "The server can't read this version from storage. Sync will try again."
            }
            other => other.reason(),
        }
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Unavailable => {
                "The native tree is unavailable. Check the mount, credentials and available space."
            }
            Self::Changed => {
                "A file changed while it was being published. Retrying with a fresh listing."
            }
            Self::Unsupported => "A file or folder cannot be represented safely on this volume.",
            #[cfg(target_os = "linux")]
            Self::Ownership => {
                "Sync can’t keep an existing item’s owner or group. Ask the host to change the ownership or give Sync permission to keep it, then try again."
            }
            #[cfg(target_os = "linux")]
            Self::Permissions => {
                "Sync can’t read, create or replace an item here and keep its permissions. Ask the host to check write access and inherited access rules, then try again."
            }
            #[cfg(target_os = "linux")]
            Self::AccessDenied => {
                "The host denied access to this path. Check its owner and permissions."
            }
            #[cfg(target_os = "linux")]
            Self::HiddenFiles => {
                "Another app has hidden files in this folder. Move them out of the folder or rename the file in Drive."
            }
            Self::Identity => "The native root changed. Restore the original directory or bucket.",
            Self::Replica => {
                "The native writer could not sync. Check the grant and the storage quota."
            }
            Self::Lease => "Another server is publishing this space.",
            Self::Incomplete => "The listing was incomplete. No missing files were moved to Trash.",
            Self::Protection => {
                "An encrypted file changed outside Sync. Keep a copy and restore the protected file."
            }
            Self::ImportedMount => {
                "A separately shared item would leave the imported folder. Check its contents in Drive before reconnecting the folder."
            }
            Self::Stopped => "The check was stopped.",
            Self::Collision => "Multiple items have the same external path. Rename one in Drive.",
            Self::Name => "An item's name cannot be used on both sides. Rename it.",
            Self::Content => "A file could not be read from the object store.",
            Self::Quota => {
                "This item doesn't fit in the owner's storage quota. Free up space or raise the quota. Sync will try again."
            }
            Self::Database => "The server could not save its progress. Sync will try again.",
            #[cfg(target_os = "linux")]
            Self::Interrupted => {
                "An interrupted file replacement could not be recovered. Check the mount and its permissions."
            }
        }
    }
}

impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self {
        Self::Unavailable
    }
}
impl From<fsync_client::Error> for Failure {
    fn from(_: fsync_client::Error) -> Self {
        Self::Replica
    }
}
impl From<StoreError> for Failure {
    fn from(_: StoreError) -> Self {
        Self::Database
    }
}

/// Paths at and below which nothing may be inferred, changed or removed.
/// `None` waits quietly, for example for a second scan of a missing file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Blocked(BTreeMap<String, Option<Failure>>);

impl Blocked {
    /// The first reason wins. Later attempts usually fail because of it.
    pub fn insert(&mut self, path: impl Into<String>, why: Option<Failure>) {
        let slot = self.0.entry(path.into()).or_default();
        *slot = slot.or(why);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn collision(&self, path: &str) -> bool {
        self.0.get(path) == Some(&Some(Failure::Collision))
    }

    /// True for a blocked path and everything inside it.
    pub fn covers(&self, path: &str) -> bool {
        !self.0.is_empty() && ancestors(path).any(|p| self.0.contains_key(p))
    }

    /// True for a folder with a blocked path somewhere inside.
    pub fn below(&self, path: &str) -> bool {
        let start = format!("{path}/");
        self.0
            .range(start.clone()..)
            .next()
            .is_some_and(|(p, _)| p.starts_with(&start))
    }

    /// Follow a renamed folder.
    pub fn relocate(&mut self, old: &str, new: &str) {
        relocate(&mut self.0, old, new);
    }

    pub fn issues(&self) -> impl Iterator<Item = (&str, Failure)> {
        self.0.iter().filter_map(|(p, f)| Some((p.as_str(), (*f)?)))
    }
}

/// A path followed by each folder containing it, excluding the root.
pub(crate) fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |p| p.rsplit_once('/').map(|(parent, _)| parent))
}

/// What follows `folder` in the path of the folder itself or its contents.
pub(crate) fn below<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    path.strip_prefix(folder)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Rename a path and everything inside it. Returns the earlier paths.
pub(crate) fn relocate<T>(map: &mut BTreeMap<String, T>, old: &str, new: &str) -> Vec<String> {
    let inside = format!("{old}/");
    let paths: Vec<_> = map
        .contains_key(old)
        .then(|| old.to_owned())
        .into_iter()
        .chain(
            map.range(inside.clone()..)
                .map(|(path, _)| path.clone())
                .take_while(|path| path.starts_with(&inside)),
        )
        .collect();
    for path in &paths {
        if let Some(value) = map.remove(path) {
            map.insert(format!("{new}{}", &path[old.len()..]), value);
        }
    }
    paths
}

/// Everything one complete walk could establish. An entry that cannot be
/// used is reported here, and never looks like a missing file.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Listing {
    pub files: Snapshot,
    /// File paths which also have Sync's private empty-folder marker.
    /// A replacement needs to check and retire that exact marker.
    pub markers: BTreeMap<String, String>,
    /// These paths exist. Nothing is known about them or their contents.
    pub problems: Blocked,
    /// Folders that never held still. Their entries are real, but a name
    /// missing from one may have been renamed while it was being read.
    pub unsettled: BTreeSet<String>,
    /// Identities of entries that have no usable path. A tracked item
    /// with the same identity was renamed and not deleted.
    pub unnamed: BTreeSet<String>,
}

impl Listing {
    pub fn reject(&mut self, path: impl Into<String>, why: Failure) {
        self.problems.insert(path, Some(why));
    }

    pub fn is_complete(&self) -> bool {
        self.problems.is_empty() && self.unsettled.is_empty() && self.markers.is_empty()
    }

    /// For callers that need every entry, such as an import review.
    pub fn complete(self) -> Checked<Snapshot> {
        if !self.problems.is_empty() || !self.markers.is_empty() {
            return Err(Failure::Incomplete);
        }
        if !self.unsettled.is_empty() {
            return Err(Failure::Changed);
        }
        Ok(self.files)
    }

    /// Drop what was collected at or below a path found to be unusable.
    pub fn prune(&mut self) {
        if !self.problems.is_empty() {
            let problems = &self.problems;
            self.files.retain(|path, _| !problems.covers(path));
            self.markers.retain(|path, _| self.files.contains_key(path));
        }
    }
}

/// Show a name that has no valid path. Escaping a control character or
/// keeping a backslash means that it can never equal a usable path.
pub(crate) fn label(parent: &str, name: &str) -> String {
    let mut out = String::with_capacity(parent.len() + name.len() + 1);
    if !parent.is_empty() {
        out.push_str(parent);
        out.push('/');
    }
    for c in name.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// A disk inode including birth time, or the ETag and version of an S3 key.
/// Directories compare on identity, since publishing children changes mtime.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Revision {
    pub folder: bool,
    pub size: u64,
    pub identity: String,
    pub tag: String,
    pub version: Option<String>,
}

impl Revision {
    /// Whether this can be the item seen earlier under another name. Without
    /// a creation time its inode number may have been reused since, so its
    /// size, mode and modification time have to agree as well.
    pub fn follows(&self, earlier: &Self) -> bool {
        let contents = |tag: &str| {
            let mut parts = tag.split(':').map(str::to_owned);
            [parts.next(), parts.next(), parts.nth(2)]
        };
        self.folder == earlier.folder
            && self.identity == earlier.identity
            && (self.has_birth()
                || !self.folder
                    && self.size == earlier.size
                    && contents(&self.tag) == contents(&earlier.tag))
    }

    pub fn has_birth(&self) -> bool {
        !self.identity.ends_with(":0:0")
    }
}

/// What a listing has found so far. An item left out counts under the rule
/// that matched it, never under its own name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Tally {
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
    pub skipped: BTreeMap<String, u64>,
}

/// Lets another task follow a long listing and stop it between two items. A
/// call that hangs in the kernel can only be stopped once it returns.
#[derive(Default)]
pub(crate) struct Watch {
    stop: AtomicBool,
    tally: Mutex<Tally>,
}

impl Watch {
    // The counters are plain numbers, so a panic elsewhere cannot leave
    // them in a state that matters.
    fn counters(&self) -> MutexGuard<'_, Tally> {
        self.tally.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn check(&self) -> Checked<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Failure::Stopped);
        }
        Ok(())
    }

    pub fn found(&self, item: &Revision) -> Checked<()> {
        self.check()?;
        let mut tally = self.counters();
        if item.folder {
            tally.folders += 1;
        } else {
            tally.files += 1;
            tally.bytes = tally.bytes.saturating_add(item.size);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn skipped(&self, rule: &str) -> Checked<()> {
        self.check()?;
        let mut tally = self.counters();
        match tally.skipped.get_mut(rule) {
            Some(count) => *count += 1,
            None => {
                tally.skipped.insert(rule.to_owned(), 1);
            }
        }
        Ok(())
    }

    pub fn tally(&self) -> Tally {
        self.counters().clone()
    }

    /// Return to an earlier count when part of the listing starts over.
    pub fn restore(&self, earlier: Tally) {
        *self.counters() = earlier;
    }
}

/// Private, restart-disposable storage. Each export uses one stream backed
/// by a temporary file, even for files larger than available RAM.
pub(crate) struct Staged {
    pub file: File,
    pub digest: Digest,
    pub size: u64,
}

impl Staged {
    pub fn new(dir: &Path) -> Checked<Self> {
        Ok(Self {
            // Unlink before the first byte. Process death cannot strand
            // plaintext files or let a later pass reopen a stale pathname.
            file: tempfile::tempfile_in(dir)?,
            digest: [0; 32],
            size: 0,
        })
    }

    pub fn from_reader(dir: &Path, reader: &mut impl Read) -> Checked<Self> {
        let mut stage = Self::new(dir)?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0; 256 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            stage.file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            stage.size += n as u64;
        }
        stage.digest = *hasher.finalize().as_bytes();
        stage.file.rewind()?;
        Ok(stage)
    }

    pub async fn download(dir: &Path, mut stream: fsync_client::ReadStream) -> Checked<Self> {
        let mut stage = Self::new(dir)?;
        let mut hasher = blake3::Hasher::new();
        while let Some(bytes) = stream.next().await {
            let bytes = bytes?;
            hasher.update(&bytes);
            stage.file.write_all(&bytes)?;
            stage.size += bytes.len() as u64;
        }
        stage.digest = *hasher.finalize().as_bytes();
        stage.file.rewind()?;
        Ok(stage)
    }

    /// Passes consume a stage sequentially. Duplicated handles share a
    /// cursor, so a retry always starts with an explicit rewind.
    pub fn reader(&self) -> Checked<File> {
        let mut file = self.file.try_clone()?;
        file.rewind()?;
        Ok(file)
    }

    pub async fn source(&self) -> Checked<fsync_client::PutSource> {
        Ok(fsync_client_native::file_source_handle(self.file.try_clone()?).await?)
    }
}

pub(crate) fn parts(path: &str) -> Checked<(&str, &str)> {
    if path.len() > 4096
        || path.split('/').count() > 256
        || !path.split('/').all(fsync_proto::filesystem::valid_name)
    {
        return Err(Failure::Unsupported);
    }
    Ok(path.rsplit_once('/').unwrap_or(("", path)))
}

pub(crate) fn child(parent: &str, name: &str) -> Checked<String> {
    if !fsync_proto::filesystem::valid_name(name) {
        return Err(Failure::Unsupported);
    }
    let path = if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    };
    parts(&path)?;
    Ok(path)
}

/// Where a pool keeps the private part of a native space, and its files unless
/// they are imported. A space that comes back leaves the earlier copy alone
/// and starts beside it. The place is part of the recorded root identity, so a
/// later open cannot mix up the two. An older server refuses the identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place(Option<u64>);

impl Place {
    pub const ORIGINAL: Self = Self(None);
    const PREFIX: &str = "placement-";

    pub fn returned(placement: u64) -> Self {
        Self((placement > 0).then_some(placement))
    }

    pub fn of(identity: &str) -> Checked<Self> {
        let Some(rest) = identity.strip_prefix(Self::PREFIX) else {
            return Ok(Self::ORIGINAL);
        };
        rest.split_once(':')
            .and_then(|(n, _)| n.parse().ok())
            .filter(|n| *n > 0)
            .map(|n| Self(Some(n)))
            .ok_or(Failure::Identity)
    }

    pub fn directory(self) -> Option<String> {
        self.0.map(|n| format!("{}{n}", Self::PREFIX))
    }

    pub fn identify(self, root: String) -> String {
        match self.directory() {
            Some(dir) => format!("{dir}:{root}"),
            None => root,
        }
    }
}

/// The recorded root, or the number of the placement about to start.
#[derive(Clone, Copy)]
pub(crate) enum Known<'a> {
    Root(&'a str),
    First(u64),
}

impl<'a> Known<'a> {
    pub fn new(root: Option<&'a str>, placement: u64) -> Self {
        root.map_or(Self::First(placement), Self::Root)
    }
}

pub(super) enum Tree {
    S3(Box<crate::blob::s3::native::Keys>),
    #[cfg(target_os = "linux")]
    Disk(Box<crate::filesystem::native::Files>),
}

impl Tree {
    pub fn scratch(&self) -> &Path {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.scratch.path(),
            Self::S3(k) => k.scratch.path(),
        }
    }

    pub async fn open(lease: &work::Lease) -> Checked<Self> {
        let source = lease.import.as_ref();
        let known = Known::new(lease.root.as_deref(), lease.placement);
        let tree = Self::open_at(&lease.st, lease.target, known, source).await?;
        if lease.pending.is_none() {
            lease.bind(tree.identity().to_owned()).await?;
        }
        Ok(tree)
    }

    pub fn identity(&self) -> &str {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => &f.identity,
            Self::S3(k) => &k.identity,
        }
    }

    pub async fn open_at(
        st: &AppState,
        target: Target,
        known: Known<'_>,
        source: Option<&config::Import>,
    ) -> Checked<Self> {
        let scratch = tempfile::Builder::new()
            .prefix(&format!("native-{}-", hex::encode(target.space)))
            .tempdir_in(st.cfg.tmp_dir())?;
        let pool = st
            .pools
            .backend(&target.pool)
            .map_err(|_| Failure::Unavailable)?;
        match &*pool {
            #[cfg(target_os = "linux")]
            Backend::Disk(disk) => {
                if let Some(source) = source {
                    st.pools.imports.verify(disk.root(), source)?;
                }
                let files = crate::filesystem::native::Files::open(
                    disk.clone(),
                    target.space,
                    known,
                    source.map(|s| (s.root.as_str(), s.mount)),
                    scratch,
                )?;
                Ok(Self::Disk(Box::new(files)))
            }
            Backend::S3(s3) => {
                let keys = crate::blob::s3::native::Keys::open(
                    s3.for_space(&target.space),
                    known,
                    source.map(|s| s.root.as_str()),
                    scratch,
                )
                .await?;
                Ok(Self::S3(Box::new(keys)))
            }
        }
    }

    /// Every entry, or an error. See [`Tree::list`] to keep going.
    pub async fn scan(&self) -> Checked<Snapshot> {
        self.list().await?.complete()
    }

    pub async fn list(&self) -> Checked<Listing> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.list(None),
            Self::S3(s) => s.list(None).await,
        }
    }

    /// Initial approval requires a complete listing of the source.
    pub async fn survey(&self, watch: &Watch) -> Checked<Snapshot> {
        let listing = match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.list(Some(watch))?,
            Self::S3(s) => s.list(Some(watch)).await?,
        };
        listing.complete()
    }

    /// Tell a failure of one item apart from a lost mount or bucket.
    pub async fn check(&self) -> Checked<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.check(),
            Self::S3(s) => s.check().await,
        }
    }

    pub async fn confirm_missing(&self, path: &str) -> Checked<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.confirm_missing(path),
            Self::S3(s) => s.confirm_missing(path).await,
        }
    }

    /// Independently check the occupant before retiring an item of the
    /// opposite kind. A list alone can be stale or incomplete.
    pub async fn confirm_replacement(
        &self,
        path: &str,
        expected: &Revision,
        marker: Option<&str>,
        confirmed: bool,
    ) -> Checked<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.confirm_replacement(path, expected),
            Self::S3(s) => s.confirm(path, Some(expected), marker, confirmed).await,
        }
    }

    /// Confirm that nothing is left under the old name of a renamed item.
    pub async fn confirm_renamed(&self, old: &str, _new: &str) -> Checked<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.confirm_renamed(old, _new),
            Self::S3(s) => s.confirm_missing(old).await,
        }
    }

    /// The identity of what a volume finds under a path, whichever way it
    /// spells the name. Object keys always match exactly.
    pub async fn occupant(&self, _path: &str) -> Checked<Option<String>> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.occupant(_path),
            Self::S3(_) => Ok(None),
        }
    }

    /// Change only how a volume spells a name. Both names already lead to
    /// the same item, so this can neither create nor replace another one.
    pub async fn respell(&self, _old: &str, _new: &str, _expected: &Revision) -> Checked<Revision> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.respell(_old, _new, _expected).or_else(|e| {
                f.recover().map_err(|_| Failure::Interrupted)?;
                Err(e)
            }),
            Self::S3(_) => Err(Failure::Unsupported),
        }
    }

    pub async fn mkdir(&self, path: &str) -> Checked<Revision> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.mkdir(path),
            Self::S3(s) => s.mkdir(path).await,
        }
    }

    pub async fn read(&self, path: &str, expected: &Revision) -> Checked<Staged> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.read(path, expected),
            Self::S3(s) => s.read(path, expected).await,
        }
    }

    pub async fn export<F: Future<Output = Checked<()>>>(
        &self,
        path: &str,
        expected: Option<(&Revision, Digest)>,
        bytes: &Staged,
        record: impl FnOnce(Option<Revision>) -> F,
    ) -> Checked<Revision> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.export(path, expected, bytes, |r| record(Some(r))).await,
            Self::S3(s) => {
                record(None).await?;
                s.change(path, expected, Some(bytes))
                    .await?
                    .ok_or(Failure::Changed)
            }
        }
    }

    pub async fn change(
        &self,
        path: &str,
        expected: Option<(&Revision, Digest)>,
        next: Option<&Staged>,
    ) -> Checked<Option<Revision>> {
        match self {
            #[cfg(target_os = "linux")]
            // The journal holds one intent. Finish or undo a failed change
            // before a sibling can start, or stop publishing altogether.
            Self::Disk(f) => f.change(path, expected, next).or_else(|e| {
                f.recover().map_err(|_| Failure::Interrupted)?;
                Err(e)
            }),
            Self::S3(s) => s.change(path, expected, next).await,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn blocked_paths_protect_their_parents_and_contents() {
        let mut b = Blocked::default();
        assert!(!b.covers("a") && !b.below("a"));
        b.insert("a/b", None);
        b.insert("a/b", Some(Failure::Changed));
        b.insert("a/b", Some(Failure::Unsupported));
        b.insert(label("n", "x\\y\n"), Some(Failure::Name));
        for (path, covers, below) in [
            ("a", false, true),
            ("a/b", true, false),
            ("a/b/c/d", true, false),
            ("a/bc", false, false),
            ("a-b", false, false),
            ("n", false, true),
            ("n/x", false, false),
        ] {
            assert_eq!((b.covers(path), b.below(path)), (covers, below), "{path}");
        }
        assert_eq!(
            b.issues().collect::<Vec<_>>(),
            [("a/b", Failure::Changed), ("n/x\\y\\n", Failure::Name)]
        );
    }

    #[tokio::test]
    async fn staged_data_never_has_a_path_and_retries_rewind() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let payload = b"private staging lifecycle";
        let stream = Staged::from_reader(dir, &mut payload.as_slice()).unwrap();
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
        for _ in 0..2 {
            let mut data = Vec::new();
            stream.reader().unwrap().read_to_end(&mut data).unwrap();
            assert_eq!(data, payload);
            let fsync_client::PutSource::Reader(mut input) = stream.source().await.unwrap() else {
                panic!("unbounded source")
            };
            assert_eq!(input.size_hint(), Some(payload.len() as u64));
            let mut bytes = [0; 64];
            let n = input.read(&mut bytes).await.unwrap();
            assert_eq!(&bytes[..n], payload);
            assert_eq!(input.read(&mut bytes).await.unwrap(), 0);
        }
        assert!(Staged::from_reader(dir, &mut std::fs::File::open(dir).unwrap()).is_err());
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    }
}
