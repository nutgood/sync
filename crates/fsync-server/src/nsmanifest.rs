//! Namespaces and application manifests (spec 14.3-14.5, server.md S-9.12).
//!
//! - [`ManifestFetcher`]: pluggable `GET https://<domain>/.well-known/fsync-app.json`
//!   ([`HttpsManifestFetcher`] in production, [`StaticManifestFetcher`] in tests).
//! - Fetching ([`refresh`]): only namespaces with a space on the instance (SI-35), results
//!   cached in `ns_manifest`, used for at most 24 h after the fetch (spec 14.4), failed
//!   attempts retried no sooner than 1 h later, refreshed by the worker after 23 h.
//! - Policy ([`ns_policy`]): parsing with per-member sanitizing, `verified`, grant
//!   verification against the instance metering keys (spec 14.5, encoding.md E-14.6),
//!   effective metering, namespace cap and the manifest's retention.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use bytes::Bytes;
use fsync_crypto::sig::SigPublicKey;
use fsync_proto::api::{
    AppManifest, KeyChoice, ManifestGrant, Metering, MeteringKey as ProtoMeteringKey, Retention,
    RetentionVersions, parse_quota, verify_grant,
};
use fsync_proto::json::{B64, Date, Time};
use serde_json::Value;

use crate::blob::BoxFut;
use crate::clock::{DAY, Ms};
use crate::config::{
    Config, Keep as CfgKeep, MeteringConfig, PlanConfig, RetentionConfig, VersionsConfig,
    is_valid_namespace,
};
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::tables::{self, NsRow};
use crate::store::{ReadTx, StoreError, run_read, run_write};

/// A fetched manifest is used for at most this long (spec 14.4).
pub const MANIFEST_CACHE_MS: Ms = DAY;
/// The refresh worker refetches rows older than this (S-9.12.2).
pub const REFRESH_AFTER_MS: Ms = 23 * 3_600_000;
/// A failed attempt is retried no sooner than this (S-9.12.2).
pub const RETRY_AFTER_FAILURE_MS: Ms = 3_600_000;
/// Synchronous refresh budget of `GET /v1/namespaces/{ns}` (S-9.12.2).
pub const GET_REFRESH_BUDGET: Duration = Duration::from_secs(5);
/// Largest manifest body accepted (S-9.12.2).
pub const MAX_MANIFEST_BODY: usize = 64 * 1024;

// ---------------------------------------------------------------------------------------
// Names and URLs (S-9.12.1)
// ---------------------------------------------------------------------------------------

/// The namespace's domain: labels reversed (spec 14.3). `None` for an invalid name.
pub fn namespace_domain(ns: &str) -> Option<String> {
    if !is_valid_namespace(ns) {
        return None;
    }
    let mut labels: Vec<&str> = ns.split('.').collect();
    labels.reverse();
    Some(labels.join("."))
}

/// `https://<domain>/.well-known/fsync-app.json` (spec 14.4).
pub fn manifest_url(ns: &str) -> Option<String> {
    namespace_domain(ns).map(|d| format!("https://{d}/.well-known/fsync-app.json"))
}

// ---------------------------------------------------------------------------------------
// Fetchers (S-9.12.2)
// ---------------------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("http status {0}")]
    Status(u16),
    #[error("transport: {0}")]
    Transport(String),
    #[error("body larger than {MAX_MANIFEST_BODY} bytes")]
    TooLarge,
    #[error("refused: {0}")]
    Refused(String),
}

pub trait ManifestFetcher: Send + Sync + 'static {
    /// GET the URL; `Ok(Some(body))` for 200, `Ok(None)` for 404/410, `Err` otherwise.
    fn fetch(&self, url: &str) -> BoxFut<'_, Result<Option<Bytes>, FetchError>>;
}

/// reqwest: https only, no redirects, 10 s timeout, 64 KiB cap.
#[cfg(not(target_arch = "wasm32"))]
pub struct HttpsManifestFetcher {
    client: reqwest::Client,
}

#[cfg(not(target_arch = "wasm32"))]
impl HttpsManifestFetcher {
    pub fn new() -> Result<Self, FetchError> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .user_agent("fsync-server")
            .build()
            .map_err(|e| FetchError::Transport(e.to_string()))?;
        Ok(HttpsManifestFetcher { client })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ManifestFetcher for HttpsManifestFetcher {
    fn fetch(&self, url: &str) -> BoxFut<'_, Result<Option<Bytes>, FetchError>> {
        let url = url.to_string();
        Box::pin(async move {
            if !url.starts_with("https://") {
                return Err(FetchError::Refused("not https".into()));
            }
            let mut resp = self
                .client
                .get(&url)
                .send()
                .await
                .map_err(|e| FetchError::Transport(e.to_string()))?;
            let status = resp.status().as_u16();
            if status == 404 || status == 410 {
                return Ok(None);
            }
            if status != 200 {
                return Err(FetchError::Status(status));
            }
            if resp
                .content_length()
                .is_some_and(|l| l > MAX_MANIFEST_BODY as u64)
            {
                return Err(FetchError::TooLarge);
            }
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| FetchError::Transport(e.to_string()))?
            {
                if body.len() + chunk.len() > MAX_MANIFEST_BODY {
                    return Err(FetchError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(Some(Bytes::from(body)))
        })
    }
}

/// Tests: a URL → response map settable at runtime. Unknown URLs answer 404.
#[derive(Default)]
pub struct StaticManifestFetcher {
    map: Mutex<HashMap<String, Result<Bytes, u16>>>,
    calls: Mutex<Vec<String>>,
}

impl StaticManifestFetcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serves `body` with 200 at `url`.
    pub fn set(&self, url: &str, body: impl Into<Bytes>) {
        self.lock_map().insert(url.to_string(), Ok(body.into()));
    }

    /// Serves `body` at the manifest URL of `ns`.
    pub fn set_namespace(&self, ns: &str, body: impl Into<Bytes>) {
        if let Some(u) = manifest_url(ns) {
            self.set(&u, body);
        }
    }

    /// Answers `url` with an HTTP error status (a failed fetch unless 404/410).
    pub fn set_status(&self, url: &str, status: u16) {
        self.lock_map().insert(url.to_string(), Err(status));
    }

    pub fn remove(&self, url: &str) {
        self.lock_map().remove(url);
    }

    /// URLs fetched so far, in order.
    pub fn calls(&self) -> Vec<String> {
        match self.calls.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    fn lock_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Result<Bytes, u16>>> {
        match self.map.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }
}

impl ManifestFetcher for StaticManifestFetcher {
    fn fetch(&self, url: &str) -> BoxFut<'_, Result<Option<Bytes>, FetchError>> {
        let url = url.to_string();
        Box::pin(async move {
            match self.calls.lock() {
                Ok(mut g) => g.push(url.clone()),
                Err(p) => p.into_inner().push(url.clone()),
            }
            match self.lock_map().get(&url) {
                None => Ok(None),
                Some(Ok(b)) => Ok(Some(b.clone())),
                Some(Err(404 | 410)) => Ok(None),
                Some(Err(s)) => Err(FetchError::Status(*s)),
            }
        })
    }
}

// ---------------------------------------------------------------------------------------
// Parsing (S-9.12.2)
// ---------------------------------------------------------------------------------------

/// A usable manifest: the sanitized JSON object (unknown members preserved, invalid known
/// members dropped) and its typed view.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedManifest {
    pub json: Value,
    pub manifest: AppManifest,
}

/// Retention validity (S-9.12.2): known `keep`, non-negative days, non-empty rules,
/// `for_days: null` only in the last rule.
pub fn retention_valid(r: &Retention) -> bool {
    match &r.versions {
        RetentionVersions::None(_) => true,
        RetentionVersions::Rules(rules) => {
            !rules.is_empty()
                && rules
                    .iter()
                    .enumerate()
                    .all(|(i, x)| x.for_days.is_some() || i + 1 == rules.len())
        }
    }
}

fn member_valid(key: &str, v: &Value) -> bool {
    match key {
        "description" | "logo" | "homepage" => v.is_string(),
        "client_ids" => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        "key" => serde_json::from_value::<KeyChoice>(v.clone()).is_ok(),
        "retention" => {
            serde_json::from_value::<Retention>(v.clone()).is_ok_and(|r| retention_valid(&r))
        }
        "quota" => v.as_str().and_then(parse_quota).is_some(),
        "metering" => serde_json::from_value::<Metering>(v.clone()).is_ok(),
        "grant" => serde_json::from_value::<ManifestGrant>(v.clone()).is_ok(),
        _ => true,
    }
}

/// Parses a fetched body. `None` if it is not a JSON object with string `namespace` and
/// `name`; otherwise invalid optional members are dropped individually (S-9.12.2).
pub fn parse_manifest(body: &[u8]) -> Option<ParsedManifest> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let Value::Object(mut obj) = v else {
        return None;
    };
    if !obj.get("namespace").is_some_and(Value::is_string)
        || !obj.get("name").is_some_and(Value::is_string)
    {
        return None;
    }
    obj.retain(|k, v| {
        // `null` for an optional member means absent.
        !v.is_null() || k == "namespace" || k == "name"
    });
    let invalid: Vec<String> = obj
        .iter()
        .filter(|(k, v)| !member_valid(k, v))
        .map(|(k, _)| k.clone())
        .collect();
    for k in invalid {
        obj.remove(&k);
    }
    let json = Value::Object(obj);
    let manifest: AppManifest = serde_json::from_value(json.clone()).ok()?;
    Some(ParsedManifest { json, manifest })
}

// ---------------------------------------------------------------------------------------
// Metering keys and grants (S-9.12.3)
// ---------------------------------------------------------------------------------------

/// Instance metering: enabled flag, parsed keys, and a cache of grant signature checks
/// keyed by `BLAKE3(manifest JSON)`.
pub struct MeteringKeys {
    pub enabled: bool,
    keys: Vec<(ProtoMeteringKey, SigPublicKey)>,
    sig_cache: Mutex<HashMap<[u8; 32], bool>>,
}

impl MeteringKeys {
    /// Parses the configured keys; a key that does not parse is skipped with a warning
    /// (grants naming it are then invalid, i.e. metering `account`).
    pub fn from_config(cfg: &MeteringConfig) -> Self {
        let mut keys = Vec::new();
        for k in &cfg.keys {
            let parsed = k
                .public_key_bytes()
                .ok()
                .and_then(|b| SigPublicKey::from_bytes(&b).ok().map(|pk| (b, pk)));
            match parsed {
                Some((b, pk)) => keys.push((
                    ProtoMeteringKey {
                        key_id: k.key_id.clone(),
                        suite: k.suite,
                        public_key: B64(b),
                    },
                    pk,
                )),
                None => tracing::warn!(key_id = %k.key_id, "metering key does not parse; ignored"),
            }
        }
        MeteringKeys {
            enabled: cfg.enabled,
            keys,
            sig_cache: Mutex::new(HashMap::new()),
        }
    }

    /// The keys for the discovery document.
    pub fn public_keys(&self) -> Vec<ProtoMeteringKey> {
        self.keys.iter().map(|(k, _)| k.clone()).collect()
    }

    /// Whether the grant's signature verifies under the named key (expiry not checked).
    pub fn grant_signature_ok(&self, json_bytes: &[u8], m: &AppManifest) -> bool {
        let Some(g) = &m.grant else {
            return false;
        };
        let h = *blake3::hash(json_bytes).as_bytes();
        if let Some(v) = self.lock_cache().get(&h) {
            return *v;
        }
        let ok = self
            .keys
            .iter()
            .find(|(k, _)| k.key_id == g.key_id)
            .is_some_and(|(k, pk)| verify_grant(m, k, pk, Time(0)).is_ok());
        let mut c = self.lock_cache();
        if c.len() > 4096 {
            c.clear();
        }
        c.insert(h, ok);
        ok
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], bool>> {
        match self.sig_cache.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }
}

/// A grant is valid at `now` iff its signature verifies, `expires` parses as
/// `YYYY-MM-DD` and `now < expires + 1 day` (E-14.6).
pub fn grant_valid(keys: &MeteringKeys, p: &ParsedManifest, now: Ms) -> bool {
    let Some(g) = &p.manifest.grant else {
        return false;
    };
    let Some(date) = Date::parse(&g.expires) else {
        return false;
    };
    let now_s = u64::try_from(now.div_euclid(1000)).unwrap_or(0);
    if now_s >= date.valid_until().0 {
        return false;
    }
    let bytes = serde_json::to_vec(&p.json).unwrap_or_default();
    keys.grant_signature_ok(&bytes, &p.manifest)
}

// ---------------------------------------------------------------------------------------
// Policy (S-9.12.3, S-9.5.1)
// ---------------------------------------------------------------------------------------

/// What the instance applies from a namespace's manifest at one instant.
#[derive(Clone, Debug, PartialEq)]
pub struct NsPolicy {
    /// The manifest if one is usable (fetched within 24 h).
    pub manifest: Option<ParsedManifest>,
    /// The manifest names this namespace.
    pub verified: bool,
    /// Verified, with a valid grant of trusted status.
    pub trusted: bool,
    /// Effective metering.
    pub metering: Metering,
    /// Manifest `quota` (parsed) when verified.
    pub manifest_quota: Option<u64>,
    /// Manifest `retention` when verified.
    pub manifest_retention: Option<Retention>,
    /// Time of the fetch the manifest comes from.
    pub fetched_ms: Option<Ms>,
}

/// The policy of `ns` from its cached row (no fetch).
pub fn policy_from_row(keys: &MeteringKeys, ns: &str, row: Option<&NsRow>, now: Ms) -> NsPolicy {
    let fresh = row.and_then(|r| {
        let f = r.fetched_ms?;
        (now < f.saturating_add(MANIFEST_CACHE_MS)).then_some((r, f))
    });
    let manifest = fresh
        .and_then(|(r, _)| r.manifest_json.as_deref())
        .and_then(|j| parse_manifest(j.as_bytes()));
    let verified = manifest
        .as_ref()
        .is_some_and(|p| p.manifest.namespace == ns);
    let grant_ok = verified && manifest.as_ref().is_some_and(|p| grant_valid(keys, p, now));
    let m = manifest.as_ref().map(|p| &p.manifest);
    let trusted = grant_ok
        && m.and_then(|m| m.grant.as_ref())
            .and_then(|g| g.trusted)
            .unwrap_or(false);
    let manifest_quota = if verified {
        m.and_then(|m| m.quota.as_deref()).and_then(parse_quota)
    } else {
        None
    };
    let manifest_says_none = m.and_then(|m| m.metering) == Some(Metering::None);
    let metering = if !keys.enabled
        || (verified && manifest_says_none && manifest_quota.is_some() && grant_ok)
    {
        Metering::None
    } else {
        Metering::Account
    };
    let manifest_retention = if verified {
        m.and_then(|m| m.retention.clone())
    } else {
        None
    };
    NsPolicy {
        manifest,
        verified,
        trusted,
        metering,
        manifest_quota,
        manifest_retention,
        fetched_ms: fresh.map(|(_, f)| f),
    }
}

/// The policy of `ns`, reading its cached row inside `tx` (usable from any transaction).
pub fn ns_policy(
    keys: &MeteringKeys,
    tx: &mut dyn ReadTx,
    ns: &str,
    now: Ms,
) -> Result<NsPolicy, StoreError> {
    let row = tables::ns_manifest::T.get(tx, &tables::ns_manifest::key(ns))?;
    Ok(policy_from_row(keys, ns, row.as_ref(), now))
}

// ---------------------------------------------------------------------------------------
// Retention (S-9.12.4)
// ---------------------------------------------------------------------------------------

/// Converts a configured retention to the API type.
pub fn retention_from_config(r: &RetentionConfig) -> Retention {
    use fsync_proto::api::{Keep, NoneKeyword, VersionRule};
    Retention {
        versions: match &r.versions {
            VersionsConfig::None(_) => RetentionVersions::None(NoneKeyword::None),
            VersionsConfig::Rules(rules) => RetentionVersions::Rules(
                rules
                    .iter()
                    .map(|x| VersionRule {
                        keep: match x.keep {
                            CfgKeep::All => Keep::All,
                            CfgKeep::Daily => Keep::Daily,
                            CfgKeep::Monthly => Keep::Monthly,
                        },
                        for_days: x.for_days,
                    })
                    .collect(),
            ),
        },
        trash_days: r.trash_days,
    }
}

/// Effective retention (S-9.12.4): plan → instance → verified manifest → protocol
/// default; a verified manifest's `versions: none` is final (`trash_days: 0`).
pub fn effective_retention(cfg: &Config, plan: Option<&PlanConfig>, p: &NsPolicy) -> Retention {
    use fsync_proto::api::NoneKeyword;
    if let Some(r) = &p.manifest_retention
        && matches!(r.versions, RetentionVersions::None(_))
    {
        return Retention {
            versions: RetentionVersions::None(NoneKeyword::None),
            trash_days: 0,
        };
    }
    if let Some(r) = plan.and_then(|pl| pl.retention.as_ref()) {
        return retention_from_config(r);
    }
    if let Some(r) = &cfg.retention {
        return retention_from_config(r);
    }
    if let Some(r) = &p.manifest_retention {
        return r.clone();
    }
    Retention::default()
}

// ---------------------------------------------------------------------------------------
// Refresh (S-9.12.2)
// ---------------------------------------------------------------------------------------

/// Whether a row should be fetched now: never fetched or older than `stale_after`, and
/// no failed attempt within the last hour.
fn wants_fetch(row: Option<&NsRow>, now: Ms, stale_after: Ms) -> bool {
    let Some(r) = row else {
        return true;
    };
    let stale = r.fetched_ms.is_none_or(|f| f <= now - stale_after);
    let last_failed = r.fetched_ms != Some(r.attempt_ms);
    stale && !(last_failed && now < r.attempt_ms + RETRY_AFTER_FAILURE_MS)
}

/// Fetches `ns`'s manifest if it has spaces on this instance and is stale (or never
/// fetched) and no failed attempt happened within the hour. Returns whether a fetch ran.
pub async fn refresh(state: &AppState, ns: &str, stale_after: Ms) -> Result<bool, ApiError> {
    let Some(url) = manifest_url(ns) else {
        return Ok(false);
    };
    let now = state.clock.now_ms();
    let ns_owned = ns.to_string();
    let (row, spaces) = run_read(state.meta.clone(), move |tx| {
        let row = tables::ns_manifest::T.get(tx, &tables::ns_manifest::key(&ns_owned))?;
        let spaces = tables::ns_spaces::T.get(tx, &tables::ns_spaces::key(&ns_owned))?;
        Ok::<_, ApiError>((row, spaces))
    })
    .await?;
    if spaces <= 0 || !wants_fetch(row.as_ref(), now, stale_after) {
        return Ok(false);
    }
    let fetched = state.manifests.fetch(&url).await;
    let now = state.clock.now_ms();
    let outcome: Result<Option<String>, String> = match fetched {
        Ok(None) => Ok(None),
        Ok(Some(body)) => match parse_manifest(&body) {
            Some(_) => match std::str::from_utf8(&body) {
                Ok(s) => Ok(Some(s.to_string())),
                Err(_) => Err("manifest is not UTF-8".into()),
            },
            None => Err("manifest is not a usable JSON object".into()),
        },
        Err(e) => Err(e.to_string()),
    };
    if let Err(e) = &outcome {
        tracing::info!(namespace = %ns, "manifest fetch failed: {e}");
    }
    let ns_owned = ns.to_string();
    let keys = state.metering.clone();
    run_write(state.meta.clone(), move |tx| {
        let k = tables::ns_manifest::key(&ns_owned);
        let old = tables::ns_manifest::T.get(tx, &k)?;
        let row = match &outcome {
            Ok(json) => {
                let verified = json
                    .as_deref()
                    .and_then(|j| parse_manifest(j.as_bytes()))
                    .is_some_and(|p| p.manifest.namespace == ns_owned);
                let grant_sig_ok = json
                    .as_deref()
                    .and_then(|j| parse_manifest(j.as_bytes()))
                    .is_some_and(|p| grant_valid(&keys, &p, now));
                NsRow {
                    fetched_ms: Some(now),
                    attempt_ms: now,
                    manifest_json: json.clone(),
                    verified,
                    grant_sig_ok,
                }
            }
            Err(_) => match old {
                Some(mut r) => {
                    r.attempt_ms = now;
                    r
                }
                None => NsRow {
                    fetched_ms: None,
                    attempt_ms: now,
                    manifest_json: None,
                    verified: false,
                    grant_sig_ok: false,
                },
            },
        };
        tables::ns_manifest::T.put(tx, &k, &row)?;
        Ok::<_, ApiError>(())
    })
    .await?;
    Ok(true)
}

/// The NamespaceRefresh worker (S-12.1): refresh every namespace with spaces whose row
/// is older than 23 h (or missing). Returns the number of fetches.
pub async fn run_refresh_worker(state: &AppState) -> Result<u64, ApiError> {
    let mut after: Option<Vec<u8>> = None;
    let mut fetched = 0u64;
    loop {
        let start = after.clone();
        let page = run_read(state.meta.clone(), move |tx| {
            let r = match &start {
                Some(s) => crate::store::KeyRange::after(s),
                None => crate::store::KeyRange::all(),
            };
            Ok::<_, ApiError>(tables::ns_spaces::T.scan(tx, r, 500, crate::store::Dir::Asc)?)
        })
        .await?;
        let Some(last) = page.last() else {
            break;
        };
        after = Some(last.0.clone());
        for (k, n) in &page {
            if *n <= 0 {
                continue;
            }
            let key = tables::ns_spaces::decode_key(k)?;
            if refresh(state, &key.namespace, REFRESH_AFTER_MS).await? {
                fetched += 1;
            }
        }
        if page.len() < 500 {
            break;
        }
    }
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_crypto::sig::SigKeyPair;
    use fsync_proto::api::GrantSigned;
    use fsync_proto::codec::Encode;
    use fsync_proto::json::b64_encode;

    /// server.md S-9.12.1 / spec 14.3: domain = labels reversed; invalid names have none.
    #[test]
    fn domain_and_url() {
        assert_eq!(
            namespace_domain("org.example.music").unwrap(),
            "music.example.org"
        );
        assert_eq!(
            manifest_url("org.example.drive").unwrap(),
            "https://drive.example.org/.well-known/fsync-app.json"
        );
        for bad in ["Org.x", "nodot", "a..b", "-a.b", "a.b-", "a.b/c", ""] {
            assert!(manifest_url(bad).is_none(), "{bad}");
        }
        assert!(manifest_url(&format!("a.{}", "b".repeat(64))).is_none());
    }

    /// server.md S-9.12.2: invalid sub-members are dropped individually, unknown members
    /// are preserved, a body without string namespace/name is unusable.
    #[test]
    fn parse_sanitizes_members() {
        let p = parse_manifest(
            br#"{"namespace":"org.x.y","name":"Y","quota":"5 GiB","x-extra":{"a":1},
                 "retention":{"versions":[{"keep":"all","for_days":null},{"keep":"daily","for_days":3}],"trash_days":1},
                 "metering":"none","logo":7,"key":"primary","description":null}"#,
        )
        .unwrap();
        let o = p.json.as_object().unwrap();
        assert!(!o.contains_key("quota"), "invalid quota dropped");
        assert!(!o.contains_key("retention"), "null not last: dropped");
        assert!(!o.contains_key("logo"));
        assert!(!o.contains_key("description"));
        assert_eq!(o["x-extra"]["a"], 1);
        assert_eq!(p.manifest.metering, Some(Metering::None));
        assert_eq!(p.manifest.key, Some(KeyChoice::Primary));

        for bad in [
            &br#"[1]"#[..],
            br#"{"name":"x"}"#,
            br#"{"namespace":1,"name":"x"}"#,
            br#"not json"#,
        ] {
            assert!(parse_manifest(bad).is_none());
        }
        let p = parse_manifest(
            br#"{"namespace":"a.b","name":"n","retention":{"versions":[{"keep":"weekly","for_days":1}],"trash_days":1}}"#,
        )
        .unwrap();
        assert!(p.manifest.retention.is_none(), "unknown keep ignored");
        let p = parse_manifest(
            br#"{"namespace":"a.b","name":"n","retention":{"versions":[{"keep":"all","for_days":-1}],"trash_days":1}}"#,
        )
        .unwrap();
        assert!(p.manifest.retention.is_none(), "negative days ignored");
    }

    fn signed_manifest(kp: &SigKeyPair, ns: &str, expires: &str, trusted: bool) -> String {
        let mut v = serde_json::json!({
            "namespace": ns, "name": "N", "metering": "none", "quota": "50GiB",
            "grant": {"key_id": "op", "expires": expires, "trusted": trusted, "sig": ""}
        });
        let m: AppManifest = serde_json::from_value(v.clone()).unwrap();
        let signed = GrantSigned::from_manifest(&m).unwrap();
        let sig = kp.sign(GrantSigned::SIG_CTX, &[&signed.to_cbor()]).unwrap();
        v["grant"]["sig"] = Value::String(b64_encode(sig.as_bytes()));
        v.to_string()
    }

    fn keys_for(kp: &SigKeyPair, enabled: bool) -> MeteringKeys {
        MeteringKeys::from_config(&MeteringConfig {
            enabled,
            keys: vec![crate::config::MeteringKey {
                key_id: "op".into(),
                suite: 1,
                public_key: b64_encode(kp.public_key().as_bytes()),
            }],
        })
    }

    fn row(json: &str, at: Ms) -> NsRow {
        NsRow {
            fetched_ms: Some(at),
            attempt_ms: at,
            manifest_json: Some(json.to_string()),
            verified: true,
            grant_sig_ok: true,
        }
    }

    /// spec 14.5 / server.md S-9.12.3: `metering: none` requires verified + quota + a valid
    /// grant; a missing, invalid or expired grant means `account`; trusted needs
    /// `grant.trusted`; disabled instance metering means `none`; 24 h cache (spec 14.4).
    #[test]
    fn grant_and_policy() {
        let kp = SigKeyPair::generate().unwrap();
        let keys = keys_for(&kp, true);
        let now: Ms = 1_765_000_000_000; // 2025-12-06
        let good = signed_manifest(&kp, "org.x.y", "2026-01-01", true);
        let p = policy_from_row(&keys, "org.x.y", Some(&row(&good, now)), now);
        assert!(p.verified && p.trusted);
        assert_eq!(p.metering, Metering::None);
        assert_eq!(p.manifest_quota, Some(50 << 30));

        // Wrong namespace: not verified -> account.
        let p = policy_from_row(&keys, "org.x.z", Some(&row(&good, now)), now);
        assert!(!p.verified && !p.trusted);
        assert_eq!(p.metering, Metering::Account);
        assert_eq!(p.manifest_quota, None);

        // Expired grant: valid until (expires + 1 day) 00:00Z exclusive.
        let exp = signed_manifest(&kp, "org.x.y", "2025-12-05", true);
        let p = policy_from_row(&keys, "org.x.y", Some(&row(&exp, now)), now);
        assert_eq!(p.metering, Metering::Account);
        assert!(!p.trusted);
        let just = signed_manifest(&kp, "org.x.y", "2025-12-06", false);
        let p = policy_from_row(&keys, "org.x.y", Some(&row(&just, now)), now);
        assert_eq!(p.metering, Metering::None);
        assert!(!p.trusted, "grant without trusted flag");

        // Tampered: quota changed after signing.
        let tampered = good.replace("50GiB", "500GiB");
        let p = policy_from_row(&keys, "org.x.y", Some(&row(&tampered, now)), now);
        assert_eq!(p.metering, Metering::Account);

        // Signed by another key.
        let other = SigKeyPair::generate().unwrap();
        let forged = signed_manifest(&other, "org.x.y", "2026-01-01", true);
        let p = policy_from_row(&keys, "org.x.y", Some(&row(&forged, now)), now);
        assert_eq!(p.metering, Metering::Account);
        assert!(!p.trusted);

        // Cache: older than 24 h is unusable.
        let p = policy_from_row(&keys, "org.x.y", Some(&row(&good, now - DAY)), now);
        assert!(p.manifest.is_none() && !p.verified);
        assert_eq!(p.metering, Metering::Account);

        // Instance metering disabled: none.
        let off = keys_for(&kp, false);
        let p = policy_from_row(&off, "a.b", None, now);
        assert_eq!(p.metering, Metering::None);
    }

    /// server.md S-9.12.4: plan > instance > verified manifest > default; manifest
    /// `versions: none` is final.
    #[test]
    fn retention_precedence() {
        use fsync_proto::api::Keep;
        let mut cfg = Config::default();
        let kp = SigKeyPair::generate().unwrap();
        let keys = keys_for(&kp, true);
        let none =
            r#"{"namespace":"a.b","name":"n","retention":{"versions":"none","trash_days":5}}"#;
        let daily = r#"{"namespace":"a.b","name":"n","retention":{"versions":[{"keep":"daily","for_days":null}],"trash_days":5}}"#;
        let now = 1_000 * DAY;
        let p_none = policy_from_row(&keys, "a.b", Some(&row(none, now)), now);
        let p_daily = policy_from_row(&keys, "a.b", Some(&row(daily, now)), now);
        let p_empty = policy_from_row(&keys, "a.b", None, now);
        assert_eq!(
            effective_retention(&cfg, None, &p_empty),
            Retention::default()
        );
        let r = effective_retention(&cfg, None, &p_daily);
        assert_eq!(r.trash_days, 5);
        cfg.retention = Some(RetentionConfig {
            versions: VersionsConfig::Rules(vec![crate::config::VersionRule {
                keep: CfgKeep::Monthly,
                for_days: None,
            }]),
            trash_days: 9,
        });
        let r = effective_retention(&cfg, None, &p_daily);
        assert_eq!(r.trash_days, 9);
        let RetentionVersions::Rules(rules) = &r.versions else {
            panic!()
        };
        assert_eq!(rules[0].keep, Keep::Monthly);
        let r = effective_retention(&cfg, None, &p_none);
        assert!(matches!(r.versions, RetentionVersions::None(_)));
        assert_eq!(r.trash_days, 0);
    }

    /// server.md S-9.12.2: stale after 23 h, no retry within 1 h of a failure.
    #[test]
    fn fetch_scheduling() {
        let now = 100 * DAY;
        assert!(wants_fetch(None, now, REFRESH_AFTER_MS));
        let fresh = row("{}", now - 3_600_000);
        assert!(!wants_fetch(Some(&fresh), now, REFRESH_AFTER_MS));
        let old = row("{}", now - REFRESH_AFTER_MS);
        assert!(wants_fetch(Some(&old), now, REFRESH_AFTER_MS));
        let mut failed = old.clone();
        failed.attempt_ms = now - 10_000;
        assert!(!wants_fetch(Some(&failed), now, REFRESH_AFTER_MS));
        failed.attempt_ms = now - RETRY_AFTER_FAILURE_MS;
        assert!(wants_fetch(Some(&failed), now, REFRESH_AFTER_MS));
    }
}
