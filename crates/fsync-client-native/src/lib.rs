//! Sync native host glue (`docs/impl/decisions/client.md` C-19).
//!
//! [`native_host`] enables transfer workers automatically. Pass [`file_source`]
//! directly to [`fsync_client::Space::put`] to stream a local file. For a
//! selection, use [`fsync_client::Space::put_many`] and [`save_files`].
//!
//! ```no_run
//! use fsync_client::Space;
//! use fsync_client_native::{file_source, save_file, FileMode};
//!
//! async fn copy(space: &Space) -> Result<(), Box<dyn std::error::Error>> {
//!     let source = file_source("recording.flac").await?;
//!     let node = space.put("/Music/recording.flac", source, Default::default()).await?;
//!     space.flush().await?;
//!     save_file(node.read(None), "copy.flac", FileMode::CreateNew).await?;
//!     Ok(())
//! }
//! ```
//!
//! - [`ReqwestTransport`]: HTTP over reqwest + rustls, never following redirects (C-19.1).
//! - [`WsConnection`]: the realtime WebSocket over tokio-tungstenite (C-19.2).
//! - [`FileStore`]: the durable file-backed `LocalStore` with an exclusive lock, an
//!   append-only checked KV log and atomically renamed blobs (C-19.3).
//! - [`NativeClock`]: system time and tokio timers (C-19.4).
//! - [`NativeHandle`]: a `Send + Sync` handle running the `!Send` client on its own thread
//!   (C-19.5).
//! - [`DevIssuerTokens`]: ID tokens from the single-node server's bundled dev issuer, used by
//!   the `fsync` CLI (C-19.6).
//! - [`conformance`]: the `LocalStore` conformance suite, run against [`FileStore`] and the
//!   core's `MemoryStore`.
#![forbid(unsafe_code)]
#![allow(async_fn_in_trait)]
#![warn(missing_docs)]

mod clock;
pub mod conformance;
mod dev_oidc;
mod error;
mod files;
mod handle;
#[cfg(feature = "oidc")]
mod oidc;
mod realtime;
pub mod store;
mod transport;
mod workers;

#[cfg(test)]
mod tests;

pub use clock::NativeClock;
pub use dev_oidc::DevIssuerTokens;
pub use error::NativeError;
pub use files::{
    FileMode, Writer, file_source, file_source_handle, save_document, save_file, save_files,
};
pub use handle::{IdTokenSourceSend, NativeHandle};
#[cfg(feature = "oidc")]
pub use oidc::LoopbackLogin;
pub use realtime::{DEFAULT_MAX_MESSAGE_BYTES, SUBPROTOCOL, WsConnection};
pub use store::{FileStore, FileStoreOptions, FileStoreStats};
pub use transport::{
    CONNECT_TIMEOUT_MS, DEFAULT_MAX_RESPONSE_BYTES, ReqwestTransport, TransportOptions,
};
pub use workers::with_native_transfers;

use fsync_client::{Host, SyncConfig};

/// The native host: [`ReqwestTransport`], [`FileStore`] at `data_dir` and [`NativeClock`]
/// (C-2.9). Must be called inside a tokio runtime context only if the caller wants to use
/// the result there; construction itself does no I/O besides opening the store.
pub fn native_host(data_dir: impl AsRef<std::path::Path>) -> Result<Host, NativeError> {
    let transport = ReqwestTransport::new()?;
    let store = FileStore::open(data_dir)?;
    Ok(with_native_transfers(Host::new(
        transport,
        store,
        NativeClock,
    )))
}

/// Opens a `Sync` over [`native_host`] (C-2.9: drive it on a current-thread runtime inside a
/// `tokio::task::LocalSet`, with `sync.run()` spawned via `spawn_local`).
pub async fn open_native(
    config: SyncConfig,
    data_dir: impl AsRef<std::path::Path>,
) -> Result<fsync_client::Sync, NativeError> {
    let host = native_host(data_dir)?;
    Ok(fsync_client::Sync::open(config, host).await?)
}
