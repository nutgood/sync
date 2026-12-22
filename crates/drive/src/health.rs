//! Small, origin-independent probes for container runtimes. They reveal
//! no configuration, account counts or diagnostic details.
use axum::{Router, extract::State, http::StatusCode, routing::get};
use fsync_server::{AppState, Table, run_read};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};

use crate::Failure;

pub fn router(state: &AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(ready))
        .with_state(state.clone())
}

async fn ready(State(state): State<AppState>) -> StatusCode {
    let check = async {
        let exists = tokio::fs::metadata(state.cfg.blobs_dir())
            .await
            .is_ok_and(|m| m.is_dir());
        exists
            && run_read(state.meta.clone(), |tx| tx.get(Table::Host, b"instance"))
                .await
                .is_ok_and(|row| row.is_some())
    };
    if timeout(Duration::from_secs(3), check)
        .await
        .unwrap_or(false)
    {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

pub async fn check(listen: SocketAddr) -> Result<(), Failure> {
    use tokio::net::TcpStream;
    let check = async {
        let mut stream = TcpStream::connect(listen).await?;
        stream
            .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).await?;
        if line.starts_with("HTTP/1.1 200 ") {
            Ok(())
        } else {
            Err::<(), Failure>("Drive is not ready".into())
        }
    };
    timeout(Duration::from_secs(5), check).await?
}
