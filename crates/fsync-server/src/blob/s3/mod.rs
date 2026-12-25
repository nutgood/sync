//! Immutable ciphertext objects in an S3-compatible bucket. The database
//! chooses the live generation. Bucket listing is used only for first attach.
mod config;
mod delete;
pub(crate) mod native;
use super::{BlobError, BlobKey, BlobStore, BoxFut};
use crate::{MetaStore, StorageOpenError, StoreError, Table, run_read, run_write, store::volume};
use bytes::Bytes;
pub use config::{S3Auth, S3Config};
use futures_util::StreamExt;
use object_store::{Error, GetOptions, ObjectStore, ObjectStoreExt, PutMode, path::Path};
use std::sync::Arc;
use tokio::sync::Semaphore;

const MARKER: &str = "sync-volume";
const TAG: &[u8] = b"s3-v1:";
const PENDING: &[u8] = b"s3-pending:";
const MISMATCH: &str = "Metadata and the S3 prefix do not match. Restore the paired bucket and database or check the storage settings.";

#[derive(Clone)]
pub(crate) struct S3BlobStore {
    native: Option<Arc<native::Wire>>,
    volume_key: Arc<[u8]>,
    marker: Path,
    objects: Arc<dyn ObjectStore>,
    prefix: Path,
    slots: Arc<Semaphore>,
    bulk_delete: bool,
    db: Arc<dyn MetaStore>,
    identity: Bytes,
}

fn mismatch() -> StoreError {
    StoreError::Backend(MISMATCH.into())
}

fn remote(error: Error, operation: &'static str) -> BlobError {
    // Never send request URLs, response bodies, credentials or paths into logs.
    match error {
        Error::NotFound { .. } => BlobError::NotFound,
        Error::PermissionDenied { .. } | Error::Unauthenticated { .. } => {
            BlobError::Unavailable("access denied by S3")
        }
        _ => BlobError::Unavailable(operation),
    }
}

async fn verify_marker(
    objects: &dyn ObjectStore,
    path: &Path,
    id: &Bytes,
) -> Result<(), BlobError> {
    let result = objects.get(path).await.map_err(|e| match e {
        Error::NotFound { .. } => BlobError::Config(MISMATCH),
        _ => remote(e, "reading the S3 volume marker"),
    })?;
    if result.meta.size != id.len() as u64
        || result
            .bytes()
            .await
            .map_err(|e| remote(e, "reading the S3 volume marker"))?
            != *id
    {
        return Err(BlobError::Config(MISMATCH));
    }
    Ok(())
}

impl S3BlobStore {
    pub(crate) async fn open(
        cfg: &S3Config,
        db: Arc<dyn MetaStore>,
    ) -> Result<Self, StorageOpenError> {
        cfg.validate()?;
        Self::attach(cfg, db, Arc::new(cfg.client().await?)).await
    }

    /// Persist an intent before the conditional create. On a restart, only
    /// that same database may finish writing its marker to that exact prefix.
    /// Once active, a missing marker is always an error, never recreated.
    async fn attach(
        cfg: &S3Config,
        db: Arc<dyn MetaStore>,
        objects: Arc<dyn ObjectStore>,
    ) -> Result<Self, StorageOpenError> {
        Self::attach_at(cfg, db, objects, volume::ID.into(), false).await
    }

    pub(crate) async fn named(
        cfg: &S3Config,
        db: Arc<dyn MetaStore>,
        volume_key: Vec<u8>,
        active: bool,
    ) -> Result<Self, StorageOpenError> {
        cfg.validate()?;
        let objects = Arc::new(cfg.client().await?);
        let mut store =
            Self::attach_at(cfg, db, objects.clone(), volume_key.into(), active).await?;
        store.native = Some(Arc::new(native::Wire::new(cfg, objects).await?));
        Ok(store)
    }

    async fn attach_at(
        cfg: &S3Config,
        db: Arc<dyn MetaStore>,
        objects: Arc<dyn ObjectStore>,
        volume_key: Arc<[u8]>,
        active: bool,
    ) -> Result<Self, StorageOpenError> {
        let prefix = Path::from(cfg.prefix.as_str());
        let marker = prefix.clone().join(MARKER);
        let scope = blake3::hash(
            format!(
                "{}\n{}\n{}\n{}",
                cfg.endpoint.as_deref().unwrap_or_default(),
                cfg.region,
                cfg.bucket,
                cfg.prefix
            )
            .as_bytes(),
        );
        let key = volume_key.clone();
        let current = run_read(db.clone(), move |tx| tx.get(Table::Host, &key)).await?;
        let record = if let Some(v) = current {
            v
        } else {
            if active {
                return Err(mismatch().into());
            }
            let occupied = objects
                .list(Some(&prefix))
                .next()
                .await
                .transpose()
                .map_err(|e| remote(e, "checking the initial S3 prefix"))?
                .is_some();
            let id = crate::ids::random_bytes::<32>()
                .map_err(|_| StoreError::Backend("cannot generate S3 volume id".into()))?;
            let pending = [PENDING, scope.as_bytes(), &id].concat();
            let key = volume_key.clone();
            run_write(db.clone(), move |tx| {
                if let Some(v) = tx.get(Table::Host, &key)? {
                    return Ok(v);
                }
                if occupied || (&*key == volume::ID && !volume::empty(tx)?) {
                    return Err(mismatch());
                }
                tx.put(Table::Host, &key, &pending)?;
                Ok(pending.clone())
            })
            .await?
        };
        let identity = if let Some(bytes) = record.strip_prefix(PENDING) {
            if bytes.len() != 64 || &bytes[..32] != scope.as_bytes() {
                return Err(mismatch().into());
            }
            let identity = Bytes::from([TAG, &bytes[32..]].concat());
            match objects
                .put_opts(&marker, identity.clone().into(), PutMode::Create.into())
                .await
            {
                Ok(_) | Err(Error::AlreadyExists { .. } | Error::Precondition { .. }) => {}
                Err(e) => return Err(remote(e, "creating the S3 volume marker").into()),
            }
            verify_marker(objects.as_ref(), &marker, &identity).await?;
            let active = identity.clone();
            let key = volume_key.clone();
            run_write(db.clone(), move |tx| {
                let current = tx.get(Table::Host, &key)?.ok_or_else(mismatch)?;
                if current == active {
                    return Ok(());
                }
                if current != record {
                    return Err(mismatch());
                }
                tx.put(Table::Host, &key, &active)
            })
            .await?;
            identity
        } else {
            if record.len() != TAG.len() + 32 || !record.starts_with(TAG) {
                return Err(mismatch().into());
            }
            let identity = Bytes::from(record);
            verify_marker(objects.as_ref(), &marker, &identity).await?;
            identity
        };
        Ok(Self {
            native: None,
            objects,
            prefix,
            db,
            identity,
            slots: Arc::new(Semaphore::new(cfg.max_requests)),
            marker,
            volume_key,
            bulk_delete: cfg.bulk_delete,
        })
    }

    pub(crate) fn for_space(&self, space: &[u8; 16]) -> Self {
        Self {
            prefix: self.prefix.clone().join("spaces").join(hex::encode(space)),
            ..self.clone()
        }
    }

    fn path(&self, key: BlobKey) -> Path {
        let hex = key.to_hex();
        self.prefix
            .clone()
            .join("objects")
            .join(&hex[..3])
            .join(hex)
    }

    async fn permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, BlobError> {
        self.slots
            .acquire()
            .await
            .map_err(|_| BlobError::Unavailable("S3 concurrency limit"))
    }
}

impl BlobStore for S3BlobStore {
    fn shared(&self) -> bool {
        true
    }

    fn check(&self) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            let key = self.volume_key.clone();
            let id = run_read(self.db.clone(), move |tx| tx.get(Table::Host, &key))
                .await
                .map_err(|_| BlobError::Unavailable("checking S3 attachment"))?;
            if id.as_deref() != Some(self.identity.as_ref()) {
                return Err(BlobError::Config(MISMATCH));
            }
            let _slot = self.permit().await?;
            verify_marker(self.objects.as_ref(), &self.marker, &self.identity).await
        })
    }

    fn put(&self, key: BlobKey, data: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            let _slot = self.permit().await?;
            let path = self.path(key);
            match self
                .objects
                .put_opts(&path, data.clone().into(), PutMode::Create.into())
                .await
            {
                Ok(_) => Ok(()),
                // A timed-out PUT may already have succeeded. Accept an
                // identical retry, never an overwrite or a mismatched object.
                Err(Error::AlreadyExists { .. } | Error::Precondition { .. }) => {
                    let existing = self
                        .objects
                        .get(&path)
                        .await
                        .map_err(|e| remote(e, "checking a repeated PUT"))?;
                    if existing.meta.size == data.len() as u64
                        && existing
                            .bytes()
                            .await
                            .map_err(|e| remote(e, "checking a repeated PUT"))?
                            == data
                    {
                        Ok(())
                    } else {
                        Err(BlobError::Config("conflicting immutable S3 object"))
                    }
                }
                Err(e) => Err(remote(e, "writing ciphertext")),
            }
        })
    }

    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>> {
        Box::pin(async move {
            let end = offset.checked_add(len).ok_or(BlobError::Range)?;
            if len == 0 {
                let size = self.len(key).await?.ok_or(BlobError::NotFound)?;
                return if offset <= size {
                    Ok(Bytes::new())
                } else {
                    Err(BlobError::Range)
                };
            }
            let _slot = self.permit().await?;
            let path = self.path(key);
            let opts = GetOptions::new().with_range(Some(offset..end));
            let result = match self.objects.get_opts(&path, opts).await {
                Ok(v) => v,
                Err(Error::NotFound { .. }) => return Err(BlobError::NotFound),
                Err(err) => {
                    // Some services report a 416 for a start past EOF. Do not
                    // add a HEAD round trip to the successful read path.
                    if self.objects.head(&path).await.is_ok_and(|m| end > m.size) {
                        return Err(BlobError::Range);
                    }
                    return Err(remote(err, "reading ciphertext"));
                }
            };
            if end > result.meta.size || result.range != (offset..end) {
                return Err(BlobError::Range);
            }
            let bytes = result
                .bytes()
                .await
                .map_err(|e| remote(e, "streaming ciphertext"))?;
            if bytes.len() as u64 != len {
                return Err(BlobError::Unavailable("short S3 range read"));
            }
            Ok(bytes)
        })
    }

    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        Box::pin(async move {
            let _slot = self.permit().await?;
            match self.objects.head(&self.path(key)).await {
                Ok(m) => Ok(Some(m.size)),
                Err(Error::NotFound { .. }) => Ok(None),
                Err(e) => Err(remote(e, "checking ciphertext")),
            }
        })
    }

    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            let _slot = self.permit().await?;
            match self.objects.delete(&self.path(key)).await {
                Ok(()) | Err(Error::NotFound { .. }) => Ok(()),
                Err(e) => Err(remote(e, "deleting ciphertext")),
            }
        })
    }

    fn bulk_delete(&self) -> Option<&dyn super::BulkDelete> {
        self.bulk_delete.then_some(self)
    }
}

impl super::BulkDelete for S3BlobStore {
    fn delete_many(&self, keys: Vec<BlobKey>) -> BoxFut<'_, Vec<BlobKey>> {
        Box::pin(async move {
            use futures_util::{FutureExt, stream};
            use std::{collections::HashMap, panic::AssertUnwindSafe};
            // Each call owns one request permit and fits in one DeleteObjects
            // request. Match successful replies by path, never by position.
            let mut pending: HashMap<_, _> =
                keys.into_iter().map(|key| (self.path(key), key)).collect();
            if pending.is_empty() || pending.len() > 1000 {
                return Vec::new();
            }
            let Ok(_slot) = self.permit().await else {
                return Vec::new();
            };
            let paths: Vec<_> = pending.keys().cloned().map(Ok).collect();
            let delete = async {
                let mut deleted = Vec::with_capacity(pending.len());
                let mut results = self.objects.delete_stream(stream::iter(paths).boxed());
                while let Some(result) = results.next().await {
                    if let Ok(path) = result
                        && let Some(key) = pending.remove(&path)
                    {
                        deleted.push(key);
                    }
                }
                deleted
            };
            // A malformed provider reply can panic inside the S3 client's
            // key mapping. Keep the periodic worker alive and retry safely.
            AssertUnwindSafe(delete)
                .catch_unwind()
                .await
                .unwrap_or_default()
        })
    }
}

#[cfg(test)]
mod tests;
