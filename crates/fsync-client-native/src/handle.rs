//! `NativeHandle`: the `!Send` client on its own thread (client.md C-2.9, C-19.5).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

use fsync_client::{Host, HostError, IdTokenSource, Sync as SyncClient, SyncConfig};
use futures_util::future::LocalBoxFuture;
use tokio::sync::{mpsc, oneshot};

use crate::clock::NativeClock;
use crate::error::NativeError;
use crate::store::FileStore;
use crate::transport::ReqwestTransport;

/// How long `shutdown` waits for `Sync::run()` to return.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);

/// An ID token source that can be moved to the client thread (C-19.5). Its futures run on
/// that thread and need not be `Send`.
pub trait IdTokenSourceSend: Send + 'static {
    /// See `fsync_client::IdTokenSource::id_token`.
    fn id_token(&self, fresh: bool) -> LocalBoxFuture<'_, Result<String, HostError>>;

    /// As in [`IdTokenSource::session_id_token`], return None to try the
    /// existing device proof before requesting an interactive login.
    fn session_id_token(&self) -> LocalBoxFuture<'_, Result<Option<String>, HostError>> {
        Box::pin(async { self.id_token(false).await.map(Some) })
    }
}

struct IdAdapter(Box<dyn IdTokenSourceSend>);

impl IdTokenSource for IdAdapter {
    async fn id_token(&self, fresh: bool) -> Result<String, HostError> {
        self.0.id_token(fresh).await
    }

    async fn session_id_token(&self) -> Result<Option<String>, HostError> {
        self.0.session_id_token().await
    }
}

/// A job for the client thread (C-19.5).
type Job = Box<dyn FnOnce(SyncClient) -> LocalBoxFuture<'static, ()> + Send>;

enum Msg {
    Job(Job),
    Shutdown,
}

struct Shared {
    thread: Mutex<Option<JoinHandle<()>>>,
    thread_id: ThreadId,
    run_result: Arc<Mutex<Option<Result<(), String>>>>,
}

/// A `Send + Sync + Clone` handle to a client running on a dedicated OS thread with a
/// current-thread tokio runtime and a `LocalSet` (C-2.9). Dropping every clone stops the
/// thread as `shutdown` does.
#[derive(Clone)]
pub struct NativeHandle {
    tx: mpsc::UnboundedSender<Msg>,
    shared: Arc<Shared>,
}

impl core::fmt::Debug for NativeHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NativeHandle")
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl NativeHandle {
    /// Spawns the client thread, opens `Sync` with [`ReqwestTransport`],
    /// [`FileStore`]`(data_dir)` and [`NativeClock`], and spawns `sync.run()` (C-19.5).
    /// Returns once `Sync::open` finished (its error, if any, is returned here).
    pub fn start(
        config: SyncConfig,
        data_dir: PathBuf,
        id_tokens: Box<dyn IdTokenSourceSend>,
    ) -> Result<NativeHandle, NativeError> {
        Self::start_with(config, move || {
            let transport = ReqwestTransport::new()?;
            let store = FileStore::open(&data_dir)?;
            Ok(Host::new(transport, store, NativeClock).with_id_tokens(IdAdapter(id_tokens)))
        })
    }

    /// As [`start`](Self::start) with a host built on the client thread by `make_host`
    /// (e.g. a wrapping transport in tests).
    pub fn start_with<F>(config: SyncConfig, make_host: F) -> Result<NativeHandle, NativeError>
    where
        F: FnOnce() -> Result<Host, NativeError> + Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel::<Msg>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), NativeError>>();
        let run_result: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
        let rr = run_result.clone();
        let thread = std::thread::Builder::new()
            .name("fsync-client".into())
            .spawn(move || client_thread(config, make_host, rx, ready_tx, rr))
            .map_err(|e| NativeError::Runtime(e.to_string()))?;
        let thread_id = thread.thread().id();
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(NativeError::Runtime(
                    "the client thread exited during open".into(),
                ));
            }
        }
        Ok(NativeHandle {
            tx,
            shared: Arc::new(Shared {
                thread: Mutex::new(Some(thread)),
                thread_id,
                run_result,
            }),
        })
    }

    /// Runs `f` on the client thread and returns its result. Jobs run concurrently with
    /// each other and with `sync.run()`. `Err(Shutdown)` if the thread has stopped (or
    /// stops before the job finishes).
    pub async fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(SyncClient) -> LocalBoxFuture<'static, R> + Send + 'static,
    ) -> Result<R, NativeError> {
        let (rtx, rrx) = oneshot::channel();
        let job: Job = Box::new(move |sync| {
            let fut = f(sync);
            Box::pin(async move {
                let r = fut.await;
                let _ = rtx.send(r);
            })
        });
        self.tx
            .send(Msg::Job(job))
            .map_err(|_| NativeError::Shutdown)?;
        rrx.await.map_err(|_| NativeError::Shutdown)
    }

    /// Whether the client thread still accepts jobs.
    pub fn is_running(&self) -> bool {
        !self.tx.is_closed()
    }

    /// The result of `sync.run()` once it has returned (`Err` holds the error text).
    pub fn run_result(&self) -> Option<Result<(), String>> {
        self.shared.run_result.lock().ok().and_then(|g| g.clone())
    }

    /// Stops `sync.run()`, drops pending jobs and, unless called from the client thread
    /// itself, waits for the thread to exit (at most about [`SHUTDOWN_WAIT`]).
    pub fn shutdown(self) {
        let _ = self.tx.send(Msg::Shutdown);
        if std::thread::current().id() == self.shared.thread_id {
            return;
        }
        let thread = self.shared.thread.lock().ok().and_then(|mut g| g.take());
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

fn client_thread<F>(
    config: SyncConfig,
    make_host: F,
    mut rx: mpsc::UnboundedReceiver<Msg>,
    ready_tx: std::sync::mpsc::Sender<Result<(), NativeError>>,
    run_result: Arc<Mutex<Option<Result<(), String>>>>,
) where
    F: FnOnce() -> Result<Host, NativeError>,
{
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready_tx.send(Err(NativeError::Runtime(e.to_string())));
            return;
        }
    };
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        // The transport needs the runtime context, so the host is built in here.
        let host = match make_host() {
            Ok(h) => h,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let sync = match SyncClient::open(config, host).await {
            Ok(s) => s,
            Err(e) => {
                let _ = ready_tx.send(Err(e.into()));
                return;
            }
        };
        let _ = ready_tx.send(Ok(()));
        let runner = sync.clone();
        let rr = run_result.clone();
        let run = tokio::task::spawn_local(async move {
            let r = runner.run().await.map_err(|e| e.to_string());
            if let Ok(mut g) = rr.lock() {
                *g = Some(r);
            }
        });
        while let Some(msg) = rx.recv().await {
            match msg {
                Msg::Job(job) => {
                    tokio::task::spawn_local(job(sync.clone()));
                }
                Msg::Shutdown => break,
            }
        }
        rx.close();
        sync.shutdown();
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, run).await;
    });
    // Dropping the LocalSet drops unfinished jobs; their callers see `Shutdown`.
    drop(local);
}
