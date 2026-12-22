//! Drive policy and configuration for the shared OpenID Connect client.
use fsync_server::{Config, Ms, VerifiedIdentity};
use url::Url;

use super::{Denied, INVALID, UNAVAILABLE};
use crate::Failure;
pub(super) use fsync_oidc::Challenge;

pub(super) struct Provider {
    pub name: String,
    pub issuer: String,
    pub open: bool,
    pub native_ids: Vec<String>,
    client: fsync_oidc::Provider,
}

fn denied(error: fsync_oidc::Error) -> Denied {
    match error {
        fsync_oidc::Error::Invalid => INVALID,
        fsync_oidc::Error::Unavailable => UNAVAILABLE,
    }
}

fn identity(id: fsync_oidc::Identity) -> VerifiedIdentity {
    VerifiedIdentity {
        issuer: id.issuer,
        subject: id.subject,
        // Do not let the external issuer claim a reserved local address.
        email: id
            .email
            .filter(|v| !v.to_ascii_lowercase().ends_with("@drive.invalid")),
        issued_ms: id.issued_ms,
        exp_ms: id.exp_ms,
        audiences: vec![id.audience],
        azp: id.azp,
    }
}

impl Provider {
    pub fn load(cfg: &Config, issuer: String) -> Result<Self, Failure> {
        use std::env::var;
        let name = var("FSYNC_OIDC_NAME").unwrap_or_else(|_| "Single sign-on".into());
        if name.trim().is_empty() || name.len() > 80 || name.chars().any(char::is_control) {
            return Err("Set FSYNC_OIDC_NAME to a short display name".into());
        }
        let id = var("FSYNC_OIDC_CLIENT_ID").map_err(|_| "Missing FSYNC_OIDC_CLIENT_ID")?;
        if id.is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
            return Err("Invalid FSYNC_OIDC_CLIENT_ID".into());
        }
        let secret = std::env::var_os("FSYNC_OIDC_CLIENT_SECRET_FILE")
            .map(|path| {
                let text = zeroize::Zeroizing::new(
                    std::fs::read_to_string(path)
                        .map_err(|_| "Cannot read FSYNC_OIDC_CLIENT_SECRET_FILE")?,
                );
                let key = text.trim_end_matches(['\n', '\r']);
                if key.is_empty() || key.chars().any(char::is_control) {
                    return Err("Invalid OIDC client secret");
                }
                Ok(zeroize::Zeroizing::new(key.to_owned()))
            })
            .transpose()?;
        let open = match var("FSYNC_OIDC_REGISTRATION").as_deref() {
            Ok("open") => true,
            Ok("invite") | Err(std::env::VarError::NotPresent) => false,
            _ => return Err("FSYNC_OIDC_REGISTRATION must be invite or open".into()),
        };
        let mut native_ids = Vec::new();
        if let Some(value) = std::env::var_os("FSYNC_OIDC_SYNC_CLIENT_IDS") {
            let value = value
                .into_string()
                .map_err(|_| "Invalid FSYNC_OIDC_SYNC_CLIENT_IDS")?;
            for app in value.split(',').map(str::trim) {
                if app.is_empty()
                    || app.len() > 256
                    || app.chars().any(char::is_control)
                    || app == id
                    || app == "drive-web"
                    || native_ids.iter().any(|s| s == app)
                    || native_ids.len() >= 32
                {
                    return Err("Use up to 32 distinct Sync client IDs, separate from the Drive browser client".into());
                }
                native_ids.push(app.to_owned());
            }
        }
        let ca_bundle = std::env::var_os("FSYNC_OIDC_CA_FILE")
            .map(|path| std::fs::read(path).map_err(|_| "Cannot read FSYNC_OIDC_CA_FILE"))
            .transpose()?;
        let client = fsync_oidc::Provider::new(fsync_oidc::Settings {
            issuer: issuer.clone(),
            allow_loopback_http: cfg.public_url_is_loopback(),
            client_id: id,
            client_secret: secret,
            callback: format!("{}/drive/oidc/callback", cfg.public_url),
            ca_bundle,
            native_ids: native_ids.clone(),
        })?;
        Ok(Self {
            name,
            issuer,
            open,
            native_ids,
            client,
        })
    }

    pub async fn native(&self, raw: &str, now: Ms) -> Result<VerifiedIdentity, Denied> {
        self.client
            .native(raw, now)
            .await
            .map(identity)
            .map_err(denied)
    }

    pub async fn begin(&self) -> Result<(Url, String, Challenge), Denied> {
        self.client.begin(false).await.map_err(denied)
    }

    pub async fn exchange(
        &self,
        challenge: Challenge,
        code: String,
        created: Ms,
        now: Ms,
    ) -> Result<VerifiedIdentity, Denied> {
        let grant = self
            .client
            .exchange(challenge, code, created, now)
            .await
            .map_err(denied)?;
        Ok(identity(grant.identity))
    }
}
