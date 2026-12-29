//! Independent client origins, never derived from a request's Host, Origin,
//! return URL or query string. This is browser policy, not authentication.
//! Native callers still need valid protocol credentials on every protected route.
use std::{collections::BTreeMap, sync::Arc};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use drive_web::{WebPolicy, origin};
use serde::Deserialize;

use crate::{Cli, Failure};

pub(crate) const DRIVE_ID: &str = "drive-web";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Registration {
    origin: String,
    client_id: String,
}

#[derive(Clone)]
pub struct BrowserClient(pub Arc<str>);

pub struct Sites {
    pub drive: String,
    pub admin: String,
    admin_policy: WebPolicy,
    api_only: bool,
    pub apps: BTreeMap<String, Arc<str>>,
    policy: WebPolicy,
}

impl Sites {
    pub fn load(cli: &Cli, api: &str) -> Result<Self, Failure> {
        let drive = origin(cli.url.as_deref().unwrap_or(api))?;
        let admin = origin(cli.admin_url.as_deref().unwrap_or(api))?;
        if admin != api && !admin.starts_with("https://") && api.starts_with("https://") {
            return Err("Use HTTPS for the administrator hostname".into());
        }
        if drive != api && !cli.api_only && cli.command.is_none() {
            return Err(
                "Use --api-only and a separate Drive web app for different public URLs".into(),
            );
        }
        let registrations: Vec<Registration> = serde_json::from_str(&cli.browser_apps)
            .map_err(|_| "FSYNC_BROWSER_APPS must be an array of {origin, clientId} objects")?;
        if registrations.len() > 64 {
            return Err("Too many browser applications".into());
        }
        let mut apps = BTreeMap::new();
        apps.insert(drive.clone(), Arc::<str>::from(DRIVE_ID));
        for entry in registrations {
            let url = origin(&entry.origin)?;
            let id = entry.client_id;
            if id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
            {
                return Err("Invalid browser clientId".into());
            }
            if url == api || apps.contains_key(&url) || apps.values().any(|s| s.as_ref() == id) {
                return Err(
                    "Use unique browser origins and client IDs, distinct from Drive and Sync"
                        .into(),
                );
            }
            apps.insert(url, id.into());
        }
        for url in apps.keys() {
            WebPolicy::new(url, api)?;
            if url.starts_with("http://") && api.starts_with("https://") {
                return Err("Do not trust an HTTP browser origin on an HTTPS API".into());
            }
        }
        if admin != api && apps.contains_key(&admin) {
            return Err("A separate administrator hostname must not be a browser app".into());
        }
        Ok(Self {
            drive,
            apps,
            admin_policy: WebPolicy::new(&admin, &admin)?,
            admin,
            api_only: cli.api_only,
            policy: WebPolicy::new(api, api)?,
        })
    }
}

fn denied() -> Response {
    (
        StatusCode::FORBIDDEN,
        "Use a configured application origin.",
    )
        .into_response()
}

/// The bare private admin address opens the console, whether the Drive UI or
/// the protocol router serves `/` on this installation.
fn console(sites: &Sites, method: &Method, path: &str, headers: &HeaderMap) -> Option<Response> {
    if method != Method::GET
        || path != "/"
        || sites.policy.valid_host(headers)
        || !sites.admin_policy.valid_host(headers)
        || !sites.admin_policy.same_origin(headers)
    {
        return None;
    }
    let mut response = Redirect::temporary("/admin/").into_response();
    sites.admin_policy.protect(response.headers_mut());
    Some(response)
}

/// This layer is only installed on UI assets and the administrator API.
pub async fn private_site(State(sites): State<Arc<Sites>>, req: Request, next: Next) -> Response {
    // Nested Axum routes can strip a matched prefix from the request URI.
    // Match the original path. A separate API image has *only* admin assets.
    let path = req
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map_or(req.uri().path(), |uri| uri.path());
    if let Some(redirect) = console(&sites, req.method(), path, req.headers()) {
        return redirect;
    }
    let admin = sites.api_only
        || path == "/admin"
        || path.starts_with("/admin/")
        // On the combined origin these are also the Drive worker scripts.
        // They need the same embedder policy as the page starting the worker.
        || (path.starts_with("/assets/") && !sites.policy.valid_host(req.headers())
            && sites.admin_policy.valid_host(req.headers()));
    let policy = if admin {
        &sites.admin_policy
    } else {
        &sites.policy
    };
    if !policy.valid_host(req.headers()) || !policy.same_origin(req.headers()) {
        return denied();
    }
    let mut response = next.run(req).await;
    if admin {
        policy.protect(response.headers_mut());
    } else {
        policy.protect_drive(&mut response);
    }
    response
}

/// Run before the protocol's CORS preflight and WebSocket upgrade. The bare
/// protocol server has public CORS. This host narrows it to registered sites.
pub async fn protocol(State(sites): State<Arc<Sites>>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    if !sites.policy.valid_host(headers) {
        return console(&sites, req.method(), req.uri().path(), headers).unwrap_or_else(denied);
    }
    let cross_origin = if sites.policy.same_origin(headers) {
        None
    } else {
        let Some(origin) = headers.get(header::ORIGIN) else {
            return denied();
        };
        let Some(client) = origin.to_str().ok().and_then(|o| sites.apps.get(o)) else {
            return denied();
        };
        Some((origin.clone(), client.clone()))
    };
    let client = cross_origin
        .as_ref()
        .map_or_else(|| Arc::from(DRIVE_ID), |(_, id)| id.clone());
    req.extensions_mut().insert(BrowserClient(client));
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    sites.policy.protect(headers);
    headers.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    if let Some((origin, _)) = cross_origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn reject_ambiguous_client_bindings() {
        let mut cli = Cli::parse_from(["drive", "--api-only"]);
        cli.url = Some("https://drive.example.org".into());
        for input in [
            r#"[{"origin":"https://sync.example.org","clientId":"notes-web"}]"#,
            r#"[{"origin":"https://Drive.example.org:443","clientId":"notes-web"}]"#,
            r#"[{"origin":"https://other.example.org","clientId":"drive-web"}]"#,
            r#"[{"origin":"https://*.example.org","clientId":"other"}]"#,
            r#"[{"origin":"https://other.example.org","clientId":"a b"}]"#,
            r#"[{"origin":"http://localhost:3000","clientId":"dev"}]"#,
            r#"[{"origin":"https://a","clientId":"test"},{"origin":"https://b","clientId":"test"}]"#,
        ] {
            cli.browser_apps = input.into();
            assert!(Sites::load(&cli, "https://sync.example.org").is_err());
        }
    }
}
