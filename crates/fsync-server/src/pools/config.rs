//! Operator policy. Pool names are public identifiers in the admin UI. The
//! mapping to mounts, endpoints and credential files stays on the server.
use super::*;
use crate::blob::S3Config;
use fsync_proto::ids::AccountId;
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
pub(super) enum Mount {
    Local,
    Nfs,
    Smb,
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
        let settings: Self = toml::from_str(&text).map_err(|e| {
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
                    if !root.is_absolute()
                        || !root.is_dir()
                        || root.canonicalize().as_ref().ok() != Some(root)
                        || paths.iter().any(|other| !separate(root, other))
                    {
                        return Err(invalid(format!(
                            "{name} requires a separate existing absolute directory without symlinks"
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
        Ok(settings)
    }
}
