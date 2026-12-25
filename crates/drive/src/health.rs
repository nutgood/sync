//! Small, origin-independent probes for container runtimes. They reveal
//! no configuration, account counts or diagnostic details.
use axum::{Router, extract::State, http::StatusCode, routing::get};
use fsync_server::{AppState, Table, store::verify_volume};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};

use crate::Failure;

pub fn router(state: &AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(ready))
        .with_state((state.clone(), Arc::new(Semaphore::new(1))))
}

async fn ready(State((state, gate)): State<(AppState, Arc<Semaphore>)>) -> StatusCode {
    if !state.serving() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let replica = state.clone();
    let check = async {
        let Ok(permit) = gate.acquire_owned().await else {
            return false;
        };
        let shared = state.blobs.shared();
        if (shared && state.blobs.check().await.is_err()) || state.pools.check().await.is_err() {
            return false;
        }
        // A hard-mounted NFS operation can wait past the HTTP deadline. Keep
        // the permit in that task so probes cannot exhaust the blocking pool.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if state
                .meta
                .cluster_store()
                .is_some_and(|db| db.check_replication().is_err())
            {
                return false;
            }
            if !shared && verify_volume(&state.cfg, state.meta.as_ref()).is_err() {
                return false;
            }
            let mut exists = false;
            state
                .meta
                .read(&mut |tx| {
                    exists = tx.get(Table::Host, b"instance")?.is_some();
                    Ok(())
                })
                .is_ok()
                && exists
        })
        .await
        .unwrap_or(false)
    };
    if timeout(Duration::from_secs(3), check)
        .await
        .unwrap_or(false)
        && replica.serving()
    {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

pub async fn check(listen: String) -> Result<(), Failure> {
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
