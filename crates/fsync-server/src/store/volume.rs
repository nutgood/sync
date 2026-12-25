//! Pair a PostgreSQL database with its encrypted object volume. A failed
//! mount, a changed secret or accidentally removing the URL must fail closed.
//! A pending marker lets startup resume across a crash at the commit boundary.
use super::{
    Dir, KeyRange, MetaStore, PostgresStore, ReadTx, SqliteStore, StoreError, Table, TableKind,
    WriteTx,
};
use crate::Config;
use std::{fs, io::Write, path::Path};

const MARKER: &str = "postgres-volume";
const PENDING: &str = ".postgres-volume.pending";
pub(crate) const ID: &[u8] = b"storage/volume";
const MISMATCH: &str = "PostgreSQL and the data directory do not match. Check the database URL and restore the paired volume.";

fn error(msg: &str) -> StoreError {
    StoreError::Backend(msg.to_owned())
}
fn io(e: std::io::Error) -> StoreError {
    error(&format!("volume marker: {e}"))
}

/// Inspect the filesystem containing a directory before creating anything
/// there. A required network volume must never fall back to the local disk.
pub fn check_mount(dir: &Path, postgres: bool, require_nfs: bool) -> Result<(), StoreError> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{NFS_SUPER_MAGIC, statfs};
        let path = std::path::absolute(dir).map_err(io)?;
        let mut ancestor = path.as_path();
        loop {
            match statfs(ancestor) {
                Ok(fs) => {
                    let nfs = fs.f_type == NFS_SUPER_MAGIC;
                    if require_nfs && !nfs {
                        return Err(error(
                            "NFS is required. Mount the configured export before starting Sync.",
                        ));
                    }
                    if nfs && !postgres {
                        return Err(error(
                            "Use PostgreSQL for metadata on NFS. SQLite requires a local filesystem.",
                        ));
                    }
                    return Ok(());
                }
                Err(rustix::io::Errno::NOENT) => {
                    ancestor = ancestor
                        .parent()
                        .ok_or_else(|| error("Cannot find the data directory's filesystem"))?
                }
                Err(e) => return Err(error(&format!("Cannot inspect the data filesystem: {e}"))),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dir, postgres);
        if require_nfs {
            return Err(error("NFS mount verification requires a Linux host"));
        }
        Ok(())
    }
}

/// Recheck the paired marker and backend during readiness checks. No repair
/// or write is allowed here, even when storage is temporarily unavailable.
pub fn verify_volume(cfg: &Config, db: &dyn MetaStore) -> Result<(), StoreError> {
    if !cfg.blobs_dir().is_dir() {
        return Err(error("Encrypted object storage is unavailable."));
    }
    if cfg.require_nfs {
        check_mount(&cfg.data_dir, cfg.database.enabled(), true)?;
        check_mount(&cfg.blobs_dir(), cfg.database.enabled(), true)?;
    }
    let expected = if cfg.database.enabled() {
        Some(marker(&cfg.data_dir.join(MARKER))?.ok_or_else(|| error(MISMATCH))?)
    } else {
        check_sqlite(&cfg.data_dir)?;
        None
    };
    db.read(&mut |tx| {
        if tx.get(Table::Host, ID)? != expected {
            return Err(error(MISMATCH));
        }
        Ok(())
    })
}

/// A SQLite installation keeps its metadata here. A PostgreSQL or FoundationDB
/// installation only uses it as scratch. Never reinterpret one as the other.
pub(crate) fn check_scratch(cfg: &Config) -> Result<(), StoreError> {
    let dir = &cfg.data_dir;
    check_sqlite(dir)?;
    let local = cfg.s3.as_ref().is_some_and(|s3| s3.sqlite);
    let expected: &[u8] = if local { b"sqlite-s3-v1\n" } else { b"" };
    let guard = dir.join("s3-scratch");
    let existing = guard.try_exists().map_err(io)?;
    if existing && fs::read(&guard).map_err(io)? != expected {
        return Err(error(
            "Different S3 metadata backend for this data directory",
        ));
    }
    if cfg.meta_path().try_exists().map_err(io)? && !(local && existing) {
        return Err(error("Refusing to attach existing file metadata to S3"));
    }
    for path in [cfg.blobs_dir(), dir.join("drive.sqlite3")] {
        if path.try_exists().map_err(io)? {
            return Err(error("use a fresh, private scratch directory for S3"));
        }
    }
    #[cfg(target_os = "linux")]
    if rustix::fs::statfs(dir)
        .map_err(|_| error("cannot inspect scratch directory"))?
        .f_type
        == rustix::fs::NFS_SUPER_MAGIC
    {
        return Err(error("S3 scratch space must not be shared over NFS"));
    }
    if !existing {
        let mut marker = fs::File::create_new(guard).map_err(io)?;
        marker.write_all(expected).map_err(io)?;
        marker.sync_all().map_err(io)?;
        #[cfg(unix)]
        fs::File::open(dir).and_then(|d| d.sync_all()).map_err(io)?;
    }
    Ok(())
}

/// A copied database can outlive the S3 directory marker. Never start a
/// local file store or migrate a remote installation over those rows.
pub(crate) fn file_sqlite(cfg: &Config) -> Result<SqliteStore, StoreError> {
    let db = SqliteStore::open(cfg.meta_path())?;
    db.read(&mut |tx| {
        if tx.get(Table::Host, ID)?.is_some() {
            return Err(error(
                "SQLite metadata is paired with another storage backend",
            ));
        }
        Ok(())
    })?;
    Ok(db)
}

pub(crate) fn check_sqlite(dir: &Path) -> Result<(), StoreError> {
    if dir.join(MARKER).try_exists().map_err(io)? || dir.join(PENDING).try_exists().map_err(io)? {
        return Err(error(
            "this volume uses PostgreSQL. Check the database configuration.",
        ));
    }
    Ok(())
}

fn marker(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    match fs::read(path) {
        Ok(id) if id.len() == 32 => Ok(Some(id)),
        Ok(_) => Err(error("damaged volume marker")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(e)),
    }
}

pub(crate) fn empty(tx: &mut dyn ReadTx) -> Result<bool, StoreError> {
    for &t in Table::ALL {
        let found = match t.kind() {
            TableKind::Map => !tx.scan(t, KeyRange::all(), 1, Dir::Asc)?.is_empty(),
            TableKind::Counter => !tx
                .scan_counters(t, KeyRange::all(), 1, Dir::Asc)?
                .is_empty(),
        };
        if found {
            return Ok(false);
        }
    }
    Ok(true)
}

// The marker and its name must both survive a restart. The active name
// can be visible even after an earlier attempt failed to sync the rename.
fn sync_marker_dir(_dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    fs::File::open(_dir)
        .and_then(|f| f.sync_all())
        .map_err(io)?;
    Ok(())
}

/// Run on a blocking thread. Only the caller holding the data directory
/// lock may request an import. The old database is never removed.
pub(crate) fn attach(cfg: &Config, db: &PostgresStore, migrate: bool) -> Result<(), StoreError> {
    let dir = &cfg.data_dir;
    let active = dir.join(MARKER);
    let pending = dir.join(PENDING);
    let mut existing = None;
    db.read(&mut |tx| {
        existing = tx.get(Table::Host, ID)?;
        Ok(())
    })?;
    if let Some(id) = marker(&active)? {
        if existing.as_deref() != Some(&id) {
            return Err(error(MISMATCH));
        }
        if migrate {
            return Err(error("volume is already attached to PostgreSQL"));
        }
        return sync_marker_dir(dir);
    }
    let unfinished = marker(&pending)?;
    if let Some(id) = existing {
        if unfinished.as_deref() != Some(&id) {
            return Err(error(MISMATCH));
        }
        fs::rename(&pending, &active).map_err(io)?;
        return sync_marker_dir(dir);
    }
    let source = if migrate {
        if !cfg.meta_path().is_file() {
            return Err(error("missing source meta.sqlite3"));
        }
        Some(file_sqlite(cfg)?)
    } else {
        if cfg.meta_path().try_exists().map_err(io)?
            || (cfg.blobs_dir().try_exists().map_err(io)?
                && fs::read_dir(cfg.blobs_dir()).map_err(io)?.next().is_some())
        {
            return Err(error(
                "existing data directory. Back it up, stop the server and run drive migrate-postgres first.",
            ));
        }
        None
    };
    let id = match unfinished {
        Some(id) => {
            // A prior writer may have stopped just before the flush.
            fs::OpenOptions::new()
                .write(true)
                .open(&pending)
                .and_then(|f| f.sync_all())
                .map_err(io)?;
            id
        }
        None => {
            let id =
                crate::ids::random_bytes::<32>().map_err(|_| error("cannot generate volume id"))?;
            let mut file = fs::File::create_new(&pending).map_err(io)?;
            file.write_all(&id).map_err(io)?;
            file.sync_all().map_err(io)?;
            id.to_vec()
        }
    };
    sync_marker_dir(dir)?;
    db.write(&mut |tx| {
        if !empty(tx)? {
            return Err(error("PostgreSQL destination must be empty"));
        }
        if let Some(source) = &source {
            source.read(&mut |src| copy_rows(src, tx))?;
        }
        tx.put(Table::Host, ID, &id)
    })?;
    fs::rename(&pending, &active).map_err(io)?;
    sync_marker_dir(dir)
}

/// Copy one stable snapshot into a single destination transaction. Keep
/// memory bounded even for large log, keyring and account rows.
fn copy_rows(src: &mut dyn ReadTx, dst: &mut dyn WriteTx) -> Result<(), StoreError> {
    for &t in Table::ALL {
        let mut last = None::<Vec<u8>>;
        loop {
            let range = last.as_deref().map_or_else(KeyRange::all, KeyRange::after);
            match t.kind() {
                TableKind::Map => {
                    let rows = src.scan_capped(t, range, 512, Dir::Asc, 16 << 20)?;
                    if rows.is_empty() {
                        break;
                    }
                    for (k, v) in rows {
                        dst.put(t, &k, &v)?;
                        last = Some(k);
                    }
                }
                TableKind::Counter => {
                    let rows = src.scan_counters(t, range, 256, Dir::Asc)?;
                    if rows.is_empty() {
                        break;
                    }
                    for (k, n) in rows {
                        dst.add(t, &k, n)?;
                        last = Some(k);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Offline SQLite to PostgreSQL migration. Hold the exclusive host lock
/// for the full operation. PostgreSQL must be configured and empty.
pub async fn migrate_postgres(cfg: &Config) -> Result<(), StoreError> {
    if cfg.s3.is_some() || cfg.data_dir.join("s3-scratch").try_exists().map_err(io)? {
        return Err(error("migrate-postgres only migrates local file volumes"));
    }
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        let db = PostgresStore::open(&cfg.database)?;
        attach(&cfg, &db, true)
    })
    .await
    .map_err(super::join_error)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_network_storage_never_creates_a_local_fallback() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("missing").join("volume");
        #[cfg(target_os = "linux")]
        if rustix::fs::statfs(root.path()).unwrap().f_type == rustix::fs::NFS_SUPER_MAGIC {
            // A developer can have TMPDIR on NFS. In this case check SQLite refusal instead.
            assert!(check_mount(&data, false, false).is_err());
            return;
        }
        assert!(check_mount(&data, true, true).is_err());
        assert!(check_mount(&data, true, false).is_ok());
        assert!(!data.exists());
    }

    #[test]
    fn probe_never_repairs_missing_or_incorrect_markers() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = Config {
            data_dir: root.path().to_owned(),
            ..Config::default()
        };
        let db = SqliteStore::open(cfg.meta_path()).unwrap();
        assert!(verify_volume(&cfg, &db).is_err());
        fs::create_dir(cfg.blobs_dir()).unwrap();
        verify_volume(&cfg, &db).unwrap();
        let path = root.path().join(MARKER);
        db.write(&mut |tx| tx.put(Table::Host, ID, &[7; 32]))
            .unwrap();
        assert!(verify_volume(&cfg, &db).is_err());
        cfg.database.url = Some("postgresql://unused/test".into());
        assert!(verify_volume(&cfg, &db).is_err());
        assert!(!path.exists());
        fs::write(&path, [2; 32]).unwrap();
        assert!(verify_volume(&cfg, &db).is_err());
        assert_eq!(fs::read(&path).unwrap(), [2; 32]);
        fs::write(path, [7; 32]).unwrap();
        verify_volume(&cfg, &db).unwrap();
    }
}
