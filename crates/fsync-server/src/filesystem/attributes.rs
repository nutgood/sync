//! Publish with the library's sharing policy. Staging stays private, including
//! when the export's group and default ACL grant access to other applications.
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, UNIX_EPOCH};

use rustix::fs::{self, Gid, Mode, Uid, XattrFlags};
use rustix::io::Errno;

use super::config::Mapping;
use super::error::{ATTRIBUTES, Fault, INHERITED, OWNER, PRIVILEGED, Result};

const ACCESS: &[u8] = b"system.posix_acl_access";
const DEFAULT: &[u8] = b"system.posix_acl_default";
const NFS4: &[u8] = b"system.nfs4_acl";

fn attr(f: &File, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let len = match fs::fgetxattr_query(f, key) {
        Ok(n) => n,
        Err(Errno::NODATA | Errno::OPNOTSUPP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if len > 65536 {
        return Err(Fault::Bad(ATTRIBUTES));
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
        fs::fsetxattr(f, key, bytes, XattrFlags::empty()).map_err(|_| Fault::Bad(ATTRIBUTES))?;
    } else if attr(f, key)?.is_some() {
        fs::fremovexattr(f, key).map_err(|_| Fault::Bad(ATTRIBUTES))?;
    }
    Ok(())
}

// Linux exposes the ACL as an XDR array of nfsace4 (RFC 8881 §6.2.1).
// The NAS decides how inheritance and the requested creation mode interact.
// Staging outside the public parent would bypass those rules. If inheritance
// applies we must not publish a new inode with only approximated permissions.
pub(super) fn nfs_inherits(mut acl: &[u8], folder: bool) -> Result<bool> {
    fn word(input: &mut &[u8]) -> Result<u32> {
        let (bytes, rest) = input
            .split_first_chunk::<4>()
            .ok_or(Fault::Bad(ATTRIBUTES))?;
        *input = rest;
        Ok(u32::from_be_bytes(*bytes))
    }
    let count = word(&mut acl)?;
    let mut inherits = false;
    for _ in 0..count {
        let _kind = word(&mut acl)?;
        let flags = word(&mut acl)?;
        let _mask = word(&mut acl)?;
        let len = word(&mut acl)? as usize;
        let padded = len.checked_add(3).ok_or(Fault::Bad(ATTRIBUTES))? & !3;
        acl = acl.get(padded..).ok_or(Fault::Bad(ATTRIBUTES))?;
        // A directory can inherit file-only rules for its future children.
        inherits |= flags & if folder { 3 } else { 1 } != 0;
    }
    if !acl.is_empty() {
        return Err(Fault::Bad(ATTRIBUTES));
    }
    Ok(inherits)
}

fn apply_owner(file: &File, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
    let current = file.metadata()?;
    let user = uid.filter(|v| *v != current.uid());
    let group = gid.filter(|v| *v != current.gid());
    if user.is_some() || group.is_some() {
        if user == Some(u32::MAX) || group == Some(u32::MAX) {
            return Err(Fault::Bad(OWNER));
        }
        fs::fchown(file, user.map(Uid::from_raw), group.map(Gid::from_raw))
            .map_err(|_| Fault::Bad(OWNER))?;
    }
    Ok(())
}

/// Do not transfer executable privileges or service-managed labels from an
/// arbitrary external file onto uploaded content. Copy ordinary user xattrs
/// (including user.DOSATTRIB), POSIX access and NFSv4 ACLs on replacements.
pub(super) fn inherit(
    mapping: &Mapping,
    file: &File,
    parent: &File,
    old: Option<&File>,
) -> Result<()> {
    inherit_from(Some(mapping), file, parent, old)
}

/// Whether publishing here may fail for a reason other than the file's
/// contents. The common case of files owned by the API itself needs no
/// trial, which would cost an extra flush on the mount.
pub(super) fn restricted(
    mapping: &Mapping,
    staged: &File,
    parent: &File,
    old: Option<&File>,
) -> Result<bool> {
    let own = staged.metadata()?;
    let Some(old) = old else {
        let md = parent.metadata()?;
        let gid = mapping
            .gid
            .or_else(|| (md.mode() & 0o2000 != 0).then_some(md.gid()));
        return Ok(gid.is_some_and(|gid| gid != own.gid()) || attr(parent, NFS4)?.is_some());
    };
    let md = old.metadata()?;
    Ok(md.uid() != own.uid()
        || md.gid() != own.gid()
        || md.mode() & 0o6000 != 0
        || attr(old, ACCESS)?.is_some()
        || attr(old, NFS4)?.is_some()
        || attr(old, b"security.capability")?.is_some())
}

pub(super) fn inherit_from(
    mapping: Option<&Mapping>,
    file: &File,
    parent: &File,
    old: Option<&File>,
) -> Result<()> {
    let preserve_owner = mapping.is_none_or(|m| m.preserve_owner);
    let folder = file.metadata()?.is_dir();
    for name in keys(file)? {
        set(file, &name, None)?;
    }
    if let Some(previous) = old {
        let md = previous.metadata()?;
        if md.mode() & 0o6000 != 0 || attr(previous, b"security.capability")?.is_some() {
            return Err(Fault::Bad(PRIVILEGED));
        }
        apply_owner(file, preserve_owner.then_some(md.uid()), Some(md.gid()))?;
        for name in keys(previous)? {
            let value = attr(previous, &name)?.ok_or(Fault::Conflict)?;
            set(file, &name, Some(&value))?;
        }
        let access = attr(previous, ACCESS)?;
        let network = attr(previous, NFS4)?;
        set(file, ACCESS, access.as_deref())?;
        fs::fchmod(file, Mode::from_bits_retain(md.mode() & 0o777))?;
        // chmod can change NFSv4 ACEs. Restore and read back the actual
        // ordered list, including explicit denies. Fail before publication
        // if the server cannot represent it on the staged inode.
        if attr(file, NFS4)? != network {
            set(file, NFS4, network.as_deref())?;
        }
        let after = file.metadata()?;
        if after.mode() & 0o777 != md.mode() & 0o777
            || after.gid() != md.gid()
            || preserve_owner && after.uid() != md.uid()
            || attr(file, ACCESS)? != access
            || attr(file, NFS4)? != network
        {
            return Err(Fault::Bad(ATTRIBUTES));
        }
    } else {
        if let Some(acl) = attr(parent, NFS4)?
            && nfs_inherits(&acl, folder)?
        {
            return Err(Fault::Bad(INHERITED));
        }
        let parent_md = parent.metadata()?;
        let setgid = parent_md.mode() & 0o2000 != 0;
        let gid = mapping
            .and_then(|m| m.gid)
            .or_else(|| setgid.then_some(parent_md.gid()));
        apply_owner(file, None, gid)?;
        let default = attr(parent, DEFAULT)?;
        // A default ACL states its own access for each user and group.
        let shared = if mapping.is_none() && default.is_none() {
            group_access(parent, file.metadata()?.gid())?
        } else {
            parent_md.mode() & 0o070
        };
        set(file, ACCESS, default.as_deref())?;
        if folder {
            set(file, DEFAULT, default.as_deref())?;
        }
        let mode = if folder {
            mapping.and_then(|m| m.dir_mode).unwrap_or(0o700 | shared)
        } else {
            mapping
                .and_then(|m| m.file_mode)
                .unwrap_or(0o600 | shared & 0o060)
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
            return Err(Fault::Bad(ATTRIBUTES));
        }
    }
    file.sync_all()?;
    Ok(())
}

/// Group permissions which a new native item may have. With an ACL the
/// group bits of the mode are only an upper bound for named users. A group
/// other than the parent's gets no more than everyone else has there.
fn group_access(parent: &File, gid: u32) -> Result<u32> {
    let md = parent.metadata()?;
    let mut bits = md.mode() >> 3 & 7;
    if let Some(acl) = attr(parent, ACCESS)? {
        bits &= owning_group(&acl)?;
    }
    if gid != md.gid() {
        bits &= md.mode() & 7;
    }
    Ok(bits << 3)
}

// Linux stores version 2, then a tag, permissions and ID for each entry.
fn owning_group(acl: &[u8]) -> Result<u32> {
    let entries = acl.strip_prefix(&2_u32.to_le_bytes());
    entries
        .into_iter()
        .flat_map(|e| e.as_chunks::<8>().0)
        .find(|e| e[..2] == [4, 0])
        .map(|e| u32::from(e[2] & 7))
        .ok_or(Fault::Bad("This folder has an unsupported access list."))
}

/// Everything about a folder which decides the attributes of a new child.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct Creation {
    gid: u32,
    mode: u32,
    lists: [Option<Vec<u8>>; 3],
}

pub(super) fn creation(dir: &File) -> Result<Creation> {
    let md = dir.metadata()?;
    Ok(Creation {
        gid: md.gid(),
        mode: md.mode(),
        lists: [attr(dir, ACCESS)?, attr(dir, DEFAULT)?, attr(dir, NFS4)?],
    })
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
