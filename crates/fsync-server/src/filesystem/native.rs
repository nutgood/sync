//! Native spaces reuse the same descriptor-relative filesystem primitives
//! as server libraries. The authoritative catalogue and history are now the
//! Sync replica. A small private intent bridges the two renames on NFS.
mod access;
mod mount;
mod names;
mod spelling;
mod unnamed;
use super::{
    error::{Fault, token},
    paths::{self, Stamp},
};
use crate::pools::Mount;
use crate::pools::native::tree::{
    self, Checked, Digest, Disk, Failure, Known, Listing, Place, Revision, Staged, Watch,
};
use fsync_proto::filesystem::Kind;
pub use mount::prepare_native_source;
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// Pauses before a folder that changed during its listing is listed again.
const RELIST: [Duration; 3] = [
    Duration::from_millis(20),
    Duration::from_millis(100),
    Duration::from_millis(500),
];

impl From<Fault> for Failure {
    fn from(e: Fault) -> Failure {
        match e {
            Fault::Conflict | Fault::Missing => Failure::Changed,
            Fault::Bad(_) => Failure::Unsupported,
            // An inaccessible entry is local to its path during reconciliation.
            // A first import must still stop rather than retry it as an outage.
            e if e.permission() => Failure::AccessDenied,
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
    /// Finds the folder again if another program renames it before recovery.
    #[serde(default)]
    parent: Option<String>,
}

/// A restore check must not initialize a missing directory or replay a
/// publication journal against a different directory.
enum Open<'a> {
    First(u64),
    Attached(&'a str),
    VerifyRestore(&'a str),
}

/// The private directory of one placement of a space.
fn private(disk: &Disk, space: &[u8; 16], place: Place, create: bool) -> Checked<File> {
    let dir = disk
        .native_root(space, create)
        .map_err(|_| Failure::Identity)?;
    match place.directory() {
        Some(name) => subdir(&dir, &name, create),
        None => Ok(dir),
    }
}

/// Outside programs may still use the files of an earlier placement. Leave
/// them alone, along with any rename it did not finish.
fn vacant(dir: &File, names: &[&str]) -> Checked<bool> {
    for name in names {
        match paths::dir(dir, name) {
            Ok(dir) if paths::list(&dir)? != (Vec::new(), 0) => return Ok(false),
            Ok(_) | Err(Fault::Missing) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

/// A private stage can be identified before it takes its public name.
/// Preserve the opened parent across the database commit.
struct Change<'a> {
    dir: File,
    name: &'a str,
    original: Option<(Stamp, Digest)>,
    incoming: Option<(Stamp, Digest)>,
}

pub(crate) struct Files {
    pub scratch: tempfile::TempDir,
    disk: Disk,
    space: [u8; 16],
    place: Place,
    root: File,
    source: Option<PathBuf>,
    work: File,
    stage: File,
    // Siblings can download in parallel but share one stage and journal.
    exporting: tokio::sync::Mutex<()>,
    medium: Option<Mount>,
    names: names::Names,
    smb: Option<spelling::Smb>,
    /// The first listing of a new tree also tries its permissions.
    untried: AtomicBool,
    attached: bool,
    _guard: File,
    pub identity: String,
}

impl Files {
    pub fn open(
        disk: Disk,
        space: [u8; 16],
        known: Known<'_>,
        source: Option<(&str, Option<Mount>)>,
        scratch: tempfile::TempDir,
    ) -> Checked<Self> {
        let mode = match known {
            Known::First(placement) => Open::First(placement),
            Known::Root(identity) => Open::Attached(identity),
        };
        Self::open_mode(disk, space, mode, source, scratch)
    }

    pub(crate) fn verify_restore(
        disk: Disk,
        space: [u8; 16],
        known: &str,
        source: Option<(&str, Option<Mount>)>,
        scratch: tempfile::TempDir,
    ) -> Checked<Self> {
        Self::open_mode(disk, space, Open::VerifyRestore(known), source, scratch)
    }

    fn open_mode(
        disk: Disk,
        space: [u8; 16],
        mode: Open<'_>,
        source: Option<(&str, Option<Mount>)>,
        scratch: tempfile::TempDir,
    ) -> Checked<Self> {
        let initialize = matches!(mode, Open::First(_));
        let place = match mode {
            Open::Attached(known) | Open::VerifyRestore(known) => Place::of(known)?,
            Open::First(placement) => {
                let dir = private(&disk, &space, Place::ORIGINAL, true)?;
                let used: &[&str] = match source {
                    Some(_) => &["publication"],
                    None => &["publication", "files"],
                };
                if vacant(&dir, used)? {
                    Place::ORIGINAL
                } else {
                    Place::returned(placement)
                }
            }
        };
        let dir = private(&disk, &space, place, initialize)?;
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
        let identity = place.identify(identity);
        if matches!(mode, Open::Attached(s) if s != identity) {
            return Err(Failure::Identity);
        }
        if initialize {
            // A review stopped during a permission trial.
            access::discard(&stage, access::PROBE)?;
        }
        // Only reviewed imports may start with existing files. Never
        // replay an intent from an earlier placement into another tree.
        if !matches!(mode, Open::Attached(_))
            && (paths::list(&work)? != (Vec::new(), 0)
                || initialize && source.is_none() && paths::list(&root)? != (Vec::new(), 0))
        {
            return Err(Failure::Identity);
        }
        let smb = if !access::in_place(&root)? {
            None
        } else if medium.is_some() {
            spelling::Smb::detect(&stage, "space.id")?
        } else {
            spelling::Smb::detect(&dir, "publisher.lock")?
        };
        let names = if initialize {
            names::Names::create(dir)?
        } else {
            names::Names::load(dir)?
        };
        let files = Self {
            names,
            smb,
            untried: AtomicBool::new(initialize),
            attached: matches!(mode, Open::Attached(_)),
            stage,
            exporting: tokio::sync::Mutex::new(()),
            medium,
            scratch,
            disk,
            space,
            place,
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
        let dir = private(&self.disk, &self.space, self.place, false)?;
        let actual = public_root(&dir, self.source.as_deref(), self.medium, false)?;
        let work = subdir(&dir, "publication", false)?;
        let identity = if let Some(m) = self.medium {
            same_mount(&actual, &self.root)?;
            mount::attached(&actual, m)?.1
        } else {
            Stamp::require(&actual)?.identity
        };
        if self.place.identify(identity) != self.identity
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

    pub fn check(&self) -> Checked<()> {
        self.mounted()
    }

    pub fn confirm_replacement(&self, path: &str, expected: &Revision) -> Checked<()> {
        let (dir, name) = self.parent(path)?;
        let current = paths::current(&dir, name)?.ok_or(Failure::Changed)?;
        if revision(&current) != *expected {
            return Err(Failure::Changed);
        }
        self.mounted()
    }

    #[cfg(test)]
    pub fn scan(&self) -> Checked<tree::Snapshot> {
        self.list(None)?.complete()
    }

    /// Walk the whole tree. An entry which cannot be used is reported and
    /// skipped. Losing the root or finding private staging is still fatal.
    pub fn list(&self, watch: Option<&Watch>) -> Checked<Listing> {
        self.mounted()?;
        let mut audit = self
            .untried
            .swap(false, Ordering::Relaxed)
            .then(|| access::Audit::new(&self.stage));
        let mut result = Listing::default();
        let mut todo = vec![String::new()];
        let mut vacant = vec![];
        while let Some(folder) = todo.pop() {
            match self.list_folder(&folder, &mut result, &mut audit, &mut vacant, watch) {
                Ok(children) => todo.extend(children),
                // The audit has to accept every item before the tree is attached.
                Err(e @ (Failure::Ownership | Failure::Permissions)) => return Err(e),
                Err(e) if watch.is_some() || folder.is_empty() || !e.local() => return Err(e),
                Err(e) => {
                    self.mounted()?;
                    result.reject(folder, e);
                }
            }
        }
        result.prune();
        self.mounted()?;
        // Only finish an earlier deletion when the same kept directory
        // is now empty. Ignore another application's replacement.
        for (path, identity) in vacant {
            let (dir, name) = self.parent(&path)?;
            if matches!(paths::current(&dir, name), Ok(Some(s)) if s.kind == Kind::Folder && s.identity == identity)
                && fs::unlinkat(&dir, name, AtFlags::REMOVEDIR).is_ok()
            {
                dir.sync_all()?;
                result.files.remove(&path);
            }
        }
        self.names.settle(&mut result)?;
        Ok(result)
    }

    /// Outside writers can change a folder while it is read. Try again a
    /// few times, then say that names missing from it are not conclusive.
    fn list_folder(
        &self,
        folder: &str,
        result: &mut Listing,
        audit: &mut Option<access::Audit<'_>>,
        vacant: &mut Vec<(String, String)>,
        watch: Option<&Watch>,
    ) -> Checked<Vec<String>> {
        let initial = watch.map(Watch::tally);
        let mut attempt = 0;
        loop {
            if let Some(watch) = watch {
                watch.check()?;
            }
            let dir = if folder.is_empty() {
                self.root.try_clone()?
            } else {
                let (parent, name) = self.parent(folder)?;
                self.child_dir(&parent, name)?
            };
            if let Some(audit) = audit.as_mut() {
                audit.folder(&dir)?;
            }
            let before = Stamp::require(&dir)?;
            let (names, skipped) = paths::list(&dir)?;
            let empty = names.is_empty() && skipped == 0;
            let mut found = Vec::with_capacity(names.len());
            let mut rejected = Vec::new();
            let mut settled = true;
            for name in names {
                if self.medium.is_some() && folder.is_empty() && name == mount::STAGING {
                    continue;
                }
                let path = match tree::child(folder, &name) {
                    Ok(path) => path,
                    Err(_) => {
                        rejected.push((tree::label(folder, &name), Failure::Name));
                        continue;
                    }
                };
                if self.names.ignored(&path)? {
                    if let Some(watch) = watch {
                        watch.skipped(names::rule(&name).unwrap_or_default())?;
                    }
                    continue;
                }
                if let Err(e) = self.check_path(&path) {
                    rejected.push((path, e));
                    continue;
                }
                match paths::current(&dir, &name) {
                    Ok(Some(stamp)) => {
                        if stamp.kind != Kind::Folder
                            && let Some(audit) = audit.as_mut()
                        {
                            audit.file(&dir, &name, &stamp)?;
                        }
                        if stamp.kind == Kind::Folder
                            && let Some(smb) = &self.smb
                        {
                            smb.remember(&name)?;
                        }
                        let item = revision(&stamp);
                        if let Some(watch) = watch {
                            watch.found(&item)?;
                        }
                        found.push((path, item));
                    }
                    Ok(None) => rejected.push((path, Failure::Unsupported)),
                    Err(Fault::Missing) => settled = false,
                    Err(e) => rejected.push((path, e.into())),
                }
            }
            let mut unnamed = Vec::new();
            if skipped != 0 {
                unnamed = unnamed::list(&dir)?;
            }
            settled &= Stamp::require(&dir)? == before;
            if !settled && attempt < RELIST.len() {
                if let (Some(watch), Some(initial)) = (watch, &initial) {
                    std::thread::sleep(RELIST[attempt]);
                    watch.restore(initial.clone());
                }
                attempt += 1;
                continue;
            }
            if !settled {
                result.unsettled.insert(folder.to_owned());
            } else if empty
                && !folder.is_empty()
                && self.attached
                && self.names.kept(folder)?.as_ref() == Some(&before.identity)
            {
                vacant.push((folder.to_owned(), before.identity));
            }
            // Keep the identity of anything set aside. A tracked file
            // that was renamed to one of these has not been deleted.
            for (path, why) in rejected {
                let name = path.rsplit('/').next().unwrap_or(&path);
                result
                    .unnamed
                    .extend(unnamed::identity(&dir, name.as_ref()));
                result.reject(path, why);
            }
            for (name, identity) in unnamed {
                result.unnamed.extend(identity);
                result.reject(tree::label(folder, &name), Failure::Name);
            }
            let mut folders = Vec::new();
            for (path, item) in found {
                if item.folder {
                    folders.push(path.clone());
                }
                if result.files.insert(path, item).is_some() {
                    return Err(Failure::Incomplete);
                }
            }
            return Ok(folders);
        }
    }

    /// Prepare to create a path. If another program already uses an ignored
    /// name or a kept folder, show it in the next listing. The two sides are
    /// then reconciled like any other independent creation.
    fn claim(&self, path: &str, dir: &File, name: &str) -> Checked<()> {
        if self.smb_alias(dir, name)?.is_some() {
            return Err(Failure::Changed);
        }
        if !self.names.ignored(path)? && self.names.kept(path)?.is_none() {
            return Ok(());
        }
        let free = match paths::current(dir, name) {
            Err(Fault::Missing) => true,
            Ok(Some(_)) => false,
            Ok(None) => return Err(Failure::Unsupported),
            Err(e) => return Err(e.into()),
        };
        self.names.publish(path)?;
        if free { Ok(()) } else { Err(Failure::Changed) }
    }

    /// Whether only files of other programs prevent the removal of a folder.
    fn residue(&self, path: &str, dir: &File, name: &str) -> Checked<bool> {
        let (names, skipped) = paths::list(&self.child_dir(dir, name)?)?;
        if skipped != 0 {
            return Ok(false);
        }
        for name in names {
            let path = tree::child(path, &name)?;
            if !self.names.ignored(&path)? && self.names.kept(&path)?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A listing is only a candidate set. Confirm each absence through a
    /// second lookup. A missing ancestor also confirms a missing descendant.
    fn absent(&self, path: &str) -> Checked<bool> {
        self.mounted()?;
        self.check_path(path)?;
        tree::parts(path)?;
        let mut dir = self.root.try_clone()?;
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            if self.smb_alias(&dir, name)?.is_some() {
                self.mounted()?;
                return Ok(true);
            }
            match paths::current(&dir, name) {
                Err(Fault::Missing) => {
                    paths::absent(&dir, name)?;
                    self.mounted()?;
                    return Ok(true);
                }
                Ok(Some(s)) if s.kind == Kind::Folder && parts.peek().is_some() => {
                    dir = self.child_dir(&dir, name)?;
                }
                _ => return Ok(false),
            }
        }
        Ok(false)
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
        self.create_folder(path, &dir, name)
            .map_err(|e| self.occupied(path, &dir, name, e))
    }

    fn create_folder(&self, path: &str, dir: &File, name: &str) -> Checked<Revision> {
        self.claim(path, dir, name)?;
        if access::in_place(dir)? {
            let folder = paths::create_dir(dir, name)?;
            if let Some(smb) = &self.smb {
                smb.remember(name)?;
            }
            return Ok(revision(&Stamp::require(&folder)?));
        }
        paths::absent(dir, name)?;
        // Nobody else can open the folder until it has its final access.
        let folder = paths::create_dir(&self.stage, "incoming")?;
        let created = (|| {
            access::inherit(&folder, dir, None)?;
            let stamp = Stamp::require(&folder)?;
            paths::move_exclusive(&self.stage, "incoming", dir, name, &stamp)?;
            dir.sync_all()?;
            self.stage.sync_all()?;
            paths::current(dir, name)?
                .filter(|s| stamp.matches_identity(s))
                .ok_or(Failure::Changed)
        })();
        if created.is_err() {
            access::discard(&self.stage, "incoming")?;
        }
        Ok(revision(&created?))
    }

    fn journal(&self, intent: &Intent) -> Checked<()> {
        // Renaming over an earlier intent would orphan the file it moved.
        paths::absent(&self.work, "intent")?;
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

    pub fn recover(&self) -> Checked<()> {
        self.mounted()?;
        paths::unlink(&self.work, "preparing")?;
        // Only incoming contains our own bytes, which are durable in Sync.
        access::discard(&self.stage, "incoming")?;
        access::discard(&self.stage, access::PROBE)?;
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
        // An entry which is no ordinary file was moved aside in a race.
        // It goes back as it is.
        let old = match paths::current(&self.stage, key) {
            Ok(s) => s,
            Err(Fault::Missing) => return self.clear(),
            _ => return Err(Failure::Identity),
        };
        let name = tree::parts(&pending.path)?.1;
        let Some(dir) = self.original_parent(&pending)? else {
            self.rescue(&pending.path, key)?;
            return self.clear();
        };
        let current = match paths::current(&dir, name) {
            Err(Fault::Missing) => None,
            result => result?,
        };
        if let (Some(old), Some(current)) = (&old, &current)
            && old.kind == Kind::File
            && current.kind == Kind::File
            && digest(&paths::regular(&self.stage, key, old)?)? == pending.original
            && Some(digest(&paths::regular(&dir, name, current)?)?) == pending.replacement
        {
            paths::unlink(&self.stage, key)?;
        } else {
            match paths::put_back(&self.stage, key, &dir, name) {
                // A concurrent writer won the public name. Preserve its
                // displaced predecessor too. It will import on the next scan.
                Err(Fault::Conflict) => {
                    paths::put_back(&self.stage, key, &dir, &format!("Recovered-{key}"))?;
                }
                result => result?,
            }
        }
        dir.sync_all()?;
        self.stage.sync_all()?;
        self.clear()
    }

    /// Open the folder a displaced file came from, even under a new name.
    /// Without a creation time an inode number may belong to another folder
    /// by now, so only its original path is trusted in that case.
    fn original_parent(&self, pending: &Intent) -> Checked<Option<File>> {
        let direct = match self.parent(&pending.path) {
            Ok((dir, _)) => Some(dir),
            Err(Failure::Changed | Failure::Unsupported) => None,
            Err(e) => return Err(e),
        };
        let Some(known) = &pending.parent else {
            return Ok(direct);
        };
        let same = |dir: &File| -> Checked<bool> {
            let now = Stamp::require(dir)?;
            let was = Stamp {
                identity: known.clone(),
                ..now.clone()
            };
            Ok(was.matches_identity(&now))
        };
        if let Some(dir) = direct
            && same(&dir)?
        {
            return Ok(Some(dir));
        }
        if known.ends_with(":0:0") {
            return Ok(None);
        }
        let mut todo = vec![String::new()];
        while let Some(folder) = todo.pop() {
            let dir = if folder.is_empty() {
                self.root.try_clone()?
            } else {
                match self
                    .parent(&folder)
                    .and_then(|(p, n)| self.child_dir(&p, n))
                {
                    Ok(dir) => dir,
                    Err(Failure::Changed | Failure::Unsupported) => continue,
                    Err(e) => return Err(e),
                }
            };
            if same(&dir)? {
                return Ok(Some(dir));
            }
            for name in paths::list(&dir)?.0 {
                // A folder in a recycle bin was deleted, not renamed.
                if names::metadata(&name)
                    || self.medium.is_some() && folder.is_empty() && name == mount::STAGING
                {
                    continue;
                }
                match paths::inspect(&dir, &name) {
                    Ok(Some(s)) if s.kind == Kind::Folder => {
                        todo.push(tree::child(&folder, &name)?);
                    }
                    Ok(_) | Err(Fault::Missing) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(None)
    }

    /// The original folder is gone. Its permissions protected this file, so
    /// give it a new private folder below the nearest one that is left.
    fn rescue(&self, path: &str, key: &str) -> Checked<()> {
        let (parent, name) = tree::parts(path)?;
        let mut dir = self.root.try_clone()?;
        for part in parent.split('/').filter(|s| !s.is_empty()) {
            if names::metadata(part) {
                break;
            }
            match self.child_dir(&dir, part) {
                Ok(next) => dir = next,
                Err(Failure::Changed | Failure::Unsupported) => break,
                Err(e) => return Err(e),
            }
        }
        let folder = subdir(&dir, &format!("Recovered-{key}"), true)?;
        paths::put_back(&self.stage, key, &folder, name)?;
        dir.sync_all()?;
        Ok(())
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
        let Some(change) = self.prepare(path, expected, next)? else {
            return Ok(None);
        };
        self.install(path, change)
    }

    /// Record the physical identity of the staged file in the existing
    /// intent before making the file visible. If the mount is renamed
    /// while we wait, don't apply a write to a different directory.
    pub async fn export<F: Future<Output = Checked<()>>>(
        &self,
        path: &str,
        expected: Option<(&Revision, Digest)>,
        next: &Staged,
        record: impl FnOnce(Revision) -> F,
    ) -> Checked<Revision> {
        let _slot = self.exporting.lock().await;
        let result = async {
            let change = self
                .prepare(path, expected, Some(next))?
                .ok_or(Failure::Changed)?;
            let (stamp, _) = change.incoming.as_ref().ok_or(Failure::Changed)?;
            record(revision(stamp)).await?;
            let (parent, _) = self.parent(path)?;
            if !Stamp::require(&change.dir)?.matches_identity(&Stamp::require(&parent)?) {
                return Err(Failure::Changed);
            }
            self.install(path, change)?.ok_or(Failure::Changed)
        }
        .await;
        result.or_else(|e| {
            self.recover().map_err(|_| Failure::Interrupted)?;
            Err(e)
        })
    }

    /// Check before downloading a replacement, and again before creation.
    /// A folder left behind because of .DS_Store or similar files must
    /// stay hidden. Publishing it would create a new conflict in Drive.
    pub fn check_file(&self, path: &str) -> Checked<()> {
        if let Some(kept) = self.names.kept(path)? {
            let (dir, name) = self.parent(path)?;
            if let Ok(Some(found)) = paths::current(&dir, name)
                && found.kind == Kind::Folder
                && found.identity == kept
                && self.residue(path, &dir, name)?
            {
                return Err(Failure::HiddenFiles);
            }
        }
        Ok(())
    }

    fn prepare<'a>(
        &self,
        path: &'a str,
        expected: Option<(&Revision, Digest)>,
        next: Option<&Staged>,
    ) -> Checked<Option<Change<'a>>> {
        let (dir, name) = self.parent(path)?;
        let original = if let Some((want, digest)) = expected {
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
                match fs::unlinkat(&dir, name, AtFlags::REMOVEDIR).map_err(Fault::from) {
                    Ok(()) => {
                        dir.sync_all()?;
                        self.names.forget(path)?;
                    }
                    // Not empty, but nothing in there belongs to Sync.
                    Err(Fault::Conflict) if self.residue(path, &dir, name)? => {
                        self.names.keep(path, &observed.identity)?;
                    }
                    Err(_) => return Err(Failure::Changed),
                }
                return Ok(None);
            }
            Some((observed, digest))
        } else {
            self.check_file(path)?;
            self.claim(path, &dir, name)
                .and_then(|()| Ok(paths::absent(&dir, name)?))
                .map_err(|e| self.occupied(path, &dir, name, e))?;
            None
        };

        let incoming = if let Some(data) = next {
            let existing = original
                .as_ref()
                .map(|(stamp, _)| paths::regular(&dir, name, stamp))
                .transpose()?;
            let mut stage = paths::exclusive(&self.stage, "incoming")?;
            if std::io::copy(&mut data.reader()?, &mut stage)? != data.size {
                return Err(Failure::Changed);
            }
            access::inherit(&stage, &dir, existing.as_ref())?;
            stage.sync_all()?;
            self.stage.sync_all()?;
            Some((Stamp::require(&stage)?, data.digest))
        } else {
            None
        };

        Ok(Some(Change {
            dir,
            name,
            original,
            incoming,
        }))
    }

    fn install(&self, path: &str, change: Change<'_>) -> Checked<Option<Revision>> {
        let Change {
            dir,
            name,
            original,
            incoming,
        } = change;
        let displaced = token()?;
        let replacing = original.is_some();
        if let Some((original, hash)) = original {
            self.journal(&Intent {
                path: path.to_owned(),
                displaced: displaced.clone(),
                original: hash,
                replacement: incoming.as_ref().map(|(_, digest)| *digest),
                parent: Some(Stamp::require(&dir)?.identity),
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
        let after = if let Some((stamp, expected)) = incoming {
            if let Err(e) = paths::move_exclusive(&self.stage, "incoming", &dir, name, &stamp) {
                self.recover()?;
                return Err(e.into());
            }
            dir.sync_all()?;
            self.stage.sync_all()?;
            let actual = paths::current(&dir, name)?.ok_or(Failure::Changed)?;
            if !stamp.same_after_rename(&actual)
                || digest(&paths::regular(&dir, name, &actual)?)? != expected
            {
                self.recover()?;
                return Err(Failure::Changed);
            }
            Some(revision(&actual))
        } else {
            None
        };
        if replacing {
            paths::unlink(&self.stage, &displaced)?;
            self.stage.sync_all()?;
            self.clear()?;
        }
        if after.is_none() {
            self.names.forget(path)?;
        }
        self.mounted()?;
        Ok(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    pub(super) fn fixture() -> (tempfile::TempDir, Disk, Files) {
        let temp = tempfile::tempdir().unwrap();
        let disk = Disk::disposable(temp.path().to_owned());
        let files = Files::open(
            disk.clone(),
            [9; 16],
            Known::First(0),
            None,
            tempfile::tempdir().unwrap(),
        )
        .unwrap();
        (temp, disk, files)
    }

    pub(super) fn reopen(disk: Disk, files: Files) -> Files {
        let known = files.identity.clone();
        drop(files);
        loop {
            let scratch = tempfile::tempdir().unwrap();
            match Files::open(disk.clone(), [9; 16], Known::Root(&known), None, scratch) {
                // A process started by another test can hold a copy of the
                // released lock until it executes its program.
                Err(Failure::Lease) => std::thread::yield_now(),
                files => return files.unwrap(),
            }
        }
    }

    fn public(temp: &tempfile::TempDir) -> PathBuf {
        let space = hex::encode([9; 16]);
        temp.path().join("spaces").join(space).join("files")
    }

    pub(super) fn data(text: &str) -> Staged {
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
                Known::Root(&f.identity),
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
        let listing = f.list(None).unwrap();
        assert!(listing.files.is_empty() && listing.problems.covers("bad"));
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
                Known::Root(&known),
                None,
                tempfile::tempdir().unwrap()
            ),
            Err(Failure::Identity)
        ));
    }

    #[test]
    fn a_listing_reports_exact_counts_and_can_be_stopped() {
        let (temp, _, f) = fixture();
        let root = public(&temp);
        for dir in ["a/@eaDir", "a/b", "#recycle"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for name in [
            "one",
            "a/two",
            "a/b/three",
            "a/@eaDir/x",
            "a/.nfs01",
            ".nfs02",
        ] {
            std::fs::write(root.join(name), "12345").unwrap();
        }
        let watch = Watch::default();
        assert_eq!(f.list(Some(&watch)).unwrap().complete().unwrap().len(), 5);
        let tally = watch.tally();
        assert_eq!((tally.files, tally.folders, tally.bytes), (3, 2, 15));
        assert_eq!(
            tally.skipped.into_iter().collect::<Vec<_>>(),
            [
                ("#recycle".into(), 1),
                (".nfs*".into(), 2),
                ("@eaDir".into(), 1)
            ]
        );
        watch.stop();
        assert!(matches!(f.list(Some(&watch)), Err(Failure::Stopped)));
        // A stopped listing leaves nothing behind that affects the next one.
        assert_eq!(f.scan().unwrap().len(), 5);
    }

    #[test]
    fn a_busy_folder_is_listed_again_without_counting_twice() {
        let (temp, _, f) = fixture();
        let root = public(&temp);
        for n in 0..200 {
            std::fs::write(root.join(format!("{n:03}")), "x").unwrap();
        }
        let busy = root.clone();
        let writer = std::thread::spawn(move || {
            for n in 0..60 {
                let path = busy.join(format!("temporary-{n}"));
                std::fs::write(&path, "x").unwrap();
                std::thread::sleep(Duration::from_millis(1));
                std::fs::remove_file(path).unwrap();
            }
        });
        let watch = Watch::default();
        let seen = f.list(Some(&watch)).unwrap().complete().unwrap();
        writer.join().unwrap();
        assert!(seen.len() >= 200);
        assert_eq!(watch.tally().files, seen.len() as u64);
        assert_eq!(watch.tally().bytes, seen.len() as u64);
    }

    #[test]
    fn a_returning_space_leaves_its_earlier_files_alone() {
        let (tmp, disk, f) = fixture();
        let open = |known| {
            let scratch = tempfile::tempdir().unwrap();
            Files::open(disk.clone(), [9; 16], known, None, scratch)
        };
        let (old, new) = (data("old"), data("new"));
        f.change("Report", None, Some(&old)).unwrap();
        let original = f.identity.clone();
        drop(f);
        // A first placement never adopts files it did not write.
        assert!(matches!(open(Known::First(0)), Err(Failure::Identity)));
        let f = open(Known::First(2)).unwrap();
        assert!(f.scan().unwrap().is_empty());
        f.change("Report", None, Some(&new)).unwrap();
        let returned = f.identity.clone();
        assert!(returned.starts_with("placement-2:"));
        drop(f);
        let space = tmp.path().join("spaces").join(hex::encode([9; 16]));
        let read = |path| std::fs::read(space.join(path)).unwrap();
        assert_eq!(read("files/Report"), b"old");
        assert_eq!(read("placement-2/files/Report"), b"new");
        for (known, bytes) in [(&original, old.digest), (&returned, new.digest)] {
            let f = open(Known::Root(known)).unwrap();
            let scan = f.scan().unwrap();
            assert_eq!(f.read("Report", &scan["Report"]).unwrap().digest, bytes);
        }
        // An older server compares the full text and finds the original root.
        assert_ne!(original, returned);
        assert!(matches!(
            open(Known::Root("placement-3:1:2:3")),
            Err(Failure::Identity)
        ));
        assert!(!space.join("placement-3").exists());
        // The usual path is preferred while nothing else has used it.
        std::fs::remove_file(space.join("files/Report")).unwrap();
        assert_eq!(open(Known::First(4)).unwrap().identity, original);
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
                parent: None,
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
                Known::Root(&known),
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

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    fn chmod(path: &Path, bits: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap();
    }

    #[test]
    fn new_folders_have_the_access_of_their_parent() {
        let (tmp, disk, f) = fixture();
        let root = public(&tmp);
        // Any second group of this user shows that the parent's one is used.
        let own = std::fs::metadata(&root).unwrap().gid();
        let team = rustix::process::getgroups()
            .unwrap()
            .into_iter()
            .map(|g| g.as_raw())
            .find(|g| *g != own)
            .unwrap_or(own);
        std::os::unix::fs::chown(&root, None, Some(team)).unwrap();
        chmod(&root, 0o2770);
        f.mkdir("Plans").unwrap();
        f.mkdir("Plans/May").unwrap();
        let note = data("note");
        f.change("Plans/May/a.txt", None, Some(&note)).unwrap();
        for (path, bits) in [
            ("Plans", 0o2770),
            ("Plans/May", 0o2770),
            ("Plans/May/a.txt", 0o660),
        ] {
            assert_eq!(mode(&root.join(path)), bits, "{path}");
            assert_eq!(std::fs::metadata(root.join(path)).unwrap().gid(), team);
        }
        assert_eq!(f.mkdir("Plans"), Err(Failure::Changed));
        std::fs::write(root.join("file"), "keep").unwrap();
        assert_eq!(f.mkdir("file"), Err(Failure::Changed));
        assert_eq!(std::fs::read(root.join("file")).unwrap(), b"keep");
        assert!(paths::list(&f.stage).unwrap().0.is_empty());

        // Never more than the parent allows, also for a different group.
        chmod(&root, 0o750);
        f.mkdir("Read only").unwrap();
        let bits = if team == own { 0o750 } else { 0o700 };
        assert_eq!(mode(&root.join("Read only")), bits);
        chmod(&root, 0o700);
        f.mkdir("Private").unwrap();
        assert_eq!(mode(&root.join("Private")), 0o700);

        // Stopped between creating the folder and moving it into place.
        paths::create_dir(&f.stage, "incoming").unwrap();
        let f = reopen(disk, f);
        assert!(paths::list(&f.stage).unwrap().0.is_empty());
        f.mkdir("Later").unwrap();
    }

    #[test]
    fn new_items_respect_posix_acls_when_supported() {
        let (tmp, _disk, f) = fixture();
        let root = public(&tmp);
        // Kernel format: version, then tag, permissions and ID per entry.
        let list = |user: u8, group: u8, mask: u8| {
            let mut bytes = 2_u32.to_le_bytes().to_vec();
            for (tag, access, id) in [
                (1, 7, u32::MAX),
                (2, user, 65519),
                (4, group, u32::MAX),
                (0x10, mask, u32::MAX),
                (0x20, 0, u32::MAX),
            ] {
                bytes.extend([tag, 0, access, 0]);
                bytes.extend(id.to_le_bytes());
            }
            bytes
        };
        let set = |kind: &str, value: Vec<u8>| {
            fs::fsetxattr(&f.root, kind, &value, fs::XattrFlags::empty())
        };
        let acl = |path: &Path, kind: &str| {
            let mut bytes = [0; 256];
            let file = File::open(path).unwrap();
            let n = fs::fgetxattr(&file, kind, &mut bytes[..]).unwrap();
            bytes[..n].to_vec()
        };
        // The mask makes the mode look group-writable. The group is not.
        match set("system.posix_acl_access", list(7, 0, 7)) {
            Err(rustix::io::Errno::OPNOTSUPP) => return,
            result => result.unwrap(),
        }
        assert_eq!(mode(&root) & 0o070, 0o070);
        f.mkdir("Private").unwrap();
        f.change("private.txt", None, Some(&data("x"))).unwrap();
        assert_eq!(mode(&root.join("Private")), 0o700);
        assert_eq!(mode(&root.join("private.txt")), 0o600);
        set("system.posix_acl_default", list(5, 7, 7)).unwrap();
        f.mkdir("Shared").unwrap();
        f.mkdir("Shared/Nested").unwrap();
        for path in ["Shared", "Shared/Nested"] {
            let kind = "system.posix_acl_default";
            assert_eq!(acl(&root.join(path), kind), acl(&root, kind));
            assert_eq!(mode(&root.join(path)) & 0o007, 0);
        }
        let granted = acl(&root.join("Shared"), "system.posix_acl_access");
        assert!(granted.windows(4).any(|v| v == 65519_u32.to_le_bytes()));
    }

    /// Stop after `Reports/a.txt` was moved aside for a newer version.
    fn interrupt(f: &Files, published: bool) -> (String, Staged) {
        let (old, new) = (data("original"), data("edited"));
        f.mkdir("Reports").unwrap();
        f.change("Reports/a.txt", None, Some(&old)).unwrap();
        let dir = paths::dir(&f.root, "Reports").unwrap();
        let key = token().unwrap();
        f.journal(&Intent {
            path: "Reports/a.txt".into(),
            displaced: key.clone(),
            original: old.digest,
            replacement: Some(new.digest),
            parent: Some(Stamp::require(&dir).unwrap().identity),
        })
        .unwrap();
        paths::park(&dir, "a.txt", &f.stage, &key).unwrap();
        if published {
            f.change("Reports/a.txt", None, Some(&new)).unwrap();
        }
        (key, new)
    }

    #[test]
    fn recovery_follows_a_renamed_folder() {
        for published in [false, true] {
            for replaced in [false, true] {
                let (tmp, disk, f) = fixture();
                let root = public(&tmp);
                f.mkdir("Archive").unwrap();
                let (_, new) = interrupt(&f, published);
                std::fs::rename(root.join("Reports"), root.join("Archive/2026")).unwrap();
                if replaced {
                    // The old name now belongs to an unrelated folder.
                    std::fs::create_dir(root.join("Reports")).unwrap();
                }
                let f = reopen(disk, f);
                let seen = f.scan().unwrap();
                let moved = root.join("Archive/2026/a.txt");
                let bytes = std::fs::read(&moved).unwrap();
                if published {
                    assert_eq!(bytes, b"edited");
                } else {
                    assert_eq!(bytes, b"original");
                    let old = (
                        &seen["Archive/2026/a.txt"],
                        *blake3::hash(&bytes).as_bytes(),
                    );
                    f.change("Archive/2026/a.txt", Some(old), Some(&new))
                        .unwrap();
                    assert_eq!(std::fs::read(&moved).unwrap(), b"edited");
                }
                assert_eq!(seen.len(), 3 + usize::from(replaced));
                assert!(paths::list(&f.work).unwrap().0.is_empty());
            }
        }
    }

    #[test]
    fn recovery_keeps_a_file_private_when_its_folder_is_gone() {
        for case in ["deleted", "recycled", "file", "no birth time"] {
            let (tmp, disk, f) = fixture();
            let root = public(&tmp);
            chmod(&root, 0o755);
            let (key, new) = interrupt(&f, false);
            let reports = root.join("Reports");
            match case {
                "recycled" => {
                    std::fs::create_dir(root.join("#recycle")).unwrap();
                    std::fs::rename(&reports, root.join("#recycle/Reports")).unwrap();
                }
                "no birth time" => {
                    let path = f.work.try_clone().unwrap();
                    let stamp = paths::current(&path, "intent").unwrap().unwrap();
                    let file = paths::regular(&path, "intent", &stamp).unwrap();
                    let mut intent: Intent = serde_json::from_reader(file).unwrap();
                    let known = intent.parent.take().unwrap();
                    let inode = known.split(':').next().unwrap();
                    intent.parent = Some(format!("{inode}:0:0"));
                    paths::unlink(&path, "intent").unwrap();
                    f.journal(&intent).unwrap();
                    std::fs::rename(&reports, root.join("Renamed")).unwrap();
                }
                _ => std::fs::remove_dir(&reports).unwrap(),
            }
            if case == "file" {
                std::fs::write(&reports, "now a file").unwrap();
            }
            // Stopped again after the new folder was created.
            std::fs::create_dir(root.join(format!("Recovered-{key}"))).unwrap();
            chmod(&root.join(format!("Recovered-{key}")), 0o700);
            let f = reopen(disk, f);
            let path = format!("Recovered-{key}/a.txt");
            let seen = f.scan().unwrap();
            assert_eq!(std::fs::read(root.join(&path)).unwrap(), b"original");
            assert_eq!(mode(&root.join(format!("Recovered-{key}"))), 0o700);
            assert!(paths::list(&f.work).unwrap().0.is_empty(), "{case}");
            // Publication works again, next to the recovered version.
            f.change("a.txt", None, Some(&new)).unwrap();
            assert_eq!(f.scan().unwrap().len(), seen.len() + 1);
        }
    }

    #[test]
    fn recovery_returns_a_link_which_replaced_the_file() {
        let (tmp, disk, f) = fixture();
        let root = public(&tmp);
        let (key, _) = interrupt(&f, false);
        let work = root.with_file_name("publication").join(key);
        std::fs::remove_file(&work).unwrap();
        std::os::unix::fs::symlink("elsewhere", &work).unwrap();
        let f = reopen(disk, f);
        let link = std::fs::read_link(root.join("Reports/a.txt")).unwrap();
        assert_eq!(link, Path::new("elsewhere"));
        assert_eq!(f.scan(), Err(Failure::Incomplete));
        std::fs::remove_file(root.join("Reports/a.txt")).unwrap();
        assert_eq!(f.scan().unwrap().len(), 1);
    }
}
