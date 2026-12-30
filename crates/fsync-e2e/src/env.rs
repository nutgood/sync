//! The E2E harness (client.md C-20.1): a real in-process server, real native clients over
//! a [`TamperTransport`], one shared clock.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use fsync_client::{
    AccountId, AccountStatus, AutoComplete, Clock, Confidentiality, Error, Event, EventStream,
    Follow, Host, HostError, IdTokenSource, Sync, SyncConfig, SyncPolicy,
};
use fsync_client_native::{FileStore, with_native_transfers};
use fsync_server::testing::{TestOptions, TestServer};

use crate::calls::{Call, MethodKey};
use crate::net::{TamperHandle, TamperTransport};

/// Real-time limit of every wait (C-20.1).
pub const WAIT: Duration = Duration::from_secs(20);

/// The namespace E2E clients use unless a test picks another.
pub const NAMESPACE: &str = "org.fsync.e2e";

/// OAuth client ID of the dev issuer's test tokens (server.md S-16).
pub const CLIENT_ID: &str = "fsync-test";

/// A client [`Clock`] sharing the server's offset plus a fixed skew (C-20.1).
#[derive(Clone, Debug)]
pub struct TestClock {
    offset: Arc<AtomicI64>,
    skew_ms: i64,
}

impl TestClock {
    /// Current client time in ms.
    pub fn now_ms(&self) -> u64 {
        let sys = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        sys.saturating_add(self.offset.load(Ordering::SeqCst))
            .saturating_add(self.skew_ms)
            .max(0) as u64
    }
}

impl Clock for TestClock {
    fn now_unix_ms(&self) -> u64 {
        self.now_ms()
    }

    async fn sleep_ms(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

/// A person known to the dev OIDC issuer (C-20.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    /// Verified email of the ID tokens.
    pub email: String,
}

/// ID tokens for a [`Person`], minted by the in-process dev issuer.
struct PersonTokens {
    server: Rc<TestServer>,
    email: String,
}

impl IdTokenSource for PersonTokens {
    async fn id_token(&self, _fresh: bool) -> Result<String, HostError> {
        Ok(self.server.issue_id_token(&self.email))
    }
}

/// Per-device options.
#[derive(Clone, Debug)]
pub struct DeviceOpts {
    /// Emulate discovery on an older server for staged upload conformance tests.
    pub staged_uploads: bool,
    /// Write compact checkpoint pages for the Drive storage proof.
    pub compact_pages: bool,
    /// Realtime (default) or long-poll.
    pub realtime: bool,
    /// Extra client clock skew in ms.
    pub skew_ms: i64,
    /// Namespace (default [`NAMESPACE`]).
    pub namespace: String,
    /// Checkpoint every this many batches (default 1000).
    pub checkpoint_every_batches: u64,
    /// Time threshold for automatic checkpoints. Defaults to the SDK policy.
    pub checkpoint_every_ms: u64,
    /// Invite completion policy (default `VerifiedOnly`).
    pub auto_complete: AutoComplete,
    /// Which spaces to follow.
    pub follow: Follow,
    /// Whether `run()` is spawned (default true).
    pub run: bool,
}

impl Default for DeviceOpts {
    fn default() -> Self {
        DeviceOpts {
            staged_uploads: false,
            compact_pages: false,
            realtime: true,
            skew_ms: 0,
            namespace: NAMESPACE.into(),
            checkpoint_every_batches: 1000,
            checkpoint_every_ms: SyncPolicy::default().checkpoint_every_ms,
            auto_complete: AutoComplete::VerifiedOnly,
            follow: Follow::Namespace,
            run: true,
        }
    }
}

impl DeviceOpts {
    /// Long-poll device (tamper tests, C-20.2).
    pub fn http_only() -> Self {
        DeviceOpts {
            realtime: false,
            ..Default::default()
        }
    }
}

/// The test environment (C-20.1).
pub struct TestEnv {
    /// The in-process server.
    pub server: Rc<TestServer>,
}

impl TestEnv {
    /// Default for new spaces, including those created after a cold enrollment.
    pub fn default_confidentiality() -> Confidentiality {
        match std::env::var("FSYNC_TEST_PROFILE").as_deref() {
            Ok("plaintext") => Confidentiality::Plaintext,
            Ok("e2ee") | Err(std::env::VarError::NotPresent) => Confidentiality::E2ee,
            other => panic!("unknown FSYNC_TEST_PROFILE {other:?}"),
        }
    }

    /// Starts a server on `127.0.0.1:0` (SQLite + local files in a tempdir, dev issuer).
    pub async fn start(mut opts: TestOptions) -> TestEnv {
        if Self::default_confidentiality() == Confidentiality::Plaintext {
            opts.config
                .get_or_insert_with(Default::default)
                .spaces
                .allow_plaintext = true;
        }
        TestEnv {
            server: Rc::new(TestServer::start(opts).await),
        }
    }

    /// Starts a server with default options.
    pub async fn default_env() -> TestEnv {
        Self::start(TestOptions::default()).await
    }

    /// A client clock sharing the server offset, with `skew_ms` extra.
    pub fn clock(&self, skew_ms: i64) -> TestClock {
        TestClock {
            offset: self.server.clock.offset_handle(),
            skew_ms,
        }
    }

    /// Moves the server and every client clock forward.
    pub fn advance(&self, d: Duration) {
        self.server.clock.advance(d);
    }

    /// A dev OIDC identity.
    pub fn person(&self, email: &str) -> Person {
        Person {
            email: email.to_string(),
        }
    }

    /// A configuration for this server.
    pub fn config(&self, label: &str, opts: &DeviceOpts) -> SyncConfig {
        let mut c = SyncConfig::new(
            self.server.url.clone(),
            opts.namespace.clone(),
            CLIENT_ID,
            label,
        );
        c.allow_http = true;
        c.policy = SyncPolicy {
            default_confidentiality: Self::default_confidentiality(),
            compact_pages: opts.compact_pages,
            checkpoint_every_batches: opts.checkpoint_every_batches,
            checkpoint_every_ms: opts.checkpoint_every_ms,
            auto_complete_invites: opts.auto_complete,
            follow: opts.follow,
            use_realtime: opts.realtime,
            ..SyncPolicy::default()
        };
        c
    }

    /// A new device of `p` with an empty data directory; `run()` is spawned on the current
    /// `LocalSet` unless `opts.run` is false.
    pub async fn device(&self, p: &Person, label: &str, opts: DeviceOpts) -> TestDevice {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(e) => panic!("tempdir: {e}"),
        };
        self.open_device(p, label, opts, Rc::new(dir), TamperHandle::default())
            .await
    }

    /// Opens a device over an existing data directory and network handle.
    pub async fn open_device(
        &self,
        p: &Person,
        label: &str,
        opts: DeviceOpts,
        dir: Rc<tempfile::TempDir>,
        net: TamperHandle,
    ) -> TestDevice {
        let store = match FileStore::open(dir.path()) {
            Ok(s) => s,
            Err(e) => panic!("FileStore::open: {e}"),
        };
        let port = self.server.url.rsplit(':').next().unwrap_or("");
        net.set_label(&format!("{port}:{label}"));
        if opts.staged_uploads {
            net.on_http(
                crate::Matcher::call(crate::calls::DISCOVERY),
                |_, response| {
                    if response.status == 200 {
                        let mut config: serde_json::Value =
                            serde_json::from_slice(&response.body).expect("discovery");
                        config["limits"]
                            .as_object_mut()
                            .expect("limits")
                            .remove("commit_bytes");
                        response.body = serde_json::to_vec(&config).expect("legacy discovery");
                    }
                    crate::Action::Keep
                },
            );
        }
        let transport = TamperTransport::new(net.clone());
        let clock = self.clock(opts.skew_ms);
        let host = Host::new(transport, store, clock.clone()).with_id_tokens(PersonTokens {
            server: self.server.clone(),
            email: p.email.clone(),
        });
        // Keep the instrumented transport and clock, with the same bounded
        // transfer workers and prefetch defaults as a normal native device.
        let sync = match Sync::open(self.config(label, &opts), with_native_transfers(host)).await {
            Ok(s) => s,
            Err(e) => panic!("Sync::open({label}): {e:?}"),
        };
        let events = sync.events();
        let run = opts.run.then(|| tokio::task::spawn_local(sync.run()));
        TestDevice {
            sync,
            dir,
            net,
            person: p.clone(),
            label: label.to_string(),
            opts,
            clock,
            events,
            run,
        }
    }
}

/// One client device (C-20.1).
pub struct TestDevice {
    /// The client.
    pub sync: Sync,
    /// Its data directory.
    pub dir: Rc<tempfile::TempDir>,
    /// C-20.2: rules, offline switch, call log.
    pub net: TamperHandle,
    /// The person.
    pub person: Person,
    /// Device label.
    pub label: String,
    /// Options it was opened with.
    pub opts: DeviceOpts,
    /// Its clock.
    pub clock: TestClock,
    /// Events since open.
    pub events: EventStream,
    run: Option<tokio::task::JoinHandle<Result<(), Error>>>,
}

impl TestDevice {
    /// Stops `run()` and closes the store, keeping the data directory.
    pub async fn stop(mut self) -> StoppedDevice {
        self.shutdown_run().await;
        StoppedDevice {
            dir: self.dir.clone(),
            net: self.net.clone(),
            person: self.person.clone(),
            label: self.label.clone(),
            opts: self.opts.clone(),
        }
        // `self` (and with it every handle on the store) is dropped here.
    }

    async fn shutdown_run(&mut self) {
        self.sync.shutdown();
        if let Some(h) = self.run.take() {
            match tokio::time::timeout(WAIT, h).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(e))) => panic!("{}: run() failed: {e:?}", self.label),
                Ok(Err(e)) => panic!("{}: run() panicked: {e}", self.label),
                Err(_) => panic!("{}: run() did not stop within 20 s", self.label),
            }
        }
    }

    /// Drops the client and reopens the same `FileStore` (C-20.1 `restart`).
    pub async fn restart(self, env: &TestEnv) -> TestDevice {
        self.stop().await.start(env).await
    }

    /// Every call this device made (C-20.1 `calls`).
    pub fn calls(&self) -> Vec<(MethodKey, &'static str)> {
        self.net.calls()
    }

    /// Asserts that every call in `covers` appears in the call log (C-20.5).
    pub fn assert_called(&self, covers: &[Call]) {
        let calls = self.calls();
        for c in covers {
            assert!(
                calls
                    .iter()
                    .any(|(m, t)| *m == c.method && *t == c.template),
                "{}: expected a call to {c}",
                self.label
            );
        }
    }

    /// The account ID; panics unless the device is ready.
    pub fn account(&self) -> AccountId {
        match self.sync.account_status() {
            AccountStatus::Ready { account_id, .. } => account_id,
            AccountStatus::MasterKeyUnconfirmed { account_id } => account_id,
            s => panic!("{}: no account ({s:?})", self.label),
        }
    }

    /// The data directory path.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// `flush()` that panics on error.
    pub async fn flush(&self) {
        match tokio::time::timeout(WAIT * 3, self.sync.flush()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("{}: flush failed: {e:?}", self.label),
            Err(_) => panic!("{}: flush did not finish within 60 s", self.label),
        }
    }

    /// `flush()` returning its result.
    pub async fn try_flush(&self) -> Result<(), Error> {
        match tokio::time::timeout(WAIT * 3, self.sync.flush()).await {
            Ok(r) => r,
            Err(_) => panic!("{}: flush did not finish within 60 s", self.label),
        }
    }

    /// Waits for an event matching `pred` (C-20.1 `wait_event`, 20 s real time).
    pub async fn wait_event(&mut self, mut pred: impl FnMut(&Event) -> bool) -> Event {
        let label = self.label.clone();
        let r = tokio::time::timeout(WAIT, async {
            loop {
                match self.events.next().await {
                    Some(e) if pred(&e) => return e,
                    Some(_) => {}
                    None => panic!("{label}: event stream closed"),
                }
            }
        })
        .await;
        match r {
            Ok(e) => e,
            Err(_) => panic!("{label}: no matching event within 20 s"),
        }
    }

    /// Every queued event (without waiting).
    pub fn drain_events(&mut self) -> Vec<Event> {
        let mut v = Vec::new();
        while let Some(e) = self.events.try_next() {
            v.push(e);
        }
        v
    }
}

impl Drop for TestDevice {
    fn drop(&mut self) {
        if self.run.is_some() {
            self.sync.shutdown();
        }
    }
}

/// A device whose client is closed (its directory and network handle are kept).
pub struct StoppedDevice {
    /// Data directory.
    pub dir: Rc<tempfile::TempDir>,
    /// Network handle.
    pub net: TamperHandle,
    /// Person.
    pub person: Person,
    /// Label.
    pub label: String,
    /// Options.
    pub opts: DeviceOpts,
}

impl StoppedDevice {
    /// Reopens it.
    pub async fn start(self, env: &TestEnv) -> TestDevice {
        env.open_device(&self.person, &self.label, self.opts, self.dir, self.net)
            .await
    }

    /// Reopens it with other options.
    pub async fn start_with(self, env: &TestEnv, opts: DeviceOpts) -> TestDevice {
        env.open_device(&self.person, &self.label, opts, self.dir, self.net)
            .await
    }

    /// Copies the data directory into a new tempdir (C-20.3 E-29).
    pub fn snapshot(&self) -> Rc<tempfile::TempDir> {
        let to = match tempfile::tempdir() {
            Ok(d) => d,
            Err(e) => panic!("tempdir: {e}"),
        };
        copy_dir(self.dir.path(), to.path());
        Rc::new(to)
    }
}

/// Recursively copies `from` into the existing directory `to`.
pub fn copy_dir(from: &Path, to: &Path) {
    let entries = match std::fs::read_dir(from) {
        Ok(e) => e,
        Err(e) => panic!("read_dir {}: {e}", from.display()),
    };
    for e in entries.flatten() {
        let src: PathBuf = e.path();
        let dst = to.join(e.file_name());
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if let Err(err) = std::fs::create_dir_all(&dst) {
                panic!("mkdir {}: {err}", dst.display());
            }
            copy_dir(&src, &dst);
        } else if ft.is_file()
            && let Err(err) = std::fs::copy(&src, &dst)
        {
            panic!("copy {}: {err}", src.display());
        }
    }
}

/// Polls `f` (after a `flush` of every device in `devs`) until it returns `Some`, for at
/// most 20 s of real time.
pub async fn eventually<T, F, Fut>(devs: &[&TestDevice], what: &str, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        for d in devs {
            let _ = tokio::time::timeout(WAIT, d.sync.flush()).await;
        }
        if let Some(v) = f().await {
            return v;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for: {what}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Runs a test body on a current-thread runtime inside a `LocalSet` (C-20.1).
pub fn run_local<F: std::future::Future<Output = ()>>(f: F) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => panic!("tokio runtime: {e}"),
    };
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, f);
}

/// The answers to a master key ceremony (C-6.8): the asked groups of its text.
pub fn ceremony_answers(c: &fsync_client::MasterKeyCeremony) -> Vec<(u8, String)> {
    let groups: Vec<&str> = c.text.split('-').skip(1).collect();
    c.ask_groups
        .iter()
        .map(|g| (*g, groups[usize::from(*g) - 1].to_string()))
        .collect()
}

/// Completes the pending master key ceremony of `sync` (C-6.8).
pub async fn confirm_ceremony(sync: &Sync) {
    let Some(c) = sync.master_key_ceremony() else {
        panic!("no master key ceremony pending");
    };
    if let Err(e) = sync.confirm_master_key(&ceremony_answers(&c)).await {
        panic!("confirm_master_key: {e:?}");
    }
}

impl TestEnv {
    /// A new account: device, `sign_up`, ceremony confirmed (C-18.1).
    pub async fn account(&self, p: &Person, label: &str, opts: DeviceOpts) -> TestDevice {
        let d = self.device(p, label, opts).await;
        match d.sync.sign_up().await {
            Ok(fsync_client::SignUpOutcome::Created { .. }) => {}
            other => panic!("{label}: sign_up: {other:?}"),
        }
        confirm_ceremony(&d.sync).await;
        d
    }
}

impl TestEnv {
    /// A second device of `existing`'s account, approved by `existing` with `key`
    /// (C-18.2).
    pub async fn second_device(
        &self,
        existing: &TestDevice,
        label: &str,
        opts: DeviceOpts,
        key: fsync_client::KeyChoice,
    ) -> TestDevice {
        let n = self.device(&existing.person, label, opts).await;
        let p = match n.sync.request_enrollment(key).await {
            Ok(p) => p,
            Err(e) => panic!("{label}: request_enrollment: {e:?}"),
        };
        let (out, ok) = tokio::join!(n.sync.await_enrollment(), async {
            existing.sync.devices().approve(&p.enrollment_id, key).await
        });
        if let Err(e) = ok {
            panic!("{label}: approve: {e:?}");
        }
        match out {
            Ok(fsync_client::EnrollmentOutcome::Approved { .. }) => {}
            other => panic!("{label}: await_enrollment: {other:?}"),
        }
        n
    }
}
