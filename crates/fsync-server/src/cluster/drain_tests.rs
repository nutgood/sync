//! Shutdown and lease loss with a scripted coordinator, without a database service.
use super::*;
use crate::ratelimit::{Budget, Charge, Rate};
use crate::store::{DatabaseActivity, ReadFn, WriteFn};
use crate::{
    Config, Effect, Email, MemoryMailer, MetaStore, Server, ServerDeps, StoreError, Table, Worker,
};
use axum::{Router, body::Body, routing::get};
use std::sync::atomic::AtomicU32;
use tokio::sync::Notify;
use tower::ServiceExt;

struct Scripted {
    db: Arc<dyn MetaStore>,
    /// Whether the coordination service answers at all.
    silent: bool,
    /// Whether the coordination service currently grants a session.
    up: watch::Sender<bool>,
    attempts: AtomicU32,
    /// Set when the server gives up its admission.
    released: AtomicBool,
}

impl MetaStore for Scripted {
    fn cluster_store(&self) -> Option<&dyn ClusterStore> {
        Some(self)
    }
    fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
        self.db.read(f)
    }
    fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        self.db.write(f)
    }
}

#[async_trait::async_trait]
impl ClusterStore for Scripted {
    async fn participate(&self, state: &AppState, started: &mut Option<Startup>) -> io::Result<()> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.silent {
            std::future::pending::<()>().await;
        }
        let mut up = self.up.subscribe();
        if !*up.borrow_and_update() {
            return Err(io::Error::other("refused"));
        }
        self.released.store(false, Ordering::SeqCst);
        state.coordination.ready.store(true, Ordering::Release);
        if let Some(started) = started.take() {
            let _ = started.send(Ok(()));
        }
        let _ = up.wait_for(|up| !up).await;
        Err(io::Error::other("lost"))
    }
    fn disconnect(&self) {
        self.released.store(true, Ordering::SeqCst);
    }
    fn check_replication(&self) -> Result<(), StoreError> {
        Ok(())
    }
    fn activity(&self) -> DatabaseActivity {
        Default::default()
    }
    fn report(&self, _: i32, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
    fn replicas(&self, _: i32) -> Result<Vec<Replica>, StoreError> {
        Ok(Vec::new())
    }
    fn charge(
        &self,
        _: &mut [([u8; 32], Rate)],
        _: f64,
        _: Budget,
        _: usize,
    ) -> Result<Charge, StoreError> {
        Err(StoreError::Aborted)
    }
    fn sweep_limits(&self) -> Result<u64, StoreError> {
        Ok(0)
    }
    fn scan_lanes(&self) -> usize {
        1
    }
}

#[derive(Clone, Copy)]
struct Setup {
    coordinated: bool,
    silent: bool,
    workers: bool,
    shutdown_timeout_secs: u64,
}

struct Node {
    _data: tempfile::TempDir,
    mailer: Arc<MemoryMailer>,
    state: AppState,
    /// None for a plain SQLite server.
    script: Option<Arc<Scripted>>,
    url: String,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<io::Result<()>>,
}

impl Node {
    async fn start(coordinated: bool, shutdown_timeout_secs: u64) -> Self {
        let node = Self::launch(Setup {
            coordinated,
            silent: false,
            workers: false,
            shutdown_timeout_secs,
        })
        .await;
        node.until("serving", |n| n.state.serving()).await;
        node
    }

    async fn launch(setup: Setup) -> Self {
        let data = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut cfg = Config {
            data_dir: data.path().to_owned(),
            public_url: url.clone(),
            shutdown_timeout_secs: setup.shutdown_timeout_secs,
            ..Default::default()
        };
        cfg.workers.enabled = setup.workers;
        let mut deps = ServerDeps::from_config(&cfg).await.unwrap();
        let mailer = Arc::new(MemoryMailer::new());
        deps.mailer = mailer.clone();
        let script = setup.coordinated.then(|| {
            Arc::new(Scripted {
                db: deps.meta.clone(),
                silent: setup.silent,
                up: watch::channel(true).0,
                attempts: AtomicU32::new(0),
                released: AtomicBool::new(false),
            })
        });
        if let Some(script) = &script {
            deps.meta = script.clone();
        }
        let server = Server::new(cfg, deps).await.unwrap();
        let state = server.state().clone();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (started, go) = (entered.clone(), release.clone());
        let held = move || {
            let (started, go) = (started.clone(), go.clone());
            async move {
                started.notify_one();
                go.notified().await;
                "done"
            }
        };
        // A transaction that is still running when its client disconnects.
        let (writer, started, go) = (state.clone(), entered.clone(), release.clone());
        let commit = move || {
            let (writer, started, go) = (writer.clone(), started.clone(), go.clone());
            async move {
                let runtime = tokio::runtime::Handle::current();
                let mail = Email {
                    to: "a@example.org".into(),
                    subject: "committed".into(),
                    text: String::new(),
                };
                let result = writer.write_effects(move |tx| {
                    started.notify_one();
                    // Bounded, or a failed test could not end.
                    let go = tokio::time::timeout(Duration::from_secs(20), go.notified());
                    runtime.block_on(go).expect("released");
                    tx.put(Table::Host, b"drain-test", b"stored")?;
                    Ok::<_, StoreError>(((), vec![Effect::Mail(mail.clone())]))
                });
                result.await.map_err(|e| e.to_string())
            }
        };
        let app = Router::new()
            .route("/held", get(held))
            .route("/commit", get(commit))
            .route("/healthz", get(|| async { "live" }));
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.serve_router(app, listener, async {
            let _ = stopped.await;
        }));
        Node {
            _data: data,
            mailer,
            state,
            script,
            url,
            entered,
            release,
            stop: Some(stop),
            task,
        }
    }

    async fn until(&self, what: &str, test: impl Fn(&Self) -> bool) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while !test(self) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting: {what}"));
    }

    /// A request that already reached its handler.
    async fn held(&self) -> JoinHandle<(u16, String)> {
        let url = format!("{}/held", self.url);
        let task = tokio::spawn(async move {
            let reply = reqwest::get(url).await.unwrap();
            (reply.status().as_u16(), reply.text().await.unwrap())
        });
        self.entered.notified().await;
        task
    }

    async fn signal(&mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        self.until("draining", |n| n.state.coordination.stopping())
            .await;
    }

    /// A request on a connection that is still open when the shutdown begins.
    async fn late(&self, path: &str) -> u16 {
        let app = Router::new().route(path, get(|| async { "new" })).layer(
            axum::middleware::from_fn_with_state(self.state.clone(), available),
        );
        let request = Request::get(path).body(Body::empty()).unwrap();
        app.oneshot(request).await.unwrap().status().as_u16()
    }

    fn released(&self) -> bool {
        self.script
            .as_ref()
            .is_some_and(|s| s.released.load(Ordering::SeqCst))
    }

    async fn ended(self) {
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("shutdown is bounded")
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn shutdown_finishes_running_requests_before_releasing_admission() {
    for coordinated in [true, false] {
        let mut node = Node::start(coordinated, 30).await;
        let held = node.held().await;
        node.signal().await;
        assert_eq!(node.late("/new").await, 503);
        assert_eq!(node.late("/healthz").await, 200);
        sleep(Duration::from_millis(300)).await;
        assert!(!held.is_finished() && !node.task.is_finished());
        assert!(!node.released(), "the lease must cover the running request");
        node.release.notify_one();
        assert_eq!(held.await.unwrap(), (200, "done".into()));
        let script = node.script.clone();
        node.ended().await;
        assert!(script.is_none_or(|s| s.released.load(Ordering::SeqCst)));
    }
}

#[tokio::test]
async fn shutdown_waits_for_a_commit_whose_client_disconnected() {
    use tokio::io::AsyncWriteExt;
    for coordinated in [true, false] {
        let mut node = Node::start(coordinated, 30).await;
        let addr = node.url.strip_prefix("http://").unwrap();
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /commit HTTP/1.1\r\nhost: a\r\n\r\n")
            .await
            .unwrap();
        node.entered.notified().await;
        drop(client);
        node.signal().await;
        sleep(Duration::from_millis(300)).await;
        assert!(!node.task.is_finished() && !node.released());
        node.release.notify_one();
        let (state, mailer) = (node.state.clone(), node.mailer.clone());
        node.ended().await;
        assert_eq!(mailer.take().len(), 1, "its effects follow it");
        let stored = crate::run_read::<_, StoreError, _>(state.meta.clone(), |tx| {
            tx.get(Table::Host, b"drain-test")
        });
        assert_eq!(stored.await.unwrap().as_deref(), Some(&b"stored"[..]));
    }
}

/// Collects what the server logs on this thread.
#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

impl Log {
    fn record(&self) -> tracing::subscriber::DefaultGuard {
        let log = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || log.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl io::Write for Log {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(line);
        Ok(line.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// All connections are closed by then, so the HTTP server ends without a complaint.
#[tokio::test]
async fn the_drain_deadline_reports_a_commit_whose_client_disconnected() {
    use tokio::io::AsyncWriteExt;
    const REPORT: &str = "still running 1 seconds after the shutdown signal: 1;";
    for coordinated in [true, false] {
        let log = Log::default();
        let _recording = log.record();
        for finished in [true, false] {
            let mut node = Node::start(coordinated, 1).await;
            let addr = node.url.strip_prefix("http://").unwrap();
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client
                .write_all(b"GET /commit HTTP/1.1\r\nhost: a\r\n\r\n")
                .await
                .unwrap();
            node.entered.notified().await;
            drop(client);
            let release = node.release.clone();
            if finished {
                release.notify_one();
            }
            node.signal().await;
            node.ended().await;
            // Let the transaction end, or the test would wait for its thread.
            release.notify_one();
            let text = log.text();
            assert_eq!(text.contains(REPORT), !finished, "{text}");
            assert!(!text.contains("interrupting requests"), "{text}");
        }
    }
}

/// A single server has no heartbeat that would end its maintenance.
#[tokio::test]
async fn maintenance_stops_when_a_single_server_drains() {
    let mut node = Node::launch(Setup {
        coordinated: false,
        silent: false,
        workers: true,
        shutdown_timeout_secs: 30,
    })
    .await;
    node.until("leading", |n| n.state.worker_leader()).await;
    let state = node.state.clone();
    // A kick stays pending until a worker takes it.
    let pending = async || {
        state.kicks.kick(Worker::Housekeeping);
        sleep(Duration::from_millis(500)).await;
        let wait = state.kicks.wait(Worker::Housekeeping);
        tokio::time::timeout(Duration::from_millis(10), wait)
            .await
            .is_ok()
    };
    // The first pass can take a while on a busy machine.
    let started = std::time::Instant::now();
    while pending().await {
        assert!(started.elapsed() < Duration::from_secs(20), "no worker");
    }
    let held = node.held().await;
    node.signal().await;
    sleep(Duration::from_millis(100)).await;
    assert!(pending().await, "a worker still runs");
    node.release.notify_one();
    assert_eq!(held.await.unwrap().0, 200);
    node.ended().await;
}

#[tokio::test]
async fn shutdown_ends_the_wait_for_admission() {
    let mut node = Node::launch(Setup {
        coordinated: true,
        silent: true,
        workers: true,
        shutdown_timeout_secs: 30,
    })
    .await;
    let script = node.script.clone().unwrap();
    node.until("joining", |_| script.attempts.load(Ordering::SeqCst) == 1)
        .await;
    node.signal().await;
    let state = node.state.clone();
    node.ended().await;
    assert!(script.released.load(Ordering::SeqCst));
    assert!(!state.serving() && state.activity().reconnects == 0);
}

#[tokio::test]
async fn losing_the_lease_during_a_drain_interrupts_requests() {
    let mut node = Node::start(true, 30).await;
    let held = node.held().await;
    node.signal().await;
    let script = node.script.clone().unwrap();
    script.up.send_replace(false);
    assert_eq!(held.await.unwrap().0, 503);
    assert!(node.released());
    let state = node.state.clone();
    node.ended().await;
    // A draining server must not join again or report this as an outage.
    assert_eq!(script.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(state.activity().reconnects, 0);
}

#[tokio::test]
async fn drain_deadline_interrupts_stuck_requests_and_connections() {
    use tokio::io::AsyncWriteExt;
    for coordinated in [true, false] {
        let mut node = Node::start(coordinated, 1).await;
        // This client never completes its request head.
        let addr = node.url.strip_prefix("http://").unwrap();
        let mut partial = tokio::net::TcpStream::connect(addr).await.unwrap();
        partial.write_all(b"GET /held HTTP/1.1\r\n").await.unwrap();
        let held = node.held().await;
        node.signal().await;
        assert_eq!(held.await.unwrap().0, 503);
        node.ended().await;
        drop(partial);
    }
}

#[tokio::test]
async fn disconnects_count_lost_sessions_and_not_failed_reconnects() {
    let node = Node::start(true, 5).await;
    let script = node.script.clone().unwrap();
    let count = || node.state.activity().reconnects;
    assert_eq!(count(), 0);
    for outage in 1..=2 {
        let before = script.attempts.load(Ordering::SeqCst);
        script.up.send_replace(false);
        node.until("failed reconnects", |_| {
            script.attempts.load(Ordering::SeqCst) >= before + 3
        })
        .await;
        assert!(!node.state.serving());
        assert_eq!(count(), outage);
        script.up.send_replace(true);
        node.until("readmission", |n| n.state.serving()).await;
        assert_eq!(count(), outage);
    }
    let mut node = node;
    node.signal().await;
    let state = node.state.clone();
    node.ended().await;
    assert_eq!(state.activity().reconnects, 2);
}
