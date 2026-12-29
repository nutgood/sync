//! The boundary between Sync and an external file tree. All mutating
//! operations require the exact revision observed by a completed scan.
use super::*;
use std::io::{Read, Seek, Write};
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
}

impl Failure {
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
            Self::Collision => "Multiple items have the same external path. Rename one in Drive.",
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
        Self::Unavailable
    }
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
        let tree = Self::open_at(&lease.st, lease.target, lease.root.as_deref(), source).await?;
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
        known: Option<&str>,
        source: Option<&config::Import>,
    ) -> Checked<Self> {
        let scratch = tempfile::Builder::new()
            .prefix(&format!("native-{}-", hex::encode(target.space)))
            .tempdir_in(st.cfg.tmp_dir())?;
        let pool = st
            .pools
            .backends
            .get(&target.pool)
            .ok_or(Failure::Identity)?;
        match pool {
            #[cfg(target_os = "linux")]
            Backend::Disk(disk) => {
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

    pub async fn scan(&self) -> Checked<Snapshot> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.scan(),
            Self::S3(s) => s.scan().await,
        }
    }

    pub async fn confirm_missing(&self, path: &str) -> Checked<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.confirm_missing(path),
            Self::S3(s) => s.confirm_missing(path).await,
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

    pub async fn change(
        &self,
        path: &str,
        expected: Option<(&Revision, Digest)>,
        next: Option<&Staged>,
    ) -> Checked<Option<Revision>> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Disk(f) => f.change(path, expected, next),
            Self::S3(s) => s.change(path, expected, next).await,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
