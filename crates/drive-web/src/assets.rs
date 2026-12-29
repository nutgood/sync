//! Serve only public Vite assets loaded at build or startup. File variants never
//! apply to authenticated API traffic or private data.
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::{Failure, public};

fn configure(html: &Bytes, key: &str, value: &str) -> Result<Bytes, Failure> {
    let marker = format!(r#"<meta name="{key}" content="">"#);
    let source = std::str::from_utf8(html)?;
    if !source.contains(&marker) {
        return Err(format!("Missing {key} marker. Rebuild the web app.").into());
    }
    let tag = format!(r#"<meta name="{key}" content="{}">"#, crate::origin(value)?);
    Ok(Bytes::from(source.replacen(&marker, &tag, 1)))
}

#[derive(Clone, Copy)]
pub enum Site<'a> {
    /// Set the Drive origin when the admin console has its own hostname.
    Combined {
        drive: Option<&'a str>,
    },
    Admin {
        drive: Option<&'a str>,
    },
    Drive {
        api: &'a str,
    },
}

pub fn assets(
    dir: Option<&Path>,
    embedded: &'static [(&'static str, &'static [u8])],
    site: Site<'_>,
) -> Result<Router, Failure> {
    // Bundles don't inspect the working directory for web code. An explicit
    // --web overrides the complete app, so assets from two builds never mix.
    let files: BTreeMap<String, Bytes> = if dir.is_none() && !embedded.is_empty() {
        embedded
            .iter()
            .map(|&(name, data)| (name.to_owned(), Bytes::from_static(data)))
            .collect()
    } else {
        let dir = dir.unwrap_or_else(|| Path::new("./drive/dist"));
        let names = public::files(dir).map_err(|e| {
            format!(
                "Cannot load {} ({e}). Build the web app with ./drive.sh first.",
                dir.display()
            )
        })?;
        let mut files = BTreeMap::new();
        for name in names {
            let data = fs::read(dir.join(&name))?;
            files.insert(name, Bytes::from(data));
        }
        files
    };
    let html = files
        .get("index.html")
        .ok_or("missing Drive index")?
        .clone();
    let html = match site {
        Site::Drive { api } => configure(&html, "sync-api", api)?,
        Site::Admin { drive: Some(drive) } | Site::Combined { drive: Some(drive) } => {
            configure(&html, "drive-origin", drive)?
        }
        _ => html,
    };
    let index =
        get(move || async move { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html) });
    let mut app = Router::new();
    if !matches!(site, Site::Drive { .. }) {
        app = app
            .route("/admin", index.clone())
            .route("/admin/", index.clone())
            .route("/admin/oidc/callback", index.clone());
    }
    if !matches!(site, Site::Admin { .. }) {
        app = app
            .route("/", index.clone())
            .route("/drive/oidc/callback", index.clone())
            .route("/drive/oidc/connect", index.clone())
            .route("/link/{space}", index.clone())
            .route("/join/{id}", index)
            .merge(crate::office::router(
                std::env::var_os("DRIVE_OFFICE").as_deref(),
            )?);
    }
    let prefix = if matches!(site, Site::Admin { .. }) {
        "/admin"
    } else {
        ""
    };
    // A stale chunk URL after a rollout, or a direct request for an
    // encoding sidecar, is a web miss. Falling through to Sync would
    // consume the caller's anonymous protocol request budget.
    app = app.route(
        &format!("{prefix}/assets/{{*missing}}"),
        get(|| async { StatusCode::NOT_FOUND }),
    );
    for (file, data) in &files {
        if file == "drive-media.js" && matches!(site, Site::Admin { .. }) {
            continue;
        }
        let path = Path::new(file);
        let Some(mime) = public::mime(path) else {
            continue;
        };
        let body = Representations {
            raw: data.clone(),
            br: files.get(&format!("{file}.br")).cloned(),
            gzip: files.get(&format!("{file}.gz")).cloned(),
        };
        // Vite's default eight-character hash is base64url. A dash can
        // occur inside it, so splitting on the last dash misses some assets.
        let immutable = path
            .file_stem()
            .and_then(|stem| stem.as_encoded_bytes().last_chunk::<9>())
            .is_some_and(|part| {
                part[0] == b'-'
                    && part[1..]
                        .iter()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            });
        let cache = if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-store"
        };
        app = app.route(
            &format!("{prefix}/{file}"),
            get(move |headers: HeaderMap| async move { body.respond(&headers, mime, cache) }),
        );
    }
    Ok(app)
}

#[derive(Clone)]
struct Representations {
    raw: Bytes,
    br: Option<Bytes>,
    gzip: Option<Bytes>,
}

impl Representations {
    fn respond(self, headers: &HeaderMap, mime: &'static str, cache: &'static str) -> Response {
        // Prefer Brotli on ties. Uncompressed is always a fallback unless
        // explicitly excluded. Without Accept-Encoding, serve the raw bytes.
        let [br, gzip, identity, any] = preferences(headers);
        let fallback = any.unwrap_or(0);
        let raw = identity.unwrap_or(u16::from(any != Some(0)));
        let best = [
            (br.unwrap_or(fallback), Some("br"), self.br),
            (gzip.unwrap_or(fallback), Some("gzip"), self.gzip),
            (raw, None, Some(self.raw)),
        ]
        .into_iter()
        .rev()
        .filter(|(q, _, data)| *q > 0 && data.is_some())
        .max_by_key(|x| x.0);
        let Some((_, coding, Some(body))) = best else {
            return (
                StatusCode::NOT_ACCEPTABLE,
                [(header::VARY, "Accept-Encoding")],
            )
                .into_response();
        };
        let mut response = (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, cache),
                (header::VARY, "Accept-Encoding"),
            ],
            body,
        )
            .into_response();
        if let Some(coding) = coding {
            response
                .headers_mut()
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
        }
        response
    }
}

// Quality values are thousandths in the range 0..=1. A malformed weight
// never enables a coding the client might be unable to decode.
fn quality(param: &str) -> Option<u16> {
    let (key, value) = param.trim().split_once('=')?;
    if !key.eq_ignore_ascii_case("q") {
        return None;
    }
    let (n, frac) = value.split_once('.').unwrap_or((value, ""));
    if frac.len() > 3 || !frac.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    match n {
        "1" if frac.bytes().all(|c| c == b'0') => Some(1000),
        "0" => Some(
            frac.bytes()
                .zip([100, 10, 1])
                .map(|(c, w)| u16::from(c - b'0') * w)
                .sum(),
        ),
        _ => None,
    }
}

pub(crate) fn preferences(headers: &HeaderMap) -> [Option<u16>; 4] {
    let mut prefs = [None; 4];
    for header in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(line) = header.to_str() else { continue };
        for part in line.split(',') {
            let (name, q) = part
                .split_once(';')
                .map_or((part, 1000), |(n, p)| (n, quality(p).unwrap_or(0)));
            if let Some(i) = ["br", "gzip", "identity", "*"]
                .iter()
                .position(|n| n.eq_ignore_ascii_case(name.trim()))
            {
                prefs[i] = Some(q);
            }
        }
    }
    prefs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_supported_representations_and_respects_exclusions() {
        let variants = Representations {
            raw: Bytes::from_static(b"raw"),
            gzip: Some(Bytes::from_static(b"gzip")),
            br: Some(Bytes::from_static(b"br")),
        };
        let check = |values: &[&'static str], expected: Option<&str>| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            }
            let r = variants
                .clone()
                .respond(&headers, "application/wasm", "no-store");
            assert_eq!(r.status(), StatusCode::OK);
            assert_eq!(
                r.headers()
                    .get(header::CONTENT_ENCODING)
                    .map(|h| h.to_str().unwrap()),
                expected
            );
        };
        check(&[], None);
        check(&[""], None);
        check(&["identity;q=1, br;q=0.5, gzip;q=0.5"], None);
        check(&["BR;q=0.001, gzip;q=0.002"], Some("gzip"));
        check(&["gzip,deflate", "Br"], Some("br"));
        check(&["br;q=0,*"], Some("gzip"));
        check(&["gzip;q=2, br;q=oops"], None);
        check(&["gzip;q=0.000,br;q=0.001"], Some("br"));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, *;q=0"),
        );
        let only_gzip = Representations {
            br: None,
            ..variants
        };
        assert_eq!(
            only_gzip.respond(&headers, "text/css", "no-store").status(),
            StatusCode::NOT_ACCEPTABLE
        );
    }
}
