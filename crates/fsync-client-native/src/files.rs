//! File adapters shared by native applications and the command-line tools.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use fsync_client::{ByteSink, ByteSource, HostError, LocalFuture, Node, PutSource, ReadStream};
use futures_util::stream::{FuturesUnordered, TryStreamExt};
use tempfile::{NamedTempFile, TempPath};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
};

use fsync_client::Error;

fn io_error(error: io::Error) -> HostError {
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => HostError::StorageFull,
        _ => HostError::Other(error.to_string()),
    }
}

struct FileSource {
    file: File,
    expected: Option<(u64, Option<SystemTime>)>,
    offset: u64,
}

/// Open an input without loading it into memory. For regular files, reject
/// length changes and observed modification-time changes before publishing.
/// Use a filesystem snapshot if concurrent writers require a consistent view.
pub async fn file_source(path: impl AsRef<Path>) -> io::Result<PutSource> {
    checked_source(File::open(path).await?).await
}

/// Stream a regular file through an existing handle. Useful for unlinked
/// temporary files and descriptor-relative opens. Reading starts at byte zero.
/// The caller transfers ownership and must not seek via another shared handle.
pub async fn file_source_handle(mut file: std::fs::File) -> io::Result<PutSource> {
    std::io::Seek::rewind(&mut file)?;
    checked_source(File::from_std(file)).await
}

async fn checked_source(file: File) -> io::Result<PutSource> {
    let meta = file.metadata().await?;
    let expected = meta.is_file().then(|| (meta.len(), meta.modified().ok()));
    Ok(PutSource::reader(FileSource {
        file,
        expected,
        offset: 0,
    }))
}

impl ByteSource for FileSource {
    fn size_hint(&self) -> Option<u64> {
        self.expected
            .map(|(size, _)| size.saturating_sub(self.offset))
    }

    fn read<'a>(&'a mut self, buf: &'a mut [u8]) -> LocalFuture<'a, Result<usize, HostError>> {
        Box::pin(async move {
            let n = self.file.read(buf).await.map_err(io_error)?;
            self.offset += n as u64;
            if let Some((size, modified)) = self.expected {
                let changed = || HostError::Other("source changed while being read".into());
                if self.offset > size {
                    return Err(changed());
                }
                if n == 0 && !buf.is_empty() {
                    let meta = self.file.metadata().await.map_err(io_error)?;
                    if self.offset != size || meta.len() != size || meta.modified().ok() != modified
                    {
                        return Err(changed());
                    }
                }
            }
            Ok(n)
        })
    }
}

/// Adapt any Tokio writer to [`ByteSink`]. Flush or close the writer after
/// the read. For an atomic download use [`save_file`].
pub struct Writer<W>(pub W);

impl<W: AsyncWrite + Unpin> ByteSink for Writer<W> {
    fn write<'a>(&'a mut self, bytes: &'a [u8]) -> LocalFuture<'a, Result<(), HostError>> {
        Box::pin(async move { self.0.write_all(bytes).await.map_err(io_error) })
    }
}

/// Policy for publishing a complete download.
#[derive(Clone, Copy, Debug, Default)]
pub enum FileMode {
    /// Fail if any file or symlink exists at the destination.
    #[default]
    CreateNew,
    /// Atomically replace the destination directory entry.
    Replace,
}

struct Output {
    writer: Writer<File>,
    temp: TempPath,
    dest: PathBuf,
}

impl Output {
    fn open(path: &Path) -> io::Result<Self> {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let (file, temp) = NamedTempFile::new_in(dir)?.into_parts();
        Ok(Self {
            writer: Writer(File::from_std(file)),
            temp,
            dest: path.to_owned(),
        })
    }

    async fn finish(mut self, mode: FileMode) -> io::Result<()> {
        self.writer.0.flush().await?;
        self.writer.0.sync_all().await?;
        drop(self.writer);
        match mode {
            FileMode::CreateNew => self.temp.persist_noclobber(self.dest)?,
            FileMode::Replace => self.temp.persist(self.dest)?,
        }
        Ok(())
    }
}

/// Stream a [`ReadStream`] to a private temporary file beside the destination,
/// then publish it only after verification, flush and file sync succeed.
/// On cancellation or failure the unfinished file is discarded.
pub async fn save_file(
    stream: ReadStream,
    destination: impl AsRef<Path>,
    mode: FileMode,
) -> Result<u64, Error> {
    let mut output = Output::open(destination.as_ref()).map_err(io_error)?;
    let count = stream.read_to(&mut output.writer).await?;
    output.finish(mode).await.map_err(io_error)?;
    Ok(count)
}

/// Atomically publish just the plain text body of a collaborative document.
/// Keep its fields, list, formatting and revision data inside the replica.
pub async fn save_document(
    document: &fsync_client::document::Content,
    destination: impl AsRef<Path>,
    mode: FileMode,
) -> Result<u64, Error> {
    let text = document.text();
    let bytes = text.as_bytes();
    let mut output = Output::open(destination.as_ref()).map_err(io_error)?;
    output.writer.write(bytes).await?;
    output.finish(mode).await.map_err(io_error)?;
    Ok(bytes.len() as u64)
}

/// Download to distinct, application-chosen paths. Small files share a
/// bounded window. A large or unknown-size stream uses the full window
/// alone. Always publish one complete file at a time. If any file fails,
/// already published files remain and unfinished temporary files are removed.
pub async fn save_files(
    files: impl IntoIterator<Item = (Node, PathBuf)>,
    mode: FileMode,
) -> Result<u64, Error> {
    let files: Vec<_> = files.into_iter().collect();
    let mut seen = HashSet::new();
    if files.iter().any(|(_, path)| !seen.insert(path)) {
        return Err(Error::InvalidArgument(
            "duplicate download destination".into(),
        ));
    }
    let mut small = FuturesUnordered::new();
    let mut total = 0;
    for (node, path) in files {
        let (info, stream) = node.read_snapshot().await?;
        if info.size.is_some_and(|n| n <= 256 * 1024) {
            small.push(save_file(stream, path, mode));
            if small.len() >= 8 {
                total += small.try_next().await?.expect("nonempty window");
            }
        } else {
            while let Some(n) = small.try_next().await? {
                total += n;
            }
            total += save_file(stream, path, mode).await?;
        }
    }
    while let Some(n) = small.try_next().await? {
        total += n;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_capacity_errors_are_preserved_for_file_transfers() {
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            assert_eq!(io_error(kind.into()), HostError::StorageFull);
        }
        assert!(matches!(
            io_error(io::ErrorKind::NotFound.into()),
            HostError::Other(_)
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_full_output_reports_storage_full_instead_of_a_network_error() {
        let file = tokio::fs::File::options()
            .write(true)
            .open("/dev/full")
            .await
            .unwrap();
        let mut sink = Writer(file);
        // Tokio may defer the write error until a later write or flush.
        let result = match sink.write(b"data").await {
            Ok(()) => sink.0.flush().await.map_err(io_error),
            Err(e) => Err(e),
        };
        assert_eq!(result, Err(HostError::StorageFull));
    }

    #[tokio::test]
    async fn source_observes_size_and_rejects_change_before_eof() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("input");
        std::fs::write(&path, b"read this").unwrap();
        let PutSource::Reader(mut reader) = file_source(&path).await.unwrap() else {
            panic!("buffered")
        };
        assert_eq!(reader.size_hint(), Some(9));
        let mut bytes = [0; 10];
        assert_eq!(reader.read(&mut bytes).await.unwrap(), 9);
        assert_eq!(reader.size_hint(), Some(0));
        std::fs::write(&path, b"short").unwrap();
        assert!(reader.read(&mut bytes).await.is_err());
    }

    #[tokio::test]
    async fn abandoning_a_download_or_losing_a_create_race_preserves_the_original() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("output");
        let mut lost = Output::open(&path).unwrap();
        lost.writer.write(b"partial").await.unwrap();
        assert!(!path.exists());
        std::fs::write(&path, b"original").unwrap();
        assert!(lost.finish(FileMode::CreateNew).await.is_err());
        let mut cancelled = Output::open(&path).unwrap();
        cancelled.writer.write(b"drop this").await.unwrap();
        drop(cancelled);
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        let mut complete = Output::open(&path).unwrap();
        complete.writer.write(b"one").await.unwrap();
        complete.writer.write(b"two").await.unwrap();
        complete.finish(FileMode::Replace).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"onetwo");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_write_ignores_planted_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let victim = d.path().join("victim");
        let path = d.path().join("out.bin");
        std::fs::write(&victim, b"precious").unwrap();
        std::os::unix::fs::symlink(&victim, d.path().join(".out.bin.fsync-tmp")).unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        let mut output = Output::open(&path).unwrap();
        output.writer.write(b"data").await.unwrap();
        output.finish(FileMode::Replace).await.unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert_eq!(std::fs::read(&path).unwrap(), b"data");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
