//! Operator configuration for the shared object store. Secrets come from
//! files or the selected workload identity, never from the public API.
use super::super::BlobError;
use crate::store::StoreError;
use object_store::{
    Certificate, ClientOptions, RetryConfig,
    aws::{AmazonS3, AmazonS3Builder, AmazonS3ConfigKey, S3ConditionalPut},
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum S3Auth {
    #[default]
    Files,
    WebIdentity,
    Instance,
}

/// A single, dedicated bucket prefix per database. The role provider is
/// explicitly selected so a missing key never falls back to node credentials.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3Config {
    /// Explicit opt-in for a single durable local metadata file. An omitted
    /// database credential must never create a replacement installation.
    pub sqlite: bool,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub auth: S3Auth,
    pub access_key_id_file: Option<PathBuf>,
    pub secret_access_key_file: Option<PathBuf>,
    pub session_token_file: Option<PathBuf>,
    pub role_arn: Option<String>,
    pub web_identity_token_file: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
    pub allow_http: bool,
    pub max_requests: usize,
    /// Use DeleteObjects. Disable on endpoints that only accept DELETE.
    pub bulk_delete: bool,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            sqlite: false,
            bucket: String::new(),
            prefix: "sync".into(),
            region: "us-east-1".into(),
            endpoint: None,
            auth: S3Auth::Files,
            access_key_id_file: None,
            secret_access_key_file: None,
            session_token_file: None,
            role_arn: None,
            web_identity_token_file: None,
            ca_file: None,
            allow_http: false,
            max_requests: 64,
            bulk_delete: true,
        }
    }
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("sqlite", &self.sqlite)
            .field("auth", &self.auth)
            .field("custom_endpoint", &self.endpoint.is_some())
            .field("custom_ca", &self.ca_file.is_some())
            .field("max_requests", &self.max_requests)
            .field("bulk_delete", &self.bulk_delete)
            .finish_non_exhaustive()
    }
}

fn invalid(msg: &str) -> StoreError {
    StoreError::Backend(format!("S3: {msg}"))
}

impl S3Config {
    pub fn apply_env(
        current: &mut Option<Self>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), StoreError> {
        let mut cfg = current.clone().unwrap_or_default();
        let mut specified = current.is_some();
        let mut val = |key: &str| {
            let setting = env(key).filter(|v| !v.is_empty());
            specified |= setting.is_some();
            setting
        };
        if let Some(bucket) = val("FSYNC_S3_BUCKET") {
            cfg.bucket = bucket;
        }
        if let Some(v) = val("FSYNC_S3_SQLITE") {
            cfg.sqlite = v.parse().map_err(|_| invalid("invalid FSYNC_S3_SQLITE"))?;
        }
        if let Some(region) = val("FSYNC_S3_REGION") {
            cfg.region = region;
        }
        if let Some(prefix) = val("FSYNC_S3_PREFIX") {
            cfg.prefix = prefix;
        }
        if let Some(endpoint) = val("FSYNC_S3_ENDPOINT") {
            cfg.endpoint = Some(endpoint);
        }
        if let Some(auth) = val("FSYNC_S3_AUTH") {
            cfg.auth = match auth.as_str() {
                "files" => S3Auth::Files,
                "web-identity" => S3Auth::WebIdentity,
                "instance" => S3Auth::Instance,
                _ => {
                    return Err(invalid(
                        "FSYNC_S3_AUTH must be files, web-identity or instance",
                    ));
                }
            };
        }
        if let Some(v) = val("FSYNC_S3_MAX_REQUESTS") {
            cfg.max_requests = v
                .parse()
                .map_err(|_| invalid("invalid FSYNC_S3_MAX_REQUESTS"))?;
        }
        if let Some(v) = val("FSYNC_S3_BULK_DELETE") {
            cfg.bulk_delete = v
                .parse()
                .map_err(|_| invalid("invalid FSYNC_S3_BULK_DELETE"))?;
        }
        if let Some(v) = val("FSYNC_S3_ALLOW_HTTP") {
            cfg.allow_http = v
                .parse()
                .map_err(|_| invalid("invalid FSYNC_S3_ALLOW_HTTP"))?;
        }
        for (var, path) in [
            ("FSYNC_S3_ACCESS_KEY_ID_FILE", &mut cfg.access_key_id_file),
            (
                "FSYNC_S3_SECRET_ACCESS_KEY_FILE",
                &mut cfg.secret_access_key_file,
            ),
            ("FSYNC_S3_SESSION_TOKEN_FILE", &mut cfg.session_token_file),
            (
                "FSYNC_S3_WEB_IDENTITY_TOKEN_FILE",
                &mut cfg.web_identity_token_file,
            ),
            ("FSYNC_S3_CA_FILE", &mut cfg.ca_file),
        ] {
            if let Some(v) = val(var) {
                *path = Some(v.into());
            }
        }
        if let Some(arn) = val("FSYNC_S3_ROLE_ARN") {
            cfg.role_arn = Some(arn);
        }
        if specified {
            if cfg.auth == S3Auth::WebIdentity {
                cfg.role_arn = cfg.role_arn.or_else(|| env("AWS_ROLE_ARN"));
                cfg.web_identity_token_file = cfg
                    .web_identity_token_file
                    .or_else(|| env("AWS_WEB_IDENTITY_TOKEN_FILE").map(Into::into));
            }
            *current = Some(cfg);
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), StoreError> {
        let bucket_ok = (3..=63).contains(&self.bucket.len())
            && self.bucket.parse::<std::net::IpAddr>().is_err()
            && self.bucket.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            });
        if !bucket_ok {
            return Err(invalid("supply a valid FSYNC_S3_BUCKET"));
        }
        if self.prefix.len() > 512
            || self.prefix.split('/').any(|part| {
                matches!(part, "" | "." | "..")
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            })
        {
            return Err(invalid("use a dedicated prefix with safe path segments"));
        }
        if self.region.is_empty()
            || self.region.len() > 64
            || !self
                .region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(invalid("invalid region"));
        }
        if !(1..=2048).contains(&self.max_requests) {
            return Err(invalid("max_requests must be between 1 and 2048"));
        }
        if let Some(endpoint) = &self.endpoint {
            let url =
                reqwest::Url::parse(endpoint).map_err(|_| invalid("invalid endpoint origin"))?;
            let valid_http = self.allow_http
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                && url.scheme() == "http";
            if (!valid_http && url.scheme() != "https")
                || !url.has_host()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.path() != "/"
                || url.fragment().is_some()
                || url.query().is_some()
                || endpoint.trim_end_matches('/') != url.origin().ascii_serialization()
            {
                return Err(invalid(
                    "use an HTTPS endpoint origin without credentials or a path",
                ));
            }
        } else if self.allow_http {
            return Err(invalid(
                "allow_http is only available for a loopback test endpoint",
            ));
        }
        let files = self.access_key_id_file.is_some()
            || self.secret_access_key_file.is_some()
            || self.session_token_file.is_some();
        let role = self.role_arn.is_some() || self.web_identity_token_file.is_some();
        match self.auth {
            S3Auth::Files
                if !role
                    && self.access_key_id_file.is_some()
                    && self.secret_access_key_file.is_some() => {}
            S3Auth::WebIdentity
                if !files
                    && self.role_arn.as_ref().is_some_and(|s| !s.trim().is_empty())
                    && self.web_identity_token_file.is_some() => {}
            S3Auth::Instance if !files && !role => {}
            _ => {
                return Err(invalid(
                    "select one credential source and provide all required files",
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn client(&self) -> Result<AmazonS3, BlobError> {
        let mut options = ClientOptions::new()
            .with_connect_timeout(Duration::from_secs(5))
            .with_timeout(Duration::from_secs(45));
        if let Some(path) = &self.ca_file {
            let bytes = tokio::fs::read(path)
                .await
                .map_err(|_| BlobError::Config("cannot read S3 CA file"))?;
            options = options.with_root_certificate(
                Certificate::from_pem(&bytes)
                    .map_err(|_| BlobError::Config("invalid S3 CA certificate"))?,
            );
        }
        let mut builder = AmazonS3Builder::new()
            .with_http_connector(super::delete::CheckedConnector)
            .with_bucket_name(&self.bucket)
            .with_region(&self.region)
            .with_disable_bulk_delete(!self.bulk_delete)
            .with_client_options(options)
            .with_retry(RetryConfig {
                max_retries: 4,
                retry_timeout: Duration::from_secs(60),
                ..Default::default()
            })
            .with_conditional_put(S3ConditionalPut::ETagMatch);
        if let Some(endpoint) = &self.endpoint {
            builder = builder
                .with_endpoint(endpoint.trim_end_matches('/'))
                .with_allow_http(endpoint.starts_with("http://") && self.allow_http)
                .with_virtual_hosted_style_request(false);
        }
        match self.auth {
            S3Auth::Files => {
                builder = builder
                    .with_access_key_id(secret(self.access_key_id_file.as_ref()).await?)
                    .with_secret_access_key(secret(self.secret_access_key_file.as_ref()).await?);
                if self.session_token_file.is_some() {
                    builder = builder.with_token(secret(self.session_token_file.as_ref()).await?);
                }
            }
            S3Auth::WebIdentity => {
                let file = self
                    .web_identity_token_file
                    .as_ref()
                    .and_then(|p| p.to_str())
                    .ok_or(BlobError::Config("invalid S3 web identity token file"))?;
                builder = builder
                    .with_config(AmazonS3ConfigKey::WebIdentityTokenFile, file)
                    .with_config(
                        AmazonS3ConfigKey::RoleArn,
                        self.role_arn.as_deref().unwrap_or_default(),
                    );
            }
            S3Auth::Instance => {}
        }
        builder
            .build()
            .map_err(|_| BlobError::Config("cannot configure S3 client"))
    }
}

async fn secret(path: Option<&PathBuf>) -> Result<String, BlobError> {
    let err = || BlobError::Config("supply a readable, nonempty S3 credential file");
    let mut s = tokio::fs::read_to_string(path.ok_or_else(err)?)
        .await
        .map_err(|_| err())?;
    s.truncate(s.trim_end_matches(['\r', '\n']).len());
    if s.is_empty() || s.len() > 16_384 || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(err());
    }
    Ok(s)
}
