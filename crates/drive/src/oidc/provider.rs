//! Drive policy and configuration for the shared OpenID Connect client.
use fsync_server::{Config, Ms, VerifiedIdentity};
use std::env::var;

use super::{Denied, INVALID, UNAVAILABLE};
use crate::Failure;
pub(super) use fsync_oidc::Challenge;

pub(crate) struct Provider {
    pub name: String,
    pub issuer: String,
    pub open: bool,
    pub native_ids: Vec<String>,
    pub(super) client: fsync_oidc::Provider,
    pub(super) attempts: super::Attempts,
    pub(crate) binding: [u8; 32],
}

pub(super) fn denied(error: fsync_oidc::Error) -> Denied {
    match error {
        fsync_oidc::Error::Invalid => INVALID,
        fsync_oidc::Error::Unavailable => UNAVAILABLE,
    }
}

pub(super) fn identity(id: fsync_oidc::Identity) -> VerifiedIdentity {
    VerifiedIdentity {
        issuer: id.issuer,
        subject: id.subject,
        // Do not let the external issuer claim a reserved local address.
        email: id
            .email
            .filter(|v| !v.to_ascii_lowercase().ends_with("@drive.invalid")),
        unverified_email: id
            .unverified_email
            .filter(|v| !v.to_ascii_lowercase().ends_with("@drive.invalid")),
        issued_ms: id.issued_ms,
        exp_ms: id.exp_ms,
        audiences: vec![id.audience],
        azp: id.azp,
    }
}

impl Provider {
    pub fn load(cfg: &Config, issuer: String, origin: &str, site: &str) -> Result<Self, Failure> {
        let id = var("FSYNC_OIDC_CLIENT_ID").map_err(|_| "Missing FSYNC_OIDC_CLIENT_ID")?;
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
        Self::new(
            cfg,
            issuer,
            id,
            "FSYNC_OIDC",
            format!("{origin}/{site}/oidc/callback"),
            open,
            native_ids,
        )
    }

    pub(crate) fn admin(cfg: &Config, reuse_drive: bool) -> Result<Self, Failure> {
        let prefix = if reuse_drive {
            "FSYNC_OIDC"
        } else {
            "FSYNC_ADMIN_OIDC"
        };
        let issuer =
            var(format!("{prefix}_ISSUER")).map_err(|_| format!("Missing {prefix}_ISSUER"))?;
        let id = var(format!("{prefix}_CLIENT_ID"))
            .map_err(|_| format!("Missing {prefix}_CLIENT_ID"))?;
        Self::new(
            cfg,
            issuer,
            id,
            prefix,
            format!("{}/admin/oidc/callback", cfg.public_url),
            false,
            Vec::new(),
        )
    }

    fn new(
        cfg: &Config,
        issuer: String,
        id: String,
        prefix: &str,
        callback: String,
        open: bool,
        native_ids: Vec<String>,
    ) -> Result<Self, Failure> {
        let name = match var(format!("{prefix}_NAME")) {
            Ok(name)
                if !name.trim().is_empty()
                    && name.len() <= 80
                    && !name.chars().any(char::is_control) =>
            {
                name
            }
            Err(std::env::VarError::NotPresent) => "Single sign-on".into(),
            _ => return Err(format!("Set {prefix}_NAME to a short display name").into()),
        };
        let secret = std::env::var_os(format!("{prefix}_CLIENT_SECRET_FILE"))
            .map(|path| {
                let text = zeroize::Zeroizing::new(
                    std::fs::read_to_string(path)
                        .map_err(|_| format!("Cannot read {prefix}_CLIENT_SECRET_FILE"))?,
                );
                let key = text.trim_end_matches(['\n', '\r']);
                if key.is_empty() || key.chars().any(char::is_control) {
                    return Err(format!("Invalid {prefix}_CLIENT_SECRET_FILE"));
                }
                Ok(zeroize::Zeroizing::new(key.to_owned()))
            })
            .transpose()?;
        let ca_bundle = std::env::var_os(format!("{prefix}_CA_FILE"))
            .map(|path| std::fs::read(path).map_err(|_| format!("Cannot read {prefix}_CA_FILE")))
            .transpose()?;
        let binding =
            *blake3::hash(&serde_json::to_vec(&(&issuer, &id, &callback, open))?).as_bytes();
        let client = fsync_oidc::Provider::new(fsync_oidc::Settings {
            issuer: issuer.clone(),
            allow_loopback_http: cfg.public_url_is_loopback(),
            client_id: id,
            client_secret: secret,
            callback,
            ca_bundle,
            native_ids: native_ids.clone(),
        })?;
        Ok(Self {
            name,
            issuer,
            open,
            native_ids,
            client,
            attempts: Default::default(),
            binding,
        })
    }

    pub async fn native(&self, raw: &str, now: Ms) -> Result<VerifiedIdentity, Denied> {
        self.client
            .native(raw, now)
            .await
            .map(identity)
            .map_err(denied)
    }
}
