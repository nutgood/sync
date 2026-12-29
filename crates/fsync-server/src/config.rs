//! Server configuration (server.md S-15.1).
//!
//! `Config` is read from TOML with `deny_unknown_fields`; absent members take the
//! defaults shown in S-15.1. Environment overrides (`FSYNC_LISTEN`,
//! `FSYNC_PUBLIC_URL`, `FSYNC_DATA_DIR`, `FSYNC_LOG`) apply after the file.
//! [`Config::validate`] runs the start-time checks: `public_url` is an http(s) URL without
//! query or fragment (stored without trailing `/`), plan quotas parse (encoding.md E-15.4),
//! retention rules are well formed, metering keys decode.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use fsync_proto::api::SpacePolicy;
use serde::{Deserialize, Serialize};

/// Environment variable naming the config file.
pub const ENV_CONFIG: &str = "FSYNC_CONFIG";
pub const ENV_LISTEN: &str = "FSYNC_LISTEN";
pub const ENV_PUBLIC_URL: &str = "FSYNC_PUBLIC_URL";
pub const ENV_DATA_DIR: &str = "FSYNC_DATA_DIR";
pub const ENV_CLUSTER: &str = "FSYNC_CLUSTER";
pub const ENV_FILESYSTEM_SPACES: &str = "FSYNC_FILESYSTEM_SPACES_FILE";
pub const ENV_LOG: &str = "FSYNC_LOG";
pub const ENV_SHUTDOWN_TIMEOUT: &str = "FSYNC_SHUTDOWN_TIMEOUT_SECS";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading config file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing config: {0}")]
    Parse(String),
    #[error("environment variable {var}: {msg}")]
    Env { var: &'static str, msg: String },
    #[error("invalid config: {0}")]
    Invalid(String),
}

fn invalid(msg: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(msg.into())
}

// Operators need a diagnostic for misspelled access settings. Clients
// reading this same policy from discovery must tolerate future fields.
#[derive(Deserialize)]
#[serde(
    remote = "SpacePolicy",
    default = "SpacePolicy::default",
    deny_unknown_fields
)]
struct ConfigSpacePolicy {
    home: fsync_proto::Confidentiality,
    allow_e2ee: bool,
    allow_plaintext: bool,
    plaintext_login: bool,
}

/// Complete server configuration (S-15.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub listen: SocketAddr,
    /// Discovery `api`; signed into sessions; stored without trailing slash.
    pub public_url: String,
    pub data_dir: PathBuf,
    /// Default for new spaces only. Existing installations remain encrypted.
    #[serde(deserialize_with = "ConfigSpacePolicy::deserialize")]
    pub spaces: SpacePolicy,
    /// Accept explicitly approved server-indexed relations.
    pub shared_refs: bool,
    /// Additionally allow references to convey current read access.
    pub shared_ref_grants: bool,
    /// Explicit mapping for optional server-readable directories.
    pub filesystem_spaces_file: Option<PathBuf>,
    /// Server-only configuration of immutable storage pools and new-space defaults.
    pub storage_file: Option<PathBuf>,
    /// Host-side service files, such as OIDC secrets, which may never
    /// be inside an imported directory. Supplied by the embedding server.
    #[serde(skip)]
    pub private_paths: Vec<PathBuf>,
    /// Refuse to start on an unmounted local directory in NFS deployments.
    pub require_nfs: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pub database: crate::store::DatabaseConfig,
    /// Optional hosted metadata. Cannot be combined with a PostgreSQL URL.
    pub foundationdb: crate::store::FoundationConfig,
    /// Shared immutable objects. None retains the local file store.
    #[cfg(not(target_arch = "wasm32"))]
    pub s3: Option<crate::blob::S3Config>,
    /// Share login, operator, rate limit and realtime state across API replicas.
    /// Requires shared metadata, immutable shared objects and a configured issuer.
    pub cluster: bool,
    /// Optional process label for authenticated operator diagnostics.
    pub replica_name: Option<String>,
    /// How long running requests may take to finish after a shutdown signal. Keep it
    /// below the time the service manager waits before it kills the process.
    pub shutdown_timeout_secs: u64,
    pub session: SessionConfig,
    pub oidc: OidcConfig,
    pub metering: MeteringConfig,
    pub plans: PlansConfig,
    /// Instance retention override, same shape as a plan's retention.
    pub retention: Option<RetentionConfig>,
    pub mail: MailConfig,
    pub rate_limit: RateLimitConfig,
    pub uploads: UploadConfig,
    pub realtime: RealtimeConfig,
    pub metrics: MetricsConfig,
    pub workers: WorkersConfig,
    pub truncation: TruncationConfig,
    /// `FSYNC_LOG` (tracing env-filter); environment only, not in the file.
    #[serde(skip)]
    pub log_filter: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 8080)),
            public_url: "http://127.0.0.1:8080".into(),
            data_dir: PathBuf::from("./data"),
            spaces: Default::default(),
            shared_refs: false,
            shared_ref_grants: false,
            filesystem_spaces_file: None,
            storage_file: None,
            private_paths: Vec::new(),
            require_nfs: false,
            #[cfg(not(target_arch = "wasm32"))]
            database: Default::default(),
            foundationdb: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            s3: None,
            cluster: false,
            replica_name: None,
            shutdown_timeout_secs: 40,
            session: SessionConfig::default(),
            oidc: OidcConfig::default(),
            metering: MeteringConfig::default(),
            plans: PlansConfig::default(),
            retention: None,
            mail: MailConfig::default(),
            rate_limit: RateLimitConfig::default(),
            uploads: UploadConfig::default(),
            realtime: RealtimeConfig::default(),
            metrics: MetricsConfig::default(),
            workers: WorkersConfig::default(),
            truncation: TruncationConfig::default(),
            log_filter: "info".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SessionConfig {
    /// SI-1: one hour.
    pub ttl_secs: u64,
    pub id_token_max_age_days: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        SessionConfig {
            ttl_secs: 3600,
            id_token_max_age_days: 30,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OidcConfig {
    pub dev_issuer: bool,
    pub dev_test_endpoints: bool,
    pub issuers: Vec<OidcIssuer>,
}

impl Default for OidcConfig {
    fn default() -> Self {
        OidcConfig {
            dev_issuer: true,
            dev_test_endpoints: false,
            issuers: Vec::new(),
        }
    }
}

/// A configured ID token issuer (S-13.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcIssuer {
    /// Exact `iss` string.
    pub issuer: String,
    /// Absent = any `aud`.
    #[serde(default)]
    pub audiences: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MeteringConfig {
    pub enabled: bool,
    pub keys: Vec<MeteringKey>,
}

impl Default for MeteringConfig {
    fn default() -> Self {
        MeteringConfig {
            enabled: true,
            keys: Vec::new(),
        }
    }
}

/// A metering key that signs manifest grants (spec 14.5, S-9.12.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeteringKey {
    pub key_id: String,
    /// Only suite 1 is accepted (S-9.12.3).
    pub suite: u8,
    /// B64 composite public key (crypto C-6).
    pub public_key: String,
}

/// Length of a suite-1 `SigPublicKey` (crypto.md C-4.1: `0x01 ‖ mldsa_pk(1952) ‖
/// p384_point(97)`).
pub const SIG_PUBLIC_KEY_LEN: usize = 2050;
const MLDSA65_PK_LEN: usize = 1952;

impl MeteringKey {
    /// The decoded public key bytes (validated by [`Config::validate`]).
    pub fn public_key_bytes(&self) -> Result<Vec<u8>, ConfigError> {
        crate::ids::b64_decode(&self.public_key).map_err(|_| {
            invalid(format!(
                "metering key {:?}: public_key is not base64url",
                self.key_id
            ))
        })
    }

    /// Decodes the key and checks the suite-1 `SigPublicKey` layout (crypto.md C-4.1):
    /// 2050 bytes, suite byte `0x01`, uncompressed SEC1 point tag `0x04` after the ML-DSA
    /// key. Whether the point is on the curve is checked where the key is parsed with
    /// `fsync-crypto` (namespace manifests).
    pub fn check_public_key(&self) -> Result<Vec<u8>, ConfigError> {
        let b = self.public_key_bytes()?;
        if b.len() != SIG_PUBLIC_KEY_LEN {
            return Err(invalid(format!(
                "metering key {:?}: public key is {} bytes, a suite-1 signature key is {SIG_PUBLIC_KEY_LEN}",
                self.key_id,
                b.len()
            )));
        }
        if b[0] != 0x01 || b[1 + MLDSA65_PK_LEN] != 0x04 {
            return Err(invalid(format!(
                "metering key {:?}: not a suite-1 signature public key (crypto C-4.1)",
                self.key_id
            )));
        }
        Ok(b)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PlansConfig {
    pub default: String,
    pub plan: Vec<PlanConfig>,
}

impl Default for PlansConfig {
    fn default() -> Self {
        PlansConfig {
            default: "standard".into(),
            plan: vec![PlanConfig {
                name: "standard".into(),
                quota: "100GiB".into(),
                retention: None,
                namespace_quota: BTreeMap::new(),
            }],
        }
    }
}

impl PlansConfig {
    pub fn get(&self, name: &str) -> Option<&PlanConfig> {
        self.plan.iter().find(|p| p.name == name)
    }

    /// The default plan (exists after validation).
    pub fn default_plan(&self) -> Option<&PlanConfig> {
        self.get(&self.default)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanConfig {
    pub name: String,
    /// Quota string (encoding.md E-15.4).
    pub quota: String,
    #[serde(default)]
    pub retention: Option<RetentionConfig>,
    /// Namespace -> quota string.
    #[serde(default)]
    pub namespace_quota: BTreeMap<String, String>,
}

impl PlanConfig {
    /// Quota in bytes (validated by [`Config::validate`]).
    pub fn quota_bytes(&self) -> Option<u64> {
        parse_quota(&self.quota)
    }

    /// Per-namespace quota in bytes, if configured.
    pub fn namespace_quota_bytes(&self, ns: &str) -> Option<u64> {
        self.namespace_quota.get(ns).and_then(|q| parse_quota(q))
    }
}

/// Retention policy (API Namespaces `Retention`; S-9.6.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionConfig {
    pub versions: VersionsConfig,
    pub trash_days: u32,
}

/// `versions`: the string `"none"` or a list of rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VersionsConfig {
    None(NoneTag),
    Rules(Vec<VersionRule>),
}

/// The literal `"none"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoneTag {
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    All,
    Daily,
    Monthly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionRule {
    pub keep: Keep,
    /// Absent = unbounded, allowed only in the last rule (S-9.6.2).
    #[serde(default)]
    pub for_days: Option<u32>,
}

impl RetentionConfig {
    fn validate(&self, what: &str) -> Result<(), ConfigError> {
        if let VersionsConfig::Rules(rules) = &self.versions {
            if rules.is_empty() {
                return Err(invalid(format!("{what}: versions must not be empty")));
            }
            for (i, r) in rules.iter().enumerate() {
                if r.for_days.is_none() && i + 1 != rules.len() {
                    return Err(invalid(format!(
                        "{what}: only the last version rule may omit for_days"
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailKind {
    Log,
    Dir,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MailConfig {
    pub kind: MailKind,
    /// For `kind = "dir"`; default `<data_dir>/outbox`.
    pub dir: Option<PathBuf>,
}

impl Default for MailConfig {
    fn default() -> Self {
        MailConfig {
            kind: MailKind::Log,
            dir: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RateLimitConfig {
    pub enabled: bool,
    pub trust_forwarded_for: bool,
    pub per_account_rps: u32,
    pub per_account_burst: u32,
    pub per_ip_rps: u32,
    pub per_ip_burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        RateLimitConfig {
            enabled: true,
            trust_forwarded_for: false,
            per_account_rps: 50,
            per_account_burst: 200,
            per_ip_rps: 10,
            per_ip_burst: 50,
        }
    }
}

/// Reads a number from an environment variable. An empty one keeps the default.
fn number<T: std::str::FromStr>(
    env: impl Fn(&str) -> Option<String>,
    var: &'static str,
    to: &mut T,
) -> Result<(), ConfigError> {
    if let Some(v) = env(var).filter(|v| !v.is_empty()) {
        *to = v.parse().map_err(|_| ConfigError::Env {
            var,
            msg: "expected a whole number".into(),
        })?;
    }
    Ok(())
}

/// Limits on upload bodies held in local scratch space, per process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UploadConfig {
    /// Most scratch space all uploads may reserve (E-15.4 size, 64 MiB or more).
    pub spool_size: String,
    /// Uploads admitted at once.
    pub max_concurrent: usize,
    /// Uploads admitted at once for one account, across its devices and spaces.
    pub max_per_account: usize,
    /// Longest wait for 64 KiB of a body, or for its end.
    pub idle_timeout_secs: u64,
}

impl Default for UploadConfig {
    fn default() -> Self {
        // A client sends 4 requests of up to 8 MiB per space. The largest
        // reservation is 1 GiB, half of the scratch space.
        UploadConfig {
            spool_size: "2GiB".into(),
            max_concurrent: 256,
            max_per_account: 32,
            idle_timeout_secs: 30,
        }
    }
}

impl UploadConfig {
    /// `spool_size` in bytes (validated by [`Config::validate`]).
    pub fn spool_bytes(&self) -> Option<u64> {
        parse_quota(&self.spool_size)
    }

    /// Applies the `FSYNC_UPLOAD_*` variables. Empty values keep the default.
    pub fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
        if let Some(v) = env("FSYNC_UPLOAD_SPOOL_SIZE").filter(|v| !v.is_empty()) {
            self.spool_size = v;
        }
        number(
            &env,
            "FSYNC_UPLOAD_MAX_CONCURRENT",
            &mut self.max_concurrent,
        )?;
        number(
            &env,
            "FSYNC_UPLOAD_MAX_PER_ACCOUNT",
            &mut self.max_per_account,
        )?;
        number(
            &env,
            "FSYNC_UPLOAD_IDLE_TIMEOUT_SECS",
            &mut self.idle_timeout_secs,
        )
    }

    fn validate(&self) -> Result<(), ConfigError> {
        // Twice the largest request of the bundled clients.
        if self.spool_bytes().is_none_or(|n| n < 64 << 20) {
            return Err(invalid(
                "uploads.spool_size must be a size of at least 64MiB, such as 2GiB",
            ));
        }
        if self.max_concurrent == 0 || self.max_per_account == 0 {
            return Err(invalid("upload limits must be positive"));
        }
        if !(1..=3600).contains(&self.idle_timeout_secs) {
            return Err(invalid("uploads.idle_timeout_secs must be 1 to 3600"));
        }
        Ok(())
    }
}

/// Limits on realtime connections, per process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RealtimeConfig {
    /// Connections open at once, including those not authenticated yet.
    pub max_connections: usize,
    /// Most bytes queued for all connections together.
    pub queue_bytes: u64,
    /// Spaces subscribed to at once by all connections together.
    pub max_subscriptions: usize,
}

impl Default for RealtimeConfig {
    fn default() -> Self {
        // For a process with 2 GiB of memory.
        RealtimeConfig {
            max_connections: 2048,
            queue_bytes: 128 << 20,
            max_subscriptions: 131_072,
        }
    }
}

impl RealtimeConfig {
    /// Applies the `FSYNC_REALTIME_*` variables. Empty values keep the default.
    pub fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
        const QUEUE_BYTES: &str = "FSYNC_REALTIME_QUEUE_BYTES";
        if let Some(v) = env(QUEUE_BYTES).filter(|v| !v.is_empty()) {
            let bytes = v.parse().ok().or_else(|| parse_quota(&v));
            self.queue_bytes = bytes.ok_or_else(|| ConfigError::Env {
                var: QUEUE_BYTES,
                msg: "expected bytes, or a size such as 128MiB".into(),
            })?;
        }
        number(
            &env,
            "FSYNC_REALTIME_MAX_CONNECTIONS",
            &mut self.max_connections,
        )?;
        number(
            &env,
            "FSYNC_REALTIME_MAX_SUBSCRIPTIONS",
            &mut self.max_subscriptions,
        )
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if !(1..=1_000_000).contains(&self.max_connections) {
            return Err(invalid("realtime.max_connections must be 1 to 1000000"));
        }
        // Half of what is shared must have room for the largest keyring entry.
        if !((64 << 20)..=(4 << 30) - 1).contains(&self.queue_bytes) {
            return Err(invalid(
                "realtime.queue_bytes must be at least 64 MiB and less than 4 GiB",
            ));
        }
        if self.queue_bytes / (self.max_connections as u64) < 16 << 10 {
            return Err(invalid(
                "realtime.queue_bytes must be at least 16 KiB per connection of realtime.max_connections",
            ));
        }
        // One connection may subscribe to 10,000 spaces.
        if !(10_000..=100_000_000).contains(&self.max_subscriptions) {
            return Err(invalid(
                "realtime.max_subscriptions must be 10000 to 100000000",
            ));
        }
        Ok(())
    }
}

/// Optional private Prometheus listener. The public router never serves metrics.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MetricsConfig {
    pub listen: Option<SocketAddr>,
    pub token_file: Option<PathBuf>,
}

impl MetricsConfig {
    pub fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
        const LISTEN: &str = "FSYNC_METRICS_LISTEN";
        if let Some(addr) = env(LISTEN) {
            self.listen = Some(addr.parse().map_err(|_| ConfigError::Env {
                var: LISTEN,
                msg: "expected IP:port".into(),
            })?);
        }
        if let Some(path) = env("FSYNC_METRICS_TOKEN_FILE") {
            self.token_file = Some(path.into());
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        match (self.listen, &self.token_file) {
            (None, None) => Ok(()),
            (Some(addr), Some(file)) if addr.port() != 0 && !file.as_os_str().is_empty() => Ok(()),
            _ => Err(invalid(
                "metrics requires a listen address with a nonzero port and a token_file",
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WorkersConfig {
    pub enabled: bool,
}

impl Default for WorkersConfig {
    fn default() -> Self {
        WorkersConfig { enabled: true }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TruncationConfig {
    pub enabled: bool,
}

impl Default for TruncationConfig {
    fn default() -> Self {
        TruncationConfig { enabled: true }
    }
}

/// Parses a quota string `^(0|[1-9][0-9]*)(B|KiB|MiB|GiB|TiB)$` to bytes; `None` if it
/// does not match or does not fit `u64` (encoding.md E-15.4).
pub fn parse_quota(s: &str) -> Option<u64> {
    let split = s.find(|c: char| !c.is_ascii_digit())?;
    let (num, unit) = s.split_at(split);
    if num.is_empty() || (num.len() > 1 && num.starts_with('0')) {
        return None;
    }
    let shift = match unit {
        "B" => 0,
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        "TiB" => 40,
        _ => return None,
    };
    let n: u64 = num.parse().ok()?;
    n.checked_mul(1u64 << shift)
}

/// Namespace syntax (server.md S-9.12.1): `^[a-z0-9-]+(\.[a-z0-9-]+)+$`, length <= 253,
/// labels 1..=63 chars, no label starting or ending with `-`.
pub fn is_valid_namespace(ns: &str) -> bool {
    if ns.is_empty() || ns.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = ns.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

/// Validates and normalizes `public_url`: `http://` or `https://`, non-empty authority,
/// no query, fragment, whitespace or userinfo; trailing `/` removed.
pub fn normalize_public_url(u: &str) -> Result<String, ConfigError> {
    let rest = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
        .ok_or_else(|| invalid("public_url must start with http:// or https://"))?;
    if u.contains(['?', '#']) {
        return Err(invalid("public_url must not have a query or fragment"));
    }
    if u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("public_url must not contain whitespace"));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(invalid("public_url has no host"));
    }
    if authority.contains('@') {
        return Err(invalid("public_url must not contain userinfo"));
    }
    // authority = host [":" port]; host = "[" IPv6 "]" | reg-name / IPv4.
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (addr, after) = v6
            .split_once(']')
            .ok_or_else(|| invalid("public_url has an unterminated IPv6 literal"))?;
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(invalid("public_url has an invalid IPv6 literal"));
        }
        let port = match after {
            "" => None,
            p => Some(
                p.strip_prefix(':')
                    .ok_or_else(|| invalid("public_url has garbage after the IPv6 literal"))?,
            ),
        };
        (None, port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (Some(h), Some(p)),
            None => (Some(authority), None),
        }
    };
    if let Some(h) = host
        && (h.is_empty()
            || h.starts_with(['.', '-'])
            || h.contains("..")
            || !h
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-'))
    {
        return Err(invalid("public_url has an invalid host"));
    }
    if let Some(p) = port
        && (p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()) || p.parse::<u16>().is_err())
    {
        return Err(invalid("public_url has an invalid port"));
    }
    Ok(u.trim_end_matches('/').to_string())
}

impl Config {
    /// Parses TOML (no environment, no validation).
    pub fn from_toml_str(s: &str) -> Result<Config, ConfigError> {
        let mut c: Config = toml::from_str(s).map_err(|e| ConfigError::Parse(e.to_string()))?;
        if c.log_filter.is_empty() {
            c.log_filter = "info".into();
        }
        Ok(c)
    }

    /// Reads the file at `path` (no environment, no validation).
    pub fn from_file(path: &Path) -> Result<Config, ConfigError> {
        let s = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&s)
    }

    /// Applies the environment overrides of S-15.1 from `env`.
    pub fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
        if let Some(v) = env(ENV_LISTEN) {
            self.listen = v.parse().map_err(|e| ConfigError::Env {
                var: ENV_LISTEN,
                msg: format!("{e}"),
            })?;
        }
        if let Some(v) = env(ENV_PUBLIC_URL) {
            self.public_url = v;
        }
        if let Some(v) = env(ENV_DATA_DIR) {
            if v.is_empty() {
                return Err(ConfigError::Env {
                    var: ENV_DATA_DIR,
                    msg: "empty".into(),
                });
            }
            self.data_dir = PathBuf::from(v);
        }
        #[cfg(not(target_arch = "wasm32"))]
        crate::blob::S3Config::apply_env(&mut self.s3, &env).map_err(|e| invalid(e.to_string()))?;
        #[cfg(not(target_arch = "wasm32"))]
        self.database
            .apply_env(&env)
            .map_err(|e| invalid(e.to_string()))?;
        self.foundationdb
            .apply_env(&env)
            .map_err(|e| invalid(e.to_string()))?;
        self.uploads.apply_env(&env)?;
        self.realtime.apply_env(&env)?;
        self.metrics.apply_env(&env)?;
        self.apply_shutdown(&env)?;
        self.apply_space_policy(&env)?;
        if let Some(v) = env(ENV_FILESYSTEM_SPACES) {
            self.filesystem_spaces_file = Some(v.into());
        }
        if let Some(v) = env(ENV_CLUSTER) {
            self.cluster = v.parse().map_err(|_| ConfigError::Env {
                var: ENV_CLUSTER,
                msg: "expected true or false".into(),
            })?;
        }
        if let Some(v) = env("FSYNC_REPLICA_NAME") {
            self.replica_name = Some(v);
        }
        if let Some(v) = env(ENV_LOG) {
            self.log_filter = v;
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn metadata_backend(&self) -> &'static str {
        if self.foundationdb.enabled() {
            "FoundationDB"
        } else if self.database.enabled() {
            "PostgreSQL"
        } else {
            "SQLite"
        }
    }

    /// Checked again by operator commands that only open storage.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn validate_metadata(&self) -> Result<(), crate::StoreError> {
        use crate::StoreError::Backend;
        self.database.validate()?;
        self.foundationdb.validate()?;
        if self.foundationdb.enabled() {
            if self.database.enabled() {
                return Err(Backend("configure only one metadata database".into()));
            }
            if self.cluster && self.s3.is_none() {
                return Err(Backend(
                    "A FoundationDB API cluster requires S3 with private local scratch space"
                        .into(),
                ));
            }
            if self.cluster && self.foundationdb.live_addr.is_none() {
                return Err(Backend(
                    "a FoundationDB cluster requires a private FSYNC_FDB_LIVE_ADDR per replica"
                        .into(),
                ));
            }
        }
        if let Some(s3) = &self.s3 {
            if self.require_nfs {
                return Err(Backend("S3 needs a private local data directory".into()));
            }
            let external = self.database.enabled() || self.foundationdb.enabled();
            if s3.sqlite && (external || self.cluster) {
                return Err(Backend(
                    "FSYNC_S3_SQLITE requires one server with local SQLite metadata".into(),
                ));
            }
            if !s3.sqlite && !external {
                return Err(Backend(
                    "Choose PostgreSQL or FoundationDB, or set FSYNC_S3_SQLITE=true for a new single-server installation".into(),
                ));
            }
        }
        Ok(())
    }

    /// Apply the shutdown deadline in both the API and Drive binaries.
    pub fn apply_shutdown(
        &mut self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), ConfigError> {
        if let Some(v) = env(ENV_SHUTDOWN_TIMEOUT) {
            self.shutdown_timeout_secs = v.parse().map_err(|_| ConfigError::Env {
                var: ENV_SHUTDOWN_TIMEOUT,
                msg: "expected a number of seconds".into(),
            })?;
        }
        Ok(())
    }

    /// Apply storage configuration in both the API and Drive binaries.
    pub fn apply_space_policy(
        &mut self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), ConfigError> {
        use fsync_proto::Confidentiality;
        if let Some(v) = env("FSYNC_STORAGE_FILE") {
            self.storage_file = Some(v.into());
        }
        if let Some(v) = env("FSYNC_HOME_CONFIDENTIALITY") {
            self.spaces.home = match v.as_str() {
                "e2ee" => Confidentiality::E2ee,
                "plaintext" => Confidentiality::Plaintext,
                _ => {
                    return Err(invalid(
                        "FSYNC_HOME_CONFIDENTIALITY must be e2ee or plaintext",
                    ));
                }
            };
        }
        for (var, field) in [
            ("FSYNC_SHARED_REFS", &mut self.shared_refs),
            ("FSYNC_SHARED_REF_GRANTS", &mut self.shared_ref_grants),
            ("FSYNC_ALLOW_E2EE", &mut self.spaces.allow_e2ee),
            ("FSYNC_ALLOW_PLAINTEXT", &mut self.spaces.allow_plaintext),
            ("FSYNC_PLAINTEXT_LOGIN", &mut self.spaces.plaintext_login),
        ] {
            if let Some(v) = env(var) {
                *field = v.parse().map_err(|_| ConfigError::Env {
                    var,
                    msg: "expected true or false".into(),
                })?;
            }
        }
        self.validate_space_policy()
    }

    fn validate_space_policy(&self) -> Result<(), ConfigError> {
        if self.shared_ref_grants && !self.shared_refs {
            return Err(invalid(
                "FSYNC_SHARED_REF_GRANTS requires FSYNC_SHARED_REFS",
            ));
        }
        if !self.spaces.valid() {
            return Err(invalid(
                "The home profile must be allowed and plaintext login requires plaintext spaces",
            ));
        }
        Ok(())
    }

    /// Start-time validation and normalization (S-15.1).
    pub fn validate(&mut self) -> Result<(), ConfigError> {
        self.validate_space_policy()?;
        self.public_url = normalize_public_url(&self.public_url)?;
        #[cfg(not(target_arch = "wasm32"))]
        self.validate_metadata()
            .map_err(|e| invalid(e.to_string()))?;
        if let Some(name) = &self.replica_name
            && (name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
        {
            return Err(invalid(
                "FSYNC_REPLICA_NAME must be 1 to 128 letters, digits, dots, underscores or hyphens",
            ));
        }
        if let Some(path) = &self.filesystem_spaces_file {
            if !cfg!(target_os = "linux") {
                return Err(invalid("Native filesystem spaces require a Linux host"));
            }
            if self.cluster {
                return Err(invalid(
                    "Native filesystem spaces require a single active Sync process",
                ));
            }
            if !path.is_absolute() {
                return Err(invalid(
                    "FSYNC_FILESYSTEM_SPACES_FILE must be an absolute path",
                ));
            }
            if !self.public_url_is_loopback() && !self.public_url.starts_with("https://") {
                return Err(invalid(
                    "Native filesystem spaces require an HTTPS public URL or loopback",
                ));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.cluster {
            if self.s3.is_none() {
                return Err(invalid(
                    "FSYNC_CLUSTER requires PostgreSQL and S3 or FoundationDB and S3",
                ));
            }
            if self.oidc.dev_issuer || self.oidc.dev_test_endpoints {
                return Err(invalid(
                    "FSYNC_CLUSTER cannot use a process-local development issuer",
                ));
            }
        }
        #[cfg(target_arch = "wasm32")]
        if self.cluster || self.require_nfs || self.storage_file.is_some() || self.oidc.dev_issuer {
            return Err(invalid(
                "The embedded server requires single-node storage and an injected identity provider",
            ));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(s3) = &self.s3 {
            s3.validate().map_err(|e| invalid(e.to_string()))?;
        }
        if self.data_dir.as_os_str().is_empty() {
            return Err(invalid("data_dir must not be empty"));
        }
        if self.session.ttl_secs == 0 {
            return Err(invalid("session.ttl_secs must be positive"));
        }

        // Plans.
        if self.plans.plan.is_empty() {
            return Err(invalid("at least one plan is required"));
        }
        let mut names = std::collections::HashSet::new();
        for p in &self.plans.plan {
            if p.name.is_empty() {
                return Err(invalid("plan name must not be empty"));
            }
            if !names.insert(p.name.as_str()) {
                return Err(invalid(format!("duplicate plan {:?}", p.name)));
            }
            if parse_quota(&p.quota).is_none() {
                return Err(invalid(format!(
                    "plan {:?}: invalid quota {:?}",
                    p.name, p.quota
                )));
            }
            for (ns, q) in &p.namespace_quota {
                if !is_valid_namespace(ns) {
                    return Err(invalid(format!(
                        "plan {:?}: invalid namespace {ns:?}",
                        p.name
                    )));
                }
                if parse_quota(q).is_none() {
                    return Err(invalid(format!(
                        "plan {:?}: invalid quota {q:?} for {ns}",
                        p.name
                    )));
                }
            }
            if let Some(r) = &p.retention {
                r.validate(&format!("plan {:?} retention", p.name))?;
            }
        }
        if self.plans.default_plan().is_none() {
            return Err(invalid(format!(
                "default plan {:?} is not defined",
                self.plans.default
            )));
        }
        if let Some(r) = &self.retention {
            r.validate("retention")?;
        }

        // OIDC issuers.
        let mut iss = std::collections::HashSet::new();
        for i in &self.oidc.issuers {
            if !(i.issuer.starts_with("https://") || i.issuer.starts_with("http://")) {
                return Err(invalid(format!(
                    "oidc issuer {:?} must be an http(s) URL",
                    i.issuer
                )));
            }
            if !iss.insert(i.issuer.as_str()) {
                return Err(invalid(format!("duplicate oidc issuer {:?}", i.issuer)));
            }
            if let Some(a) = &i.audiences
                && a.is_empty()
            {
                return Err(invalid(format!(
                    "oidc issuer {:?}: audiences must not be empty (omit it to accept any)",
                    i.issuer
                )));
            }
        }

        // Metering keys.
        let mut ids = std::collections::HashSet::new();
        for k in &self.metering.keys {
            if k.key_id.is_empty() {
                return Err(invalid("metering key_id must not be empty"));
            }
            if !ids.insert(k.key_id.as_str()) {
                return Err(invalid(format!("duplicate metering key {:?}", k.key_id)));
            }
            if k.suite != 1 {
                return Err(invalid(format!(
                    "metering key {:?}: only suite 1 is supported",
                    k.key_id
                )));
            }
            k.check_public_key()?;
        }

        self.uploads.validate()?;
        self.realtime.validate()?;
        self.metrics.validate()?;
        if self.shutdown_timeout_secs > 3600 {
            return Err(invalid("shutdown_timeout_secs must be at most 3600"));
        }

        // Rate limits.
        let r = &self.rate_limit;
        if r.enabled
            && (r.per_account_rps == 0
                || r.per_account_burst == 0
                || r.per_ip_rps == 0
                || r.per_ip_burst == 0)
        {
            return Err(invalid("rate limits must be positive when enabled"));
        }
        if self.log_filter.is_empty() {
            self.log_filter = "info".into();
        }
        Ok(())
    }

    /// The config file path: `--config <path>` if given, else `FSYNC_CONFIG`, else
    /// none (all defaults).
    pub fn resolve_path(
        cli: Option<PathBuf>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Option<PathBuf> {
        cli.or_else(|| env(ENV_CONFIG).filter(|s| !s.is_empty()).map(PathBuf::from))
    }

    /// Full S-15.1 loading: file (or defaults), environment overrides, validation.
    pub fn load_with(
        cli_path: Option<PathBuf>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Config, ConfigError> {
        let mut c = match Self::resolve_path(cli_path, &env) {
            Some(p) => Self::from_file(&p)?,
            None => Config::default(),
        };
        c.apply_env(&env)?;
        c.validate()?;
        Ok(c)
    }

    /// [`Config::load_with`] using the process environment.
    pub fn load(cli_path: Option<PathBuf>) -> Result<Config, ConfigError> {
        Self::load_with(cli_path, |k| std::env::var(k).ok())
    }

    /// `<data_dir>/meta.sqlite3` (S-5.2).
    pub fn meta_path(&self) -> PathBuf {
        self.data_dir.join("meta.sqlite3")
    }

    /// `<data_dir>/blobs` (S-6.2).
    pub fn blobs_dir(&self) -> PathBuf {
        self.data_dir.join("blobs")
    }

    /// `<data_dir>/tmp`: upload staging files (S-10.6.3).
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }

    /// `<data_dir>/oidc-es256.der` (S-13.1).
    pub fn dev_issuer_key_path(&self) -> PathBuf {
        self.data_dir.join("oidc-es256.der")
    }

    /// Mail directory for `kind = "dir"`.
    pub fn mail_dir(&self) -> PathBuf {
        self.mail
            .dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("outbox"))
    }

    /// Whether `public_url` points at a loopback host (dev issuer warning, S-13.1).
    pub fn public_url_is_loopback(&self) -> bool {
        let rest = self
            .public_url
            .strip_prefix("https://")
            .or_else(|| self.public_url.strip_prefix("http://"))
            .unwrap_or(&self.public_url);
        let authority = rest.split('/').next().unwrap_or("");
        let host = if let Some(h) = authority.strip_prefix('[') {
            h.split(']').next().unwrap_or("")
        } else {
            authority.rsplit_once(':').map_or(authority, |(h, _)| h)
        };
        host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// server.md S-15.1: defaults equal the values shown.
    #[test]
    fn plaintext_requires_explicit_creation_and_login_settings() {
        use fsync_proto::Confidentiality::{E2ee, Plaintext};
        let mut cfg = Config::default();
        assert!(cfg.spaces.allows(E2ee));
        assert!(!cfg.spaces.allows(Plaintext));
        for (var, value) in [
            ("FSYNC_HOME_CONFIDENTIALITY", "invalid"),
            ("FSYNC_HOME_CONFIDENTIALITY", "plaintext"),
            ("FSYNC_ALLOW_E2EE", "false"),
            ("FSYNC_ALLOW_PLAINTEXT", "yes"),
            ("FSYNC_PLAINTEXT_LOGIN", "true"),
        ] {
            assert!(
                Config::default()
                    .apply_space_policy(|k| (k == var).then(|| value.into()))
                    .is_err()
            );
        }
        cfg.apply_space_policy(|k| match k {
            "FSYNC_HOME_CONFIDENTIALITY" => Some("plaintext".into()),
            "FSYNC_ALLOW_PLAINTEXT" | "FSYNC_PLAINTEXT_LOGIN" => Some("true".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.spaces.home, Plaintext);
        assert!(cfg.spaces.allows(E2ee) && cfg.spaces.allows(Plaintext));
        assert!(cfg.spaces.plaintext_login);
    }

    #[test]
    fn space_policy_rejects_typos_and_keeps_discovery_defaults() {
        assert!(
            Config::from_toml_str(
                "[spaces]
allow_plaintex = true"
            )
            .is_err()
        );
        let c = Config::from_toml_str(
            "[spaces]
allow_plaintext = true",
        )
        .unwrap();
        assert_eq!(
            c.spaces,
            SpacePolicy {
                allow_plaintext: true,
                ..SpacePolicy::default()
            }
        );
    }

    #[test]
    fn defaults_match_s15() {
        let mut c = Config::from_toml_str("").unwrap();
        assert_eq!(c, Config::default());
        c.validate().unwrap();
        assert_eq!(c.listen.to_string(), "127.0.0.1:8080");
        assert_eq!(c.public_url, "http://127.0.0.1:8080");
        assert_eq!(c.data_dir, PathBuf::from("./data"));
        assert_eq!(c.session.ttl_secs, 3600, "SI-1");
        assert_eq!(c.session.id_token_max_age_days, 30);
        assert!(c.oidc.dev_issuer);
        assert!(!c.oidc.dev_test_endpoints);
        assert!(c.metering.enabled);
        assert_eq!(c.plans.default, "standard");
        assert_eq!(
            c.plans.default_plan().unwrap().quota_bytes(),
            Some(100 << 30)
        );
        assert_eq!(c.mail.kind, MailKind::Log);
        assert_eq!(c.mail_dir(), PathBuf::from("./data/outbox"));
        assert!(c.rate_limit.enabled);
        assert!(!c.rate_limit.trust_forwarded_for);
        assert_eq!(
            (
                c.rate_limit.per_account_rps,
                c.rate_limit.per_account_burst,
                c.rate_limit.per_ip_rps,
                c.rate_limit.per_ip_burst
            ),
            (50, 200, 10, 50)
        );
        assert!(c.workers.enabled);
        assert!(c.truncation.enabled);
        assert_eq!(c.log_filter, "info");
        assert_eq!(c.shutdown_timeout_secs, 40);
        assert_eq!(c.meta_path(), PathBuf::from("./data/meta.sqlite3"));
        assert_eq!(c.blobs_dir(), PathBuf::from("./data/blobs"));
        assert!(c.public_url_is_loopback());
    }

    #[test]
    fn shutdown_deadline() {
        let mut c = Config::from_toml_str("shutdown_timeout_secs = 5").unwrap();
        c.apply_env(|k| (k == ENV_SHUTDOWN_TIMEOUT).then(|| "300".into()))
            .unwrap();
        c.validate().unwrap();
        assert_eq!(c.shutdown_timeout_secs, 300);
        for bad in ["-1", "10m", ""] {
            assert!(
                c.apply_env(|k| (k == ENV_SHUTDOWN_TIMEOUT).then(|| bad.into()))
                    .is_err()
            );
        }
        c.shutdown_timeout_secs = 3601;
        assert!(c.validate().is_err());
    }

    #[test]
    fn upload_limits() {
        let mut c = Config::from_toml_str("[uploads]\nspool_size = \"512MiB\"").unwrap();
        c.apply_env(|k| match k {
            "FSYNC_UPLOAD_MAX_PER_ACCOUNT" => Some("8".into()),
            "FSYNC_UPLOAD_MAX_CONCURRENT" => Some(String::new()),
            _ => None,
        })
        .unwrap();
        c.validate().unwrap();
        assert_eq!(c.uploads.spool_bytes(), Some(512 << 20));
        assert_eq!(
            (c.uploads.max_per_account, c.uploads.max_concurrent),
            (8, 256)
        );
        for (var, bad) in [
            ("FSYNC_UPLOAD_SPOOL_SIZE", "63MiB"),
            ("FSYNC_UPLOAD_SPOOL_SIZE", "2 GB"),
            ("FSYNC_UPLOAD_MAX_CONCURRENT", "0"),
            ("FSYNC_UPLOAD_MAX_PER_ACCOUNT", "many"),
            ("FSYNC_UPLOAD_IDLE_TIMEOUT_SECS", "0"),
        ] {
            let mut c = Config::default();
            let set = c.apply_env(|k| (k == var).then(|| bad.into()));
            assert!(set.and_then(|()| c.validate()).is_err(), "{var}={bad}");
        }
    }

    #[test]
    fn realtime_limits() {
        let mut c = Config::from_toml_str("[realtime]\nmax_subscriptions = 20000").unwrap();
        let set = |c: &mut Config, vars: &[(&str, &str)]| {
            let find = |k: &str| vars.iter().find(|v| v.0 == k).map(|v| v.1.to_string());
            c.apply_env(find).and_then(|()| c.validate())
        };
        set(&mut c, &[("FSYNC_REALTIME_MAX_CONNECTIONS", "")]).unwrap();
        let mut want = RealtimeConfig {
            max_subscriptions: 20_000,
            ..RealtimeConfig::default()
        };
        assert_eq!(
            (want.max_connections, want.queue_bytes),
            (2048, 134_217_728)
        );
        assert_eq!(c.realtime, want);
        for size in ["536870912", "512MiB"] {
            let vars = [
                ("FSYNC_REALTIME_QUEUE_BYTES", size),
                ("FSYNC_REALTIME_MAX_CONNECTIONS", "10000"),
                ("FSYNC_REALTIME_MAX_SUBSCRIPTIONS", "640000"),
            ];
            set(&mut c, &vars).unwrap();
        }
        want.queue_bytes = 512 << 20;
        want.max_connections = 10_000;
        want.max_subscriptions = 640_000;
        assert_eq!(c.realtime, want);
        for (var, value) in [
            ("FSYNC_REALTIME_QUEUE_BYTES", "63MiB"),
            ("FSYNC_REALTIME_QUEUE_BYTES", "4GiB"),
            ("FSYNC_REALTIME_QUEUE_BYTES", "128 MB"),
            ("FSYNC_REALTIME_MAX_CONNECTIONS", "0"),
            // Less than 16 KiB each.
            ("FSYNC_REALTIME_MAX_CONNECTIONS", "8193"),
            ("FSYNC_REALTIME_MAX_CONNECTIONS", "many"),
            ("FSYNC_REALTIME_MAX_SUBSCRIPTIONS", "9999"),
        ] {
            let mut c = Config::default();
            assert!(set(&mut c, &[(var, value)]).is_err(), "{var}={value}");
        }
    }

    /// A structurally valid suite-1 SigPublicKey (crypto C-4.1 layout).
    fn good_key_bytes() -> Vec<u8> {
        let mut b = vec![0x01];
        b.extend((0..1952u32).map(|i| (i % 251) as u8));
        b.push(0x04);
        b.extend([0x11; 96]);
        b
    }

    fn good_key() -> String {
        crate::ids::b64_encode(&good_key_bytes())
    }

    /// server.md S-15.1 "metering keys decode": the suite-1 SigPublicKey layout is
    /// checked at start (review fix; "AQID" used to pass).
    #[test]
    fn metering_key_layout() {
        let key = |b: &[u8]| MeteringKey {
            key_id: "k".into(),
            suite: 1,
            public_key: crate::ids::b64_encode(b),
        };
        let good = good_key_bytes();
        assert_eq!(good.len(), SIG_PUBLIC_KEY_LEN);
        assert_eq!(key(&good).check_public_key().unwrap(), good);
        assert!(key(&[1, 2, 3]).check_public_key().is_err());
        assert!(key(&good[..2049]).check_public_key().is_err());
        let mut long = good.clone();
        long.push(0);
        assert!(key(&long).check_public_key().is_err());
        let mut bad_suite = good.clone();
        bad_suite[0] = 0x02;
        assert!(key(&bad_suite).check_public_key().is_err());
        let mut compressed = good.clone();
        compressed[1953] = 0x02;
        assert!(key(&compressed).check_public_key().is_err());
    }

    /// server.md S-15.1: the full example file parses.
    #[test]
    fn full_file_parses() {
        let toml = r#"
listen = "0.0.0.0:9000"
public_url = "https://sync.example.com/"
data_dir = "/var/lib/fsync"

[session]
ttl_secs = 7200
id_token_max_age_days = 7

[oidc]
dev_issuer = false
dev_test_endpoints = true
[[oidc.issuers]]
issuer = "https://accounts.example.com"
audiences = ["client-a", "client-b"]
[[oidc.issuers]]
issuer = "https://other.example.com"

[metering]
enabled = true
[[metering.keys]]
key_id = "op-2026"
suite = 1
public_key = "GOODKEY"

[plans]
default = "free"
[[plans.plan]]
name = "free"
quota = "5GiB"
retention = { versions = [{ keep = "all", for_days = 30 }, { keep = "monthly" }], trash_days = 30 }
namespace_quota = { "org.example.drive" = "10GiB" }
[[plans.plan]]
name = "pro"
quota = "1TiB"
retention = { versions = "none", trash_days = 0 }

[retention]
versions = [{ keep = "daily", for_days = 365 }]
trash_days = 14

[mail]
kind = "dir"
dir = "/tmp/outbox"

[rate_limit]
enabled = false
trust_forwarded_for = true

[workers]
enabled = false

[truncation]
enabled = false
"#;
        let toml = toml.replace("GOODKEY", &good_key());
        let mut c = Config::from_toml_str(&toml).unwrap();
        c.validate().unwrap();
        assert_eq!(
            c.public_url, "https://sync.example.com",
            "trailing / removed"
        );
        assert!(!c.public_url_is_loopback());
        assert_eq!(c.oidc.issuers.len(), 2);
        assert_eq!(c.oidc.issuers[1].audiences, None);
        assert_eq!(
            c.metering.keys[0].public_key_bytes().unwrap(),
            good_key_bytes()
        );
        let free = c.plans.default_plan().unwrap();
        assert_eq!(free.quota_bytes(), Some(5 << 30));
        assert_eq!(
            free.namespace_quota_bytes("org.example.drive"),
            Some(10 << 30)
        );
        assert_eq!(free.namespace_quota_bytes("org.example.other"), None);
        match &free.retention.as_ref().unwrap().versions {
            VersionsConfig::Rules(r) => {
                assert_eq!(r.len(), 2);
                assert_eq!(r[0].keep, Keep::All);
                assert_eq!(r[1].for_days, None);
            }
            v => panic!("{v:?}"),
        }
        assert_eq!(
            c.plans
                .get("pro")
                .unwrap()
                .retention
                .as_ref()
                .unwrap()
                .versions,
            VersionsConfig::None(NoneTag::None)
        );
        assert_eq!(c.retention.as_ref().unwrap().trash_days, 14);
        assert_eq!(c.mail_dir(), PathBuf::from("/tmp/outbox"));
        assert!(!c.workers.enabled);
        // Unspecified members keep their defaults.
        assert_eq!(c.rate_limit.per_ip_rps, 10);
    }

    /// server.md S-15.1: `deny_unknown_fields` at every level.
    #[test]
    fn unknown_fields_rejected() {
        for bad in [
            "lisen = \"127.0.0.1:1\"",
            "[session]\nttl = 5",
            "[oidc]\n[[oidc.issuers]]\nissuer = \"https://a\"\nextra = 1",
            "[plans]\n[[plans.plan]]\nname = \"x\"\nquota = \"1B\"\nfoo = 1",
            "[workers]\nenable = true",
            "[mail]\nkind = \"smtp\"",
            "log_filter = \"debug\"",
        ] {
            assert!(
                matches!(Config::from_toml_str(bad), Err(ConfigError::Parse(_))),
                "{bad}"
            );
        }
    }

    /// server.md S-15.1: environment overrides apply after the file.
    #[test]
    fn cluster_requires_shared_services() {
        let mut cfg = Config::default();
        assert!(!cfg.cluster);
        assert!(
            cfg.apply_env(|k| (k == ENV_CLUSTER).then(|| "auto".into()))
                .is_err()
        );
        cfg.apply_env(|k| (k == ENV_CLUSTER).then(|| "true".into()))
            .unwrap();
        assert!(cfg.cluster);
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("PostgreSQL and S3")
        );
        cfg.database.url = Some("host=localhost dbname=sync".into());
        assert!(cfg.validate().is_err());
        cfg.apply_env(|k| (k == ENV_CLUSTER).then(|| "false".into()))
            .unwrap();
        assert!(!cfg.cluster);
    }

    #[test]
    fn env_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(
            &path,
            "listen = \"127.0.0.1:1000\"\npublic_url = \"http://a.example\"\n",
        )
        .unwrap();
        let env = |k: &str| match k {
            ENV_LISTEN => Some("127.0.0.1:2000".to_string()),
            ENV_DATA_DIR => Some("/srv/data".to_string()),
            ENV_LOG => Some("debug".to_string()),
            _ => None,
        };
        let c = Config::load_with(Some(path.clone()), env).unwrap();
        assert_eq!(c.listen.port(), 2000);
        assert_eq!(c.public_url, "http://a.example");
        assert_eq!(c.data_dir, PathBuf::from("/srv/data"));
        assert_eq!(c.log_filter, "debug");

        // FSYNC_CONFIG is used when --config is absent; --config wins.
        let p2 = path.to_string_lossy().to_string();
        let env2 = move |k: &str| (k == ENV_CONFIG).then(|| p2.clone());
        let c = Config::load_with(None, &env2).unwrap();
        assert_eq!(c.listen.port(), 1000);
        assert_eq!(
            Config::resolve_path(Some("/x".into()), &env2),
            Some(PathBuf::from("/x"))
        );
        assert_eq!(Config::resolve_path(None, no_env), None);
        let c = Config::load_with(None, no_env).unwrap();
        assert_eq!(c.public_url, "http://127.0.0.1:8080");

        let bad = |k: &str| (k == ENV_LISTEN).then(|| "not-an-addr".to_string());
        assert!(matches!(
            Config::load_with(None, bad),
            Err(ConfigError::Env {
                var: ENV_LISTEN,
                ..
            })
        ));
        let bad = |k: &str| (k == ENV_PUBLIC_URL).then(|| "ftp://x".to_string());
        assert!(matches!(
            Config::load_with(None, bad),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            Config::load_with(Some(dir.path().join("missing.toml")), no_env),
            Err(ConfigError::Read { .. })
        ));
    }

    /// server.md S-15.1: public_url parses as http(s) URL without query/fragment, stored
    /// without trailing `/`.
    #[test]
    fn public_url_validation() {
        assert_eq!(
            normalize_public_url("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_public_url("https://x.example/sync//").unwrap(),
            "https://x.example/sync"
        );
        assert_eq!(
            normalize_public_url("http://[::1]:8080").unwrap(),
            "http://[::1]:8080"
        );
        assert_eq!(
            normalize_public_url("https://[2001:db8::1]/api").unwrap(),
            "https://[2001:db8::1]/api"
        );
        assert_eq!(
            normalize_public_url("https://sync-1.Example.com:443").unwrap(),
            "https://sync-1.Example.com:443"
        );
        for bad in [
            "x.example",
            "ftp://x.example",
            "https://",
            "https:///path",
            "https://x.example?a=1",
            "https://x.example/#f",
            "https://x .example",
            "https://u:p@x.example",
            "https://x.example:99999",
            "https://x.example:",
            "HTTPS://x.example",
            "http://:8080",
            "http://[::1",
            "http://[::1]x",
            "http://[::1]:",
            "http://[zz]:80",
            "http://[]",
            "http://a:b:c",
            "http://x.example:+80",
            "http://x_y.example",
            "http://.example",
            "http://-x.example",
            "http://a..b",
            "http://%61.example",
        ] {
            assert!(normalize_public_url(bad).is_err(), "{bad}");
        }
        let mut c = Config {
            public_url: "http://[::1]:9/".into(),
            ..Config::default()
        };
        c.validate().unwrap();
        assert!(c.public_url_is_loopback());
        c.public_url = "http://localhost:9".into();
        assert!(c.public_url_is_loopback());
    }

    /// encoding.md E-15.4: quota grammar, `n * 1024^k`, must fit u64.
    #[test]
    fn quota_grammar() {
        assert_eq!(parse_quota("50GiB"), Some(53_687_091_200));
        assert_eq!(parse_quota("0B"), Some(0));
        assert_eq!(parse_quota("1KiB"), Some(1024));
        assert_eq!(parse_quota("3MiB"), Some(3 << 20));
        assert_eq!(parse_quota("2TiB"), Some(2 << 40));
        assert_eq!(parse_quota("18446744073709551615B"), Some(u64::MAX));
        assert_eq!(parse_quota("16777216TiB"), None, "overflow");
        assert_eq!(parse_quota("18446744073709551616B"), None, "overflow");
        for bad in [
            "", "GiB", "01GiB", "00B", "1gib", "1 GiB", "1GB", "1PiB", "-1B", "+1B", "1.5GiB",
            "1GiBx", "1",
        ] {
            assert_eq!(parse_quota(bad), None, "{bad}");
        }
    }

    /// server.md S-9.12.1 namespace syntax.
    #[test]
    fn namespace_syntax() {
        assert!(is_valid_namespace("org.example.drive"));
        assert!(is_valid_namespace("a.b"));
        assert!(is_valid_namespace("x-1.y2"));
        for bad in [
            "",
            "org",
            "Org.example",
            "org..example",
            ".org.example",
            "org.example.",
            "-org.example",
            "org-.example",
            "org.exa_mple",
            "org.ex ample",
        ] {
            assert!(!is_valid_namespace(bad), "{bad}");
        }
        let long_label = format!("{}.b", "a".repeat(64));
        assert!(!is_valid_namespace(&long_label));
        let ok_label = format!("{}.b", "a".repeat(63));
        assert!(is_valid_namespace(&ok_label));
        let too_long = vec!["a".repeat(63); 4].join(".") + ".bb";
        assert!(too_long.len() > 253);
        assert!(!is_valid_namespace(&too_long));
    }

    /// server.md S-15.1 start-time validation: quotas, retention, metering keys, plans.
    #[test]
    fn validation_errors() {
        let cases = [
            "[[plans.plan]]\nname = \"standard\"\nquota = \"10GB\"",
            "[plans]\ndefault = \"gold\"",
            "[[plans.plan]]\nname = \"a\"\nquota = \"1B\"\n[[plans.plan]]\nname = \"a\"\nquota = \"1B\"\n[plans]\ndefault = \"a\"",
            "[[plans.plan]]\nname = \"standard\"\nquota = \"1B\"\nnamespace_quota = { \"bad\" = \"1B\" }",
            "[[plans.plan]]\nname = \"standard\"\nquota = \"1B\"\nnamespace_quota = { \"a.b\" = \"1XB\" }",
            "[[plans.plan]]\nname = \"standard\"\nquota = \"1B\"\nretention = { versions = [{ keep = \"all\" }, { keep = \"daily\", for_days = 3 }], trash_days = 1 }",
            "[[plans.plan]]\nname = \"standard\"\nquota = \"1B\"\nretention = { versions = [], trash_days = 1 }",
            "[retention]\nversions = [{ keep = \"monthly\" }, { keep = \"all\" }]\ntrash_days = 1",
            "[[metering.keys]]\nkey_id = \"k\"\nsuite = 2\npublic_key = \"GOODKEY\"",
            "[[metering.keys]]\nkey_id = \"k\"\nsuite = 1\npublic_key = \"AQID\"",
            "[[metering.keys]]\nkey_id = \"k\"\nsuite = 1\npublic_key = \"AQ==\"",
            "[[metering.keys]]\nkey_id = \"k\"\nsuite = 1\npublic_key = \"\"",
            "[[metering.keys]]\nkey_id = \"k\"\nsuite = 1\npublic_key = \"GOODKEY\"\n[[metering.keys]]\nkey_id = \"k\"\nsuite = 1\npublic_key = \"GOODKEY\"",
            "[[oidc.issuers]]\nissuer = \"accounts.example.com\"",
            "[[oidc.issuers]]\nissuer = \"https://a\"\naudiences = []",
            "[session]\nttl_secs = 0",
            "[rate_limit]\nper_ip_rps = 0",
            "public_url = \"http://x?y\"",
        ];
        let key = good_key();
        for toml in cases {
            let toml = toml.replace("GOODKEY", &key);
            let parsed = Config::from_toml_str(&toml);
            let r = parsed.and_then(|mut c| c.validate());
            assert!(r.is_err(), "{toml}");
        }
        // The metering cases above fail for the stated reason only: one well-formed key
        // is accepted.
        let ok = format!("[[metering.keys]]\nkey_id = \"k\"\nsuite = 1\npublic_key = \"{key}\"");
        Config::from_toml_str(&ok).unwrap().validate().unwrap();
        // Unknown `keep` and negative days fail at parse time.
        assert!(
            Config::from_toml_str(
                "[retention]\nversions = [{ keep = \"weekly\", for_days = 1 }]\ntrash_days = 1"
            )
            .is_err()
        );
        assert!(
            Config::from_toml_str(
                "[retention]\nversions = [{ keep = \"all\", for_days = -1 }]\ntrash_days = 1"
            )
            .is_err()
        );
        assert!(Config::from_toml_str("[retention]\nversions = \"some\"\ntrash_days = 1").is_err());
    }
}
