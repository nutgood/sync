//! Static, first-party web assets. This crate has no storage or Sync SDK dependencies.
#![forbid(unsafe_code)]
mod assets;
mod office;
mod public;

use axum::http::{HeaderMap, HeaderValue, header};
use url::{Host, Url};

pub use assets::{Site, assets};
pub type Failure = Box<dyn std::error::Error + Send + Sync>;

/// An exact origin suitable for Host/Origin comparison, HTML metadata and CSP.
/// Parse the raw authority too. URL parsing alone normalizes away backslashes,
/// dot segments and some control characters.
pub fn origin(input: &str) -> Result<String, Failure> {
    let invalid = "Expected an exact HTTPS origin without credentials, path, query or fragment";
    let (_, raw) = input.split_once("://").ok_or(invalid)?;
    if raw
        .strip_suffix('/')
        .unwrap_or(raw)
        .contains(['/', '\\', '@', '#', '?', '*', '%'])
        || input.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(invalid.into());
    }
    let url = Url::parse(input)?;
    let local = match url.host().ok_or(invalid)? {
        Host::Domain("localhost") => true,
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        _ => false,
    };
    if !(url.scheme() == "https" || (url.scheme() == "http" && local)) || url.port() == Some(0) {
        return Err(invalid.into());
    }
    let canonical = url.origin().ascii_serialization();
    if !canonical
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".:-/[]_".contains(&b))
    {
        return Err(invalid.into());
    }
    Ok(canonical)
}

/// Pin the public host even for requests that do not carry an Origin header.
#[derive(Clone)]
pub struct WebPolicy {
    origin: HeaderValue,
    host: HeaderValue,
    csp: HeaderValue,
    drive_csp: HeaderValue,
}

impl WebPolicy {
    pub fn new(site: &str, api: &str) -> Result<Self, Failure> {
        let site = origin(site)?;
        let api = origin(api)?;
        if site.starts_with("https://") && api.starts_with("http://") {
            return Err("An HTTPS site requires an HTTPS Sync endpoint".into());
        }
        let extra = if site == api {
            String::new()
        } else {
            format!(" {api} {}", api.replacen("http", "ws", 1))
        };
        let csp = format!(
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; connect-src 'self'{extra}; style-src 'self'; font-src 'self'; img-src 'self' blob: data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'"
        );
        Ok(Self {
            host: HeaderValue::from_str(site.split_once("://").unwrap().1)?,
            origin: HeaderValue::from_str(&site)?,
            csp: HeaderValue::from_str(&format!("{csp}; media-src blob:"))?,
            drive_csp: HeaderValue::from_str(&format!(
                "{csp}; media-src 'self' blob:; frame-src 'self'"
            ))?,
        })
    }

    pub fn valid_host(&self, headers: &HeaderMap) -> bool {
        headers.get(header::HOST) == Some(&self.host)
            && headers.get_all(header::HOST).iter().nth(1).is_none()
            && headers.get_all(header::ORIGIN).iter().nth(1).is_none()
    }

    pub fn same_origin(&self, headers: &HeaderMap) -> bool {
        headers.get(header::ORIGIN).is_none_or(|h| h == self.origin)
    }

    /// Only Drive can embed the two office frames. An opaque sandbox
    /// returned by our asset router carries its own restrictive policy.
    pub fn protect_drive(&self, response: &mut axum::response::Response) {
        let frame = response.extensions_mut().remove::<office::FramePolicy>();
        let headers = response.headers_mut();
        self.protect(headers);
        let csp = if let Some(policy) = frame {
            // Firefox treats the sandbox as a different origin even for the
            // initial document. Only the embedding Drive origin is allowed
            // by frame-ancestors, and the frame has no private information.
            headers.insert(
                "cross-origin-resource-policy",
                HeaderValue::from_static("cross-origin"),
            );
            policy.0
        } else {
            self.drive_csp.clone()
        };
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
        // Credentialless enables the threaded editor on supported hosts.
        // Engines without support keep the ordinary tab-sharing context.
        headers.insert(
            "cross-origin-embedder-policy",
            HeaderValue::from_static("credentialless"),
        );
    }

    pub fn protect(&self, headers: &mut HeaderMap) {
        headers.insert(header::CONTENT_SECURITY_POLICY, self.csp.clone());
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        headers.insert(
            "cross-origin-resource-policy",
            HeaderValue::from_static("same-origin"),
        );
        headers.insert(
            "cross-origin-opener-policy",
            HeaderValue::from_static("same-origin"),
        );
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-store"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_origins() {
        for input in [
            "http://api.example.org",
            "https://*.example.org",
            "https://a.b/path/..",
            "https://a.b//",
            "https://example.org:0",
            "https://a.b#test",
            "https://a.b?x",
            "https://user@a.b",
            "https://a.b\\",
            "https://a.b;script-src",
            "https://a.b\"evil",
            "https://a.b\n",
            "https://a%2eb",
            "https://a.b:9010/path",
            "null",
            "*",
        ] {
            assert!(origin(input).is_err(), "accepted {input:?}");
        }
        assert_eq!(
            origin("https://API.example.org:443/").unwrap(),
            "https://api.example.org"
        );
        assert_eq!(origin("http://[::1]:345").unwrap(), "http://[::1]:345");
        assert_eq!(origin("http://localhost:80").unwrap(), "http://localhost");
        assert!(WebPolicy::new("https://app.example", "http://localhost").is_err());
    }
}
