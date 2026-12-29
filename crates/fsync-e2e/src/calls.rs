//! The 40 calls of the API reference and their path templates (client.md C-20.5).
//!
//! The call log of [`crate::net::TamperTransport`] records `(method, template)` for every
//! request; [`template_of`] maps a concrete request path onto one of these templates.

use fsync_client::Method;

/// One API call: method and path template.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Call {
    /// HTTP method (`GET /v1/realtime` is the WebSocket upgrade).
    pub method: MethodKey,
    /// Path template, e.g. `/v1/spaces/{space_id}/log`.
    pub template: &'static str,
}

/// An orderable copy of [`Method`] (the client's enum is not `Ord`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MethodKey {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `DELETE`.
    Delete,
}

impl From<Method> for MethodKey {
    fn from(m: Method) -> Self {
        match m {
            Method::Get => MethodKey::Get,
            Method::Post => MethodKey::Post,
            Method::Put => MethodKey::Put,
            Method::Delete => MethodKey::Delete,
        }
    }
}

impl From<MethodKey> for Method {
    fn from(m: MethodKey) -> Self {
        match m {
            MethodKey::Get => Method::Get,
            MethodKey::Post => Method::Post,
            MethodKey::Put => Method::Put,
            MethodKey::Delete => Method::Delete,
        }
    }
}

impl core::fmt::Display for Call {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let m = match self.method {
            MethodKey::Get => "GET",
            MethodKey::Post => "POST",
            MethodKey::Put => "PUT",
            MethodKey::Delete => "DELETE",
        };
        write!(f, "{m} {}", self.template)
    }
}

const fn c(method: MethodKey, template: &'static str) -> Call {
    Call { method, template }
}

use MethodKey::{Delete as D, Get as G, Post as P, Put as U};

/// `GET /.well-known/fsync.json`
pub const DISCOVERY: Call = c(G, "/.well-known/fsync.json");
/// `POST /v1/sessions`
pub const SESSION_CREATE: Call = c(P, "/v1/sessions");
/// `POST /v1/sessions/{id}/prove`
pub const SESSION_PROVE: Call = c(P, "/v1/sessions/{session_id}/prove");
/// `DELETE /v1/sessions/current`
pub const SESSION_DELETE: Call = c(D, "/v1/sessions/current");
/// `POST /v1/accounts`
pub const ACCOUNT_CREATE: Call = c(P, "/v1/accounts");
/// `GET /v1/me`
pub const ME: Call = c(G, "/v1/me");
/// `GET /v1/accounts/{id}/chain`
pub const CHAIN_GET: Call = c(G, "/v1/accounts/{account_id}/chain");
/// `POST /v1/accounts/{id}/chain`
pub const CHAIN_APPEND: Call = c(P, "/v1/accounts/{account_id}/chain");
/// `POST /v1/enrollments`
pub const ENROLL_CREATE: Call = c(P, "/v1/enrollments");
/// `GET /v1/enrollments`
pub const ENROLL_LIST: Call = c(G, "/v1/enrollments");
/// `GET /v1/enrollments/{id}`
pub const ENROLL_GET: Call = c(G, "/v1/enrollments/{enrollment_id}");
/// `DELETE /v1/enrollments/{id}`
pub const ENROLL_DELETE: Call = c(D, "/v1/enrollments/{enrollment_id}");
/// `POST /v1/recovery/master-blob`
pub const RECOVERY_BLOB: Call = c(P, "/v1/recovery/master-blob");
/// `PUT /v1/me/master-blob`
pub const MASTER_BLOB_PUT: Call = c(U, "/v1/me/master-blob");
/// `POST /v1/me/reset`
pub const RESET_START: Call = c(P, "/v1/me/reset");
/// `DELETE /v1/me/reset`
pub const RESET_CANCEL: Call = c(D, "/v1/me/reset");
/// `GET /v1/namespaces/{ns}`
pub const NAMESPACE: Call = c(G, "/v1/namespaces/{namespace}");
/// `GET /v1/me/usage`
pub const ME_USAGE: Call = c(G, "/v1/me/usage");
/// `GET /v1/spaces/{id}/usage`
pub const SPACE_USAGE: Call = c(G, "/v1/spaces/{space_id}/usage");
/// `POST /v1/spaces`
pub const SPACE_CREATE: Call = c(P, "/v1/spaces");
/// `GET /v1/spaces`
pub const SPACE_LIST: Call = c(G, "/v1/spaces");
/// `GET /v1/spaces/{id}`
pub const SPACE_GET: Call = c(G, "/v1/spaces/{space_id}");
/// `GET /v1/spaces/{id}/keyring`
pub const KEYRING_GET: Call = c(G, "/v1/spaces/{space_id}/keyring");
/// `POST /v1/keyring`
pub const KEYRING_APPEND: Call = c(P, "/v1/keyring");
/// `GET /v1/spaces/{id}/log`
pub const LOG_GET: Call = c(G, "/v1/spaces/{space_id}/log");
/// `POST /v1/spaces/{id}/log`
pub const LOG_APPEND: Call = c(P, "/v1/spaces/{space_id}/log");
/// Optional conditional append. Keep the original 40-call suite intact.
pub const COMMIT: Call = c(P, "/v1/spaces/{space_id}/commit");
/// `POST /v1/spaces/{id}/lease`
pub const LEASE: Call = c(P, "/v1/spaces/{space_id}/lease");
/// `GET /v1/spaces/{id}/checkpoints`
pub const CHECKPOINTS: Call = c(G, "/v1/spaces/{space_id}/checkpoints");
/// `DELETE /v1/spaces/{id}`
pub const SPACE_DELETE: Call = c(D, "/v1/spaces/{space_id}");
/// `POST /v1/spaces/{id}/invites/{id}/send`
pub const INVITE_SEND: Call = c(P, "/v1/spaces/{space_id}/invites/{invite_id}/send");
/// `GET /v1/invites/{id}`
pub const INVITE_GET: Call = c(G, "/v1/invites/{invite_id}");
/// `POST /v1/invites/{id}/accept`
pub const INVITE_ACCEPT: Call = c(P, "/v1/invites/{invite_id}/accept");
/// `GET /v1/spaces/{id}/invites`
pub const INVITES_ADMIN: Call = c(G, "/v1/spaces/{space_id}/invites");
/// `GET /v1/me/invites`
pub const MY_INVITES: Call = c(G, "/v1/me/invites");
/// `POST /v1/spaces/{id}/reservations`
pub const RESERVE: Call = c(P, "/v1/spaces/{space_id}/reservations");
/// `POST /v1/spaces/{id}/chunks/have`
pub const CHUNKS_HAVE: Call = c(P, "/v1/spaces/{space_id}/chunks/have");
/// `PUT /v1/spaces/{id}/chunks`
pub const CHUNKS_PUT: Call = c(U, "/v1/spaces/{space_id}/chunks");
/// `POST /v1/spaces/{id}/manifests/{id}/edges`
pub const EDGES: Call = c(P, "/v1/spaces/{space_id}/manifests/{manifest_id}/edges");
/// `POST /v1/spaces/{id}/chunks/read`
pub const CHUNKS_READ: Call = c(P, "/v1/spaces/{space_id}/chunks/read");
/// `GET /v1/realtime` (WebSocket upgrade)
pub const REALTIME: Call = c(G, "/v1/realtime");

/// `POST /v1/spaces/{space_id}/storage/import/review`
pub const IMPORT_REVIEW: Call = c(P, "/v1/spaces/{space_id}/storage/import/review");
/// `GET /v1/spaces/{space_id}/storage/import/review`
pub const IMPORT_PROGRESS: Call = c(G, "/v1/spaces/{space_id}/storage/import/review");

/// Every call of the API reference (C-20.5): exactly 40.
pub const ALL: [Call; 40] = [
    DISCOVERY,
    SESSION_CREATE,
    SESSION_PROVE,
    SESSION_DELETE,
    ACCOUNT_CREATE,
    ME,
    CHAIN_GET,
    CHAIN_APPEND,
    ENROLL_CREATE,
    ENROLL_LIST,
    ENROLL_GET,
    ENROLL_DELETE,
    RECOVERY_BLOB,
    MASTER_BLOB_PUT,
    RESET_START,
    RESET_CANCEL,
    NAMESPACE,
    ME_USAGE,
    SPACE_USAGE,
    SPACE_CREATE,
    SPACE_LIST,
    SPACE_GET,
    KEYRING_GET,
    KEYRING_APPEND,
    LOG_GET,
    LOG_APPEND,
    LEASE,
    CHECKPOINTS,
    SPACE_DELETE,
    INVITE_SEND,
    INVITE_GET,
    INVITE_ACCEPT,
    INVITES_ADMIN,
    MY_INVITES,
    RESERVE,
    CHUNKS_HAVE,
    CHUNKS_PUT,
    EDGES,
    CHUNKS_READ,
    REALTIME,
];

/// Template for a request path without its query (`/v1/spaces/ab12.../log` →
/// `/v1/spaces/{space_id}/log`), or `None` for a path that is not one of the 40 calls
/// (e.g. the dev issuer under `/oidc`). Literal segments win over parameters, so
/// `/v1/sessions/current` is never read as `/v1/sessions/{session_id}`.
pub fn template_of(method: MethodKey, path: &str) -> Option<&'static str> {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let segs: Vec<&str> = path.split('/').collect();
    let mut best: Option<(usize, &'static str)> = None;
    for call in ALL
        .iter()
        .chain([&COMMIT, &IMPORT_REVIEW, &IMPORT_PROGRESS])
        .filter(|c| c.method == method)
    {
        let t: Vec<&str> = call.template.split('/').collect();
        if t.len() != segs.len() {
            continue;
        }
        let mut literal = 0usize;
        let mut ok = true;
        for (a, b) in t.iter().zip(&segs) {
            if a.starts_with('{') && a.ends_with('}') {
                if b.is_empty() {
                    ok = false;
                    break;
                }
            } else if a == b {
                literal += 1;
            } else {
                ok = false;
                break;
            }
        }
        if ok && best.is_none_or(|(l, _)| literal > l) {
            best = Some((literal, call.template));
        }
    }
    best.map(|(_, t)| t)
}

/// The path (with query) of an absolute URL: everything from the first `/` after the
/// authority. `http://h:1/v1/me?x` → `/v1/me?x`.
pub fn url_path(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    match rest.find('/') {
        Some(i) => &rest[i..],
        None => "/",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// client.md C-20.5: the call table has exactly 40 distinct calls.
    #[test]
    fn forty_distinct_calls() {
        let set: BTreeSet<Call> = ALL.iter().copied().collect();
        assert_eq!(set.len(), 40);
    }

    /// Every template maps to itself, and concrete paths map to their template.
    #[test]
    fn template_matching() {
        for c in ALL {
            assert_eq!(template_of(c.method, c.template), Some(c.template), "{c}");
        }
        let s = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            template_of(
                MethodKey::Get,
                &format!("/v1/spaces/{s}/log?after=3&limit=10")
            ),
            Some("/v1/spaces/{space_id}/log")
        );
        assert_eq!(
            template_of(MethodKey::Delete, "/v1/sessions/current"),
            Some("/v1/sessions/current")
        );
        assert_eq!(
            template_of(MethodKey::Post, "/v1/sessions/s_abc/prove"),
            Some("/v1/sessions/{session_id}/prove")
        );
        // `/v1/me/usage` is a literal path, not `/v1/me` with a suffix.
        assert_eq!(
            template_of(MethodKey::Get, "/v1/me/usage"),
            Some("/v1/me/usage")
        );
        assert_eq!(
            template_of(MethodKey::Get, "/v1/me/invites"),
            Some("/v1/me/invites")
        );
        assert_eq!(template_of(MethodKey::Get, "/oidc/token"), None);
        assert_eq!(template_of(MethodKey::Put, "/v1/me"), None);
        // Adversarial: empty parameter segments and extra slashes do not match.
        assert_eq!(template_of(MethodKey::Get, "/v1/spaces//log"), None);
        assert_eq!(template_of(MethodKey::Get, "/v1/spaces/x/log/"), None);
    }

    #[test]
    fn url_paths() {
        assert_eq!(url_path("http://127.0.0.1:9/v1/me?x=1"), "/v1/me?x=1");
        assert_eq!(url_path("https://h"), "/");
        assert_eq!(url_path("ws://h:1/v1/realtime"), "/v1/realtime");
    }
}
