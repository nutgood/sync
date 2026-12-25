//! The boundary between Sync and an external file tree. All mutating
//! operations require the exact revision observed by a completed scan.
use super::*;
use std::io::{Read, Seek, Write};
use tempfile::NamedTempFile;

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
}

impl Failure {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Unavailable => {
                "The native tree is unavailable. Check the mount, credentials and available space."
            }
            Self::Changed => {
                "A file changed while it was being published. Retrying with a fresh listing."
            }
            Self::Unsupported => "A file or folder cannot be represented safely on this volume.",
            Self::Identity => "The native root changed. Restore the original directory or bucket.",
            Self::Replica => {
                "The native writer could not sync. Check the grant and the storage quota."
            }
            Self::Lease => "Another server is publishing this space.",
            Self::Incomplete => "The listing was incomplete. No missing files were moved to Trash.",
            Self::Protection => {
                "An encrypted file changed outside Sync. Keep a copy and restore the protected file."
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

/// Private, restart-disposable storage. The replica handles one stream at a
/// time, even for files larger than available RAM.
pub(crate) struct Staged {
    pub file: NamedTempFile,
    pub digest: Digest,
    pub size: u64,
}

impl Staged {
    pub fn new() -> Checked<Self> {
        Ok(Self {
            file: NamedTempFile::new()?,
            digest: [0; 32],
            size: 0,
        })
    }

    pub fn from_reader(reader: &mut impl Read) -> Checked<Self> {
        let mut stage = Self::new()?;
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

    pub async fn download(mut stream: fsync_client::ReadStream) -> Checked<Self> {
        let mut stage = Self::new()?;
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

    pub async fn source(&self) -> Checked<fsync_client::PutSource> {
        Ok(fsync_client_native::file_source(self.file.path()).await?)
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
    Disk(crate::filesystem::native::Files),
}

impl Tree {
    pub async fn open(lease: &work::Lease) -> Checked<Self> {
        let pool = lease
            .st
            .pools
            .backends
            .get(&lease.target.pool)
            .ok_or(Failure::Identity)?;
        match pool {
            #[cfg(target_os = "linux")]
            Backend::Disk(disk) => {
                let files = crate::filesystem::native::Files::open(
                    disk.clone(),
                    lease.space,
                    lease.root.as_deref(),
                )?;
                lease.bind(files.identity.clone()).await?;
                Ok(Self::Disk(files))
            }
            Backend::S3(s3) => {
                let keys = crate::blob::s3::native::Keys::open(
                    s3.for_space(&lease.space),
                    lease.root.as_deref(),
                )
                .await?;
                lease.bind(keys.identity.clone()).await?;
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
