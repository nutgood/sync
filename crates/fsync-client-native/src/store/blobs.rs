//! Durable blob groups (C-2.4). The file data must reach disk before rename,
//! then both levels of directory entries must reach disk before any row can
//! refer to a blob. Failed groups may leave immutable unreferenced files.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use fsync_client::{BlobKind, BlobWrite, StoreError};
use futures_util::{StreamExt, TryStreamExt, stream};
use tempfile::{NamedTempFile, TempPath};

use super::{BLOBS_DIR, BLOBS_TMP, FileStore, create_dir_private, io_err, kind_dir, sync_dir};

const PARALLEL: usize = 8;

fn stage(dir: &Path, bytes: &[u8]) -> io::Result<TempPath> {
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_data()?;
    Ok(tmp.into_temp_path())
}

impl FileStore {
    // Tokio cannot stop a blocking write in progress. Keep the process
    // lock alive until it returns. Only the caller can rename a staged file.
    async fn disk<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let lock = self._lock.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            work()
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn store_group(
        &self,
        kind: BlobKind,
        group: &[BlobWrite<'_>],
    ) -> Result<(), StoreError> {
        let kdir = self.dir.join(BLOBS_DIR).join(kind_dir(kind));
        let tmpdir = self.dir.join(BLOBS_DIR).join(BLOBS_TMP);
        let mut prefixes = BTreeMap::<u8, PathBuf>::new();
        let mut missing = Vec::new();
        let mut need_kind = false;
        let dirs = || {
            self.blobs
                .lock()
                .map_err(|_| StoreError::Io("blob lock poisoned by a panic".into()))
        };
        {
            let known = dirs()?;
            let mut seen = HashSet::new();
            for blob in group {
                if !seen.insert(blob.id) {
                    continue;
                }
                let (parent, path) = self.blob_path(kind, blob.id);
                let prefix = blob.id[0];
                let durable = known.is_durable(kind, prefix);
                match fs::symlink_metadata(&path) {
                    Ok(_) if durable => continue,
                    Ok(_) => {} // Could be left by an interrupted flush.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        create_dir_private(&parent).map_err(|e| io_err("create", &parent, e))?;
                        missing.push((path, blob.bytes));
                    }
                    Err(e) => return Err(io_err("stat", &path, e)),
                }
                need_kind |= !durable;
                prefixes.insert(prefix, parent);
            }
        }
        let threaded = tokio::runtime::Handle::try_current().is_ok();
        let new_files = !missing.is_empty();
        let files: Vec<_> = stream::iter(missing)
            .map(|(path, bytes)| {
                let dir = &tmpdir;
                async move {
                    let result = if threaded {
                        let dir = dir.clone();
                        let owned = bytes.to_vec();
                        self.disk(move || stage(&dir, &owned)).await
                    } else {
                        stage(dir, bytes)
                    };
                    Ok::<_, StoreError>((result.map_err(|e| io_err("stage", &path, e))?, path))
                }
            })
            .buffer_unordered(PARALLEL)
            .try_collect()
            .await?;

        // Clear first. On cancellation, a failed rename, or a directory
        // flush failure, even a retry that finds every file must flush again.
        {
            let mut state = dirs()?;
            for &prefix in prefixes.keys() {
                state.set_durable(kind, prefix, false);
            }
        }
        for (tmp, path) in files {
            tmp.persist(&path)
                .map_err(|e| io_err("publish", &path, e.error))?;
        }
        let mut sync: Vec<_> = prefixes.values().cloned().collect();
        if need_kind {
            if new_files {
                sync.insert(0, kdir);
            } else {
                sync.push(kdir);
            }
        }
        #[cfg(test)]
        for dir in &sync {
            dirs()?
                .before_sync(dir)
                .map_err(|e| io_err("sync", dir, e))?;
        }
        stream::iter(sync)
            .map(|dir| async move {
                let result = if threaded {
                    let path = dir.clone();
                    self.disk(move || sync_dir(&path)).await
                } else {
                    sync_dir(&dir)
                };
                result.map_err(|e| io_err("sync", &dir, e))
            })
            .buffer_unordered(PARALLEL)
            .try_for_each(|_| std::future::ready(Ok(())))
            .await?;
        let mut state = dirs()?;
        for &prefix in prefixes.keys() {
            state.set_durable(kind, prefix, true);
        }
        Ok(())
    }
}
