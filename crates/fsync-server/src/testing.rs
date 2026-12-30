//! Testing hooks (server.md S-16), `feature = "testing"` only.
//!
//! [`TestServer`] runs the real server in-process on an ephemeral loopback port with an
//! [`OffsetClock`] (shared with clients through `offset_handle()`), a [`MemoryMailer`], a
//! [`StaticManifestFetcher`], the dev issuer with its test token endpoint, a test
//! metering key, and the periodic workers disabled (tests call `run_maintenance_once`).

use std::sync::Arc;

use fsync_crypto::secret::KeySeed;
use fsync_crypto::sig::SigKeyPair;
use fsync_proto::api::{AppManifest, GrantSigned, LogAppendResponse};
use fsync_proto::codec::Encode;
use fsync_proto::json::b64_encode;
use serde_json::Value;

pub use crate::clock::OffsetClock;
use crate::config::{Config, MeteringKey};
use crate::error::{ApiError, ApiResult};
#[cfg(target_os = "linux")]
pub use crate::filesystem::emulated::{Emulated, emulate};
use crate::mail::MemoryMailer;
use crate::nsmanifest::{StaticManifestFetcher, manifest_url, parse_manifest};
use crate::store::tables::{self, NsRow};
use crate::store::{Dir, KeyRange, run_read, run_write};
use crate::workers::Workers;
use crate::{JwksVerifier, Server, ServerDeps, StartError, oidc_dev};

/// `key_id` of the test metering key (S-16).
pub const TEST_METERING_KEY_ID: &str = "fsync-test";

/// The test metering key pair (deterministic, test only).
pub fn test_metering_key() -> SigKeyPair {
    SigKeyPair::from_seed(&KeySeed::from_bytes([0x7e; 32]))
}

/// Options of [`TestServer::start`] (S-16).
#[derive(Clone, Debug)]
pub struct TestOptions {
    pub initial_offset_ms: i64,
    pub rate_limits: bool,
    pub truncation: bool,
    /// Run actual scheduled workers and leader election in lifecycle tests.
    pub start_workers: bool,
    /// Base configuration; `listen`, `public_url`, `data_dir`, the dev issuer, workers
    /// and rate limits are overridden.
    pub config: Option<Config>,
}

impl Default for TestOptions {
    fn default() -> Self {
        TestOptions {
            initial_offset_ms: 0,
            rate_limits: false,
            truncation: true,
            start_workers: false,
            config: None,
        }
    }
}

/// An in-process server on `http://127.0.0.1:<ephemeral>`.
pub struct TestServer {
    /// Equal to the discovery `api`.
    pub url: String,
    pub clock: Arc<OffsetClock>,
    pub mailer: Arc<MemoryMailer>,
    pub manifests: Arc<StaticManifestFetcher>,
    pub workers: Workers,
    pub data_dir: tempfile::TempDir,
    server: Server,
    issuer: Arc<oidc_dev::DevIssuer>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

impl TestServer {
    /// Starts a server. Panics on failure (test helper); see [`TestServer::try_start`].
    pub async fn start(opts: TestOptions) -> TestServer {
        match Self::try_start(opts).await {
            Ok(s) => s,
            Err(e) => panic!("TestServer failed to start: {e}"),
        }
    }

    pub async fn try_start(opts: TestOptions) -> Result<TestServer, StartError> {
        Self::with_blob_layer(opts, |store| store).await
    }

    /// Decorate the real backend to exercise failure, delay and recovery in
    /// the full authenticated streaming path.
    pub async fn with_blob_layer(
        opts: TestOptions,
        layer: impl FnOnce(Arc<dyn crate::BlobStore>) -> Arc<dyn crate::BlobStore>,
    ) -> Result<TestServer, StartError> {
        let data_dir = tempfile::tempdir().map_err(|e| StartError::Storage(e.into()))?;
        Self::listen(opts, data_dir, 0, layer).await
    }

    /// Reopen the same disposable store and issuer on the original port.
    /// Drop all connections and in-memory state before starting a new server.
    pub async fn restart(mut self, opts: TestOptions) -> Result<TestServer, StartError> {
        let port = self.server.state().cfg.listen.port();
        let scratch = tempfile::tempdir().map_err(|e| StartError::Storage(e.into()))?;
        let data_dir = std::mem::replace(&mut self.data_dir, scratch);
        self.shutdown().await;
        Self::listen(opts, data_dir, port, |store| store).await
    }

    async fn listen(
        opts: TestOptions,
        data_dir: tempfile::TempDir,
        port: u16,
        layer: impl FnOnce(Arc<dyn crate::BlobStore>) -> Arc<dyn crate::BlobStore>,
    ) -> Result<TestServer, StartError> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|e| StartError::Storage(e.into()))?;
        let addr = listener
            .local_addr()
            .map_err(|e| StartError::Storage(e.into()))?;
        let url = format!("http://127.0.0.1:{}", addr.port());
        let mut cfg = opts.config.unwrap_or_default();
        cfg.listen = addr;
        if cfg.cluster && cfg.foundationdb.enabled() && cfg.foundationdb.live_addr.is_none() {
            // Each clone of a cluster fixture needs its own loopback LIVE address.
            cfg.foundationdb.live_addr = Some(
                std::net::TcpListener::bind("127.0.0.1:0")
                    .and_then(|l| l.local_addr())
                    .map_err(|e| StartError::Storage(e.into()))?,
            );
        }
        cfg.public_url = url.clone();
        cfg.data_dir = data_dir.path().to_path_buf();
        // A cluster fixture mints tokens in the test process, but must not
        // expose independent local development issuers on the replicas.
        cfg.oidc.dev_issuer = !cfg.cluster;
        cfg.oidc.dev_test_endpoints = !cfg.cluster;
        cfg.rate_limit.enabled = opts.rate_limits;
        cfg.workers.enabled = opts.start_workers;
        cfg.truncation.enabled = opts.truncation;
        if !cfg
            .metering
            .keys
            .iter()
            .any(|k| k.key_id == TEST_METERING_KEY_ID)
        {
            cfg.metering.keys.push(MeteringKey {
                key_id: TEST_METERING_KEY_ID.into(),
                suite: 1,
                public_key: b64_encode(test_metering_key().public_key().as_bytes()),
            });
        }
        cfg.validate()?;

        let clock = OffsetClock::new(opts.initial_offset_ms);
        let mailer = Arc::new(MemoryMailer::new());
        let manifests = Arc::new(StaticManifestFetcher::new());
        let (meta, blobs) = crate::open_backends(&cfg).await?;
        let dev = Arc::new(oidc_dev::DevIssuer::load_or_create(
            &cfg.dev_issuer_key_path(),
            crate::dev_issuer_url(&cfg),
            clock.clone(),
        )?);
        let deps = ServerDeps {
            clock: clock.clone(),
            meta,
            blobs: layer(blobs),
            mailer: mailer.clone(),
            manifests: manifests.clone(),
            id_tokens: Arc::new(JwksVerifier::new(&cfg.oidc, Some(dev.clone()))?),
        };
        let server = Server::new(cfg, deps).await?;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(server.clone().serve(listener, async move {
            let _ = rx.await;
        }));
        Ok(TestServer {
            url,
            clock,
            mailer,
            manifests,
            workers: server.workers(),
            data_dir,
            server,
            issuer: dev,
            shutdown: Some(tx),
            task: Some(task),
        })
    }

    /// `== url`.
    pub fn origin(&self) -> &str {
        &self.url
    }

    pub fn server(&self) -> &Server {
        &self.server
    }

    fn dev(&self) -> &oidc_dev::DevIssuer {
        &self.issuer
    }

    /// A verified-email ID token for `client_id` `fsync-test`.
    pub fn issue_id_token(&self, email: &str) -> String {
        self.mint_id_token(email, oidc_dev::TEST_CLIENT_ID)
    }

    /// A verified-email ID token from the dev issuer (times from the server Clock).
    pub fn mint_id_token(&self, email: &str, client_id: &str) -> String {
        match self
            .dev()
            .mint(email, client_id, true, oidc_dev::ID_TOKEN_TTL_SECS, None)
        {
            Ok(t) => t,
            Err(e) => panic!("minting a test ID token: {e}"),
        }
    }

    /// Runs every worker once (`workers.run_all_once()`).
    pub async fn run_maintenance_once(&self) {
        if let Err(e) = self.workers.run_all_once().await {
            panic!("maintenance failed: {e}");
        }
    }

    /// Per-account plan override (`AccountRow.quota_override`, S-16).
    pub async fn set_account_quota(&self, account: [u8; 32], bytes: u64) {
        let r = run_write(self.server.state().meta.clone(), move |tx| {
            let k = tables::account::key(&account);
            let mut row = tables::account::T
                .get(tx, &k)?
                .ok_or_else(ApiError::not_found)?;
            row.quota_override = Some(bytes);
            tables::account::T.put(tx, &k, &row)?;
            Ok::<_, ApiError>(())
        })
        .await;
        if let Err(e) = r {
            panic!("set_account_quota: {e}");
        }
    }

    /// Installs a fetched, verified manifest for `ns` now (and serves it from the static
    /// fetcher so refreshes keep it). A `grant` whose `sig` is `"auto"` is signed with the
    /// test metering key (`key_id` defaults to [`TEST_METERING_KEY_ID`]).
    pub async fn set_namespace_policy(&self, ns: &str, manifest_json: &str) {
        let json = match sign_auto_grant(manifest_json) {
            Ok(j) => j,
            Err(e) => panic!("set_namespace_policy: {e}"),
        };
        if let Some(url) = manifest_url(ns) {
            self.manifests.set(&url, json.clone().into_bytes());
        }
        let st = self.server.state().clone();
        let ns2 = ns.to_string();
        let r = run_write(st.meta.clone(), move |tx| {
            let now = st.now_ms();
            let parsed = parse_manifest(json.as_bytes());
            let verified = parsed.as_ref().is_some_and(|p| p.manifest.namespace == ns2);
            let grant_sig_ok = parsed
                .as_ref()
                .is_some_and(|p| crate::nsmanifest::grant_valid(&st.metering, p, now));
            tables::ns_manifest::T.put(
                tx,
                &tables::ns_manifest::key(&ns2),
                &NsRow {
                    fetched_ms: Some(now),
                    attempt_ms: now,
                    manifest_json: Some(json.clone()),
                    verified,
                    grant_sig_ok,
                },
            )?;
            Ok::<_, ApiError>(())
        })
        .await;
        if let Err(e) = r {
            panic!("set_namespace_policy: {e}");
        }
    }

    /// Number of physical blobs (`blob` rows).
    pub async fn blob_count(&self) -> u64 {
        let r = run_read(self.server.state().meta.clone(), |tx| {
            let mut n = 0u64;
            let mut after: Option<Vec<u8>> = None;
            loop {
                let r = match &after {
                    Some(a) => KeyRange::after(a),
                    None => KeyRange::all(),
                };
                let keys = tables::blob::T.scan_keys(tx, r, 10_000, Dir::Asc)?;
                n += keys.len() as u64;
                if keys.len() < 10_000 {
                    return Ok::<_, ApiError>(n);
                }
                after = keys.last().cloned();
            }
        })
        .await;
        match r {
            Ok(n) => n,
            Err(e) => panic!("blob_count: {e}"),
        }
    }

    /// Stops serving and waits for the server task.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.task.take() {
            let _ = t.await;
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Replaces `grant.sig == "auto"` with a signature by the test metering key over the
/// manifest's `GrantSigned` (encoding.md E-14.6).
pub fn sign_auto_grant(manifest_json: &str) -> Result<String, String> {
    let mut v: Value = serde_json::from_str(manifest_json).map_err(|e| e.to_string())?;
    let auto = v
        .get("grant")
        .and_then(|g| g.get("sig"))
        .and_then(Value::as_str)
        == Some("auto");
    if !auto {
        return Ok(manifest_json.to_string());
    }
    if let Some(g) = v.get_mut("grant").and_then(Value::as_object_mut) {
        g.entry("key_id")
            .or_insert_with(|| Value::String(TEST_METERING_KEY_ID.into()));
        g.insert("sig".into(), Value::String(String::new()));
    }
    let m: AppManifest = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
    let signed = GrantSigned::from_manifest(&m).ok_or("grant does not parse")?;
    let sig = test_metering_key()
        .sign(GrantSigned::SIG_CTX, &[&signed.to_cbor()])
        .map_err(|e| e.to_string())?;
    v["grant"]["sig"] = Value::String(b64_encode(sig.as_bytes()));
    Ok(v.to_string())
}

/// Result of [`commit_batch`].
pub type Ack = LogAppendResponse;

/// In-process commit entry point (S-16.1; prolly-tree.md PT-13 S5, PT-11.6 W3): the code
/// path of `POST /v1/spaces/{id}/log` minus HTTP parsing and the request MAC, for a
/// synthetic session of (`session_account`, `device`).
pub async fn commit_batch(
    server: &Server,
    session_account: [u8; 32],
    device: [u8; 16],
    batch_bytes: &[u8],
) -> ApiResult<Ack> {
    crate::domain::commit::commit_batch_in_process(
        server.state(),
        session_account,
        device,
        batch_bytes,
    )
    .await
}
