//! Operator policy. Pool names are public identifiers in the admin UI. The
//! mapping to mounts, endpoints and credential files stays on the server.
use super::*;
use crate::blob::S3Config;
use fsync_proto::ids::{AccountId, SpaceId};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub pools: BTreeMap<String, Driver>,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub tenants: BTreeMap<String, Tenant>,
    #[serde(default)]
    pub users: BTreeMap<String, Defaults>,
    #[serde(default)]
    pub imports: BTreeMap<String, Import>,
    #[serde(default)]
    pub sources: BTreeMap<String, Source>,
    #[cfg(target_os = "linux")]
    #[serde(skip)]
    pub roots: Arc<std::sync::Mutex<roots::Checked>>,
    #[serde(default)]
    pub native: Native,
}

/// How native trees are checked for changes made outside Sync.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Native {
    /// The longest pause between two checks of an unchanged tree.
    pub scan_seconds: u32,
}

impl Default for Native {
    fn default() -> Self {
        Self { scan_seconds: 60 }
    }
}

impl Native {
    pub fn idle_ms(&self) -> Result<crate::Ms, StoreError> {
        if !(5..=86_400).contains(&self.scan_seconds) {
            return Err(invalid("scan_seconds must be between 5 and 86400"));
        }
        Ok(crate::Ms::from(self.scan_seconds) * 1000)
    }
}

/// A named, operator-allowlisted mount or bucket prefix. Only id, label
/// and pool are sent to Sync Admin. The owner reviews a concrete import.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub name: String,
    pub pool: String,
    pub root: String,
    /// A separately mounted tree with an operator-prepared staging directory.
    pub mount: Option<Mount>,
}

/// The operator explicitly pairs a public root with one owner and one
/// space. The owner sees the label, never the host path or S3 credentials.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Import {
    pub name: String,
    pub owner: String,
    pub pool: String,
    pub root: String,
    /// A separately mounted tree with an operator-prepared staging directory.
    pub mount: Option<Mount>,
    /// Seed the operator limit when the import is approved. Subsequent
    /// changes are audited and live in Sync Admin, like pool assignments.
    #[serde(default)]
    pub initial_server_access: fsync_proto::native::ServerAccess,
}

pub(super) fn space(value: &str) -> Result<Space, StoreError> {
    SpaceId::from_hex(value)
        .filter(|id| !id.is_zero() && id.to_hex() == value)
        .map(|id| id.0)
        .ok_or_else(|| invalid("expected a lowercase, nonzero 32-digit Sync space ID"))
}

impl Import {
    pub fn fingerprint(&self, space: &Space) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("sync native import location 1");
        hash.update(space);
        for part in [&self.owner, &self.pool, &self.root] {
            hash.update(&(part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        if let Some(mount) = self.mount {
            hash.update(match mount {
                Mount::Local => b"mount-local",
                Mount::Nfs => b"mount-nfs",
                Mount::Smb => b"mount-smb",
            });
        }
        *hash.finalize().as_bytes()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tenant {
    pub accounts: Vec<String>,
    pub defaults: Defaults,
}

#[derive(Deserialize)]
#[serde(tag = "driver", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Driver {
    Filesystem { root: PathBuf, mount: Mount },
    S3 { config: Box<S3Config> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mount {
    Local,
    Nfs,
    Smb,
}

/// Compare paths before looking at the disk. A missing directory has no
/// canonical form that could reveal an overlap.
fn plain(path: &Path) -> bool {
    use std::path::Component;
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

fn separate(a: &Path, b: &Path) -> bool {
    !a.starts_with(b) && !b.starts_with(a)
}

pub(super) fn valid_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(super) fn account(value: &str) -> Result<[u8; 32], StoreError> {
    AccountId::from_hex(value)
        .filter(|id| !id.is_zero() && id.to_hex() == value)
        .map(|id| id.0)
        .ok_or_else(|| invalid("expected a lowercase, nonzero 64-digit Sync account ID"))
}

impl Driver {
    pub fn medium(&self) -> &'static str {
        match self {
            Self::S3 { .. } => "s3",
            Self::Filesystem { mount, .. } => match mount {
                Mount::Local => "local",
                Mount::Nfs => "nfs",
                Mount::Smb => "smb",
            },
        }
    }

    // Bind the location and the driver, without binding rotatable credentials.
    pub fn fingerprint(&self) -> Result<[u8; 32], StoreError> {
        let parts = match self {
            Self::Filesystem { root, .. } => vec![
                self.medium(),
                root.to_str()
                    .ok_or_else(|| invalid("pool roots must be UTF-8"))?,
            ],
            Self::S3 { config } => vec![
                "s3",
                config.endpoint.as_deref().unwrap_or_default(),
                &config.region,
                &config.bucket,
                &config.prefix,
            ],
        };
        Ok(*blake3::hash(parts.join("\0").as_bytes()).as_bytes())
    }
}

impl Settings {
    pub fn load(cfg: &Config) -> Result<Self, StoreError> {
        let Some(path) = &cfg.storage_file else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path)
            .map_err(|_| invalid("could not read FSYNC_STORAGE_FILE"))?;
        // Do not include the source TOML or provider parameters in logs.
        #[cfg_attr(not(target_os = "linux"), expect(unused_mut))]
        let mut settings: Self = toml::from_str(&text).map_err(|e| {
            invalid(format!(
                "invalid storage TOML near byte {}",
                e.span().unwrap_or_default().start
            ))
        })?;
        if !(1..=64).contains(&settings.pools.len()) {
            return Err(invalid("configure between one and 64 pools"));
        }
        let mut paths = vec![
            cfg.data_dir
                .canonicalize()
                .or_else(|_| std::path::absolute(&cfg.data_dir))
                .map_err(|_| invalid("invalid data directory"))?,
        ];
        #[cfg(target_os = "linux")]
        if let Some(legacy) = &cfg.filesystem_spaces_file {
            let legacy = crate::filesystem::config::Settings::load(legacy, &cfg.data_dir)
                .map_err(invalid)?;
            paths.push(legacy.index_directory);
            for library in legacy.space {
                paths.extend([library.root, library.state]);
            }
        }
        let mut buckets: Vec<&S3Config> = cfg.s3.iter().collect();
        for (name, driver) in &settings.pools {
            if !valid_name(name) {
                return Err(invalid("pool names must match [a-z][a-z0-9-]{0,47}"));
            }
            match driver {
                Driver::Filesystem { root, mount } => {
                    if !cfg!(target_os = "linux") {
                        return Err(invalid("named filesystem pools require Linux"));
                    }
                    if cfg.cluster && *mount == Mount::Local {
                        return Err(invalid(
                            "a node-local pool cannot be shared by API replicas",
                        ));
                    }
                    if !plain(root) || paths.iter().any(|other| !separate(root, other)) {
                        return Err(invalid(format!(
                            "{name} requires a separate absolute directory without symlinks"
                        )));
                    }
                    paths.push(root.clone());
                }
                Driver::S3 { config: s3 } => {
                    s3.validate()?;
                    if buckets.iter().any(|b| {
                        s3.bucket == b.bucket
                            && !separate(Path::new(&b.prefix), Path::new(&s3.prefix))
                    }) {
                        return Err(invalid(format!("{name} requires a separate bucket prefix")));
                    }
                    buckets.push(s3);
                }
            }
        }
        if settings.imports.len() + settings.sources.len() > 1024 {
            return Err(invalid("configure at most 1024 imported roots"));
        }
        if !settings.imports.is_empty() || !settings.sources.is_empty() {
            settings.validate_imports(cfg, paths, buckets)?;
        }
        #[cfg(target_os = "linux")]
        {
            settings.roots = Arc::new(settings.inspect()?.into());
        }
        Ok(settings)
    }

    /// Reject anything that is present but wrong. Leave a missing directory to
    /// the pool that attaches it or to the first use of the import.
    #[cfg(target_os = "linux")]
    fn inspect(&self) -> Result<roots::Checked, StoreError> {
        use roots::{Found, Root};
        let private = |pool: &str| match self.pools.get(pool) {
            Some(Driver::Filesystem { root, .. }) => Some(root.clone()),
            _ => None,
        };
        let fixed = self
            .imports
            .iter()
            .map(|(id, s)| (id, &s.pool, &s.root, s.mount));
        let named = self
            .sources
            .iter()
            .map(|(id, s)| (id, &s.pool, &s.root, s.mount));
        let mut names = Vec::new();
        let mut roots = Vec::new();
        for name in self.pools.keys() {
            if let Some(path) = private(name) {
                names.push(name);
                roots.push(Root { path, import: None });
            }
        }
        for (id, pool, path, mount) in fixed.chain(named) {
            if let Some(private) = private(pool) {
                names.push(id);
                roots.push(Root {
                    path: path.into(),
                    import: Some((private, mount)),
                });
            }
        }
        let mut checked = roots::Checked::default();
        for ((name, root), found) in names
            .into_iter()
            .zip(&roots)
            .zip(roots::inspect(roots.clone()))
        {
            match found {
                Found::Invalid => {
                    return Err(invalid(format!(
                        "{name} requires a separate absolute directory without symlinks"
                    )));
                }
                Found::Ready(volume) => {
                    if !checked.accept(&root.path, volume) {
                        return Err(invalid(
                            "a prepared native source may only be configured once",
                        ));
                    }
                }
                Found::Unavailable if root.import.is_some() => {
                    tracing::warn!(
                        source = %name,
                        "imported directory unavailable, check the mount and its type and run drive prepare-native-source for a new separate mount"
                    );
                    checked.unavailable.insert(root.path.clone());
                }
                Found::Unavailable => {}
            }
        }
        Ok(checked)
    }

    fn validate_imports<'a>(
        &'a self,
        cfg: &Config,
        mut paths: Vec<PathBuf>,
        buckets: Vec<&'a S3Config>,
    ) -> Result<(), StoreError> {
        let mut prefixes = Vec::new();
        for b in buckets {
            prefixes.push((&b.bucket, Path::new(&b.prefix)));
            for file in [
                &b.ca_file,
                &b.access_key_id_file,
                &b.secret_access_key_file,
                &b.session_token_file,
                &b.web_identity_token_file,
            ]
            .into_iter()
            .flatten()
            {
                paths.push(
                    file.canonicalize()
                        .map_err(|_| invalid("check S3 credential paths"))?,
                );
            }
        }
        for file in [
            &cfg.storage_file,
            &cfg.filesystem_spaces_file,
            &cfg.metrics.token_file,
            &cfg.database.url_file,
            &cfg.database.ca_file,
            &cfg.foundationdb.cluster_file,
        ]
        .into_iter()
        .flatten()
        {
            paths.push(
                file.canonicalize()
                    .map_err(|_| invalid("check storage and service file paths"))?,
            );
        }
        for file in &cfg.private_paths {
            paths.push(
                file.canonicalize()
                    .map_err(|_| invalid("check private service paths"))?,
            );
        }
        if let Some(path) = &cfg.mail.dir {
            paths.push(
                path.canonicalize()
                    .or_else(|_| std::path::absolute(path))
                    .map_err(|_| invalid("check the mail directory"))?,
            );
        }
        for (id, source) in &self.imports {
            space(id)?;
            account(&source.owner)?;
        }
        if self.sources.keys().any(|id| !valid_name(id)) {
            return Err(invalid("source IDs must match [a-z][a-z0-9-]{0,47}"));
        }
        let fixed = self
            .imports
            .values()
            .map(|s| (&s.name, &s.pool, &s.root, s.mount));
        let selectable = self
            .sources
            .values()
            .map(|s| (&s.name, &s.pool, &s.root, s.mount));
        for (name, pool, path, mount) in fixed.chain(selectable) {
            if name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
                return Err(invalid("supply a short display name for the imported root"));
            }
            let root = Path::new(path);
            match self
                .pools
                .get(pool)
                .ok_or_else(|| invalid("unknown import pool"))?
            {
                Driver::Filesystem { .. } => {
                    if !plain(root) || paths.iter().any(|p| !separate(root, p)) {
                        return Err(invalid(
                            "import a separate absolute directory without symlinks or legacy library mappings",
                        ));
                    }
                    if cfg.cluster && mount == Some(Mount::Local) {
                        return Err(invalid("a local import cannot be shared by API replicas"));
                    }
                    paths.push(root.to_owned());
                }
                Driver::S3 { config } => {
                    if mount.is_some() {
                        return Err(invalid("a bucket prefix cannot have a mount type"));
                    }
                    let mut external = config.clone();
                    external.prefix.clone_from(path);
                    external.validate()?;
                    if prefixes.iter().any(|(bucket, prefix)| {
                        **bucket == config.bucket && !separate(prefix, root)
                    }) {
                        return Err(invalid(
                            "each imported prefix must be separate from private storage and other imports",
                        ));
                    }
                    prefixes.push((&config.bucket, root));
                }
            }
        }
        Ok(())
    }
}
