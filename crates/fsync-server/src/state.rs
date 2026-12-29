//! Shared application state and post-commit effects (server.md S-1.3, S-2.3).
//!
//! [`AppState`] is the axum router state: cheap to clone, it holds the configuration, the
//! injected dependencies (S-1.3 `ServerDeps`), the hub, the rate limiter, the caches of
//! verified account chains and keyrings (S-8) and the worker kick handles.
//!
//! **Effects after commit (S-2.3).** A write closure never performs I/O other than the
//! store. It returns `(T, Vec<Effect>)` and [`AppState::write_effects`] applies them after
//! commit, even if the caller is gone by then. In a cluster the relay records effects in
//! the same transaction while the sequencer guard and database row locks are still held.

use std::ops::Deref;
use std::sync::Arc;

use crate::auth::idtoken::IdTokenVerifier;
use crate::blob::{BlobStore, ChunkLocks};
use crate::clock::Clock;
use crate::config::Config;
use crate::domain::state::{ChainCache, KeyringCache};
use crate::hub::{Hub, KillSelector, Notify, NotifyKind, SequencerGuard, SpaceEvent};
use crate::idempotency::IdemLocks;
use crate::mail::{Email, Mailer};
pub use crate::metrics::{StageActivity, Stages};
use crate::nsmanifest::{ManifestFetcher, MeteringKeys};
#[cfg(not(target_arch = "wasm32"))]
use crate::oidc_dev::DevIssuer;
use crate::ratelimit::RateLimiter;
use crate::store::MetaStore;
use crate::workers::{Kicks, Worker};

/// Everything a handler needs.
pub struct AppInner {
    pub pools: crate::pools::Pools,
    /// Shared between replicas. Only protects short-lived index positions.
    pub(crate) reference_cursor_key: Option<fsync_crypto::secret::AeadKey>,
    #[cfg(target_os = "linux")]
    pub(crate) filesystem: crate::filesystem::Service,
    pub cfg: Config,
    pub clock: Arc<dyn Clock>,
    pub meta: Arc<dyn MetaStore>,
    pub blobs: Arc<dyn BlobStore>,
    pub mailer: Arc<dyn Mailer>,
    pub manifests: Arc<dyn ManifestFetcher>,
    pub id_tokens: Arc<dyn IdTokenVerifier>,
    /// The bundled dev issuer (S-13.1), when enabled.
    #[cfg(not(target_arch = "wasm32"))]
    pub dev_issuer: Option<Arc<DevIssuer>>,
    pub hub: Hub,
    pub(crate) coordination: crate::cluster::Coordination,
    pub rate: RateLimiter,
    pub idem: IdemLocks,
    pub chunk_locks: ChunkLocks,
    /// Admission of upload bodies to this process's scratch disk.
    pub uploads: crate::http::storage::Uploads,
    /// Process-wide request stage timings, with no principal or object identifiers.
    pub stages: Arc<Stages>,
    /// What the host's latest readiness probe found, for the metrics listener.
    pub readiness: crate::readiness::Readiness,
    /// Limits and use of this process's realtime connections.
    pub realtime: crate::http::realtime::Realtime,
    pub(crate) commit_slots: crate::auth::commit::CommitSlots,
    /// Concurrent small object writes across all bounded commits.
    pub(crate) commit_puts: tokio::sync::Semaphore,
    /// Bounded scratch for file staging and optional parallel read-ahead.
    pub(crate) file_batches: tokio::sync::Semaphore,
    pub(crate) read_ahead: Arc<tokio::sync::Semaphore>,
    /// Reference fetches buffered in memory. Unlike read-ahead these are never held
    /// for a client that does not read.
    pub(crate) reference_reads: tokio::sync::Semaphore,
    pub chains: ChainCache,
    pub keyrings: KeyringCache,
    pub metering: Arc<MeteringKeys>,
    pub kicks: Kicks,
}

/// The router state (`Router<AppState>`).
#[derive(Clone)]
pub struct AppState(pub Arc<AppInner>);

impl Deref for AppState {
    type Target = AppInner;
    fn deref(&self) -> &AppInner {
        &self.0
    }
}

/// Something to do after a transaction committed (S-2.3).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Effect {
    /// Publish a space event (realtime pushes, long-poll wakeups).
    Space([u8; 16], SpaceEvent),
    /// `NOTIFY` to an account's connections.
    Notify([u8; 32], Notify),
    /// Close matching realtime connections (4401).
    Kill(KillSelector),
    /// Matching realtime connections re-authorize their subscriptions (AUTHZ-2).
    Reauth(KillSelector),
    /// Send an email (best effort).
    #[serde(skip)]
    Mail(Email),
    /// Wake a background worker early.
    Kick(Worker),
}

impl Effect {
    /// Shorthand for a notification.
    pub fn notify(account: [u8; 32], kind: NotifyKind, r#ref: impl Into<String>) -> Effect {
        Effect::Notify(
            account,
            Notify {
                kind,
                r#ref: r#ref.into(),
            },
        )
    }
}

impl AppState {
    /// Commits a change and its realtime effects together. Cluster relays
    /// publish dependent changes in order. Only the writing node sends mail.
    pub async fn write_effects<T, E, F>(&self, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<crate::StoreError> + Send + 'static,
        F: FnMut(&mut dyn crate::WriteTx) -> Result<(T, Vec<Effect>), E> + Send + 'static,
    {
        self.write_effects_locked(None, f).await
    }

    /// Like [`Self::write_effects`], for a change to the spaces locked by `guard`. The
    /// guard is released after the effects, in either case.
    ///
    /// The transaction cannot be recalled when the request is dropped, for example because
    /// the client disconnected. Its effects must then still follow it, in order.
    pub async fn write_effects_locked<T, E, F>(
        &self,
        guard: impl Into<Option<SequencerGuard>>,
        f: F,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<crate::StoreError> + Send + 'static,
        F: FnMut(&mut dyn crate::WriteTx) -> Result<(T, Vec<Effect>), E> + Send + 'static,
    {
        let state = self.clone();
        let guard = guard.into();
        let commit = crate::store::inherit(async move {
            let _guard = guard;
            state.commit_effects(f).await
        });
        // An embedded worker has neither disconnects nor suspended transactions.
        #[cfg(target_arch = "wasm32")]
        return commit.await;
        #[cfg(not(target_arch = "wasm32"))]
        crate::runtime::spawn(commit).await.unwrap_or_else(|e| {
            Err(E::from(crate::StoreError::Backend(format!(
                "commit task: {e}"
            ))))
        })
    }

    async fn commit_effects<T, E, F>(&self, mut f: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<crate::StoreError> + Send + 'static,
        F: FnMut(&mut dyn crate::WriteTx) -> Result<(T, Vec<Effect>), E> + Send + 'static,
    {
        let shared = self.cfg.cluster;
        let (value, local, queued) = crate::run_write(self.meta.clone(), move |tx| {
            let (value, mut effects) = f(tx)?;
            let queued = shared && crate::cluster::enqueue(tx, &mut effects)?;
            Ok::<_, E>((value, effects, queued))
        })
        .await?;
        if queued {
            self.coordination.wake.notify_one();
        }
        self.apply_effects(local).await;
        Ok(value)
    }

    /// Runs effects in order. Mail failures are logged, never returned (S-14).
    pub async fn apply_effects(&self, effects: Vec<Effect>) {
        for e in effects {
            match e {
                Effect::Space(s, ev) => self.hub.publish_space(s, ev),
                Effect::Notify(a, n) => self.hub.notify(a, n),
                Effect::Kill(sel) => {
                    self.hub.kill(sel);
                }
                Effect::Reauth(sel) => {
                    self.hub.reauth(sel);
                }
                Effect::Mail(m) => {
                    let to = m.to.clone();
                    if let Err(err) = self.mailer.send(m).await {
                        tracing::warn!(%to, "sending mail failed: {err}");
                    }
                }
                Effect::Kick(w) => self.kicks.kick(w),
            }
        }
    }

    /// Configured library roles for an operator account detail view.
    /// Uses in-memory configuration only. No mount access or host paths.
    pub fn filesystem_spaces(&self, account: &[u8; 32]) -> Vec<fsync_proto::filesystem::Space> {
        #[cfg(target_os = "linux")]
        {
            self.filesystem.list(account)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = account;
            Vec::new()
        }
    }

    /// Current time (S-2.1).
    pub fn now_ms(&self) -> crate::clock::Ms {
        self.clock.now_ms()
    }
}
