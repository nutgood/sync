//! Operator OIDC has its own callback, attempts, and explicit authorization
//! policy. It cannot consume a Drive invitation or mint a Drive login grant.
use fsync_server::{Config, store::tables};
use serde::Deserialize;
use std::{collections::BTreeSet, env};

use super::*;
use crate::oidc::{Finish, Provider};

pub(super) struct Policy {
    provider: Provider,
    subjects: BTreeSet<String>,
    groups: BTreeSet<String>,
    claim: String,
    scope: Option<String>,
}

const PREFIX: &str = "FSYNC_ADMIN_OIDC_";
const PROVIDER_KEYS: &[&str] = &[
    "ISSUER",
    "CLIENT_ID",
    "CLIENT_SECRET_FILE",
    "CA_FILE",
    "NAME",
];

fn list(key: &str, value: Option<&str>) -> std::result::Result<BTreeSet<String>, Failure> {
    let Some(raw) = value else {
        return Ok(BTreeSet::new());
    };
    let entries: Vec<String> = serde_json::from_str(raw)
        .map_err(|_| format!("{PREFIX}{key} must be a JSON array of strings"))?;
    let mut distinct = BTreeSet::new();
    for item in entries {
        if item.is_empty()
            || item.trim() != item
            || item == "*"
            || item.len() > 512
            || item.chars().any(char::is_control)
            || !distinct.insert(item)
            || distinct.len() > 512
        {
            return Err(format!(
                "{PREFIX}{key} must contain up to 512 distinct, nonempty exact names"
            )
            .into());
        }
    }
    Ok(distinct)
}

impl Policy {
    pub(super) fn load(cfg: &Config) -> std::result::Result<Option<Self>, Failure> {
        let mut values = std::collections::BTreeMap::new();
        for (key, val) in env::vars_os() {
            let Some(key) = key.to_str().and_then(|s| s.strip_prefix(PREFIX)) else {
                continue;
            };
            if !PROVIDER_KEYS.contains(&key)
                && !matches!(
                    key,
                    "USE_DRIVE" | "SUBJECTS" | "GROUPS" | "GROUP_CLAIM" | "GROUP_SCOPE"
                )
            {
                return Err(format!("Unrecognized {PREFIX}{key}").into());
            }
            values.insert(
                key.to_owned(),
                val.into_string()
                    .map_err(|_| format!("Invalid {PREFIX}{key}"))?,
            );
        }
        let reuse = match values.remove("USE_DRIVE").as_deref() {
            Some("true") => true,
            Some("false") | None => false,
            _ => return Err("FSYNC_ADMIN_OIDC_USE_DRIVE must be true or false".into()),
        };
        if !reuse && values.is_empty() {
            return Ok(None);
        }
        if reuse && PROVIDER_KEYS.iter().any(|key| values.contains_key(*key)) {
            return Err(
                "Choose either FSYNC_ADMIN_OIDC_USE_DRIVE or a separate admin provider".into(),
            );
        }
        let get = |k: &str| values.get(k).map(String::as_str);
        let subjects = list("SUBJECTS", get("SUBJECTS"))?;
        let groups = list("GROUPS", get("GROUPS"))?;
        if groups.is_empty() && subjects.is_empty() {
            return Err("Admin OIDC requires an explicit FSYNC_ADMIN_OIDC_SUBJECTS or FSYNC_ADMIN_OIDC_GROUPS allowlist".into());
        }
        if groups.is_empty() && (get("GROUP_CLAIM").is_some() || get("GROUP_SCOPE").is_some()) {
            return Err(
                "Configure FSYNC_ADMIN_OIDC_GROUPS before setting a group claim or scope".into(),
            );
        }
        let claim = get("GROUP_CLAIM").unwrap_or("groups");
        let scope = get("GROUP_SCOPE").unwrap_or("groups");
        if claim.is_empty()
            || claim.len() > 255
            || claim.chars().any(|c| c.is_control() || c.is_whitespace())
            || matches!(
                claim,
                "aud"
                    | "amr"
                    | "iss"
                    | "sub"
                    | "email"
                    | "azp"
                    | "nonce"
                    | "exp"
                    | "iat"
                    | "auth_time"
            )
        {
            return Err(
                "Set FSYNC_ADMIN_OIDC_GROUP_CLAIM to a dedicated top-level array claim".into(),
            );
        }
        if scope.len() > 128
            || scope
                .bytes()
                .any(|c| !c.is_ascii_graphic() || matches!(c, b'"' | b'\\'))
            || matches!(scope, "openid" | "email" | "offline_access")
        {
            return Err(
                "Set FSYNC_ADMIN_OIDC_GROUP_SCOPE to one group scope or an empty string".into(),
            );
        }
        let mut provider = Provider::admin(cfg, reuse)?;
        // A login under a different group, claim or subject policy must
        // restart, even when both processes use the same OIDC client.
        provider.binding = *blake3::hash(&serde_json::to_vec(&(
            provider.binding,
            &subjects,
            &groups,
            claim,
            scope,
        ))?)
        .as_bytes();
        Ok(Some(Self {
            scope: (!groups.is_empty() && !scope.is_empty()).then(|| scope.to_owned()),
            claim: claim.to_owned(),
            provider,
            subjects,
            groups,
        }))
    }

    pub(super) fn binding(&self) -> Id {
        self.provider.binding
    }

    pub(super) fn details(&self) -> Value {
        json!({"issuer":self.provider.issuer,"name":self.provider.name,"subjects":self.subjects.len(),"groups":self.groups.len()})
    }

    fn allowed(&self, grant: &fsync_oidc::Grant) -> bool {
        let id = &grant.identity;
        id.issuer == self.provider.issuer
            && (self.subjects.contains(&id.subject)
                || (!self.groups.is_empty()
                    && grant
                        .string_list(&self.claim)
                        .is_ok_and(|names| names.iter().any(|name| self.groups.contains(name)))))
    }
}

pub(super) async fn config(State(admin): State<Service>) -> Json<Value> {
    Json(json!({
        "key":admin.key.is_some(),
        "oidc":admin.oidc.as_ref().map(|p|json!({"name":p.provider.name}))
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Start {}

pub(super) async fn start(
    State(admin): State<Service>,
    parts: Parts,
    Json(_): Json<Start>,
) -> Reply {
    let policy = admin.oidc.as_ref().ok_or(MISSING)?;
    throttle(&admin, &parts, "oidc").await?;
    policy
        .provider
        .begin(&admin.state, None, true, policy.scope.as_deref())
        .await
        .map_err(|(status, msg)| Problem(status, msg))
}

pub(super) async fn finish(State(admin): State<Service>, Json(input): Json<Finish>) -> Reply {
    let policy = admin.oidc.as_ref().ok_or(MISSING)?;
    let (grant, _) = policy
        .provider
        .complete(&admin.state, input)
        .await
        .map_err(|(s, m)| Problem(s, m))?;
    if !policy.allowed(&grant) {
        return Err(Problem(
            StatusCode::FORBIDDEN,
            "This identity has no administrator access. Use an authorized account.",
        ));
    }
    let id = grant.identity;
    // A verified address is a display hint only. Audit events retain a stable
    // issuer/subject fingerprint across address changes and reassignments.
    let key = tables::identity::key(&id.issuer, &id.subject);
    let fingerprint = hex::encode(&blake3::hash(&key).as_bytes()[..10]);
    let who = id
        .email
        .or_else(|| {
            id.unverified_email
                .map(|address| format!("{address} (unverified)"))
        })
        .unwrap_or_else(|| "Operator".to_owned());
    let label = format!("{who} · OIDC {fingerprint}");
    let expires = id.exp_ms;
    drop(grant.id_token);
    issue(&admin, label, Some(expires)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_names_are_exact_and_unambiguous() {
        let names = list("SUBJECTS", Some(r#"["A,B","X","x"]"#)).unwrap();
        assert_eq!(names.len(), 3);
        assert!(!names.contains("B"));
        for raw in [
            "",
            "a,b",
            "true",
            "[123]",
            r#"["*"]"#,
            r#"[" team"]"#,
            r#"["A","A"]"#,
            r#"["a\nb"]"#,
        ] {
            assert!(list("GROUPS", Some(raw)).is_err());
        }
    }
}
