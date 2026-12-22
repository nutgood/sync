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
const ID: &[u8] = b"storage/volume";
const MISMATCH: &str = "PostgreSQL and the data directory do not match. Check the database URL and restore the paired volume.";

fn error(msg: &str) -> StoreError {
    StoreError::Backend(msg.to_owned())
}
fn io(e: std::io::Error) -> StoreError {
    error(&format!("volume marker: {e}"))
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

fn empty(tx: &mut dyn ReadTx) -> Result<bool, StoreError> {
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
        return Ok(());
    }
    let unfinished = marker(&pending)?;
    if let Some(id) = existing {
        if unfinished.as_deref() != Some(&id) {
            return Err(error(MISMATCH));
        }
        fs::rename(&pending, &active).map_err(io)?;
        return Ok(());
    }
    let source = if migrate {
        if !cfg.meta_path().is_file() {
            return Err(error("missing source meta.sqlite3"));
        }
        Some(SqliteStore::open(cfg.meta_path())?)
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
        Some(id) => id,
        None => {
            let id =
                crate::ids::random_bytes::<32>().map_err(|_| error("cannot generate volume id"))?;
            let mut file = fs::File::create_new(&pending).map_err(io)?;
            file.write_all(&id).map_err(io)?;
            file.sync_all().map_err(io)?;
            id.to_vec()
        }
    };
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
    Ok(())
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
                    let rows = src.scan(t, range, 32, Dir::Asc)?;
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
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        let db = PostgresStore::open(&cfg.database)?;
        attach(&cfg, &db, true)
    })
    .await
    .map_err(super::join_error)?
}
