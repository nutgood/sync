//! Per-process measurements for a private monitoring network. Scrapes never
//! check out a database connection, probe storage, or run on the API router.
mod exposition;
mod stages;
mod traffic;

pub use stages::{StageActivity, Stages};

use std::convert::Infallible;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use zeroize::Zeroizing;

use crate::{AppState, config::MetricsConfig};
use traffic::Traffic;

const MAX_SCRAPES: usize = 8;

pub(super) struct Listener {
    socket: TcpListener,
    token: blake3::Hash,
    traffic: Arc<Traffic>,
}

impl Listener {
    pub async fn bind(config: &MetricsConfig) -> io::Result<Option<Self>> {
        let Some(addr) = config.listen else {
            return Ok(None);
        };
        let path = config.token_file.as_deref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "missing metrics token file")
        })?;
        let token = read_token(path).await?;
        let socket = TcpListener::bind(addr).await.map_err(|e| {
            io::Error::new(e.kind(), format!("binding metrics listener {addr}: {e}"))
        })?;
        Ok(Some(Self {
            socket,
            token,
            traffic: Default::default(),
        }))
    }

    pub fn track(&self, app: Router) -> Router {
        app.layer(axum::middleware::from_fn_with_state(
            self.traffic.clone(),
            traffic::observe,
        ))
    }

    pub async fn run(self, state: AppState) {
        let mut tasks = JoinSet::new();
        loop {
            // One request per connection with a deadline covering both headers
            // and the reply. A stalled collector cannot accumulate tasks.
            let stream = tokio::select! {
                _ = tasks.join_next(), if !tasks.is_empty() => continue,
                accepted = self.socket.accept(), if tasks.len() < MAX_SCRAPES => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        tracing::warn!(%error, "metrics listener could not accept connection");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                }
            };
            let state = state.clone();
            let token = self.token;
            let traffic = self.traffic.clone();
            tasks.spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let response = scrape(request, &token, &state, &traffic);
                    std::future::ready(Ok::<_, Infallible>(response))
                });
                let mut http = http1::Builder::new();
                http.keep_alive(false)
                    .max_headers(32)
                    .max_buf_size(16 * 1024);
                let connection = http.serve_connection(TokioIo::new(stream), service);
                let _ = tokio::time::timeout(Duration::from_secs(5), connection).await;
            });
        }
    }
}

async fn read_token(path: &Path) -> io::Result<blake3::Hash> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(515));
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| io::Error::new(e.kind(), "cannot open the metrics token file"))?;
    // Accept a single token with an optional LF or CRLF.
    file.take(515).read_to_end(&mut bytes).await?;
    let line = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(&bytes);
    if !(32..=512).contains(&line.len()) || !line.iter().all(u8::is_ascii_graphic) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "metrics token must contain 32 to 512 printable ASCII characters without spaces",
        ));
    }
    Ok(blake3::hash(line))
}

fn authorized(headers: &HeaderMap, token: &blake3::Hash) -> bool {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next().and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let Some((scheme, supplied)) = value.split_once(' ') else {
        return false;
    };
    values.next().is_none()
        && scheme.eq_ignore_ascii_case("Bearer")
        && blake3::hash(supplied.as_bytes()) == *token
}

fn scrape<B>(
    request: hyper::Request<B>,
    token: &blake3::Hash,
    state: &AppState,
    traffic: &Traffic,
) -> Response {
    if request.method() != Method::GET
        || request.uri().path() != "/metrics"
        || request.uri().query().is_some()
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !authorized(request.headers(), token) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    (
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        exposition::render(state, traffic),
    )
        .into_response()
}

#[cfg(test)]
mod tests;
