//! Private filesystem objects. An object key is a fresh generation, never a
//! user path. The database intent is our crash journal. A partially written
//! generation cannot be read until a publisher has synced it and all parents.
use super::{config::Mount, *};
use crate::blob::{BlobKey, BoxFut};
use bytes::Bytes;
use rustix::fs::{self, Mode, OFlags};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use tokio::sync::Semaphore;

const CHANGED: &str = "pool directory, mount or volume marker changed";
const DETACHED: &str = "a check of the pool directory and mount";
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW);

fn directory(root: &File, name: &str, create: bool) -> io::Result<File> {
    if create {
        match fs::mkdirat(root, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        // A concurrent creator might not have flushed the entry yet.
        root.sync_all()?;
    }
    Ok(fs::openat(root, name, DIR, Mode::empty())?.into())
}

fn root_at(path: &PathBuf, expected: Mount) -> Result<File, BlobError> {
    let root: File = fs::open(path, DIR, Mode::empty())
        .map_err(io::Error::from)?
        .into();
    if mount_kind(&root)? != expected {
        return Err(BlobError::Config(
            "storage pool mount type does not match configuration",
        ));
    }
    Ok(root)
}

pub(crate) fn mount_kind(root: &File) -> io::Result<Mount> {
    let ty = fs::fstatfs(root)?.f_type;
    Ok(if ty == fs::NFS_SUPER_MAGIC {
        Mount::Nfs
    } else if matches!(ty as u32, 0xff534d42 | 0xfe534d42 | 0x517b) {
        Mount::Smb
    } else {
        Mount::Local
    })
}

#[derive(Clone)]
pub(crate) struct Disk {
    root: PathBuf,
    mount: Mount,
    identity: (u64, u64),
    marker: String,
    slots: Arc<Semaphore>,
}

impl Disk {
    #[cfg(test)]
    pub(crate) fn disposable(path: PathBuf) -> Self {
        Self::open(path, Mount::Local, [3; 32], true).unwrap()
    }
    pub(super) fn open(
        root: PathBuf,
        mount: Mount,
        id: [u8; 32],
        pending: bool,
    ) -> Result<Self, BlobError> {
        let dir = root_at(&root, mount)?;
        let info = dir.metadata()?;
        let disk = Self {
            root,
            mount,
            identity: (info.dev(), info.ino()),
            marker: format!(".sync-volume-{}", hex::encode(id)),
            slots: Arc::new(Semaphore::new(32)),
        };
        if pending {
            // Bind this database only to an empty private root. A crash after
            // mkdir is recoverable because the intended marker was committed.
            if std::fs::read_dir(&disk.root)?.next().transpose()?.is_none() {
                directory(&dir, &disk.marker, true)?;
            }
            dir.sync_all()?;
        }
        disk.verify()?;
        Ok(disk)
    }

    pub(super) fn same_volume(&self, other: &Self) -> bool {
        self.identity == other.identity
    }

    pub(crate) fn root(&self) -> &std::path::Path {
        &self.root
    }

    pub(crate) fn native_root(&self, space: &[u8; 16], create: bool) -> Result<File, BlobError> {
        let root = self.open_checked()?;
        let parent = directory(&root, "spaces", create)?;
        Ok(directory(&parent, &hex::encode(space), create)?)
    }

    /// Any mismatch can be a temporary outage. Report it as one so that a
    /// client retries.
    fn open_checked(&self) -> Result<File, BlobError> {
        self.verify().map_err(|_| BlobError::Unavailable(DETACHED))
    }

    fn verify(&self) -> Result<File, BlobError> {
        let dir = root_at(&self.root, self.mount)?;
        let info = dir.metadata()?;
        if (info.dev(), info.ino()) != self.identity
            || directory(&dir, &self.marker, false).is_err()
        {
            return Err(BlobError::Config(CHANGED));
        }
        Ok(dir)
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(File) -> Result<T, BlobError> + Send + 'static,
    ) -> Result<T, BlobError> {
        let slot = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| BlobError::Unavailable("pool concurrency limit"))?;
        let disk = self.clone();
        tokio::task::spawn_blocking(move || {
            // Keep the permit even if a caller cancels while NFS is blocked.
            let _slot = slot;
            work(disk.open_checked()?)
        })
        .await
        .map_err(|_| BlobError::Unavailable("filesystem pool worker"))?
    }

    pub(super) fn for_space(&self, space: &[u8; 16]) -> Arc<dyn BlobStore> {
        Arc::new(Scoped {
            disk: self.clone(),
            space: hex::encode(space),
        })
    }
}

struct Scoped {
    disk: Disk,
    space: String,
}

impl Scoped {
    async fn object<T: Send + 'static>(
        &self,
        key: BlobKey,
        create: bool,
        work: impl FnOnce(File, &str) -> io::Result<T> + Send + 'static,
    ) -> Result<T, BlobError> {
        let space = self.space.clone();
        let name = key.to_hex();
        self.disk
            .run(move |root| {
                let parent = ["spaces", &space, "objects", &name[..3]]
                    .into_iter()
                    .try_fold(root, |dir, component| directory(&dir, component, create));
                parent.and_then(|dir| work(dir, &name)).map_err(|e| {
                    if !create && e.kind() == io::ErrorKind::NotFound {
                        BlobError::NotFound
                    } else {
                        BlobError::Io(e)
                    }
                })
            })
            .await
    }
}

fn read_file(dir: &File, name: &str) -> io::Result<File> {
    let f: File = fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into();
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("expected an immutable object"));
    }
    Ok(f)
}

impl BlobStore for Scoped {
    fn shared(&self) -> bool {
        true
    }
    fn check(&self) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(self.disk.run(|_| Ok(())))
    }
    fn put(&self, key: BlobKey, data: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            self.object(key, true, move |dir, name| {
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                match fs::openat(&dir, name, flags, Mode::RUSR | Mode::WUSR) {
                    Ok(fd) => {
                        let mut file = File::from(fd);
                        file.write_all(&data)?;
                        file.sync_all()?;
                    }
                    Err(rustix::io::Errno::EXIST) => {
                        let file = read_file(&dir, name)?;
                        let mut buf = vec![0; data.len()];
                        file.read_exact_at(&mut buf, 0)?;
                        if file.metadata()?.len() != data.len() as u64 || buf != data {
                            return Err(io::Error::other("conflicting object generation"));
                        }
                        file.sync_all()?;
                    }
                    Err(e) => return Err(e.into()),
                }
                dir.sync_all()
            })
            .await?;
            self.check().await
        })
    }
    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>> {
        Box::pin(async move {
            let end = offset.checked_add(len).ok_or(BlobError::Range)?;
            let size = usize::try_from(len).map_err(|_| BlobError::Range)?;
            self.object(key, false, move |dir, name| {
                let file = read_file(&dir, name)?;
                if end > file.metadata()?.len() {
                    return Ok(None);
                }
                let mut buf = vec![0; size];
                file.read_exact_at(&mut buf, offset)?;
                Ok(Some(Bytes::from(buf)))
            })
            .await?
            .ok_or(BlobError::Range)
        })
    }
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        Box::pin(async move {
            match self
                .object(key, false, |dir, name| {
                    Ok(read_file(&dir, name)?.metadata()?.len())
                })
                .await
            {
                Ok(size) => Ok(Some(size)),
                Err(BlobError::NotFound) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }
    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            match self
                .object(key, false, |dir, name| {
                    fs::unlinkat(&dir, name, fs::AtFlags::empty())?;
                    dir.sync_all()
                })
                .await
            {
                Err(BlobError::NotFound) => Ok(()),
                result => result,
            }
        })
    }
}
