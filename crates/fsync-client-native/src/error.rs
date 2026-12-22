//! Errors of the native host glue.

use fsync_client::StoreError;

/// Failures of [`ReqwestTransport`](crate::ReqwestTransport) construction, the
/// [`NativeHandle`](crate::NativeHandle) and the dev-issuer token source.
#[derive(Debug, thiserror::Error)]
pub enum NativeError {
    /// The HTTP client could not be built.
    #[error("http client: {0}")]
    Http(String),
    /// The local store failed to open.
    #[error("store: {0}")]
    Store(#[from] StoreError),
    /// The client core failed (e.g. `Sync::open`).
    #[error("client: {0}")]
    Client(#[from] fsync_client::Error),
    /// The runtime or the client thread could not be started.
    #[error("runtime: {0}")]
    Runtime(String),
    /// The client thread has stopped (after `shutdown`, or it panicked).
    #[error("the client thread has stopped")]
    Shutdown,
    /// A sign-in step failed (dev issuer).
    #[error("sign-in: {0}")]
    SignIn(String),
}
