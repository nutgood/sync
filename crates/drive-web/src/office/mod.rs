//! The editor and downloader are distinct opaque origins. Only the second
//! can reach the public distribution server when the host allows it.
//! Neither frame receives account credentials or a handle to the replica.
use std::ffi::OsStr;
use std::path::Path;

use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use tokio_util::io::ReaderStream;

use crate::{Failure, assets::preferences};

#[derive(Clone)]
pub(crate) struct FramePolicy(pub HeaderValue);

const ENGINE: &str = include_str!("frame.js");
const INSTALLER: &str = include_str!("download.js");
const STYLE: &str = "html,body,canvas{width:100%;height:100%;margin:0;overflow:hidden;display:block;outline:none}canvas{caret-color:transparent;user-select:none}";
const NAMES: [&str; 4] = [
    "soffice.js",
    "soffice.data.js.metadata",
    "soffice.wasm",
    "soffice.data",
];

fn frame(app: Router, route: &str, script: &str, editor: bool) -> Result<Router, Failure> {
    let hash = |s: &str| STANDARD.encode(Sha256::digest(s.as_bytes()));
    // Emscripten's embind invokers use Function. Permit this only in the
    // networkless, sandboxed engine, including the blob-backed pthreads.
    let (sources, connections) = if editor {
        (
            "blob: 'unsafe-eval'",
            "connect-src blob:; worker-src blob:; img-src blob: data:",
        )
    } else {
        (
            "",
            "connect-src https://cdn.zetaoffice.net/zetaoffice_latest/",
        )
    };
    let policy = FramePolicy(HeaderValue::from_str(&format!(
        "default-src 'none'; sandbox allow-scripts; frame-ancestors 'self'; base-uri 'none'; form-action 'none'; script-src 'sha256-{}' {sources}; style-src 'sha256-{}'; {connections}",
        hash(script),
        hash(STYLE)
    ))?);
    let page = Bytes::from(format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>Office</title><style>{STYLE}</style><canvas id="qtcanvas" tabindex="0" contenteditable="true"></canvas><script>{script}</script></html>"#
    ));
    Ok(app.route(
        route,
        get(move || async move {
            let mut res =
                ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], page).into_response();
            res.extensions_mut().insert(policy);
            res
        }),
    ))
}

pub(crate) fn router(source: Option<&OsStr>) -> Result<Router, Failure> {
    let mut app = Router::new();
    let mode = if source == Some(OsStr::new("off")) {
        "off"
    } else {
        app = frame(app, "/office/v1/editor", ENGINE, true)?;
        let ask = source == Some(OsStr::new("ask"));
        if let Some(dir) = source.filter(|s| !s.is_empty() && !ask && *s != OsStr::new("auto")) {
            app = local(app, Path::new(dir))?;
            "local"
        } else {
            app = frame(app, "/office/v1/download", INSTALLER, false)?;
            if ask { "ask" } else { "auto" }
        }
    };
    Ok(app.route("/office/v1/mode", get(move || async move { mode })))
}

/// The optional mirror is public, administrator-managed and read only.
/// Keep large binaries out of the executable and the web server's heap.
fn local(mut app: Router, dir: &Path) -> Result<Router, Failure> {
    if !dir.is_absolute() || !dir.symlink_metadata()?.is_dir() {
        return Err("DRIVE_OFFICE must be auto, ask, off, or an absolute directory".into());
    }
    for name in NAMES {
        let path = dir.join(format!("{name}.gz"));
        let meta = path
            .symlink_metadata()
            .map_err(|e| format!("missing Drive Office asset {name}.gz ({e})"))?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > 192 * 1024 * 1024 {
            return Err(format!("invalid Drive Office asset {name}.gz").into());
        }
        app = app.route(
            &format!("/office/v1/assets/{name}"),
            get(move |headers: HeaderMap| async move {
                let [_, gz, _, all] = preferences(&headers);
                if gz.or(all).unwrap_or_default() == 0 {
                    return (
                        StatusCode::NOT_ACCEPTABLE,
                        [(header::VARY, "Accept-Encoding")],
                    )
                        .into_response();
                }
                let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                if !meta.is_file() {
                    return StatusCode::NOT_FOUND.into_response();
                }
                let Ok(file) = tokio::fs::File::open(&path).await else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                (
                    [
                        (header::VARY, "Accept-Encoding"),
                        (header::CONTENT_TYPE, "application/octet-stream"),
                        (header::CONTENT_ENCODING, "gzip"),
                        (header::CACHE_CONTROL, "private, max-age=86400"),
                    ],
                    Body::from_stream(ReaderStream::with_capacity(file, 128 * 1024)),
                )
                    .into_response()
            }),
        );
    }
    Ok(app)
}
