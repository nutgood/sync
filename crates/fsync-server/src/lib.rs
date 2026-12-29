//! Sync server (server.md).
//!
//! - Storage: [`store`] (the transactional [`store::MetaStore`] of spec 3.1, keyspace
//!   S-4, SQLite S-5), [`blob`] (spec 3.1 blob store, local files S-6), [`clock`] (S-2.1),
//!   [`ids`] (S-2.2), [`config`] (S-15).
//! - HTTP core: [`http`] (router S-10.0, CORS, `Date`, rate limits, idempotency),
//!   [`auth`] (principals, request MAC, sessions, ID tokens, links), [`error`] (Problem
//!   documents), [`oidc_dev`] (bundled dev issuer), [`nsmanifest`] (namespaces), [`mail`],
//!   [`hub`] (sequencers, buses, connections), [`workers`] (S-12), [`domain`] (S-9).
//! - [`Server`] / [`ServerDeps`] (S-1.3); [`testing`] behind `feature = "testing"`.
#![forbid(unsafe_code)]

pub mod blob;
pub mod clock;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // No replica supervisor in a worker.
mod cluster;
pub mod config;
pub mod ids;
pub mod store;

pub mod auth;
pub mod domain;
pub mod error;
#[cfg(target_os = "linux")]
mod filesystem;
pub mod http;
pub mod hub;
pub mod idempotency;
pub mod mail;
#[cfg_attr(target_arch = "wasm32", path = "metrics/stages.rs")]
mod metrics;
pub mod nsmanifest;
#[cfg(not(target_arch = "wasm32"))]
pub mod oidc_dev;
pub mod pools;
pub mod ratelimit;
pub mod readiness;
mod runtime;
pub mod state;
pub mod workers;

#[cfg(feature = "testing")]
pub mod testing;

#[cfg(not(target_arch = "wasm32"))]
use std::net::SocketAddr;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
pub use auth::JwksVerifier;
pub use auth::{IdTokenVerifier, Principal, SessionCtx, VerifiedIdentity};
#[cfg(not(target_arch = "wasm32"))]
pub use blob::FsBlobStore;
pub use blob::{BlobError, BlobKey, BlobStore, ChunkLocks};
pub use clock::{Clock, DAY, ManualClock, Ms, OffsetClock, SystemClock};
pub use cluster::{Replica, ReplicaSample};
pub use config::{Config, ConfigError};
pub use error::{ApiError, ApiResult};
#[cfg(not(target_arch = "wasm32"))]
pub use mail::DirMailer;
pub use mail::{Email, LogMailer, Mailer, MemoryMailer};
#[cfg(not(target_arch = "wasm32"))]
pub use nsmanifest::HttpsManifestFetcher;
pub use nsmanifest::{ManifestFetcher, StaticManifestFetcher};
pub use state::{AppState, Effect};
#[cfg(not(target_arch = "wasm32"))]
pub use store::{DatabaseConfig, PostgresStore};
pub use store::{
    Dir, KeyRange, MetaStore, ReadTx, SqliteOptions, SqliteStore, StoreError, Table, TableKind,
    WriteTx, run_read, run_write,
};
pub use workers::{WorkReport, Worker, Workers};

/// Failure to start (S-1.3, S-15.3).
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Storage(#[from] StorageOpenError),
    #[error(transparent)]
    #[cfg(not(target_arch = "wasm32"))]
    DevIssuer(#[from] oidc_dev::DevIssuerError),
    #[error("ID token verifier: {0}")]
    IdTokens(#[from] auth::IdTokenError),
    #[error("manifest fetcher: {0}")]
    Fetcher(#[from] nsmanifest::FetchError),
}

/// The injected dependencies (S-1.3).
pub struct ServerDeps {
    pub clock: Arc<dyn Clock>,
    pub meta: Arc<dyn MetaStore>,
    pub blobs: Arc<dyn BlobStore>,
    pub mailer: Arc<dyn Mailer>,
    pub manifests: Arc<dyn ManifestFetcher>,
    pub id_tokens: Arc<dyn IdTokenVerifier>,
}

/// `fsync@<host of public_url>`.
#[cfg(not(target_arch = "wasm32"))]
fn mail_from(cfg: &Config) -> String {
    let rest = cfg
        .public_url
        .split_once("://")
        .map_or(cfg.public_url.as_str(), |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("localhost");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(h, _)| h)
            .to_string()
    };
    format!("fsync@{host}")
}

/// The dev issuer's URL (S-13.1).
pub fn dev_issuer_url(cfg: &Config) -> String {
    format!("{}/oidc", cfg.public_url)
}

#[cfg(not(target_arch = "wasm32"))]
impl ServerDeps {
    /// PostgreSQL or SQLite at `<data_dir>/meta.sqlite3`, files at `<data_dir>/blobs`, `SystemClock`,
    /// the mailer from config, the HTTPS manifest fetcher, and the JWKS verifier (with
    /// the in-process dev issuer when enabled) (S-1.3, S-15.3).
    pub async fn from_config(cfg: &Config) -> Result<Self, StartError> {
        let mut cfg = cfg.clone();
        cfg.validate()?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let (meta, blobs) = open_backends(&cfg).await?;
        let mailer: Arc<dyn Mailer> = match cfg.mail.kind {
            config::MailKind::Log => Arc::new(LogMailer),
            config::MailKind::Dir => Arc::new(DirMailer::new(
                cfg.mail_dir(),
                mail_from(&cfg),
                clock.clone(),
            )),
        };
        let dev = if cfg.oidc.dev_issuer {
            Some(Arc::new(oidc_dev::DevIssuer::load_or_create(
                &cfg.dev_issuer_key_path(),
                dev_issuer_url(&cfg),
                clock.clone(),
            )?))
        } else {
            None
        };
        Ok(ServerDeps {
            clock,
            meta,
            blobs,
            mailer,
            manifests: Arc::new(HttpsManifestFetcher::new()?),
            id_tokens: Arc::new(JwksVerifier::new(&cfg.oidc, dev)?),
        })
    }
}

/// The server (S-1.3).
#[derive(Clone)]
pub struct Server {
    state: AppState,
}

impl Server {
    /// Builds the application state. Loads (or creates) the dev issuer key when enabled.
    pub async fn new(mut cfg: Config, deps: ServerDeps) -> Result<Server, StartError> {
        cfg.validate()?;
        #[cfg(not(target_arch = "wasm32"))]
        let dev_issuer = if cfg.oidc.dev_issuer {
            if !cfg.public_url_is_loopback() {
                tracing::warn!(
                    "the bundled dev OIDC issuer is enabled on a non-loopback public_url;                      anyone can sign in as any email (server.md S-13.1)"
                );
            }
            Some(Arc::new(oidc_dev::DevIssuer::load_or_create(
                &cfg.dev_issuer_key_path(),
                dev_issuer_url(&cfg),
                deps.clock.clone(),
            )?))
        } else {
            None
        };
        if cfg.cluster && (deps.meta.cluster_store().is_none() || !deps.blobs.shared()) {
            return Err(StorageOpenError::Store(StoreError::Backend(
                "cluster requires shared coordination and shared objects".into(),
            ))
            .into());
        }
        #[cfg(target_os = "linux")]
        let filesystem = filesystem::Service::open(&cfg, deps.clock.clone()).await?;
        let pools = pools::Pools::open(&cfg, deps.meta.clone()).await?;
        let reference_cursor_key = if cfg.shared_refs {
            Some(
                store::run_write(deps.meta.clone(), domain::references::cursor_key)
                    .await
                    .map_err(StorageOpenError::Store)?,
            )
        } else {
            None
        };
        let inner = state::AppInner {
            pools,
            reference_cursor_key,
            #[cfg(target_os = "linux")]
            filesystem,
            // Even a single-process shared store needs admission fencing.
            coordination: cluster::Coordination::new(deps.meta.cluster_store().is_some()),
            rate: ratelimit::RateLimiter::new(&cfg.rate_limit, deps.clock.clone()),
            metering: Arc::new(nsmanifest::MeteringKeys::from_config(&cfg.metering)),
            uploads: http::storage::Uploads::new(&cfg.uploads),
            realtime: http::realtime::Realtime::new(&cfg.realtime),
            cfg,
            clock: deps.clock,
            meta: deps.meta,
            blobs: deps.blobs,
            mailer: deps.mailer,
            manifests: deps.manifests,
            id_tokens: deps.id_tokens,
            #[cfg(not(target_arch = "wasm32"))]
            dev_issuer,
            hub: hub::Hub::new(),
            idem: idempotency::IdemLocks::new(),
            chunk_locks: ChunkLocks::new(),
            // At most 64 MiB of encoded commits waiting to be processed.
            // Unlike staged uploads these are read directly into memory.
            commit_slots: auth::commit::CommitSlots::new(
                64 * 1024 * 1024 / fsync_proto::api::COMMIT_BYTES as usize,
            ),
            // Eight batches with eight PUTs used to occupy all the spool
            // slots. Preserve that I/O bound even for single-object commits.
            commit_puts: tokio::sync::Semaphore::new(64),
            file_batches: tokio::sync::Semaphore::new(8),
            read_ahead: Arc::new(tokio::sync::Semaphore::new(8)),
            reference_reads: tokio::sync::Semaphore::new(8),
            stages: Arc::default(),
            readiness: readiness::Readiness::default(),
            chains: domain::state::ChainCache::default(),
            keyrings: domain::state::KeyringCache::default(),
            kicks: workers::Kicks::default(),
        };
        Ok(Server {
            state: AppState(Arc::new(inner)),
        })
    }

    /// The complete app, including `/oidc` when the dev issuer is enabled.
    pub fn router(&self) -> axum::Router {
        http::router(self.state.clone())
    }

    /// The worker scheduler (cheap clone).
    pub fn workers(&self) -> Workers {
        Workers::new(self.state.clone())
    }

    /// The shared state (for in-process callers such as `testing`).
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Serves on `listener` until `shutdown` resolves (S-1.3). Starts the periodic
    /// workers iff `workers.enabled`. At shutdown realtime connections and long polls
    /// end at once and other requests get `shutdown_timeout_secs` to finish. A shutdown
    /// while the server still waits for admission ends that wait.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn serve(
        self,
        listener: tokio::net::TcpListener,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let router = self.router();
        self.serve_router(router, listener, shutdown).await
    }

    /// Like [`Self::serve`], for hosts adding their own UI and identity routes to
    /// [`Self::router`]. Keeps worker and connection shutdown under the same lifecycle.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn serve_router(
        self,
        app: axum::Router,
        listener: tokio::net::TcpListener,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let metrics = metrics::Listener::bind(&self.state.cfg.metrics).await?;
        let mut shutdown = Box::pin(shutdown);
        let tasks = tokio::select! {
            biased;
            () = &mut shutdown => {
                // The database may have granted the admission already.
                self.state.coordination.stop();
                if let Some(db) = self.state.meta.cluster_store() {
                    db.disconnect();
                    db.shutdown().await;
                }
                return Ok(());
            }
            tasks = cluster::start(&self.state) => tasks?,
        };
        let app = app.layer(axum::middleware::from_fn_with_state(
            self.state.clone(),
            cluster::available,
        ));
        let state = self.state.clone();
        // A streamed response may flush its headers before the first small
        // body frame is ready. Send that frame without waiting for a TCP ACK.
        use axum::serve::ListenerExt;
        let listener = listener.tap_io(|socket| {
            if let Err(error) = socket.set_nodelay(true) {
                tracing::warn!(%error, "could not disable TCP buffering");
            }
            // The kernel would otherwise queue megabytes for a client that does not read.
            // This leaves data in flight, and so throughput, unlimited.
            #[cfg(target_os = "linux")]
            if let Err(error) = socket2::SockRef::from(&*socket).set_tcp_notsent_lowat(128 << 10) {
                tracing::warn!(%error, "could not limit unsent TCP data");
            }
        });
        let app = match &metrics {
            Some(m) => m.track(app),
            None => app,
        };
        let http = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown.await;
            state.coordination.drain();
        });
        let limit = std::time::Duration::from_secs(self.state.cfg.shutdown_timeout_secs);
        let http = cluster::serve(&self.state, limit, http.into_future());
        let result = if let Some(m) = metrics {
            // Dropping the private listener also stops its active scrapes.
            tokio::select! {
                result = http => result,
                () = m.run(self.state.clone()) => unreachable!(),
            }
        } else {
            http.await
        };
        // Fence detached database work before another server can take the admission.
        if let Some(db) = self.state.meta.cluster_store() {
            db.disconnect();
        }
        drop(tasks);
        if let Some(db) = self.state.meta.cluster_store() {
            db.shutdown().await;
        }
        result
    }
}

/// Resolves on the first request to stop the process: Ctrl-C, or SIGTERM from a
/// service manager or container runtime. Handles signals from the call on, not only once
/// polled. Until then Linux discards a SIGTERM to the first process of a container, so
/// call this before any slow part of the startup. Must run inside a Tokio runtime.
#[cfg(not(target_arch = "wasm32"))]
pub fn shutdown_signal() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    let signals = {
        use tokio::signal::unix::{SignalKind, signal};
        [SignalKind::interrupt(), SignalKind::terminate()].map(|kind| {
            signal(kind)
                .inspect_err(|error| tracing::warn!(%error, "could not handle a stop signal"))
                .ok()
        })
    };
    async move {
        #[cfg(unix)]
        {
            let [interrupt, terminate] = signals.map(async |signal| match signal {
                Some(mut signal) => {
                    signal.recv().await;
                }
                None => std::future::pending().await,
            });
            tokio::select! {
                () = interrupt => {}
                () = terminate => {}
            }
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// How long abandoned blocking work may delay the exit of a stopped process. A file
/// operation on an unreachable mount might never return.
pub const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Failure to prepare the data directory (server.md S-15.3).
#[derive(Debug, thiserror::Error)]
pub enum StorageOpenError {
    #[error("data directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("metadata store: {0}")]
    Store(#[from] StoreError),
    #[error("blob store: {0}")]
    Blob(#[from] BlobError),
}

/// Open only the transactional database. Operator commands must never
/// clear temporary files while the server is running.
#[cfg(not(target_arch = "wasm32"))]
pub async fn open_metadata(cfg: &Config) -> Result<Arc<dyn MetaStore>, StoreError> {
    let db = open_database(cfg).await?;
    if let Some(s3) = &cfg.s3 {
        blob::s3::S3BlobStore::open(s3, db.clone())
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))?;
    }
    Ok(db)
}

#[cfg(not(target_arch = "wasm32"))]
async fn open_database(cfg: &Config) -> Result<Arc<dyn MetaStore>, StoreError> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || -> Result<Arc<dyn MetaStore>, StoreError> {
        cfg.validate_metadata()?;
        store::check_mount(
            &cfg.data_dir,
            cfg.database.enabled() || cfg.foundationdb.enabled(),
            cfg.require_nfs,
        )?;
        if cfg.require_nfs {
            store::check_mount(&cfg.blobs_dir(), true, true)?;
        }
        if let Some(s3) = &cfg.s3 {
            s3.validate()?;
            store::volume::check_scratch(&cfg)?;
            if s3.sqlite {
                return Ok(Arc::new(SqliteStore::open(cfg.meta_path())?));
            }
            #[cfg(feature = "foundationdb")]
            if cfg.foundationdb.enabled() {
                return Ok(Arc::new(store::FoundationStore::open(&cfg.foundationdb)?));
            }
            return Ok(Arc::new(PostgresStore::open(&cfg.database)?));
        }
        if cfg
            .data_dir
            .join("s3-scratch")
            .try_exists()
            .map_err(|e| StoreError::Backend(e.to_string()))?
        {
            return Err(StoreError::Backend(
                "S3 configuration missing for this data directory".into(),
            ));
        }
        #[cfg(feature = "foundationdb")]
        if cfg.foundationdb.enabled() {
            let db = store::FoundationStore::open(&cfg.foundationdb)?;
            store::volume::attach(&cfg, &db, false)?;
            return Ok(Arc::new(db));
        }
        if cfg.database.enabled() {
            let db = PostgresStore::open(&cfg.database)?;
            store::volume::attach(&cfg, &db, false)?;
            Ok(Arc::new(db))
        } else {
            store::volume::check_sqlite(&cfg.data_dir)?;
            Ok(Arc::new(store::volume::file_sqlite(&cfg)?))
        }
    })
    .await
    .map_err(|e| StoreError::Backend(format!("open task failed: {e}")))?
}

/// Storage part of startup (server.md S-15.3): creates `data_dir`, empties
/// `<data_dir>/tmp`, opens PostgreSQL or the default SQLite metadata store
/// and the file blob store at `<data_dir>/blobs` (emptying its `.tmp`, S-6.2).
#[cfg(not(target_arch = "wasm32"))]
pub async fn open_storage(
    cfg: &Config,
) -> Result<(Arc<dyn MetaStore>, FsBlobStore), StorageOpenError> {
    if cfg.s3.is_some() {
        return Err(BlobError::Config(
            "open_storage is for file volumes, use open_backends for S3",
        )
        .into());
    }
    tokio::fs::create_dir_all(&cfg.data_dir).await?;
    let meta = open_metadata(cfg).await?;
    reset_tmp(cfg).await?;
    let blobs = FsBlobStore::open(cfg.blobs_dir()).await?;
    Ok((meta, blobs))
}

/// Open the configured metadata and ciphertext backends. A replica's upload
/// spool is private to that replica, even when its object store is shared.
#[cfg(not(target_arch = "wasm32"))]
pub async fn open_backends(
    cfg: &Config,
) -> Result<(Arc<dyn MetaStore>, Arc<dyn BlobStore>), StorageOpenError> {
    let Some(s3) = &cfg.s3 else {
        let (meta, files) = open_storage(cfg).await?;
        return Ok((meta, Arc::new(files)));
    };
    tokio::fs::create_dir_all(&cfg.data_dir).await?;
    let meta = open_database(cfg).await?;
    let blobs = blob::s3::S3BlobStore::open(s3, meta.clone()).await?;
    reset_tmp(cfg).await?;
    Ok((meta, Arc::new(blobs)))
}

#[cfg(not(target_arch = "wasm32"))]
async fn reset_tmp(cfg: &Config) -> Result<(), StorageOpenError> {
    let tmp = cfg.tmp_dir();
    match tokio::fs::remove_dir_all(&tmp).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    tokio::fs::create_dir_all(&tmp).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// server.md S-15.3: startup creates data_dir, empties tmp/, creates blobs/ and the
    /// SQLite database.
    #[tokio::test]
    async fn open_storage_prepares_data_dir() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config {
            data_dir: d.path().join("data"),
            ..Config::default()
        };
        let (meta, blobs) = open_storage(&cfg).await.unwrap();
        assert!(cfg.meta_path().is_file());
        assert!(cfg.blobs_dir().is_dir());
        std::fs::write(cfg.tmp_dir().join("upload-1"), b"partial").unwrap();
        meta.write(&mut |tx| tx.put(Table::Blob, b"k", b"v"))
            .unwrap();
        blobs
            .put(BlobKey([1; 32]), bytes::Bytes::from_static(b"x"))
            .await
            .unwrap();
        drop((meta, blobs));
        let (meta, blobs) = open_storage(&cfg).await.unwrap();
        assert_eq!(std::fs::read_dir(cfg.tmp_dir()).unwrap().count(), 0);
        let mut v = None;
        meta.read(&mut |tx| {
            v = tx.get(Table::Blob, b"k")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(v, Some(b"v".to_vec()));
        assert_eq!(blobs.len(BlobKey([1; 32])).await.unwrap(), Some(1));
    }
}
