//! Small, origin-independent probes for container runtimes. They reveal
//! no configuration, account counts or diagnostic details.
use axum::{Router, extract::State, http::StatusCode, routing::get};
use fsync_server::{AppState, Table, readiness::Check, store::verify_volume};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Semaphore, watch};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};

use crate::Failure;

pub fn router(state: &AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(ready))
        .with_state((state.clone(), Arc::new(Probes::new())))
}

struct Probes {
    current: Mutex<Option<watch::Receiver<bool>>>,
    gate: Arc<Semaphore>,
}

impl Probes {
    fn new() -> Self {
        Self {
            current: Mutex::new(None),
            gate: Arc::new(Semaphore::new(1)),
        }
    }

    // Share work only while a check is running. The receiver in the slot
    // never consumes the result, so a change marks the end of this group.
    fn join(&self, state: AppState) -> watch::Receiver<bool> {
        let mut current = self.current.lock().unwrap();
        if let Some(rx) = &*current
            && matches!(rx.has_changed(), Ok(false))
        {
            return rx.clone();
        }
        let (tx, rx) = watch::channel(false);
        *current = Some(rx.clone());
        let gate = self.gate.clone();
        // The first caller can disconnect without cancelling the check
        // or making all the other callers start over.
        tokio::spawn(async move {
            let _ = tx.send(probe(state, gate).await);
        });
        rx
    }
}

async fn ready(State((state, probes)): State<(AppState, Arc<Probes>)>) -> StatusCode {
    if !state.serving() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let mut result = probes.join(state.clone());
    if result.changed().await.is_ok() && *result.borrow() && state.serving() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

async fn probe(state: AppState, gate: Arc<Semaphore>) -> bool {
    let replica = state.clone();
    let check = async {
        let Ok(permit) = gate.acquire_owned().await else {
            return Err(state.readiness.current());
        };
        let shared = state.blobs.shared();
        // A named pool can be unavailable while unrelated spaces still
        // work. Report those failures separately through storage metrics.
        if shared {
            state.readiness.enter(Check::ObjectStore);
            if state.blobs.check().await.is_err() {
                return Err(Check::ObjectStore);
            }
        }
        // A hard-mounted NFS operation can wait past the HTTP deadline. Keep
        // the permit in that task so probes cannot exhaust the blocking pool.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            state.readiness.enter(Check::Replication);
            if state
                .meta
                .cluster_store()
                .is_some_and(|db| db.check_replication().is_err())
            {
                return Err(Check::Replication);
            }
            if !shared {
                state.readiness.enter(Check::Volume);
                if verify_volume(&state.cfg, state.meta.as_ref()).is_err() {
                    return Err(Check::Volume);
                }
            }
            state.readiness.enter(Check::Metadata);
            let mut exists = false;
            let read = state.meta.read(&mut |tx| {
                exists = tx.get(Table::Host, b"instance")?.is_some();
                Ok(())
            });
            if read.is_ok() && exists {
                Ok(())
            } else {
                Err(Check::Metadata)
            }
        })
        .await
        .unwrap_or_else(|_| Err(replica.readiness.current()))
    };
    let result = timeout(Duration::from_secs(3), check)
        .await
        .unwrap_or_else(|_| Err(replica.readiness.current()));
    replica.readiness.record(result);
    result.is_ok()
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use fsync_server::blob::BoxFut;
    use fsync_server::{BlobError, BlobKey, BlobStore, Server, SystemClock};
    use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

    /// A shared object store that passes, fails or never answers its check.
    #[derive(Default)]
    struct Bucket(AtomicU8, AtomicU8);

    impl BlobStore for Bucket {
        fn shared(&self) -> bool {
            true
        }
        fn check(&self) -> BoxFut<'_, Result<(), BlobError>> {
            Box::pin(async {
                self.1.fetch_add(1, Relaxed);
                tokio::task::yield_now().await;
                match self.0.load(Relaxed) {
                    0 => Ok(()),
                    1 => Err(BlobError::Unavailable("check")),
                    _ => std::future::pending().await,
                }
            })
        }
        fn put(&self, _: BlobKey, _: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
            unreachable!()
        }
        fn get_range(&self, _: BlobKey, _: u64, _: u64) -> BoxFut<'_, Result<Bytes, BlobError>> {
            unreachable!()
        }
        fn len(&self, _: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
            unreachable!()
        }
        fn delete(&self, _: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
            unreachable!()
        }
    }

    async fn with_bucket() -> (tempfile::TempDir, Server, Arc<Bucket>) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = fsync_server::Config {
            data_dir: tmp.path().to_owned(),
            ..Default::default()
        };
        let (_, mut deps) = crate::local_services(&cfg, Arc::new(SystemClock), Default::default())
            .await
            .unwrap();
        let bucket = Arc::new(Bucket::default());
        deps.blobs = bucket.clone();
        let server = Server::new(cfg, deps).await.unwrap();
        (tmp, server, bucket)
    }

    #[tokio::test]
    async fn overlapping_readiness_checks_share_one_result_and_the_next_call_checks_again() {
        let (_tmp, server, bucket) = with_bucket().await;
        let gate = Arc::new(Probes::new());
        let request = || ready(State((server.state().clone(), gate.clone())));
        for (mode, expected) in [(0, StatusCode::OK), (1, StatusCode::SERVICE_UNAVAILABLE)] {
            bucket.0.store(mode, Relaxed);
            bucket.1.store(0, Relaxed);
            // The first caller leaves before any work has completed.
            drop(gate.join(server.state().clone()));
            let results = tokio::join!(request(), request(), request(), request());
            assert_eq!(results, (expected, expected, expected, expected));
            assert_eq!(bucket.1.load(Relaxed), 1, "one bucket check per group");
        }
        bucket.0.store(0, Relaxed);
        assert_eq!(request().await, StatusCode::OK);
        assert_eq!(bucket.1.load(Relaxed), 2);
    }

    #[tokio::test]
    async fn probes_record_the_dependency_that_failed_or_stalled() {
        let (_tmp, server, bucket) = with_bucket().await;
        let state = server.state();
        assert!(state.readiness.last().is_none());
        let gate = Arc::new(Probes::new());
        for (mode, status, failed) in [
            (0, StatusCode::OK, None),
            (1, StatusCode::SERVICE_UNAVAILABLE, Some(Check::ObjectStore)),
            (2, StatusCode::SERVICE_UNAVAILABLE, Some(Check::ObjectStore)),
            (0, StatusCode::OK, None),
        ] {
            bucket.0.store(mode, Relaxed);
            let probe = ready(State((state.clone(), gate.clone())));
            assert_eq!(probe.await, status, "mode {mode}");
            assert_eq!(state.readiness.last().unwrap().1, failed, "mode {mode}");
        }
    }
}
