use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use fsync_proto::filesystem::{Access, History, Space, valid_name, valid_space};
use fsync_proto::ids::AccountId;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub index_directory: PathBuf,
    pub space: Vec<Mapping>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mapping {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub state: PathBuf,
    pub owner: String,
    #[serde(default)]
    pub editors: Vec<String>,
    #[serde(default)]
    pub readers: Vec<String>,
    #[serde(default)]
    pub history: History,
    #[serde(default = "defaults::keep")]
    pub keep: u32,
    #[serde(default = "defaults::scan")]
    pub scan_seconds: u64,
    #[serde(default = "defaults::stage")]
    pub max_staged_bytes: u64,
    #[serde(default)]
    pub max_user_staged_bytes: Option<u64>,
    #[serde(default)]
    pub max_history_bytes: Option<u64>,
    #[serde(default = "defaults::reserve")]
    pub min_free_bytes: u64,
    #[serde(default)]
    pub trash_days: Option<u32>,
    #[serde(default = "defaults::ignore")]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub require_nfs: bool,
    #[serde(default)]
    pub file_mode: Option<u32>,
    #[serde(default)]
    pub dir_mode: Option<u32>,
    #[serde(default)]
    pub gid: Option<u32>,
    #[serde(default = "defaults::yes")]
    pub preserve_owner: bool,
}

/// Names which file servers, desktops and office programs keep for their
/// own use. Native imports always leave these out.
pub(super) const DEFAULT_IGNORE: [&str; 8] = [
    ".nfs*",
    ".snapshot",
    ".snapshots",
    "#recycle",
    "@eaDir",
    "~$*",
    ".~lock.*#",
    ".DS_Store",
];

pub(super) fn matches_name(pattern: &str, name: &str) -> bool {
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        name.len() >= prefix.len() + suffix.len()
            && name.starts_with(prefix)
            && name.ends_with(suffix)
    } else {
        name == pattern
    }
}

mod defaults {
    pub fn yes() -> bool {
        true
    }
    pub fn keep() -> u32 {
        5
    }
    pub fn scan() -> u64 {
        60
    }
    pub fn reserve() -> u64 {
        64 * 1024 * 1024
    }
    pub fn ignore() -> Vec<String> {
        super::DEFAULT_IGNORE.map(String::from).into()
    }
    pub fn stage() -> u64 {
        256 * 1024 * 1024 * 1024
    }
}

pub(super) type Acl = BTreeMap<[u8; 32], Access>;
impl Mapping {
    pub fn access(&self) -> Result<Acl, String> {
        let mut allowed = Acl::new();
        for (users, role) in [
            (std::slice::from_ref(&self.owner), Access::Owner),
            (self.editors.as_slice(), Access::Editor),
            (self.readers.as_slice(), Access::Reader),
        ] {
            for user in users {
                let id = AccountId::from_hex(user)
                    .filter(|id| !id.is_zero())
                    .ok_or_else(|| {
                        format!("{}: expected a nonzero 64-digit Sync account ID", self.id)
                    })?;
                if allowed.insert(id.0, role).is_some() {
                    return Err(format!(
                        "{}: duplicate account in filesystem access list",
                        self.id
                    ));
                }
            }
        }
        Ok(allowed)
    }
    pub fn ignored(&self, name: &str) -> bool {
        self.ignore
            .iter()
            .any(|pattern| matches_name(pattern, name))
    }

    pub fn verify_paths(&self) -> Result<(), String> {
        absolute(&self.root)?;
        absolute(&self.state)?;
        if !self.root.is_dir() {
            return Err("missing filesystem export".into());
        }
        crate::store::check_mount(&self.root, true, self.require_nfs).map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn description(&self, access: Access) -> Space {
        Space {
            id: self.id.clone(),
            name: self.name.clone(),
            access,
            history: self.history,
            keep: self.keep,
            trash_days: self.trash_days,
        }
    }
}

// Only inspect the configuration and the local index on startup. An absent
// or unresponsive NAS must not hold up encrypted spaces or other libraries.
fn configured(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("expected an absolute library path without parent segments".into());
    }
    Ok(path.to_owned())
}
fn absolute(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() || path.parent().is_none() {
        return Err("filesystem paths must be absolute and cannot be /".into());
    }
    // Require a real existing parent, even when the final private directory
    // will be created. Never create the configured export on missing media.
    let parent = path.parent().unwrap();
    if parent.canonicalize().ok().as_deref() != Some(parent) {
        return Err(format!(
            "{}: expected a real parent directory without symlinks",
            path.display()
        ));
    }
    if path.try_exists().map_err(|e| e.to_string())?
        && path.canonicalize().ok().as_deref() != Some(path)
    {
        return Err(format!(
            "{}: symlinked paths are not supported",
            path.display()
        ));
    }
    Ok(path.to_owned())
}

pub(super) fn private(path: &Path) -> Result<(), String> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create private directory {}: {e}", path.display())),
    }
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{}: private directory must have mode 0700",
            path.display()
        ));
    }
    Ok(())
}
impl Settings {
    pub fn load(file: &Path, data: &Path) -> Result<Self, String> {
        let file = file
            .canonicalize()
            .map_err(|e| format!("read filesystem configuration: {e}"))?;
        let bytes = fs::read_to_string(&file).map_err(|e| e.to_string())?;
        let settings: Self = toml::from_str(&bytes)
            .map_err(|e| format!("filesystem configuration: {}", e.message()))?;
        if !(1..=64).contains(&settings.space.len()) {
            return Err("configure between 1 and 64 filesystem spaces".into());
        }
        let index = absolute(&settings.index_directory)?;
        let data = if data.exists() {
            data.canonicalize()
        } else {
            std::path::absolute(data)
        }
        .map_err(|e| e.to_string())?;
        let mut paths = vec![index.clone()];
        let mut ids = HashSet::new();
        for m in &settings.space {
            if !valid_space(&m.id)
                || !ids.insert(&m.id)
                || !valid_name(&m.name)
                || m.name.trim().is_empty()
            {
                return Err("invalid or repeated filesystem space ID or label".into());
            }
            if !(1..=100).contains(&m.keep)
                || !(5..=86400).contains(&m.scan_seconds)
                || !(1..=fsync_proto::filesystem::MAX_SIZE).contains(&m.max_staged_bytes)
            {
                return Err(format!(
                    "{}: expected keep 1–100, scan_seconds 5–86400 and a positive max_staged_bytes",
                    m.id
                ));
            }
            let max = fsync_proto::filesystem::MAX_SIZE;
            if m.max_user_staged_bytes
                .is_some_and(|n| n == 0 || n > m.max_staged_bytes)
                || m.max_history_bytes.is_some_and(|n| n == 0 || n > max)
                || m.min_free_bytes > max
                || m.trash_days.is_some_and(|n| !(1..=36500).contains(&n))
            {
                return Err(format!("{}: invalid storage limits or trash_days", m.id));
            }
            if m.ignore.len() > 128
                || m.ignore
                    .iter()
                    .any(|s| !valid_name(s) || s == "*" || s.matches('*').count() > 1)
            {
                return Err(format!(
                    "{}: expected up to 128 ignored names with at most one * each",
                    m.id
                ));
            }
            if m.file_mode
                .is_some_and(|n| n & !0o666 != 0 || n & 0o600 != 0o600)
                || m.dir_mode
                    .is_some_and(|n| n & !0o777 != 0 || n & 0o700 != 0o700)
                || m.gid == Some(u32::MAX)
            {
                return Err(format!("{}: invalid file_mode, dir_mode or gid", m.id));
            }
            m.access()?;
            let root = configured(&m.root)?;
            let state = configured(&m.state)?;
            if file.starts_with(&root)
                || data.starts_with(&root)
                || root.starts_with(&data)
                || file.starts_with(&state)
                || data.starts_with(&state)
                || state.starts_with(&data)
            {
                return Err(format!(
                    "{}: expected an existing export separate from Sync data and configuration",
                    m.id
                ));
            }

            paths.push(root);
            paths.push(state);
        }
        for (i, x) in paths.iter().enumerate() {
            if paths[..i]
                .iter()
                .any(|y| x.starts_with(y) || y.starts_with(x))
            {
                return Err(
                    "filesystem exports, private state and index paths must not overlap".into(),
                );
            }
        }
        crate::store::check_mount(&index, false, false).map_err(|e| e.to_string())?;
        private(&index)?;
        Ok(settings)
    }
}
