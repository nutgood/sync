use crate::error::ApiError;
use fsync_proto::ErrorCode;

// Refusals with a remedy of their own. Each has a stable name at the end of
// the problem type, so a client can explain it without parsing the text.
pub(super) const OWNER: &str = "The server could not preserve the file’s owner or group. Save a copy or ask the host to check the library’s ownership settings.";
pub(super) const RESTORE_OWNER: &str = "This file cannot be moved to Trash because the server cannot restore it with its current owner.";
pub(super) const ATTRIBUTES: &str = "The server could not preserve the file’s sharing settings. Save a copy or ask the host to check folder permissions.";
pub(super) const INHERITED: &str =
    "Cannot create an item here without bypassing inherited NFS permissions.";
pub(super) const PRIVILEGED: &str = "A privileged file cannot be replaced through Sync.";
pub(super) const IGNORED: &str = "This name is excluded by the library's ignore rules.";
pub(super) const UNSUPPORTED: &str =
    "This folder contains unsupported entries. Move those entries outside it first.";
pub(super) const TOO_MANY: &str =
    "This directory has more than 250,000 entries. Split it into smaller folders.";
pub(super) const TOO_DEEP: &str = "Directory nesting exceeds 256 levels.";
pub(super) const INTO_ITSELF: &str = "Cannot move a folder into itself.";
pub(super) const INCOMPLETE: &str = "A complete snapshot of this folder is unavailable.";
const DENIED: &str =
    "The host could not change this file or folder. Check the server's filesystem permissions.";

fn refusal(detail: &str) -> Option<&'static str> {
    Some(match detail {
        OWNER | RESTORE_OWNER => "file_owner",
        ATTRIBUTES | INHERITED | PRIVILEGED => "file_permissions",
        IGNORED => "ignored_name",
        UNSUPPORTED => "unsupported_entries",
        TOO_MANY => "too_many_entries",
        TOO_DEEP => "too_deep",
        INTO_ITSELF => "folder_in_itself",
        INCOMPLETE => "incomplete_snapshot",
        DENIED => "host_permissions",
        _ => return None,
    })
}

fn invalid(detail: &'static str) -> ApiError {
    let error = ApiError::invalid(detail);
    match refusal(detail) {
        Some(kind) => error.kind(kind),
        None => error,
    }
}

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
    /// Large files need a comparison which must not hold the library lock.
    #[error("file contents are still being compared")]
    Unverified,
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
    /// Out of physical space, quota or history budget.
    pub(super) fn full(&self) -> bool {
        use std::io::ErrorKind;
        matches!(self, Self::Full)
            || matches!(self,Self::Io(e) if matches!(e.kind(),ErrorKind::StorageFull|ErrorKind::QuotaExceeded))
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
            Fault::Bad(s) => invalid(s),
            Fault::Missing => Self::not_found(),
            Fault::Conflict => Self::with_detail(
                ErrorCode::HeadConflict,
                "This item changed or the name is already taken. Refresh before trying again.",
            ),
            Fault::Full => Self::new(ErrorCode::QuotaExceeded),
            Fault::Io(_) if e.full() => Self::new(ErrorCode::QuotaExceeded),
            Fault::Busy | Fault::Unverified => Self::unavailable().retry_after(1),
            Fault::Offline => Self::new(ErrorCode::Unavailable),
            Fault::Db(_) | Fault::State(_) => Self::internal(e),
            Fault::Io(ref io)
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                invalid(DENIED)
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
