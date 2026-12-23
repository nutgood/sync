//! Drive's static web server. All authentication and data requests go from
//! the browser directly to Sync.
#![forbid(unsafe_code)]
use std::{net::SocketAddr, path::PathBuf, time::Duration};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use clap::Parser;
use drive_web::{Failure, Site, WebPolicy, assets, origin};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Parser)]
#[command(version)]
struct Options {
    #[arg(long, default_value = "127.0.0.1:8081")]
    listen: SocketAddr,
    /// Public address of the Drive web app.
    #[arg(long, env = "DRIVE_PUBLIC_URL")]
    url: Option<String>,
    /// Public address of the Sync API. Defaults to the browser origin.
    #[arg(long, env = "FSYNC_PUBLIC_URL")]
    api_url: Option<String>,
    /// A prebuilt Drive web directory. Never point this at a data directory.
    #[arg(long, default_value = "./drive/dist-drive")]
    web: PathBuf,
    /// Probe the running web container over loopback and exit.
    #[arg(long)]
    healthcheck: bool,
}

async fn secure(State(policy): State<WebPolicy>, req: Request, next: Next) -> Response {
    if !policy.valid_host(req.headers()) || !policy.same_origin(req.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(req).await;
    policy.protect(response.headers_mut());
    response
}

async fn probe(listen: SocketAddr) -> Result<(), Failure> {
    let mut stream = tokio::net::TcpStream::connect(listen).await?;
    stream
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut head = [0u8; 13];
    stream.read_exact(&mut head).await?;
    if head != *b"HTTP/1.1 200 " {
        return Err("Drive web is not ready".into());
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Failure> {
    let opts = Options::parse();
    if opts.healthcheck {
        return tokio::time::timeout(Duration::from_secs(4), probe(opts.listen)).await?;
    }
    let listener = tokio::net::TcpListener::bind(opts.listen).await?;
    let url = origin(
        &opts
            .url
            .unwrap_or_else(|| format!("http://{}", listener.local_addr().unwrap())),
    )?;
    let api = origin(opts.api_url.as_deref().unwrap_or(&url))?;
    let app = assets(Some(&opts.web), &[], Site::Drive { api: &api })?
        .layer(middleware::from_fn_with_state(
            WebPolicy::new(&url, &api)?,
            secure,
        ))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(|| async { "ready" }));
    println!("Drive is listening at {url}/ and uses Sync at {api}/");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            #[cfg(unix)]
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                tokio::select! {
                    _ = sig.recv() => {},
                    _ = tokio::signal::ctrl_c() => {},
                }
                return;
            }
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
