//! Local native writer replicas are disposable. A layout change, space
//! deletion or service revocation can leave them idle on *every* API
//! host, including hosts which never run another pass for that space.
//! Walk the private cache only. Never open a pool or an imported tree.
use super::*;
use fsync_client_native::store::{BLOBS_DIR, KV_LOG, KV_LOG_TMP, LOCK_FILE};
use std::path::Path;

const BATCH: usize = 16;

pub(super) async fn periodic(st: &AppState) {
    loop {
        if let Err(e) = crate::store::maintenance(sweep(st)).await {
            tracing::warn!(reason = ?e, "native replica cleanup failed");
        }
        tokio::time::sleep(Duration::from_secs(6 * 3_600)).await;
    }
}

fn identifier<const N: usize>(name: &std::ffi::OsStr) -> Option<[u8; N]> {
    let mut id = [0; N];
    let text = name.to_str()?;
    hex::decode_to_slice(text, &mut id).ok()?;
    (hex::encode(id) == text).then_some(id)
}

// Leave unfamiliar directories alone. Reserve the pass slot as well as
// taking the store lock so a new local pass cannot race the rename.
fn discard(slot: Arc<Slot>, dir: &Path) -> std::io::Result<bool> {
    use std::{fs, io};
    if !dir.symlink_metadata()?.is_dir() {
        return Ok(false);
    }
    let mut known = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        match entry.file_name().to_str() {
            Some(KV_LOG) if ty.is_file() => known = true,
            Some(LOCK_FILE | KV_LOG_TMP) if ty.is_file() => {}
            Some(BLOBS_DIR) if ty.is_dir() => {}
            _ => return Ok(false),
        }
    }
    if !known || !dir.join(LOCK_FILE).is_file() {
        return Ok(false);
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(LOCK_FILE))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    // The private scratch tree is also emptied at startup. A crash
    // cannot leave half a replica at a name that might be reused.
    let retired = tempfile::Builder::new()
        .prefix("retired-")
        .tempdir_in(slot.st.cfg.tmp_dir())?;
    fs::rename(dir, retired.path().join("replica"))?;
    drop(lock);
    retired.close()?;
    if let Some(parent) = dir.parent() {
        match fs::remove_dir(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn active_writer(
    st: &AppState,
    tx: &mut dyn ReadTx,
    space: Space,
) -> Result<Option<Account>, StoreError> {
    if let Some(state) = get::<State>(tx, STATE, &space)?
        && state.enabled
        && let Some(writer) = state.writer
        && let Some(row) = t::space::T.get(tx, &t::space::key(&space))?
        && row.status == "active"
        && !revoked(&st.chains, tx, row.owner, writer)?
    {
        return Ok(Some(writer.0));
    }
    Ok(None)
}

async fn batch(st: &AppState, spaces: Vec<Space>, root: &Path) -> Checked<u64> {
    let ctx = st.clone();
    let keep = run_read(st.meta.clone(), move |tx| {
        spaces
            .iter()
            .map(|&space| Ok((space, active_writer(&ctx, tx, space)?)))
            .collect::<Result<Vec<_>, StoreError>>()
    })
    .await?;
    let mut removed = 0;
    for (space, active) in keep {
        let path = root.join(hex::encode(space));
        let mut writers = tokio::fs::read_dir(path).await?;
        while let Some(writer) = writers.next_entry().await? {
            if !writer.file_type().await?.is_dir() {
                continue;
            }
            let name = writer.file_name();
            let Some(text) = name.to_str() else { continue };
            // Opening a replica can also leave an old, renamed cache
            // behind if the process stops before discarding queued work.
            let Some(id) =
                identifier::<32>(text.strip_suffix(".discarded").unwrap_or(text).as_ref())
            else {
                continue;
            };
            if active == Some(id) {
                continue;
            }
            let Some(slot) = Slot::reserve(st, space, (String::new(), None)) else {
                break;
            };
            // A new writer could have published and released the slot
            // since the batch snapshot. Recheck only removal candidates.
            let ctx = st.clone();
            if run_read(st.meta.clone(), move |tx| active_writer(&ctx, tx, space)).await?
                == Some(id)
            {
                continue;
            }
            let path = writer.path();
            match tokio::task::spawn_blocking(move || discard(slot, &path)).await {
                Ok(Ok(done)) => removed += u64::from(done),
                Ok(Err(e)) => tracing::warn!(reason = %e.kind(), "native replica removal failed"),
                Err(_) => return Err(Failure::Stopped),
            }
        }
    }
    Ok(removed)
}

async fn sweep(st: &AppState) -> Checked<u64> {
    let root = st.cfg.data_dir.join("native-replicas");
    match tokio::fs::symlink_metadata(&root).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    }
    let mut dirs = tokio::fs::read_dir(&root).await?;
    let mut spaces = Vec::with_capacity(BATCH);
    let mut removed = 0;
    while let Some(entry) = dirs.next_entry().await? {
        if entry.file_type().await?.is_dir()
            && let Some(id) = identifier(&entry.file_name())
        {
            spaces.push(id);
        }
        if spaces.len() == BATCH {
            removed += batch(st, std::mem::take(&mut spaces), &root).await?;
            // Cap the rate on hosts which have seen many spaces.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    if !spaces.is_empty() {
        removed += batch(st, spaces, &root).await?;
    }
    Ok(removed)
}

#[cfg(feature = "testing")]
impl crate::testing::TestServer {
    pub async fn sweep_native_replicas(&self) -> ApiResult<u64> {
        sweep(self.server().state())
            .await
            .map_err(|_| ApiError::unavailable())
    }
}
