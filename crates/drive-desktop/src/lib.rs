//! Native Drive worker. Swift sends commands over anonymous pipes (macOS)
//! or a private socket pair (iOS). The worker owns the local replica.
#![cfg(any(target_os = "macos", target_os = "linux", target_os = "ios"))]
#![forbid(unsafe_code)]

mod auth;
mod client;
mod cloud;
mod disk;
mod documents;
mod finder;
mod index;
mod mirror;
mod mounts;
mod worker;

pub use worker::{serve, serve_connection};

use std::io;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Message(String),
    #[error("The folder is unavailable or has changed. Reconnect the original folder.")]
    Detached,
    #[error("A file changed during sync. Drive will check again.")]
    Changed,
    #[error(transparent)]
    Text(#[from] documents::TextFault),
    /// The provider returned an account that this Drive does not accept.
    #[error("Access denied. Set up this account in Drive on the web first.")]
    Refused,
    #[error("Check your internet connection and try again.")]
    Network,
    #[error("The server returned an unexpected response.")]
    InvalidResponse,
    #[error("This Drive server needs an update.")]
    Unsupported,
    #[error("Could not access a local file. {0}")]
    Io(#[from] io::Error),
    #[error("Drive couldn't read its local index. Keep your files and restart Drive.")]
    Index(#[from] rusqlite::Error),
    #[error("Drive couldn't open the saved settings.")]
    Settings(#[from] serde_json::Error),
    #[error("Drive could not complete a local file operation.")]
    Task(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Sync(#[from] fsync_client::Error),
    #[error(
        "Drive could not open the local replica. Check disk space and close other copies of Drive."
    )]
    Native(#[from] fsync_client_native::NativeError),
}

const FULL: &str = "Your Drive is full. Free up space or cancel the blocked upload.";

impl Error {
    fn disk_full(&self) -> bool {
        use fsync_client::{Error as E, HostError, StoreError};
        use fsync_client_native::NativeError;
        match self {
            Self::Io(e) => matches!(
                e.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            ),
            Self::Index(e) => e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull),
            Self::Native(NativeError::Store(StoreError::QuotaExceeded)) => true,
            Self::Sync(e) | Self::Native(NativeError::Client(e)) => matches!(
                e,
                E::Host(HostError::StorageFull) | E::Store(StoreError::QuotaExceeded)
            ),
            _ => false,
        }
    }

    // SDK errors can include a URL, a server response or a local path. Only
    // send the UI text intended for the person operating this computer.
    fn public(&self) -> String {
        use fsync_client::Error as E;
        if self.disk_full() {
            return "Free up space on this device and try again.".into();
        }
        match self {
            Self::Sync(E::Offline) | Self::Network => "Drive is offline. Changes are kept on this device.".into(),
            Self::Sync(E::InvalidArgument(reason)) => reason.clone(),
            Self::Sync(E::UnsupportedEngine) => "Update Drive to resume syncing this space.".into(),
            Self::Sync(E::Tamper(_) | E::SpaceFaulted(_)) => "Verification failed. Sync has stopped. Keep your files and contact your administrator.".into(),
            Self::Sync(E::QuotaExceeded) => FULL.into(),
            Self::Sync(E::Server {code, ..}) if *code == fsync_client::ProtoErrorCode::QuotaExceeded => FULL.into(),
            Self::Sync(E::Server {code, ..}) => format!("Sync server returned {}.", code.as_str()),
            Self::Sync(E::KeyUnavailable) => "This device doesn’t have the key for My drive. Approve it with full access.".into(),
            Self::Sync(E::NotFound) => "This item is no longer available.".into(),
            Self::Sync(_) => "Drive couldn't complete this change. Check your connection and account.".into(),
            _ => self.to_string(),
        }
    }
}

impl From<rustix::io::Errno> for Error {
    fn from(e: rustix::io::Errno) -> Self {
        Self::Io(e.into())
    }
}

type Result<T> = std::result::Result<T, Error>;
fn message(s: impl Into<String>) -> Error {
    Error::Message(s.into())
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| message("Could not get secure random bytes."))?;
    Ok(bytes)
}
