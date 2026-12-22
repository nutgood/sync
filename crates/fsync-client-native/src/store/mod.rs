//! `FileStore`: the file-backed durable [`LocalStore`] (client.md C-19.3).
//!
//! ```text
//! LOCK                      exclusive File::try_lock for the store's lifetime
//! kv.log                    KV log (see [`kvlog`])
//! kv.log.tmp                compaction output (deleted at open if present)
//! blobs/c/<hh>/<hex id>     BlobKind::Cache
//! blobs/p/<hh>/<hex id>     BlobKind::Pending
//! blobs/t/<hh>/<hex id>     BlobKind::Page
//! blobs/o/<hh>/<hex id>     BlobKind::Pinned
//! blobs/tmp/<random hex>    blob writes in progress (deleted at open)
//! ```
//!
//! The whole KV content is replayed into memory at open; every commit appends one record
//! and returns after `sync_data`. A commit that overwrites or deletes a `secrets` value
//! (C-5.1 table 2) also compacts the log before it returns, so the old secret is erased
//! from the file (client.md "Implementation note client-native-2"). Blobs are written to
//! `blobs/tmp`, synced and renamed into place; the prefix and kind directories are fsynced
//! until known durable (client.md "Implementation note client-native-3"). I/O is
//! synchronous inside the async methods (C-19.3: single small writes on a current-thread
//! runtime).

pub(crate) mod fsutil;
pub mod kvlog;

use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use fsync_client::store::table::SECRETS;
use fsync_client::{BlobKind, LocalStore, StoreError, TableId, WriteBatch, WriteOp};
use zeroize::Zeroize;

use self::fsutil::{
    create_dir_all_private, create_dir_private, private_options, remove_file_if_exists, sync_dir,
};

/// Name of the lock file.
pub const LOCK_FILE: &str = "LOCK";
/// Name of the KV log.
pub const KV_LOG: &str = "kv.log";
/// Name of the compaction output.
pub const KV_LOG_TMP: &str = "kv.log.tmp";
/// Name of the blob directory.
pub const BLOBS_DIR: &str = "blobs";
/// Name of the blob staging directory (under [`BLOBS_DIR`]).
pub const BLOBS_TMP: &str = "tmp";

/// Compaction runs when the log is larger than this (C-19.3: 64 MiB)...
pub const COMPACT_MIN_BYTES: u64 = 64 << 20;
/// ...and larger than this many times the live data (C-19.3: 2×).
pub const COMPACT_RATIO: u64 = 2;
/// Payload limit of one compaction record (C-19.3: 4 MiB).
pub const COMPACT_RECORD_BYTES: usize = 4 << 20;

/// Per-pair overhead counted in `live_bytes` (CBOR heads of the entry; an estimate of the
/// compacted size, only used for the compaction trigger).
const ENTRY_OVERHEAD: u64 = 16;

/// Tunables of a [`FileStore`]. The defaults are client.md C-19.3's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStoreOptions {
    /// Compaction runs only when the log exceeds this many bytes.
    pub compact_min_bytes: u64,
    /// Payload limit of one record written by compaction.
    pub compact_record_bytes: usize,
}

impl Default for FileStoreOptions {
    fn default() -> Self {
        FileStoreOptions {
            compact_min_bytes: COMPACT_MIN_BYTES,
            compact_record_bytes: COMPACT_RECORD_BYTES,
        }
    }
}

/// Sizes of a [`FileStore`], for diagnostics and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStoreStats {
    /// Current `kv.log` length in bytes.
    pub log_bytes: u64,
    /// Estimated size of the live KV pairs.
    pub live_bytes: u64,
    /// Number of live KV pairs.
    pub rows: usize,
    /// Number of compactions since open (including secret wipes).
    pub compactions: u64,
    /// Bytes cut off the end of `kv.log` at open (a torn final write).
    pub truncated_at_open: u64,
}

type Key = (u8, Vec<u8>);
/// A borrowed `(table, key, value)` change, as `kvlog::encode_payload` takes it.
type EntryRef<'a> = (u8, &'a [u8], Option<&'a [u8]>);
/// What `open_log` returns.
struct Opened {
    log: File,
    kv: BTreeMap<Key, Vec<u8>>,
    /// Valid length of the log.
    len: u64,
    /// Bytes cut off a torn tail.
    truncated: u64,
    /// The log still holds a `secrets` value that was later overwritten or deleted.
    stale_secret: bool,
}

struct State {
    kv: BTreeMap<Key, Vec<u8>>,
    log: File,
    log_len: u64,
    live_bytes: u64,
    /// Set when the log file may hold bytes that are not a valid record sequence (a failed
    /// append that could not be rolled back) or the handle is unusable. Every later commit
    /// fails until the store is reopened, whose replay repairs the tail.
    poisoned: Option<String>,
    /// Set when a compaction renamed `kv.log.tmp` onto `kv.log` but the directory fsync
    /// failed: the name may still revert to the old inode after a power loss, so no commit
    /// may land in the new inode until a directory fsync succeeds.
    dir_dirty: bool,
    compactions: u64,
    truncated_at_open: u64,
    #[cfg(test)]
    fault: Option<Fault>,
}

/// Injected failures for crash-safety tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The append writes half of the record, then fails.
    PartialWrite,
    /// The append writes the record, then `sync_data` fails.
    SyncFail,
    /// As `PartialWrite`, and the rollback (`set_len`) fails as well.
    PartialWriteNoRollback,
    /// Compaction fails before the rename.
    CompactBeforeRename,
    /// The compaction's rename fails.
    CompactRenameFail,
    /// The directory fsync after the compaction's rename fails.
    CompactDirSyncFail,
    /// The directory fsync fails (persistent, for `dir_dirty` tests).
    DirSyncAlwaysFails,
}

/// Prefix directories `blobs/<kind>/<hh>` known (in this process) to be durable: their
/// entry in `blobs/<kind>` was fsynced after they were created, and every blob renamed
/// into them by this process was followed by a successful fsync of the prefix directory.
/// Bit `b` of `durable[k]` is prefix `{b:02x}` of kind `k` (`ALL_KINDS` order). A bit is
/// set only after both fsyncs succeeded and cleared when a put into the prefix fails after
/// touching it, so a failed fsync is retried by the next put (Implementation note
/// client-native-3).
#[derive(Default)]
struct BlobDirs {
    durable: [[u64; 4]; ALL_KINDS.len()],
    /// Directories fsynced by blob puts, in order (tests).
    #[cfg(test)]
    synced: Vec<PathBuf>,
    /// Fail the next fsync of this directory (tests).
    #[cfg(test)]
    fail_sync: Option<PathBuf>,
}

impl BlobDirs {
    fn slot(kind: BlobKind, prefix: u8) -> (usize, usize, u64) {
        let k = match kind {
            BlobKind::Cache => 0,
            BlobKind::Pending => 1,
            BlobKind::Page => 2,
            BlobKind::Pinned => 3,
        };
        (k, usize::from(prefix / 64), 1u64 << (prefix % 64))
    }

    fn is_durable(&self, kind: BlobKind, prefix: u8) -> bool {
        let (k, w, m) = Self::slot(kind, prefix);
        self.durable[k][w] & m != 0
    }

    fn set_durable(&mut self, kind: BlobKind, prefix: u8, on: bool) {
        let (k, w, m) = Self::slot(kind, prefix);
        if on {
            self.durable[k][w] |= m;
        } else {
            self.durable[k][w] &= !m;
        }
    }

    fn sync(&mut self, dir: &Path) -> io::Result<()> {
        #[cfg(test)]
        {
            if self.fail_sync.as_deref() == Some(dir) {
                self.fail_sync = None;
                return Err(io::Error::other("injected directory fsync failure"));
            }
            self.synced.push(dir.to_path_buf());
        }
        sync_dir(dir)
    }
}

/// The file-backed durable store (client.md C-19.3). `Send + Sync`; methods may be
/// called from any thread, but the store is normally used from one client thread.
pub struct FileStore {
    dir: PathBuf,
    opts: FileStoreOptions,
    state: Mutex<State>,
    /// Blob-directory durability (held for the whole of a `blob_put`).
    blobs: Mutex<BlobDirs>,
    /// Held for the store's lifetime; the OS releases the lock when it is closed.
    _lock: File,
}

impl core::fmt::Debug for FileStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileStore")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn io_err(what: &str, path: &Path, e: io::Error) -> StoreError {
    StoreError::Io(format!("{what} {}: {e}", path.display()))
}

fn kind_dir(kind: BlobKind) -> &'static str {
    match kind {
        BlobKind::Cache => "c",
        BlobKind::Pending => "p",
        BlobKind::Page => "t",
        BlobKind::Pinned => "o",
    }
}

const ALL_KINDS: [BlobKind; 4] = [
    BlobKind::Cache,
    BlobKind::Pending,
    BlobKind::Page,
    BlobKind::Pinned,
];

fn entry_cost(key: &[u8], value: &[u8]) -> u64 {
    key.len() as u64 + value.len() as u64 + ENTRY_OVERHEAD
}

impl FileStore {
    /// Opens (creating if needed) the store in `dir` with the default options.
    pub fn open(dir: impl AsRef<Path>) -> Result<FileStore, StoreError> {
        Self::open_with(dir, FileStoreOptions::default())
    }

    /// Opens (creating if needed) the store in `dir`.
    ///
    /// Takes the exclusive lock (`StoreError::Locked` if another process, or another
    /// `FileStore` in this process, holds it), deletes leftovers of interrupted writes,
    /// replays `kv.log` and truncates a torn final record (C-19.3).
    pub fn open_with(
        dir: impl AsRef<Path>,
        opts: FileStoreOptions,
    ) -> Result<FileStore, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        create_dir_all_private(&dir).map_err(|e| io_err("create", &dir, e))?;

        // Lock first: nothing below may touch files another process is using.
        let lock_path = dir.join(LOCK_FILE);
        let lock = private_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| io_err("open", &lock_path, e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(StoreError::Locked),
            Err(TryLockError::Error(e)) => return Err(io_err("lock", &lock_path, e)),
        }

        // Leftovers of an interrupted compaction and of interrupted blob writes.
        let tmp_log = dir.join(KV_LOG_TMP);
        remove_file_if_exists(&tmp_log).map_err(|e| io_err("remove", &tmp_log, e))?;
        let blobs = dir.join(BLOBS_DIR);
        create_dir_all_private(&blobs).map_err(|e| io_err("create", &blobs, e))?;
        for k in ALL_KINDS {
            let p = blobs.join(kind_dir(k));
            create_dir_private(&p).map_err(|e| io_err("create", &p, e))?;
        }
        let blob_tmp = blobs.join(BLOBS_TMP);
        create_dir_private(&blob_tmp).map_err(|e| io_err("create", &blob_tmp, e))?;
        // The kind directories' entries in `blobs/` must be durable before any blob under
        // them is acknowledged. Synced at every open, not only when this open created one:
        // an earlier open may have created them and then failed this fsync
        // (Implementation note client-native-3).
        sync_dir(&blobs).map_err(|e| io_err("sync", &blobs, e))?;
        for ent in fs::read_dir(&blob_tmp).map_err(|e| io_err("list", &blob_tmp, e))? {
            let ent = ent.map_err(|e| io_err("list", &blob_tmp, e))?;
            let p = ent.path();
            let ft = ent.file_type().map_err(|e| io_err("stat", &p, e))?;
            if ft.is_dir() {
                fs::remove_dir_all(&p).map_err(|e| io_err("remove", &p, e))?;
            } else {
                remove_file_if_exists(&p).map_err(|e| io_err("remove", &p, e))?;
            }
        }
        sync_dir(&dir).map_err(|e| io_err("sync", &dir, e))?;

        let log_path = dir.join(KV_LOG);
        let Opened {
            log,
            kv,
            len: log_len,
            truncated,
            stale_secret,
        } = open_log(&dir, &log_path)?;
        let live_bytes = kv.iter().map(|((_, k), v)| entry_cost(k, v)).sum();
        let store = FileStore {
            dir,
            opts,
            state: Mutex::new(State {
                kv,
                log,
                log_len,
                live_bytes,
                poisoned: None,
                dir_dirty: false,
                compactions: 0,
                truncated_at_open: truncated,
                #[cfg(test)]
                fault: None,
            }),
            blobs: Mutex::new(BlobDirs::default()),
            _lock: lock,
        };
        {
            let mut st = store.lock()?;
            if stale_secret {
                // A secret wipe was interrupted (crash or failed compaction after the
                // commit): finish it before the store is used (Implementation note
                // client-native-2).
                store.compact(&mut st).map_err(|e| {
                    StoreError::Io(format!(
                        "kv.log still holds an erased secret and could not be compacted: {e}"
                    ))
                })?;
            } else {
                store.maybe_compact(&mut st);
            }
        }
        Ok(store)
    }

    /// The store directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Current sizes.
    pub fn stats(&self) -> Result<FileStoreStats, StoreError> {
        let st = self.lock()?;
        Ok(FileStoreStats {
            log_bytes: st.log_len,
            live_bytes: st.live_bytes,
            rows: st.kv.len(),
            compactions: st.compactions,
            truncated_at_open: st.truncated_at_open,
        })
    }

    /// Rewrites `kv.log` with only the live pairs, regardless of the thresholds.
    pub fn compact_now(&self) -> Result<(), StoreError> {
        let mut st = self.lock()?;
        if let Some(p) = &st.poisoned {
            return Err(StoreError::Io(p.clone()));
        }
        self.compact(&mut st)
    }

    #[cfg(test)]
    pub(crate) fn inject_fault(&self, f: Fault) {
        self.set_fault(Some(f));
    }

    #[cfg(test)]
    pub(crate) fn set_fault(&self, f: Option<Fault>) {
        if let Ok(mut st) = self.state.lock() {
            st.fault = f;
        }
    }

    #[cfg(test)]
    pub(crate) fn is_dir_dirty(&self) -> bool {
        self.state.lock().map(|st| st.dir_dirty).unwrap_or(false)
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, StoreError> {
        self.state
            .lock()
            .map_err(|_| StoreError::Io("store state lock poisoned by a panic".into()))
    }

    fn blob_path(&self, kind: BlobKind, id: &[u8; 32]) -> (PathBuf, PathBuf) {
        let h = hex::encode(id);
        let parent = self.dir.join(BLOBS_DIR).join(kind_dir(kind)).join(&h[..2]);
        let file = parent.join(&h);
        (parent, file)
    }

    /// Appends one framed record; on failure restores the previous length or poisons.
    fn append(&self, st: &mut State, record: &[u8]) -> Result<(), StoreError> {
        let path = self.dir.join(KV_LOG);
        let old_len = st.log_len;
        #[cfg(test)]
        let fault = if matches!(
            st.fault,
            Some(Fault::PartialWrite | Fault::SyncFail | Fault::PartialWriteNoRollback)
        ) {
            st.fault.take()
        } else {
            None
        };
        let res = (|| -> io::Result<()> {
            st.log.seek(SeekFrom::Start(old_len))?;
            #[cfg(test)]
            if matches!(
                fault,
                Some(Fault::PartialWrite | Fault::PartialWriteNoRollback)
            ) {
                st.log.write_all(&record[..record.len() / 2])?;
                return Err(io::Error::other("injected partial write"));
            }
            st.log.write_all(record)?;
            #[cfg(test)]
            if fault == Some(Fault::SyncFail) {
                return Err(io::Error::other("injected sync failure"));
            }
            st.log.sync_data()
        })();
        if let Err(e) = res {
            let rollback = (|| -> io::Result<()> {
                #[cfg(test)]
                if fault == Some(Fault::PartialWriteNoRollback) {
                    return Err(io::Error::other("injected rollback failure"));
                }
                st.log.set_len(old_len)?;
                st.log.sync_data()
            })();
            if let Err(re) = rollback {
                st.poisoned = Some(format!(
                    "kv.log append failed ({e}) and could not be rolled back ({re}); reopen the store"
                ));
            }
            return Err(io_err("append", &path, e));
        }
        st.log_len = old_len + record.len() as u64;
        Ok(())
    }

    fn maybe_compact(&self, st: &mut State) {
        if st.poisoned.is_some() {
            return;
        }
        let due = st.log_len > self.opts.compact_min_bytes
            && st.log_len > COMPACT_RATIO.saturating_mul(st.live_bytes);
        if due {
            // A failed compaction leaves the old log in use; the commit that triggered it
            // has already succeeded, so the failure is not reported (the next trigger
            // retries). A failed directory fsync after the rename sets `dir_dirty`, which
            // the next commit must clear before it appends.
            let _ = self.compact(st);
        }
    }

    /// Makes a pending compaction rename durable before anything is appended to the new
    /// log (Implementation note client-native-2).
    fn settle_dir(&self, st: &mut State) -> Result<(), StoreError> {
        if st.dir_dirty {
            #[cfg(test)]
            if st.fault == Some(Fault::DirSyncAlwaysFails) {
                return Err(StoreError::Io("injected directory sync failure".into()));
            }
            sync_dir(&self.dir).map_err(|e| io_err("sync", &self.dir, e))?;
            st.dir_dirty = false;
        }
        Ok(())
    }

    /// C-19.3 compaction: `kv.log.tmp` with all live pairs in records of at most
    /// `compact_record_bytes` payload, `sync_all`, rename onto `kv.log`, fsync the directory.
    fn compact(&self, st: &mut State) -> Result<(), StoreError> {
        let tmp = self.dir.join(KV_LOG_TMP);
        let log_path = self.dir.join(KV_LOG);
        let record_limit = self.opts.compact_record_bytes;
        let kv = &st.kv;
        let write = || -> io::Result<(File, u64)> {
            let f = private_options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            let mut w = io::BufWriter::with_capacity(1 << 20, f);
            w.write_all(kvlog::MAGIC)?;
            let mut len = kvlog::MAGIC.len() as u64;
            let mut group: Vec<EntryRef<'_>> = Vec::new();
            let mut group_bytes = 0usize;
            let emit =
                |group: &mut Vec<EntryRef<'_>>, w: &mut io::BufWriter<File>| -> io::Result<u64> {
                    let payload = kvlog::encode_payload(group.drain(..));
                    let rec = kvlog::frame_record(&payload)
                        .ok_or_else(|| io::Error::other("record too large"))?;
                    w.write_all(&rec)?;
                    Ok(rec.len() as u64)
                };
            for ((t, k), v) in kv {
                let cost = k.len() + v.len() + ENTRY_OVERHEAD as usize;
                if !group.is_empty() && group_bytes + cost > record_limit {
                    len += emit(&mut group, &mut w)?;
                    group_bytes = 0;
                }
                group.push((*t, k.as_slice(), Some(v.as_slice())));
                group_bytes += cost;
            }
            if !group.is_empty() {
                len += emit(&mut group, &mut w)?;
            }
            let f = w.into_inner().map_err(|e| e.into_error())?;
            f.sync_all()?;
            Ok((f, len))
        };
        let res = write();
        #[cfg(test)]
        let res = if st.fault == Some(Fault::CompactBeforeRename) {
            st.fault = None;
            res.and_then(|_| Err(io::Error::other("injected compaction failure")))
        } else {
            res
        };
        let (file, len) = match res {
            Ok(v) => v,
            Err(e) => {
                let _ = remove_file_if_exists(&tmp);
                return Err(io_err("compact", &tmp, e));
            }
        };
        // Close the old handle before the rename (Windows refuses to replace an open file);
        // the compacted handle becomes the log once the rename succeeds.
        let old = std::mem::replace(&mut st.log, file);
        drop(old);
        let renamed = fs::rename(&tmp, &log_path);
        #[cfg(test)]
        let renamed = if st.fault == Some(Fault::CompactRenameFail) {
            st.fault = None;
            Err(io::Error::other("injected rename failure"))
        } else {
            renamed
        };
        if let Err(e) = renamed {
            let _ = remove_file_if_exists(&tmp);
            // Back to a handle on the unchanged old log (`log_len` is still its length).
            match private_options().read(true).write(true).open(&log_path) {
                Ok(f) => st.log = f,
                Err(e2) => {
                    st.poisoned = Some(format!(
                        "kv.log could not be reopened after a failed compaction ({e2}); reopen the store"
                    ));
                }
            }
            return Err(io_err("rename", &tmp, e));
        }
        st.log_len = len;
        st.compactions += 1;
        // After the rename either name resolves to a complete log with the same pairs, so
        // a failed directory fsync loses nothing of what is committed so far. Commits
        // appended to the new inode would be lost if the name reverted, so `dir_dirty`
        // blocks them until a directory fsync succeeds.
        st.dir_dirty = true;
        #[cfg(test)]
        if st.fault == Some(Fault::CompactDirSyncFail) {
            st.fault = None;
            return Err(StoreError::Io("injected directory sync failure".into()));
        }
        self.settle_dir(st)
    }
}

/// Opens or creates `kv.log` and replays it. Returns the handle, the map, the valid length
/// and the number of bytes truncated.
fn open_log(dir: &Path, path: &Path) -> Result<Opened, StoreError> {
    let exists = match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(io_err("stat", path, e)),
    };
    if !exists {
        create_log(dir, path)?;
    }
    let mut f = private_options()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| io_err("open", path, e))?;
    let mut bytes: Vec<u8> = Vec::new();
    f.read_to_end(&mut bytes)
        .map_err(|e| io_err("read", path, e))?;
    if bytes.len() < kvlog::MAGIC.len() {
        // Only a prefix of the magic can be a log interrupted at creation; anything else
        // is not ours.
        if kvlog::MAGIC.starts_with(&bytes) {
            drop(f);
            create_log(dir, path)?;
            return open_log(dir, path);
        }
        return Err(StoreError::Corrupt("kv.log: bad magic".into()));
    }
    if &bytes[..kvlog::MAGIC.len()] != kvlog::MAGIC {
        return Err(StoreError::Corrupt("kv.log: bad magic".into()));
    }
    let r = replay(&mut f, path, &bytes);
    // The file image may hold secrets (live or erased ones).
    bytes.zeroize();
    let Replayed {
        kv,
        len,
        truncated,
        stale_secret,
    } = r?;
    Ok(Opened {
        log: f,
        kv,
        len,
        truncated,
        stale_secret,
    })
}

/// Result of [`replay`].
struct Replayed {
    kv: BTreeMap<Key, Vec<u8>>,
    len: u64,
    truncated: u64,
    stale_secret: bool,
}

/// Replays the records of `bytes` (a file image starting with the magic); truncates a torn
/// tail through `f`. Returns the map, the valid length, the bytes truncated and whether a
/// `secrets` value was overwritten or deleted by a later record.
fn replay(f: &mut File, path: &Path, bytes: &[u8]) -> Result<Replayed, StoreError> {
    let mut kv: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
    let mut off = kvlog::MAGIC.len();
    let mut truncated = 0u64;
    let mut stale_secret = false;
    loop {
        match kvlog::step(bytes, off) {
            kvlog::Step::End => break,
            kvlog::Step::Record { payload, next } => {
                let entries = kvlog::decode_payload(payload)
                    .map_err(|e| StoreError::Corrupt(format!("kv.log record at {off}: {e}")))?;
                for (t, k, v) in entries {
                    let old = match v {
                        Some(v) => {
                            let same = kv.get(&(t, k.clone())) == Some(&v);
                            let old = kv.insert((t, k), v);
                            if same { None } else { old }
                        }
                        None => kv.remove(&(t, k)),
                    };
                    if let Some(mut old) = old
                        && t == SECRETS.0
                    {
                        stale_secret = true;
                        old.zeroize();
                    }
                }
                off = next;
            }
            kvlog::Step::TornTail => {
                truncated = (bytes.len() - off) as u64;
                f.set_len(off as u64)
                    .and_then(|()| f.sync_all())
                    .map_err(|e| io_err("truncate", path, e))?;
                break;
            }
            kvlog::Step::Corrupt => {
                return Err(StoreError::Corrupt(format!(
                    "kv.log: record at offset {off} fails its check and is followed by more data"
                )));
            }
        }
    }
    Ok(Replayed {
        kv,
        len: off as u64,
        truncated,
        stale_secret,
    })
}

/// Creates an empty log atomically: magic into `kv.log.tmp`, `sync_all`, rename, fsync dir.
fn create_log(dir: &Path, path: &Path) -> Result<(), StoreError> {
    let tmp = dir.join(KV_LOG_TMP);
    let r = (|| -> io::Result<()> {
        let mut f = private_options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(kvlog::MAGIC)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        sync_dir(dir)
    })();
    r.map_err(|e| {
        let _ = remove_file_if_exists(&tmp);
        io_err("create", path, e)
    })
}

impl Drop for FileStore {
    fn drop(&mut self) {
        // Best effort: clear the in-memory copies of the `secrets` table.
        if let Ok(st) = self.state.get_mut() {
            let lo = (SECRETS.0, Vec::new());
            let hi = (SECRETS.0 + 1, Vec::new());
            for (_, v) in st.kv.range_mut(lo..hi) {
                v.zeroize();
            }
        }
    }
}

impl LocalStore for FileStore {
    async fn get(&self, table: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let st = self.lock()?;
        Ok(st.kv.get(&(table.0, key.to_vec())).cloned())
    }

    async fn scan(
        &self,
        table: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let st = self.lock()?;
        let mut out = Vec::new();
        if limit == 0 || end.is_some_and(|e| e <= start) {
            return Ok(out);
        }
        let lo = Bound::Included((table.0, start.to_vec()));
        for ((t, k), v) in st.kv.range((lo, Bound::Unbounded)) {
            if *t != table.0 || end.is_some_and(|e| k.as_slice() >= e) {
                break;
            }
            out.push((k.clone(), v.clone()));
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    async fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        let mut st = self.lock()?;
        if let Some(p) = &st.poisoned {
            return Err(StoreError::Io(p.clone()));
        }
        self.settle_dir(&mut st)?;
        // Resolve the ops, in order, into the net change per key; DeleteRange becomes
        // explicit deletes of the keys it covers at commit time (C-19.3).
        let mut changes: BTreeMap<Key, Option<Vec<u8>>> = BTreeMap::new();
        for op in batch.ops {
            match op {
                WriteOp::Put { table, key, value } => {
                    changes.insert((table.0, key), Some(value));
                }
                WriteOp::Delete { table, key } => {
                    changes.insert((table.0, key), None);
                }
                WriteOp::DeleteRange { table, start, end } => {
                    if start >= end {
                        continue;
                    }
                    let lo = (table.0, start);
                    let hi = (table.0, end);
                    let mut gone: Vec<Key> = st
                        .kv
                        .range(lo.clone()..hi.clone())
                        .map(|(k, _)| k.clone())
                        .collect();
                    gone.extend(changes.range(lo..hi).map(|(k, _)| k.clone()));
                    for k in gone {
                        changes.insert(k, None);
                    }
                }
            }
        }
        // Deletes of absent keys change nothing.
        changes.retain(|k, v| v.is_some() || st.kv.contains_key(k));
        if changes.is_empty() {
            return Ok(());
        }
        let touches_secrets = changes.keys().any(|(t, _)| *t == SECRETS.0);
        // Overwriting or deleting a `secrets` value must erase it from the file
        // (Implementation note client-native-2).
        let wipe = touches_secrets
            && changes.iter().any(|(k, v)| {
                k.0 == SECRETS.0 && st.kv.get(k).is_some_and(|old| Some(old) != v.as_ref())
            });
        let mut payload = kvlog::encode_payload(
            changes
                .iter()
                .map(|((t, k), v)| (*t, k.as_slice(), v.as_deref())),
        );
        let record = kvlog::frame_record(&payload);
        if touches_secrets {
            payload.zeroize();
        }
        let mut record =
            record.ok_or_else(|| StoreError::Io("commit exceeds the 4 GiB record limit".into()))?;
        let appended = self.append(&mut st, &record);
        if touches_secrets {
            record.zeroize();
        }
        if let Err(e) = appended {
            if touches_secrets {
                for v in changes.values_mut().flatten() {
                    v.zeroize();
                }
            }
            return Err(e);
        }
        for (key, v) in changes {
            let old = match v {
                Some(v) => {
                    st.live_bytes += entry_cost(&key.1, &v);
                    st.kv.insert(key.clone(), v)
                }
                None => st.kv.remove(&key),
            };
            if let Some(mut old) = old {
                st.live_bytes = st.live_bytes.saturating_sub(entry_cost(&key.1, &old));
                if key.0 == SECRETS.0 {
                    old.zeroize();
                }
            }
        }
        if wipe {
            // The commit is durable; the wipe is not optional. If it fails the store
            // refuses further commits, and the next open finishes the wipe before the
            // store can be used.
            if let Err(e) = self.compact(&mut st) {
                let msg = format!(
                    "a secret was erased but kv.log could not be compacted ({e}); the commit \
                     is durable; reopen the store to finish the wipe"
                );
                st.poisoned = Some(msg.clone());
                return Err(StoreError::Io(msg));
            }
        } else {
            self.maybe_compact(&mut st);
        }
        Ok(())
    }

    async fn blob_put(
        &self,
        kind: BlobKind,
        id: &[u8; 32],
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        // A blob is acknowledged only once its entry in `blobs/<kind>/<hh>` and that
        // directory's entry in `blobs/<kind>` are durable (C-2.4: a committed row may
        // reference it). Whether *this* call created the prefix directory, or the file,
        // says nothing about that: an earlier put may have created either and then failed
        // its fsync. So until a prefix is known durable in this process, every put into it
        // fsyncs both directories, including a put that finds the blob already present
        // (Implementation note client-native-3).
        let mut dirs = self
            .blobs
            .lock()
            .map_err(|_| StoreError::Io("blob lock poisoned by a panic".into()))?;
        let (parent, path) = self.blob_path(kind, id);
        let kdir = self.dir.join(BLOBS_DIR).join(kind_dir(kind));
        let prefix = id[0];
        let known = dirs.is_durable(kind, prefix);
        let exists = match fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(io_err("stat", &path, e)),
        };
        if exists {
            if !known {
                dirs.sync(&parent).map_err(|e| io_err("sync", &parent, e))?;
                dirs.sync(&kdir).map_err(|e| io_err("sync", &kdir, e))?;
                dirs.set_durable(kind, prefix, true);
            }
            return Ok(());
        }
        create_dir_private(&parent).map_err(|e| io_err("create", &parent, e))?;
        if !known {
            dirs.sync(&kdir).map_err(|e| io_err("sync", &kdir, e))?;
        }
        let rnd = fsync_crypto::rng::random32()
            .map_err(|e| StoreError::Io(format!("randomness for a temporary name: {e}")))?;
        let tmp = self
            .dir
            .join(BLOBS_DIR)
            .join(BLOBS_TMP)
            .join(hex::encode(&rnd[..16]));
        let mut renamed = false;
        let r = (|| -> io::Result<()> {
            let mut f = private_options().write(true).create_new(true).open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_data()?;
            drop(f);
            renamed = true;
            fs::rename(&tmp, &path)?;
            dirs.sync(&parent)
        })();
        match r {
            Ok(()) => {
                dirs.set_durable(kind, prefix, true);
                Ok(())
            }
            Err(e) => {
                if renamed {
                    // The rename may have landed without its directory fsync: the next
                    // put into this prefix (which may find this blob present) syncs again.
                    dirs.set_durable(kind, prefix, false);
                }
                let _ = remove_file_if_exists(&tmp);
                Err(io_err("write blob", &path, e))
            }
        }
    }

    async fn blob_get(&self, kind: BlobKind, id: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
        let (_, path) = self.blob_path(kind, id);
        match fs::read(&path) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err("read blob", &path, e)),
        }
    }

    async fn blob_delete(&self, kind: BlobKind, id: &[u8; 32]) -> Result<(), StoreError> {
        // Not fsynced: a delete that is lost in a crash leaves an orphan, which C-5.5
        // collects at the next open.
        let (_, path) = self.blob_path(kind, id);
        remove_file_if_exists(&path).map_err(|e| io_err("delete blob", &path, e))
    }

    async fn blob_list(&self, kind: BlobKind) -> Result<Vec<[u8; 32]>, StoreError> {
        let kdir = self.dir.join(BLOBS_DIR).join(kind_dir(kind));
        let mut out = Vec::new();
        for sub in fs::read_dir(&kdir).map_err(|e| io_err("list", &kdir, e))? {
            let sub = sub.map_err(|e| io_err("list", &kdir, e))?;
            let sp = sub.path();
            let Some(prefix) = sub.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if prefix.len() != 2 || !sp.is_dir() {
                continue;
            }
            for ent in fs::read_dir(&sp).map_err(|e| io_err("list", &sp, e))? {
                let ent = ent.map_err(|e| io_err("list", &sp, e))?;
                let name = ent.file_name();
                let Some(name) = name.to_str() else { continue };
                if name.len() != 64 || !name.starts_with(&prefix) {
                    continue;
                }
                let mut id = [0u8; 32];
                if hex::decode_to_slice(name, &mut id).is_ok() && hex::encode(id) == name {
                    out.push(id);
                }
            }
        }
        out.sort_unstable();
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;
