//! Pair an external metadata database with its file volume. A failed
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
const FDB_MARKER: &str = "foundationdb-volume";
const FDB_PENDING: &str = ".foundationdb-volume.pending";
const MISMATCH: &str = "Metadata and the data directory do not match. Check the database configuration and restore the paired volume.";

/// Distinct names prevent accidentally attaching a PostgreSQL volume to an
/// empty FoundationDB prefix (or vice versa), including interrupted startups.
fn names(cfg: &Config) -> Result<(&'static str, &'static str), StoreError> {
    let (active, other) = if cfg.foundationdb.enabled() {
        ((FDB_MARKER, FDB_PENDING), (MARKER, PENDING))
    } else {
        ((MARKER, PENDING), (FDB_MARKER, FDB_PENDING))
    };
    if cfg.data_dir.join(other.0).try_exists().map_err(io)?
        || cfg.data_dir.join(other.1).try_exists().map_err(io)?
    {
        return Err(error(MISMATCH));
    }
    Ok(active)
}

fn error(msg: &str) -> StoreError {
    StoreError::Backend(msg.to_owned())
}
fn io(e: std::io::Error) -> StoreError {
    error(&format!("volume marker: {e}"))
}

/// Inspect the filesystem containing a directory before creating anything
/// there. A required network volume must never fall back to the local disk.
pub fn check_mount(dir: &Path, external: bool, require_nfs: bool) -> Result<(), StoreError> {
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
                    if nfs && !external {
                        return Err(error(
                            "Use external metadata on NFS. SQLite requires a local filesystem.",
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
        let _ = (dir, external);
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
    let external = cfg.database.enabled() || cfg.foundationdb.enabled();
    if cfg.require_nfs {
        check_mount(&cfg.data_dir, external, true)?;
        check_mount(&cfg.blobs_dir(), external, true)?;
    }
    let expected = if external {
        let (active, _) = names(cfg)?;
        Some(marker(&cfg.data_dir.join(active))?.ok_or_else(|| error(MISMATCH))?)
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
    let mut existing = guard.try_exists().map_err(io)?;
    if existing {
        let found = fs::read(&guard).map_err(io)?;
        if found != expected {
            // An older version could stop between creating and writing the marker. It
            // had not opened any metadata then. An empty marker is also the valid one
            // of an external database, whose scratch directory has a tmp directory.
            let unused = expected.starts_with(&found)
                && !cfg.meta_path().try_exists().map_err(io)?
                && !cfg.tmp_dir().try_exists().map_err(io)?;
            if !unused {
                return Err(error(
                    "Different S3 metadata backend for this data directory",
                ));
            }
            fs::remove_file(&guard).map_err(io)?;
            existing = false;
        }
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
        create_marker(&guard, expected)?;
        sync_marker_dir(dir)?;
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
    if dir.join(FDB_MARKER).try_exists().map_err(io)?
        || dir.join(FDB_PENDING).try_exists().map_err(io)?
    {
        return Err(error(
            "this volume uses FoundationDB. Check the database configuration.",
        ));
    }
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

/// Publish a complete new marker or none. A full disk or a crash must not leave a
/// partial file that blocks every later start. Never replaces an existing marker.
fn create_marker(path: &Path, content: &[u8]) -> Result<(), StoreError> {
    let suffix = crate::ids::random_u64().map_err(|_| error("cannot name a volume marker"))?;
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".{suffix:016x}.tmp"));
    let temp = Path::new(&temp);
    let written = fs::File::create_new(temp)
        .and_then(|mut file| {
            file.write_all(content)?;
            file.sync_all()
        })
        .and_then(|()| match fs::hard_link(temp, path) {
            // Some network filesystems have no links. The data directory lock
            // excludes a second server there.
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists && !path.try_exists()? => {
                fs::rename(temp, path)
            }
            linked => linked,
        });
    let _ = fs::remove_file(temp);
    written.map_err(io)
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
pub(crate) fn attach(cfg: &Config, db: &dyn MetaStore, migrate: bool) -> Result<(), StoreError> {
    if migrate && cfg.foundationdb.enabled() {
        return Err(error("migrate-postgres cannot import into FoundationDB"));
    }
    let dir = &cfg.data_dir;
    let (name, unfinished) = names(cfg)?;
    let active = dir.join(name);
    let pending = dir.join(unfinished);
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
    let unfinished = match fs::metadata(&pending) {
        // The database never saw this ID. An older version stopped while writing it.
        Ok(file) if existing.is_none() && file.len() < 32 => {
            fs::remove_file(&pending).map_err(io)?;
            None
        }
        _ => marker(&pending)?,
    };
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
            return Err(error(if cfg.foundationdb.enabled() {
                "FoundationDB needs a new, empty volume or the original paired data directory."
            } else {
                "existing data directory. Back it up, stop the server and run drive migrate-postgres first."
            }));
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
            create_marker(&pending, &id)?;
            id.to_vec()
        }
    };
    sync_marker_dir(dir)?;
    db.write(&mut |tx| {
        if !empty(tx)? {
            return Err(error(if cfg.foundationdb.enabled() {
                "FoundationDB destination must be empty"
            } else {
                "PostgreSQL destination must be empty"
            }));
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
    fn separate_external_markers_survive_interruption_and_reject_wrong_databases() {
        // The pairing contract is backend-independent. Keep these two test
        // metadata stores separate from the blob directory under test.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config {
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        fs::create_dir_all(cfg.blobs_dir()).unwrap();
        cfg.foundationdb.cluster_file = Some(dir.path().join("test.cluster"));
        let first = SqliteStore::open(dir.path().join("one.sqlite")).unwrap();
        let wrong = SqliteStore::open(dir.path().join("two.sqlite")).unwrap();
        let marker = cfg.data_dir.join(FDB_MARKER);
        let pending = cfg.data_dir.join(FDB_PENDING);
        attach(&cfg, &first, false).unwrap();
        assert!(marker.is_file());
        assert!(!cfg.data_dir.join(MARKER).exists());
        assert!(check_sqlite(&cfg.data_dir).is_err());
        assert!(attach(&cfg, &first, true).is_err());
        assert!(attach(&cfg, &wrong, false).is_err());
        assert!(verify_volume(&cfg, &wrong).is_err());
        verify_volume(&cfg, &first).unwrap();
        let original = fs::read(&marker).unwrap();
        fs::rename(&marker, &pending).unwrap();
        assert!(verify_volume(&cfg, &first).is_err());
        assert!(check_sqlite(&cfg.data_dir).is_err());
        let mut pg = cfg.clone();
        pg.foundationdb = Default::default();
        pg.database.url = Some("postgresql://unused/test".into());
        assert!(attach(&pg, &first, false).is_err());
        assert!(verify_volume(&pg, &first).is_err());
        attach(&cfg, &first, false).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), original);
        assert!(!pending.exists());
        fs::write(cfg.data_dir.join(PENDING), [1; 32]).unwrap();
        assert!(attach(&cfg, &first, false).is_err());
        assert!(verify_volume(&cfg, &first).is_err());
    }

    #[test]
    fn a_partial_pending_marker_is_replaced_only_before_first_use() {
        for partial in [&b""[..], &[9; 7]] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = Config {
                data_dir: dir.path().join("data"),
                ..Default::default()
            };
            fs::create_dir_all(cfg.blobs_dir()).unwrap();
            cfg.database.url = Some("postgresql://unused/test".into());
            let pending = cfg.data_dir.join(PENDING);
            let active = cfg.data_dir.join(MARKER);

            let used = SqliteStore::open(dir.path().join("used.sqlite")).unwrap();
            used.write(&mut |tx| tx.put(Table::Host, ID, &[7; 32]))
                .unwrap();
            fs::write(&pending, partial).unwrap();
            assert!(attach(&cfg, &used, false).is_err());
            assert_eq!(fs::read(&pending).unwrap(), partial);

            let fresh = SqliteStore::open(dir.path().join("fresh.sqlite")).unwrap();
            attach(&cfg, &fresh, false).unwrap();
            verify_volume(&cfg, &fresh).unwrap();
            // Only the active marker and the object directory remain.
            assert_eq!(fs::read_dir(&cfg.data_dir).unwrap().count(), 2);

            // A damaged active marker always fails closed.
            fs::write(&active, partial).unwrap();
            assert!(attach(&cfg, &fresh, false).is_err());
            let empty = SqliteStore::open(dir.path().join("empty.sqlite")).unwrap();
            assert!(attach(&cfg, &empty, false).is_err());
            assert_eq!(fs::read(&active).unwrap(), partial);
        }
    }

    #[test]
    fn a_marker_is_created_completely_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marker");
        create_marker(&path, b"first").unwrap();
        assert!(create_marker(&path, b"second").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_partial_scratch_marker_is_replaced_only_before_first_use() {
        let setup = |sqlite: bool, content: &[u8]| {
            let dir = tempfile::tempdir().unwrap();
            let mut s3 = None;
            crate::blob::S3Config::apply_env(&mut s3, |key| {
                Some(
                    match key {
                        "FSYNC_S3_BUCKET" => "test",
                        "FSYNC_S3_REGION" => "test",
                        _ => return None,
                    }
                    .into(),
                )
            })
            .unwrap();
            let mut s3 = s3.unwrap();
            s3.sqlite = sqlite;
            let cfg = Config {
                data_dir: dir.path().to_owned(),
                s3: Some(s3),
                ..Default::default()
            };
            fs::write(dir.path().join("s3-scratch"), content).unwrap();
            (dir, cfg)
        };
        for partial in [&b""[..], b"sqlite-"] {
            let (dir, cfg) = setup(true, partial);
            fs::write(dir.path().join("drive.lock"), b"").unwrap();
            check_scratch(&cfg).unwrap();
            assert_eq!(
                fs::read(dir.path().join("s3-scratch")).unwrap(),
                b"sqlite-s3-v1\n"
            );
            check_scratch(&cfg).unwrap();
            // Scratch space that was in use may belong to an external database.
            let (_dir, cfg) = setup(true, partial);
            fs::create_dir(cfg.tmp_dir()).unwrap();
            assert!(check_scratch(&cfg).is_err());
            let (_dir, cfg) = setup(true, partial);
            fs::write(cfg.meta_path(), b"existing").unwrap();
            assert!(check_scratch(&cfg).is_err());
        }
        let (_dir, cfg) = setup(true, b"unknown");
        assert!(check_scratch(&cfg).is_err());
        let (_dir, cfg) = setup(false, b"sqlite-s3-v1\n");
        assert!(check_scratch(&cfg).is_err());
        let (_dir, cfg) = setup(false, b"");
        check_scratch(&cfg).unwrap();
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
