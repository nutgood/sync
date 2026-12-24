//! Local-files blob store (server.md S-6.2).
//!
//! Object `k` lives at `<root>/<hex[0..2]>/<hex[2..4]>/<hex>`. Writes go to
//! `<root>/.tmp/<B64 of 16 random bytes>`, are fsynced, then renamed into place and the
//! parent directory is fsynced, so a crash never leaves a partial object at a final path.
//! The fan-out directories `<root>/xx` and `<root>/xx/yy` are made durable too: before the
//! first object is installed under one of them (per process), its entry in the parent
//! directory is fsynced, so a power loss after `put` returned cannot drop the object by
//! losing a freshly created ancestor directory.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::{BlobError, BlobKey, BlobStore, BoxFut};

/// Name of the temp directory under the root.
pub const TMP_DIR: &str = ".tmp";

/// Blob store on the local filesystem (S-6.2).
#[derive(Debug, Clone)]
pub struct FsBlobStore {
    root: PathBuf,
    durable: Arc<DurableDirs>,
}

/// Fan-out directories known (in this process) to exist with their directory entry
/// fsynced in the parent: bit `b` of `level1` is `<root>/{b:02x}`, bit `(a << 8) | b` of
/// `level2` is `<root>/{a:02x}/{b:02x}`.
struct DurableDirs {
    level1: [AtomicU64; 4],
    level2: Box<[AtomicU64]>,
}

impl std::fmt::Debug for DurableDirs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableDirs").finish_non_exhaustive()
    }
}

impl DurableDirs {
    fn new() -> Self {
        DurableDirs {
            level1: std::array::from_fn(|_| AtomicU64::new(0)),
            level2: (0..1024).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    fn bit(words: &[AtomicU64], i: usize) -> (&AtomicU64, u64) {
        (&words[i / 64], 1u64 << (i % 64))
    }

    fn is_set(words: &[AtomicU64], i: usize) -> bool {
        let (w, m) = Self::bit(words, i);
        w.load(Ordering::Acquire) & m != 0
    }

    fn set(words: &[AtomicU64], i: usize) {
        let (w, m) = Self::bit(words, i);
        w.fetch_or(m, Ordering::Release);
    }
}

/// Creates `dir` if needed and fsyncs `parent` so the entry for `dir` is durable.
async fn create_durable(parent: &Path, dir: &Path) -> std::io::Result<()> {
    match tokio::fs::create_dir(dir).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    // Also when it already existed: another task may have created it without having
    // synced the parent yet.
    sync_dir(parent).await
}

fn not_found_as(e: std::io::Error) -> BlobError {
    if e.kind() == std::io::ErrorKind::NotFound {
        BlobError::NotFound
    } else {
        BlobError::Io(e)
    }
}

#[cfg(test)]
tokio::task_local! {
    static FAIL_SYNC: PathBuf;
}

async fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_SYNC.try_with(|p| dir == p).unwrap_or(false) {
        return Err(std::io::Error::other("directory flush failed"));
    }
    #[cfg(unix)]
    {
        tokio::fs::File::open(dir).await?.sync_all().await
    }
    #[cfg(not(unix))]
    {
        // Directories cannot be opened for syncing on this platform; rename is still
        // atomic.
        let _ = dir;
        Ok(())
    }
}

impl FsBlobStore {
    /// Opens the store at `root` (conventionally `<data_dir>/blobs`), creating it and
    /// emptying `<root>/.tmp` (S-6.2 "On startup, delete everything in `<root>/.tmp`").
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self, BlobError> {
        let root = root.into();
        tokio::fs::create_dir_all(&root).await?;
        // Persist the entry for the blob tree itself before publishing
        // anything below it. A previous startup could have stopped here.
        if let Some(parent) = root.parent() {
            sync_dir(if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            })
            .await?;
        }
        let tmp = root.join(TMP_DIR);
        match tokio::fs::remove_dir_all(&tmp).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        tokio::fs::create_dir_all(&tmp).await?;
        Ok(FsBlobStore {
            root,
            durable: Arc::new(DurableDirs::new()),
        })
    }

    /// Makes `<root>/xx` and `<root>/xx/yy` of `key` exist durably (see module docs).
    async fn ensure_fanout(&self, key: &BlobKey) -> std::io::Result<()> {
        let (a, b) = (usize::from(key.0[0]), usize::from(key.0[1]));
        let h = key.to_hex();
        let l1 = self.root.join(&h[0..2]);
        if !DurableDirs::is_set(&self.durable.level1, a) {
            create_durable(&self.root, &l1).await?;
            DurableDirs::set(&self.durable.level1, a);
        }
        let i2 = (a << 8) | b;
        if !DurableDirs::is_set(&self.durable.level2, i2) {
            create_durable(&l1, &l1.join(&h[2..4])).await?;
            DurableDirs::set(&self.durable.level2, i2);
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Final path of a key.
    pub fn path_of(&self, key: &BlobKey) -> PathBuf {
        let h = key.to_hex();
        self.root.join(&h[0..2]).join(&h[2..4]).join(&h)
    }

    async fn existing_len(path: &Path) -> Result<Option<u64>, BlobError> {
        match tokio::fs::metadata(path).await {
            Ok(m) => Ok(Some(m.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn length_mismatch(key: &BlobKey, have: u64, want: u64) -> BlobError {
        tracing::error!(
            key = %key.to_hex(),
            existing = have,
            new = want,
            "blob exists with a different length (corruption)"
        );
        BlobError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "blob {} exists with length {have}, put has length {want}",
                key.to_hex()
            ),
        ))
    }

    async fn put_impl(
        &self,
        key: BlobKey,
        data: Bytes,
        ready: impl Future<Output = Result<(), BlobError>>,
    ) -> Result<(), BlobError> {
        let final_path = self.path_of(&key);
        let want = data.len() as u64;
        // The contents are synced before rename. Seeing the final name
        // cannot prove that the process which renamed it synced the entry.
        match Self::existing_len(&final_path).await? {
            Some(have) if have == want => {
                ready.await?;
                self.ensure_fanout(&key).await?;
                sync_dir(final_path.parent().expect("blob has a fan-out directory")).await?;
                return Ok(());
            }
            Some(have) => return Err(Self::length_mismatch(&key, have, want)),
            None => {}
        }

        let rnd = crate::ids::random_bytes::<16>()
            .map_err(|e| BlobError::Io(std::io::Error::other(e.to_string())))?;
        let tmp_path = self.root.join(TMP_DIR).join(crate::ids::b64_encode(&rnd));
        let write_tmp = async {
            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .await?;
            f.write_all(&data).await?;
            f.flush().await?;
            f.sync_all().await?;
            // Before the cleanup row commits, bytes can exist only in
            // .tmp. Startup removes that directory unconditionally.
            ready.await
        };
        // A new fan-out directory and the temporary file can flush at
        // the same time. Join both on failure too, so no write can race
        // cleanup. A failed upload may leave empty fan-out directories.
        let (written, dirs) = tokio::join!(write_tmp, self.ensure_fanout(&key));
        if let Err(e) = written.and(dirs.map_err(BlobError::from)) {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(e);
        }

        let result = self.install(&key, &tmp_path, &final_path, want).await;
        if !matches!(result, Ok(true)) {
            let _ = tokio::fs::remove_file(&tmp_path).await;
        }
        result.map(|_| ())
    }

    /// Moves a synced temp file into the prepared, durable directory.
    /// `Ok(false)` leaves the duplicate temp file for the caller to remove.
    async fn install(
        &self,
        key: &BlobKey,
        tmp_path: &Path,
        final_path: &Path,
        want: u64,
    ) -> Result<bool, BlobError> {
        let parent = final_path
            .parent()
            .ok_or_else(|| std::io::Error::other("blob path has no parent"))?;
        // A concurrent put of the same key may have finished meanwhile.
        let installed = match Self::existing_len(final_path).await? {
            Some(have) if have == want => false,
            Some(have) => return Err(Self::length_mismatch(key, have, want)),
            None => {
                tokio::fs::rename(tmp_path, final_path).await?;
                true
            }
        };
        sync_dir(parent).await?;
        Ok(installed)
    }

    async fn get_range_impl(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, BlobError> {
        let path = self.path_of(&key);
        let mut f = tokio::fs::File::open(&path).await.map_err(not_found_as)?;
        let size = f.metadata().await?.len();
        let end = offset.checked_add(len).ok_or(BlobError::Range)?;
        if end > size {
            return Err(BlobError::Range);
        }
        let n = usize::try_from(len).map_err(|_| BlobError::Range)?;
        let mut buf = vec![0u8; n];
        if n > 0 {
            f.seek(SeekFrom::Start(offset)).await?;
            f.read_exact(&mut buf).await?;
        }
        Ok(Bytes::from(buf))
    }

    async fn delete_impl(&self, key: BlobKey) -> Result<(), BlobError> {
        let path = self.path_of(&key);
        let missing = match tokio::fs::remove_file(&path).await {
            Ok(()) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => return Err(e.into()),
        };
        // The queue entry is removed once we return. A previous attempt
        // may have unlinked the file without flushing the directory.
        let parent = path.parent().expect("blob has a fan-out directory");
        match sync_dir(parent).await {
            Ok(()) => Ok(()),
            Err(e) if missing && e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

impl BlobStore for FsBlobStore {
    fn put(&self, key: BlobKey, data: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(self.put_impl(key, data, std::future::ready(Ok(()))))
    }

    fn put_after<'a>(
        &'a self,
        key: BlobKey,
        data: Bytes,
        ready: BoxFut<'a, Result<(), BlobError>>,
    ) -> BoxFut<'a, Result<(), BlobError>> {
        Box::pin(self.put_impl(key, data, ready))
    }

    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>> {
        Box::pin(self.get_range_impl(key, offset, len))
    }

    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        Box::pin(Self::existing_len_owned(self.path_of(&key)))
    }

    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(self.delete_impl(key))
    }
}

impl FsBlobStore {
    async fn existing_len_owned(path: PathBuf) -> Result<Option<u64>, BlobError> {
        Self::existing_len(&path).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn key(b: u8) -> BlobKey {
        let mut k = [b; 32];
        k[1] = 0xab;
        BlobKey(k)
    }

    async fn store() -> (tempfile::TempDir, FsBlobStore) {
        let d = tempfile::tempdir().unwrap();
        let s = FsBlobStore::open(d.path().join("blobs")).await.unwrap();
        (d, s)
    }

    /// server.md S-6.2: path layout `<root>/<hex[0..2]>/<hex[2..4]>/<hex>`.
    #[tokio::test]
    async fn path_layout() {
        let (_d, s) = store().await;
        let k = key(0x0f);
        let p = s.path_of(&k);
        let h = k.to_hex();
        assert_eq!(p, s.root().join("0f").join("ab").join(&h));
        s.put(k, Bytes::from_static(b"hello")).await.unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"hello");
    }

    /// spec 3.1 / server.md S-6.1: put, ranged get, len and delete of immutable objects.
    #[tokio::test]
    async fn put_get_range_len_delete() {
        let (_d, s) = store().await;
        let k = key(1);
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(s.len(k).await.unwrap(), None);
        s.put(k, Bytes::from(data.clone())).await.unwrap();
        assert_eq!(s.len(k).await.unwrap(), Some(200_000));
        assert_eq!(&s.get_range(k, 0, 200_000).await.unwrap()[..], &data[..]);
        assert_eq!(
            &s.get_range(k, 65_552, 1000).await.unwrap()[..],
            &data[65_552..66_552]
        );
        assert_eq!(s.get_range(k, 200_000, 0).await.unwrap().len(), 0);
        assert_eq!(
            &s.get_range(k, 199_999, 1).await.unwrap()[..],
            &data[199_999..]
        );
        s.delete(k).await.unwrap();
        assert_eq!(s.len(k).await.unwrap(), None);
        assert!(matches!(
            s.get_range(k, 0, 1).await,
            Err(BlobError::NotFound)
        ));
    }

    /// server.md S-6.1: a range beyond the object is `Range`, including overflow.
    #[tokio::test]
    async fn out_of_range_reads() {
        let (_d, s) = store().await;
        let k = key(2);
        s.put(k, Bytes::from_static(b"0123456789")).await.unwrap();
        assert!(matches!(s.get_range(k, 0, 11).await, Err(BlobError::Range)));
        assert!(matches!(s.get_range(k, 10, 1).await, Err(BlobError::Range)));
        assert!(matches!(s.get_range(k, 11, 0).await, Err(BlobError::Range)));
        assert!(matches!(
            s.get_range(k, u64::MAX, 2).await,
            Err(BlobError::Range)
        ));
        assert!(matches!(
            s.get_range(k, 1, u64::MAX).await,
            Err(BlobError::Range)
        ));
        assert!(matches!(
            s.get_range(key(3), 0, 0).await,
            Err(BlobError::NotFound)
        ));
    }

    /// server.md S-6.1: put is idempotent for the same length; delete of a missing key
    /// is Ok.
    #[tokio::test]
    async fn idempotent_put_and_delete() {
        let (_d, s) = store().await;
        let k = key(4);
        s.put(k, Bytes::from_static(b"abc")).await.unwrap();
        s.put(k, Bytes::from_static(b"abc")).await.unwrap();
        s.delete(k).await.unwrap();
        s.delete(k).await.unwrap();
        s.delete(key(5)).await.unwrap();
        // Empty object.
        s.put(key(6), Bytes::new()).await.unwrap();
        assert_eq!(s.len(key(6)).await.unwrap(), Some(0));
        assert_eq!(s.get_range(key(6), 0, 0).await.unwrap().len(), 0);
    }

    /// server.md S-6.2: an existing object with a different length is `Io` (corruption)
    /// and is left untouched.
    #[tokio::test]
    async fn different_length_is_corruption() {
        let (_d, s) = store().await;
        let k = key(7);
        s.put(k, Bytes::from_static(b"abc")).await.unwrap();
        let e = s.put(k, Bytes::from_static(b"abcd")).await.unwrap_err();
        assert!(matches!(e, BlobError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidData));
        assert_eq!(&s.get_range(k, 0, 3).await.unwrap()[..], b"abc");
        assert_eq!(
            std::fs::read_dir(s.root().join(TMP_DIR)).unwrap().count(),
            0,
            "no temp file left behind"
        );
    }

    /// server.md S-6.2: writes go through `.tmp` + rename; leftovers in `.tmp` (a crash
    /// mid-write) are deleted on open and never visible as objects.
    #[tokio::test]
    async fn temp_dir_cleaned_on_open() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("blobs");
        let s = FsBlobStore::open(&root).await.unwrap();
        s.put(key(8), Bytes::from_static(b"kept")).await.unwrap();
        std::fs::write(root.join(TMP_DIR).join("partial"), b"torn").unwrap();
        std::fs::create_dir(root.join(TMP_DIR).join("subdir")).unwrap();
        drop(s);
        let s = FsBlobStore::open(&root).await.unwrap();
        assert_eq!(std::fs::read_dir(root.join(TMP_DIR)).unwrap().count(), 0);
        assert_eq!(&s.get_range(key(8), 0, 4).await.unwrap()[..], b"kept");
    }

    /// Concurrent puts of the same key all succeed and leave one complete object.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_puts_same_key() {
        let (_d, s) = store().await;
        let s = Arc::new(s);
        let data = Bytes::from(vec![0x5a; 300_000]);
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let s = Arc::clone(&s);
            let data = data.clone();
            tasks.push(tokio::spawn(async move { s.put(key(9), data).await }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        assert_eq!(s.len(key(9)).await.unwrap(), Some(300_000));
        assert_eq!(s.get_range(key(9), 0, 300_000).await.unwrap(), data);
        assert_eq!(
            std::fs::read_dir(s.root().join(TMP_DIR)).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn store_is_object_safe() {
        let (_d, s) = store().await;
        let b: Arc<dyn BlobStore> = Arc::new(s);
        b.put(key(10), Bytes::from_static(b"x")).await.unwrap();
        assert_eq!(b.len(key(10)).await.unwrap(), Some(1));
    }

    #[tokio::test]
    async fn failed_cleanup_record_never_installs_the_temporary_file() {
        let (_d, s) = store().await;
        let k = key(4);
        let tmp = s.root().join(TMP_DIR);
        let ready = Box::pin(async {
            let path = std::fs::read_dir(&tmp)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(std::fs::read(path).unwrap(), b"private");
            assert_eq!(s.len(k).await.unwrap(), None);
            Err(BlobError::Unavailable("test cleanup record"))
        });
        assert!(matches!(
            s.put_after(k, Bytes::from_static(b"private"), ready).await,
            Err(BlobError::Unavailable("test cleanup record"))
        ));
        assert_eq!(s.len(k).await.unwrap(), None);
        assert_eq!(std::fs::read_dir(tmp).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn failed_parent_sync_leaves_no_installed_or_temporary_bytes() {
        for depth in 0..2 {
            let (_d, s) = store().await;
            let k = key(0x42);
            let failing = if depth == 0 {
                s.root().to_owned()
            } else {
                s.root().join("42")
            };
            let data = Bytes::from_static(b"retry");
            FAIL_SYNC
                .scope(failing, async {
                    assert!(s.put(k, data.clone()).await.is_err());
                    assert_eq!(s.len(k).await.unwrap(), None);
                    assert_eq!(
                        std::fs::read_dir(s.root().join(TMP_DIR)).unwrap().count(),
                        0
                    );
                    assert!(!DurableDirs::is_set(&s.durable.level2, 0x42ab));
                    // The failed flush cannot mark the directory durable.
                    assert!(s.put(k, data.clone()).await.is_err());
                })
                .await;
            s.put(k, data.clone()).await.unwrap();
            assert_eq!(std::fs::read(s.path_of(&k)).unwrap(), data);
        }
    }

    #[tokio::test]
    async fn retry_after_unlink_must_confirm_the_directory_entry() {
        let (_d, s) = store().await;
        let k = key(0x42);
        s.put(k, Bytes::from_static(b"stored")).await.unwrap();
        let path = s.path_of(&k);
        let parent = path.parent().unwrap().to_owned();
        FAIL_SYNC
            .scope(parent, async {
                assert!(s.delete(k).await.is_err());
                assert!(!path.exists());
                assert!(s.delete(k).await.is_err());
            })
            .await;
        s.delete(k).await.unwrap();
        s.delete(key(0x43)).await.unwrap();
    }

    #[tokio::test]
    async fn retry_after_rename_must_confirm_the_directory_entry() {
        let (_d, s) = store().await;
        let k = key(0x42);
        let path = s.path_of(&k);
        let bytes = Bytes::from_static(b"stored");
        let parent = path.parent().unwrap().to_owned();
        FAIL_SYNC
            .scope(parent, async {
                // The first failure is after rename. Both ways of discovering
                // this file on a retry must also report the directory error.
                assert!(s.put(k, bytes.clone()).await.is_err());
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                assert!(s.put(k, bytes.clone()).await.is_err());
                let tmp = s.root.join(TMP_DIR).join("racing");
                assert!(
                    s.install(&k, &tmp, &path, bytes.len() as u64)
                        .await
                        .is_err()
                );
            })
            .await;
        let reopened = FsBlobStore::open(s.root.clone()).await.unwrap();
        reopened.put(k, bytes).await.unwrap();
        assert!(DurableDirs::is_set(&reopened.durable.level2, 0x42ab));
    }

    /// The fan-out directories created by a put are made durable (their
    /// parent is fsynced) before the object is installed, once per directory and process;
    /// directories created by someone else (another store instance) are synced too.
    #[tokio::test]
    async fn fanout_directories_made_durable() {
        let (_d, s) = store().await;
        let other = FsBlobStore::open(s.root().to_path_buf()).await.unwrap();
        let k = key(0x42);
        assert!(!DurableDirs::is_set(&s.durable.level1, 0x42));
        // `other` creates <root>/42/ab; `s` has not seen it yet.
        other.put(k, Bytes::from_static(b"a")).await.unwrap();
        assert!(DurableDirs::is_set(&other.durable.level1, 0x42));
        assert!(DurableDirs::is_set(&other.durable.level2, 0x42ab));
        assert!(!DurableDirs::is_set(&s.durable.level2, 0x42ab));
        let mut k2 = k;
        k2.0[5] ^= 1;
        s.put(k2, Bytes::from_static(b"bb")).await.unwrap();
        assert!(DurableDirs::is_set(&s.durable.level1, 0x42));
        assert!(DurableDirs::is_set(&s.durable.level2, 0x42ab));
        assert!(!DurableDirs::is_set(&s.durable.level2, 0x42ac));
        assert!(!DurableDirs::is_set(&s.durable.level1, 0x43));
        assert_eq!(s.get_range(k, 0, 1).await.unwrap(), &b"a"[..]);
        assert_eq!(s.get_range(k2, 0, 2).await.unwrap(), &b"bb"[..]);
    }
}
