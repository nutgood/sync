//! The hosted metadata store. The configuration is always parsed, even by a
//! binary built without libfdb_c, so a missing feature cannot create a local DB.

use super::StoreError;
use std::{net::SocketAddr, path::PathBuf};

#[cfg(feature = "foundationdb")]
mod engine;
#[cfg(feature = "foundationdb")]
pub use engine::FoundationStore;
#[cfg(feature = "foundationdb")]
pub(crate) use engine::{
    control::Control,
    membership::{Admission, CONTROL_TIMEOUT_MS, MAX_NODES, Peer, Pulse},
    relay::Cursor,
};

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FoundationConfig {
    /// Explicit path. Do not consult the C client's working-directory fallback.
    pub cluster_file: Option<PathBuf>,
    /// A distinct 8-byte application subspace in hex, immutable for the deployment.
    pub prefix: Option<String>,
    /// Private socket on this replica used only for ephemeral LIVE events.
    pub live_addr: Option<SocketAddr>,
}

impl std::fmt::Debug for FoundationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FoundationConfig")
            .field("enabled", &self.enabled())
            .field("live", &self.live_addr.is_some())
            .finish()
    }
}

fn invalid(reason: &str) -> StoreError {
    StoreError::Backend(reason.to_owned())
}

impl FoundationConfig {
    pub fn enabled(&self) -> bool {
        self.cluster_file.is_some()
    }

    /// Read-only cold-start probe. Never initializes an application prefix.
    pub async fn wait_for_cluster(&self, wait: std::time::Duration) -> Result<(), StoreError> {
        self.validate()?;
        #[cfg(feature = "foundationdb")]
        {
            let path = self
                .cluster_file
                .as_ref()
                .and_then(|p| p.to_str())
                .ok_or_else(|| invalid("missing FoundationDB cluster file"))?;
            tokio::time::timeout(wait, async {
                loop {
                    if let Ok(db) = foundationdb::Database::from_path(path)
                        && let Ok(tx) = db.create_trx()
                        && tx.get_read_version().await.is_ok()
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            })
            .await
            .map_err(|_| invalid("timed out waiting for FoundationDB"))
        }
        #[cfg(not(feature = "foundationdb"))]
        {
            let _ = wait;
            Err(invalid(
                "this server was built without the foundationdb feature",
            ))
        }
    }

    pub fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), StoreError> {
        if let Some(v) = env("FSYNC_FDB_CLUSTER_FILE") {
            self.cluster_file = Some(v.into());
        }
        if let Some(v) = env("FSYNC_FDB_PREFIX") {
            self.prefix = Some(v);
        }
        if let Some(v) = env("FSYNC_FDB_LIVE_ADDR") {
            // A bare pod IP (including IPv6) from the Kubernetes downward API.
            // Native deployments can specify an explicit socket address.
            self.live_addr = Some(
                v.parse()
                    .or_else(|_| {
                        v.parse::<std::net::IpAddr>()
                            .map(|ip| SocketAddr::new(ip, 7447))
                    })
                    .map_err(|_| invalid("invalid FSYNC_FDB_LIVE_ADDR"))?,
            );
        }
        self.validate()
    }

    fn namespace(&self) -> Result<[u8; 8], StoreError> {
        let mut namespace = [0; 8];
        hex::decode_to_slice(self.prefix.as_deref().unwrap_or_default(), &mut namespace)
            .map_err(|_| invalid("FoundationDB requires FSYNC_FDB_PREFIX (16 hex digits)"))?;
        Ok(namespace)
    }

    pub fn validate(&self) -> Result<(), StoreError> {
        let Some(path) = &self.cluster_file else {
            if self.prefix.is_some() || self.live_addr.is_some() {
                return Err(invalid(
                    "FoundationDB options require FSYNC_FDB_CLUSTER_FILE",
                ));
            }
            return Ok(());
        };
        if !path.is_absolute() || path.to_str().is_none_or(|s| s.as_bytes().contains(&0)) {
            return Err(invalid(
                "FSYNC_FDB_CLUSTER_FILE must be an absolute UTF-8 path",
            ));
        }
        self.namespace()?;
        if self.live_addr.is_some_and(|addr| {
            addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast()
        }) {
            return Err(invalid(
                "FSYNC_FDB_LIVE_ADDR must be a reachable unicast address and port",
            ));
        }
        if !cfg!(feature = "foundationdb") {
            return Err(invalid(
                "this server was built without the foundationdb feature",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_is_explicit_on_all_builds() {
        let mut c = FoundationConfig::default();
        assert!(c.validate().is_ok());
        assert!(
            c.apply_env(|k| (k == "FSYNC_FDB_PREFIX").then(|| "aa".into()))
                .is_err()
        );
        c.cluster_file = Some("/private/fdb.cluster".into());
        assert!(c.validate().is_err());
        c.prefix = Some("0123456789abcdef".into());
        assert_eq!(c.validate().is_ok(), cfg!(feature = "foundationdb"));
        assert!(!format!("{c:?}").contains("private"));
        assert!(!format!("{c:?}").contains("0123456789abcdef"));
        for (value, expected) in [
            ("10.1.2.3", "10.1.2.3:7447"),
            ("fd00::1", "[fd00::1]:7447"),
            ("[fd00::2]:2750", "[fd00::2]:2750"),
        ] {
            let configured = c.apply_env(|k| (k == "FSYNC_FDB_LIVE_ADDR").then(|| value.into()));
            assert_eq!(configured.is_ok(), cfg!(feature = "foundationdb"));
            assert_eq!(c.live_addr, Some(expected.parse().unwrap()));
        }
        c.live_addr = Some("0.0.0.0:0".parse().unwrap());
        assert!(c.validate().is_err());
        c.live_addr = None;
        c.cluster_file = Some("".into());
        assert!(c.validate().is_err());
    }
}
