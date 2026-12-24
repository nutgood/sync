use crate::error::ApiError;
use fsync_proto::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub(super) enum Fault {
    #[error("{0}")]
    Bad(&'static str),
    #[error("item does not exist")]
    Missing,
    #[error("changed outside this request")]
    Conflict,
    #[error("insufficient storage")]
    Full,
    #[error("too many active filesystem copies")]
    Busy,
    #[error("the filesystem is not ready")]
    Offline,
    #[error("index: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("filesystem operation: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid storage state: {0}")]
    State(&'static str),
}

impl Fault {
    pub(super) fn cannot_link(&self) -> bool {
        matches!(self,Self::Io(e) if matches!(e.kind(),std::io::ErrorKind::PermissionDenied|std::io::ErrorKind::Unsupported))
    }
    pub(super) fn permission(&self) -> bool {
        use std::io::ErrorKind;
        matches!(self,Self::Io(e) if matches!(e.kind(),ErrorKind::PermissionDenied|ErrorKind::ReadOnlyFilesystem))
    }
}

pub(super) type Result<T> = std::result::Result<T, Fault>;

impl From<rustix::io::Errno> for Fault {
    fn from(e: rustix::io::Errno) -> Self {
        use rustix::io::Errno;
        match e {
            Errno::EXIST | Errno::NOTEMPTY | Errno::NOTDIR | Errno::ISDIR | Errno::LOOP => {
                Self::Conflict
            }
            Errno::NOENT => Self::Missing,
            Errno::NOSPC | Errno::DQUOT => Self::Full,
            Errno::XDEV => Self::Bad("This action crosses a filesystem boundary."),
            _ => Self::Io(e.into()),
        }
    }
}

impl From<Fault> for ApiError {
    fn from(e: Fault) -> Self {
        match e {
            Fault::Bad(s) => Self::invalid(s),
            Fault::Missing => Self::not_found(),
            Fault::Conflict => Self::with_detail(
                ErrorCode::HeadConflict,
                "This item changed or the name is already taken. Refresh before trying again.",
            ),
            Fault::Full => Self::new(ErrorCode::QuotaExceeded),
            Fault::Io(ref io)
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                ) =>
            {
                Self::new(ErrorCode::QuotaExceeded)
            }
            Fault::Busy => Self::unavailable().retry_after(1),
            Fault::Offline => Self::new(ErrorCode::Unavailable),
            Fault::Db(_) | Fault::State(_) => Self::internal(e),
            Fault::Io(ref io)
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                Self::invalid(
                    "The host could not change this file or folder. Check the server's filesystem permissions.",
                )
            }
            Fault::Io(io) => {
                tracing::warn!(reason=?io.kind(),"native filesystem request failed");
                Self::new(ErrorCode::Unavailable)
            }
        }
    }
}

pub(super) fn token() -> Result<String> {
    crate::ids::random_bytes::<16>()
        .map(hex::encode)
        .map_err(|_| Fault::State("random source unavailable"))
}
pub(super) fn valid_token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|v| v.is_ascii_hexdigit())
}
