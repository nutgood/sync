//! Publish with the library's sharing policy. Staging stays private, including
//! when the export's group and default ACL grant access to other applications.
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, UNIX_EPOCH};

use rustix::fs::{self, Gid, Mode, Uid, XattrFlags};
use rustix::io::Errno;

use super::config::Mapping;
use super::error::{Fault, Result};

const ACCESS: &[u8] = b"system.posix_acl_access";
const DEFAULT: &[u8] = b"system.posix_acl_default";
const ATTR_ERROR: &str = "The server could not preserve the file’s sharing settings. Save a copy or ask the host to check folder permissions.";

fn attr(f: &File, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let len = match fs::fgetxattr_query(f, key) {
        Ok(n) => n,
        Err(Errno::NODATA | Errno::OPNOTSUPP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if len > 65536 {
        return Err(Fault::Bad(ATTR_ERROR));
    }
    let mut bytes = vec![0; len.max(1)];
    let actual = fs::fgetxattr(f, key, bytes.as_mut_slice())?;
    bytes.truncate(actual);
    Ok(Some(bytes))
}
fn keys(f: &File) -> Result<Vec<Vec<u8>>> {
    let mut bytes = vec![0; 65536];
    let n = match fs::flistxattr(f, bytes.as_mut_slice()) {
        Ok(n) => n,
        Err(Errno::OPNOTSUPP) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(bytes[..n]
        .split(|b| *b == 0)
        .filter(|key| key.starts_with(b"user."))
        .map(Vec::from)
        .collect())
}

fn set(f: &File, key: &[u8], value: Option<&[u8]>) -> Result<()> {
    if let Some(bytes) = value {
        fs::fsetxattr(f, key, bytes, XattrFlags::empty()).map_err(|_| Fault::Bad(ATTR_ERROR))?;
    } else if attr(f, key)?.is_some() {
        fs::fremovexattr(f, key).map_err(|_| Fault::Bad(ATTR_ERROR))?;
    }
    Ok(())
}

fn apply_owner(file: &File, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
    let current = file.metadata()?;
    let user = uid.filter(|v| *v != current.uid());
    let group = gid.filter(|v| *v != current.gid());
    if user.is_some() || group.is_some() {
        if user == Some(u32::MAX) || group == Some(u32::MAX) {
            return Err(Fault::Bad(ATTR_ERROR));
        }
        fs::fchown(file, user.map(Uid::from_raw), group.map(Gid::from_raw))
            .map_err(|_| Fault::Bad(ATTR_ERROR))?;
    }
    Ok(())
}

/// Do not transfer executable privileges or service-managed labels from an
/// arbitrary external file onto uploaded content. Copy ordinary user xattrs
/// (including user.DOSATTRIB) and the POSIX access ACL on replacements.
pub(super) fn inherit(
    mapping: &Mapping,
    file: &File,
    parent: &File,
    old: Option<&File>,
) -> Result<()> {
    let folder = file.metadata()?.is_dir();
    for name in keys(file)? {
        set(file, &name, None)?;
    }
    if let Some(previous) = old {
        let md = previous.metadata()?;
        if md.mode() & 0o6000 != 0 || attr(previous, b"security.capability")?.is_some() {
            return Err(Fault::Bad(
                "A privileged file cannot be replaced through Sync.",
            ));
        }
        apply_owner(
            file,
            mapping.preserve_owner.then_some(md.uid()),
            Some(md.gid()),
        )?;
        for name in keys(previous)? {
            let value = attr(previous, &name)?.ok_or(Fault::Conflict)?;
            set(file, &name, Some(&value))?;
        }
        set(file, ACCESS, attr(previous, ACCESS)?.as_deref())?;
        fs::fchmod(file, Mode::from_bits_retain(md.mode() & 0o777))?;
    } else {
        let parent_md = parent.metadata()?;
        let setgid = parent_md.mode() & 0o2000 != 0;
        let gid = mapping.gid.or_else(|| setgid.then_some(parent_md.gid()));
        apply_owner(file, None, gid)?;
        let default = attr(parent, DEFAULT)?;
        set(file, ACCESS, default.as_deref())?;
        if folder {
            set(file, DEFAULT, default.as_deref())?;
        }
        let mode = if folder {
            mapping.dir_mode.unwrap_or(0o700 | parent_md.mode() & 0o070)
        } else {
            mapping
                .file_mode
                .unwrap_or(0o600 | parent_md.mode() & 0o060)
        };
        // POSIX default ACL entries are limited by the creation mode.
        let mode = if default.is_some() {
            mode & file.metadata()?.mode()
        } else {
            mode
        };
        let mode = mode | if folder && setgid { 0o2000 } else { 0 };
        fs::fchmod(file, Mode::from_bits_retain(mode))?;
        if file.metadata()?.mode() & 0o2777 != mode {
            return Err(Fault::Bad(ATTR_ERROR));
        }
    }
    file.sync_all()?;
    Ok(())
}

pub(super) fn modified(file: &File, ms: i64) -> Result<()> {
    let dt = Duration::from_millis(ms.unsigned_abs());
    let time = if ms < 0 {
        UNIX_EPOCH.checked_sub(dt)
    } else {
        UNIX_EPOCH.checked_add(dt)
    };
    file.set_modified(time.ok_or(Fault::Bad("Unsupported modification time."))?)?;
    Ok(())
}
