//! Drive the real worker against a test server, one command at a time, as the
//! connection loop does. A command that never returns fails its deadline.
use super::*;
use fsync_client::{Confidentiality, PutSource};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, env::confirm_ceremony, run_local};
use fsync_server::{config::Config, testing::TestOptions};
use tempfile::TempDir;

const EMAIL: &str = "desk@example.org";
const DEADLINE: Duration = Duration::from_secs(20);

#[derive(Default, Clone)]
struct Output(Rc<RefCell<Vec<u8>>>);
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Desk {
    tmp: Rc<TempDir>,
    env: Rc<TestEnv>,
    worker: Worker,
    rx: mpsc::UnboundedReceiver<Notice>,
    output: Output,
    last: u64,
}

impl Desk {
    async fn open(env: Rc<TestEnv>, tmp: Rc<TempDir>) -> Self {
        let data = tmp.path().join("Data");
        fs::create_dir_all(&data).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let output = Output::default();
        let worker = Worker::new(data, tx, Box::new(output.clone())).unwrap();
        let mut desk = Self {
            tmp,
            env,
            worker,
            rx,
            output,
            last: 0,
        };
        desk.ok(json!({"action":"unlock","key":"07".repeat(32),"label":"Mac"}))
            .await;
        desk
    }

    async fn sign_in(&mut self) {
        if self.worker.site.is_none() {
            self.worker.site = Some(Site {
                drive: String::new(),
                api: self.env.server.url.clone(),
                local: true,
                provider: None,
                issuer: None,
                salt: String::new(),
            });
        }
        let login = Login {
            token: self.env.server.mint_id_token(EMAIL, client::CLIENT),
            identity: "alice".into(),
            name: "Alice".into(),
            unverified: false,
            lifetime: 600_000,
        };
        self.worker.authenticated(login).await.unwrap();
    }

    /// Pair with full access and choose a folder.
    async fn pair(env: Rc<TestEnv>, web: &TestDevice) -> Self {
        let mut desk = Self::open(env, Rc::new(tempfile::tempdir().unwrap())).await;
        desk.sign_in().await;
        assert_eq!(desk.worker.phase, "device");
        desk.ok(json!({"action":"pair"})).await;
        approve(web).await;
        desk.until("approval", |w| w.phase == "folder").await;
        desk.choose_folder(true).await;
        desk
    }

    async fn choose_folder(&mut self, all: bool) {
        let path = self.folder();
        self.ok(json!({"action":"configure","path":path,
            "selection":{"all":all,"exceptions":[]}}))
            .await;
        self.until("first scan", |w| w.listing.is_some() && !w.scanning)
            .await;
    }

    fn folder(&self) -> PathBuf {
        self.tmp.path().join("Drive")
    }

    /// Stop as the app does when it quits, keeping the data directory.
    async fn reopen(self) -> Self {
        self.reopen_after(|_| {}).await
    }

    async fn reopen_after(mut self, change: impl FnOnce(&std::path::Path)) -> Self {
        self.worker.shut_down().await;
        let (env, tmp) = (self.env.clone(), self.tmp.clone());
        drop(self);
        // Wait for aborted tasks to release the replica as they would
        // on process exit. One scheduling tick can be too short under load.
        let data = tmp.path().join("Data");
        let path = data
            .join("Replica")
            .join(fsync_client_native::store::LOCK_FILE);
        if path.try_exists().unwrap() {
            let lock = fs::File::options()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            tokio::time::timeout(DEADLINE, async {
                loop {
                    match lock.try_lock() {
                        Ok(()) => return,
                        Err(fs::TryLockError::WouldBlock) => {
                            tokio::time::sleep(Duration::from_millis(10)).await
                        }
                        Err(e) => panic!("cannot check replica lock: {e}"),
                    }
                }
            })
            .await
            .expect("the previous worker still holds its replica");
        }
        change(&data);
        Self::open(env, tmp).await
    }

    async fn call(&mut self, command: Value) -> std::result::Result<Value, String> {
        self.last += 1;
        let id = self.last;
        let command_name = command["action"].to_string();
        let command: Command = serde_json::from_value(command).unwrap();
        let reply = tokio::time::timeout(DEADLINE, self.worker.handle(id, command))
            .await
            .unwrap_or_else(|_| panic!("{command_name} blocks the worker"));
        self.output.0.borrow_mut().clear();
        if let Some(result) = reply.transpose() {
            self.worker.respond(id, result).unwrap();
        }
        self.reply(id).await
    }

    async fn ok(&mut self, command: Value) -> Value {
        let text = command.to_string();
        self.call(command)
            .await
            .unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    async fn reply(&mut self, id: u64) -> std::result::Result<Value, String> {
        let end = Instant::now() + DEADLINE;
        loop {
            for line in self.output.0.borrow().split(|b| *b == b'\n') {
                if let Ok(record) = serde_json::from_slice::<Value>(line)
                    && record["id"].as_u64() == Some(id)
                {
                    return match record.get("error") {
                        Some(e) => Err(e.as_str().unwrap().into()),
                        None => Ok(record["result"].clone()),
                    };
                }
            }
            assert!(Instant::now() < end, "no reply to request {id}");
            self.step().await;
        }
    }

    async fn step(&mut self) {
        match tokio::time::timeout(Duration::from_millis(20), self.rx.recv()).await {
            Ok(Some(notice)) => {
                if let Err(e) = self.worker.notice(notice).await {
                    self.worker.detail = Some(e.public());
                }
            }
            _ => {
                if let Err(e) = self.worker.maintenance().await {
                    self.worker.detail = Some(e.public());
                }
            }
        }
        self.worker.emit_status(false).unwrap();
    }

    async fn until(&mut self, what: &str, done: impl Fn(&Worker) -> bool) {
        let end = Instant::now() + DEADLINE;
        while !done(&self.worker) {
            assert!(
                Instant::now() < end,
                "no {what}: phase {} detail {:?} issues {:?}",
                self.worker.phase,
                self.worker.detail,
                self.worker.issues
            );
            self.step().await;
        }
    }

    async fn run_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.step().await;
        }
    }

    async fn pause(&mut self, on: bool) {
        self.ok(json!({"action":"pause","on":on})).await;
    }

    // Account traffic includes unrelated requests. Pause after the first
    // content response, before read-ahead can fetch the rest of the file.
    async fn pause_during_download(&mut self, gate: Rc<client::ChunkGate>) {
        self.until("first download response", |_| gate.received.get())
            .await;
        self.pause(true).await;
        gate.release.notify_one();
    }

    fn id(&self, path: &str) -> Option<NodeId> {
        self.worker
            .items
            .iter()
            .find(|i| i.path == path)
            .map(|i| i.id)
    }

    fn sync(&self) -> Sync {
        self.worker.session().unwrap().clone()
    }
}

async fn environment(plaintext: bool) -> (Rc<TestEnv>, TestDevice, Space) {
    let env = if plaintext {
        let mut cfg = Config::default();
        cfg.spaces.home = Confidentiality::Plaintext;
        cfg.spaces.allow_plaintext = true;
        cfg.spaces.plaintext_login = true;
        TestEnv::start(TestOptions {
            config: Some(cfg),
            ..Default::default()
        })
        .await
    } else {
        TestEnv::default_env().await
    };
    let person = env.person(EMAIL);
    let opts = DeviceOpts {
        namespace: client::NAMESPACE.into(),
        compact_pages: true,
        ..Default::default()
    };
    let (web, mode) = if plaintext {
        let web = env.device(&person, "Web", opts).await;
        web.sync.sign_in_plaintext().await.unwrap();
        confirm_ceremony(&web.sync).await;
        (web, Confidentiality::Plaintext)
    } else {
        (
            env.account(&person, "Web", opts).await,
            Confidentiality::E2ee,
        )
    };
    let home = web.sync.home(client::HOME, mode).await.unwrap();
    web.flush().await;
    (Rc::new(env), web, home)
}

async fn put(web: &TestDevice, home: &Space, path: &str, bytes: &[u8]) {
    home.put(path, PutSource::Bytes(bytes.to_vec()), Default::default())
        .await
        .unwrap();
    web.flush().await;
}

async fn approve(web: &TestDevice) {
    let devices = web.sync.devices();
    for _ in 0..100 {
        if let Some(request) = devices.pending().await.unwrap().first() {
            devices
                .approve(&request.enrollment_id, KeyChoice::Primary)
                .await
                .unwrap();
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no pending request");
}

/// A device that signed in to the readable home without full access.
async fn readable(env: Rc<TestEnv>) -> Desk {
    let mut desk = Desk::open(env, Rc::new(tempfile::tempdir().unwrap())).await;
    desk.sign_in().await;
    assert_eq!(desk.worker.phase, "storage");
    desk.ok(json!({"action":"openReadable"})).await;
    assert_eq!(desk.worker.phase, "folder");
    desk.choose_folder(true).await;
    assert!(desk.sync().plaintext_only());
    desk
}

#[test]
fn a_paused_unlock_request_can_be_cancelled_before_resuming() {
    run_local(async {
        let (env, web, _home) = environment(true).await;
        let mut desk = readable(env).await;
        let reply = desk.ok(json!({"action":"unlockSpaces"})).await;
        assert!(reply["code"].is_string());
        desk.run_for(Duration::from_millis(300)).await;
        desk.pause(true).await;
        desk.run_for(Duration::from_millis(300)).await;
        desk.ok(json!({"action":"cancelUnlock"})).await;
        assert!(desk.sync().pending_upgrade().is_none());
        assert!(desk.worker.pairing.is_none());
        assert_eq!(web.sync.devices().pending().await.unwrap().len(), 1);
        desk.pause(false).await;
        desk.until("resumed scan", |w| {
            w.last_good.is_some() && !w.refreshing && !w.scanning
        })
        .await;
        // The other devices stop asking about it as well.
        for _ in 0..100 {
            if web.sync.devices().pending().await.unwrap().is_empty() {
                // A new request works after the cancelled one.
                desk.ok(json!({"action":"unlockSpaces"})).await;
                approve(&web).await;
                desk.until("upgrade", |w| w.profile().unwrap().has_primary)
                    .await;
                assert_eq!(desk.worker.phase, "ready");
                return;
            }
            desk.run_for(Duration::from_millis(50)).await;
        }
        panic!("the request was not declined");
    });
}

#[test]
fn unlock_again_after_an_approval_races_offline_cancellation() {
    run_local(async {
        let (env, web, _home) = environment(true).await;
        let mut desk = readable(env).await;
        desk.ok(json!({"action":"unlockSpaces"})).await;
        desk.pause(true).await;
        desk.ok(json!({"action":"cancelUnlock"})).await;
        assert!(desk.sync().pending_upgrade().is_none());
        // The other device can approve before the decline reaches it.
        approve(&web).await;
        desk.pause(false).await;
        desk.until("resumed scan", |w| {
            w.last_good.is_some() && !w.refreshing && !w.scanning
        })
        .await;
        assert!(desk.sync().plaintext_only());
        assert!(!desk.worker.profile().unwrap().has_primary);

        let reply = desk.ok(json!({"action":"unlockSpaces"})).await;
        assert_eq!(reply["unlocked"], true);
        assert!(reply.get("code").is_none());
        assert!(desk.worker.pairing.is_none());
        assert!(desk.worker.profile().unwrap().has_primary);
        assert!(desk.sync().holds_primary_key().await.unwrap());
        assert!(web.sync.devices().pending().await.unwrap().is_empty());
    });
}

#[test]
fn an_approval_during_a_pause_completes_after_resuming() {
    run_local(async {
        let (env, web, _home) = environment(true).await;
        let mut desk = readable(env).await;
        desk.ok(json!({"action":"unlockSpaces"})).await;
        desk.pause(true).await;
        approve(&web).await;
        desk.run_for(Duration::from_secs(3)).await;
        assert!(desk.worker.pairing.is_some());
        assert!(desk.sync().plaintext_only());
        desk.pause(false).await;
        desk.until("upgrade", |w| w.profile().unwrap().has_primary)
            .await;
        assert!(!desk.sync().plaintext_only());
    });
}

#[test]
fn commands_that_need_the_server_return_while_paused() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        for n in 0..3 {
            put(
                &web,
                &home,
                "/report.txt",
                format!("version {n}").as_bytes(),
            )
            .await;
        }
        for n in 0..12 {
            home.mkdir(&format!("/Folder {n}")).await.unwrap();
        }
        for n in 0..6 {
            let node = home.node(&format!("/Folder {n}")).await.unwrap().unwrap();
            node.delete().await.unwrap();
        }
        web.flush().await;
        // A new device starts from here and loads pages on demand.
        home.checkpoint_now().await.unwrap();
        web.flush().await;
        let mut desk = Desk::pair(env, &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        let id = desk.id("report.txt").unwrap();
        desk.pause(true).await;
        // Restart without the evictable pages, as after a cache cleanup.
        let mut desk = desk
            .reopen_after(|data| fs::remove_dir_all(data.join("Replica/blobs/c")).unwrap())
            .await;
        put(&web, &home, "/later.txt", b"later").await;
        desk.run_for(Duration::from_millis(500)).await;
        let trash = desk.call(json!({"action":"trash"})).await;
        assert!(trash.unwrap_err().starts_with("Resume sync"));
        for command in [
            json!({"action":"history","node":id}),
            json!({"action":"star","node":id,"on":true}),
            json!({"action":"createFolder","parent":fsync_tree::ROOT,"name":"New"}),
            json!({"action":"restore","node":id,"name":null}),
        ] {
            let start = Instant::now();
            if let Err(e) = desk.call(command.clone()).await {
                assert!(!e.contains("offline"), "{command}: {e}");
            }
            assert!(start.elapsed() < Duration::from_secs(5), "{command}");
        }
        let detail = desk.worker.detail.clone();
        assert!(detail.is_none_or(|d| d == "Resume sync to refresh the file list."),);
        desk.pause(false).await;
        desk.until("later file", |w| {
            w.items.iter().any(|i| i.path == "later.txt" && i.local)
        })
        .await;
        assert_eq!(fs::read(desk.folder().join("later.txt")).unwrap(), b"later");
        let trash = desk.ok(json!({"action":"trash"})).await;
        assert_eq!(trash["items"].as_array().unwrap().len(), 6);
    });
}

/// Unlike a download from a warm cache, a transfer waiting on the
/// network cannot finish before the cancel command reaches the worker.
#[test]
fn cancelling_an_active_download_ends_the_request_without_a_file() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/download.bin", &noise(91, 3 << 20)).await;
        let mut desk = Desk::online_only(env, &web).await;
        let destination = desk.tmp.path().join("cancelled.bin");
        let command = serde_json::from_value(json!({
            "action": "download", "node": desk.id("download.bin").unwrap(),
            "destination": destination
        }))
        .unwrap();
        desk.worker.network.pause(true);
        assert!(desk.worker.handle(900, command).await.unwrap().is_none());
        desk.until("active transfer", |w| {
            w.transfer
                .as_ref()
                .is_some_and(|t| t.transfer.progress().phase == fsync_client::TransferPhase::Active)
        })
        .await;

        let cancel = json!({"action":"cancelTransfer"});
        assert_eq!(desk.ok(cancel.clone()).await["cancellationRequested"], true);
        assert_eq!(desk.reply(900).await.unwrap()["cancelled"], true);
        assert!(!destination.exists());
        assert_eq!(desk.ok(cancel).await["cancellationRequested"], false);
        desk.worker.network.pause(false);
        desk.worker.shut_down().await;
    });
}

#[test]
fn a_download_continues_after_a_pause() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        let bytes: Vec<u8> = (0..32 << 20).map(|n: u32| (n * 31 / 7) as u8).collect();
        put(&web, &home, "/video.bin", &bytes).await;
        let mut desk = Desk::open(env, Rc::new(tempfile::tempdir().unwrap())).await;
        desk.sign_in().await;
        desk.ok(json!({"action":"pair"})).await;
        approve(&web).await;
        desk.until("approval", |w| w.phase == "folder").await;
        desk.choose_folder(false).await;
        desk.until("listing", |w| w.last_good.is_some()).await;
        let destination = desk.tmp.path().join("copy.bin");
        let command = json!({"action":"download","node":desk.id("video.bin").unwrap(),
            "destination":destination,"version":null});
        let command = serde_json::from_value(command).unwrap();
        let gate = desk.worker.network.hold_next_download();
        assert!(desk.worker.handle(900, command).await.unwrap().is_none());
        desk.pause_during_download(gate).await;
        desk.run_for(Duration::from_secs(1)).await;
        assert!(desk.worker.transfer.is_some(), "still downloading");
        assert!(!destination.exists());
        // Other commands don't wait for it.
        desk.ok(json!({"action":"library"})).await;
        desk.pause(false).await;
        desk.until("download", |w| w.transfer.is_none()).await;
        assert!(fs::read(&destination).unwrap() == bytes);
    });
}

#[test]
fn incomplete_history_needs_attention_until_repaired() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        let mut desk = Desk::pair(env, &web).await;
        let mut status = desk.worker.conn.as_ref().unwrap().status();
        status.history_incomplete.insert(home.id());
        desk.worker.scheduled = None;
        desk.worker.last_good = Some(now_ms());
        desk.worker.waiting = false;
        status.online = false;
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        assert_eq!(desk.worker.prev["state"], "offline");
        assert_eq!(desk.worker.prev["historyIncomplete"], json!([home.id()]));
        assert!(desk.worker.prev["detail"].is_null());
        status.online = true;
        desk.worker.creds.requested.set(true);
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        assert_eq!(desk.worker.prev["state"], "login");
        assert!(desk.worker.prev["detail"].is_null());
        desk.worker.creds.requested.set(false);
        desk.worker.removed = true;
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        assert_eq!(desk.worker.prev["state"], "removed");
        assert!(desk.worker.prev["detail"].is_null());
        desk.worker.removed = false;
        status.faulted.push(home.id());
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        assert_eq!(desk.worker.prev["state"], "blocked");
        assert!(desk.worker.prev["detail"].is_null());
        status.update_required.insert(home.id());
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        assert_eq!(desk.worker.prev["state"], "update");
        assert!(desk.worker.prev["detail"].is_null());
        assert_eq!(desk.worker.prev["historyIncomplete"], json!([home.id()]));
        status.update_required.clear();
        status.faulted.clear();
        status.pending_batches = 1;
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        assert_eq!(desk.worker.prev["state"], "syncing");
        status.pending_batches = 0;
        desk.worker.review = Some(Review {
            token: "test".into(),
            paths: vec!["first.txt".into()],
            count: 1,
            location: None,
        });
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        assert_eq!(desk.worker.prev["state"], "review");
        desk.worker.review = None;
        desk.worker.emit_snapshot(true, status.clone()).unwrap();
        let message = &desk.worker.prev;
        assert_eq!(message["state"], "attention");
        assert_eq!(message["historyIncomplete"], json!([home.id()]));
        assert!(
            message["detail"]
                .as_str()
                .unwrap()
                .contains("save unsent changes")
        );
        desk.pause(true).await;
        desk.worker.emit_snapshot(true, status).unwrap();
        assert_eq!(desk.worker.prev["state"], "paused");
        assert!(desk.worker.prev["detail"].is_null());
        desk.pause(false).await;
        desk.worker.emit_status(false).unwrap();
        assert_eq!(desk.worker.prev["historyIncomplete"], json!([]));
        assert!(desk.worker.prev["detail"].is_null());
    });
}

#[test]
fn pending_reset_still_allows_sync_and_cancellation() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        let mut desk = Desk::pair(env, &web).await;
        let reset = web.sync.recovery().start_reset().await.unwrap();
        desk.sign_in().await;
        assert_eq!(desk.worker.phase, "ready");
        desk.worker.emit_status(true).unwrap();
        assert_eq!(desk.worker.prev["resetAt"], reset.effective_at.0 * 1000);
        // A normal restart reopens the saved profile without signing in.
        // Any remembered date and previous notices are gone.
        let mut desk = desk.reopen().await;
        assert_eq!(desk.worker.phase, "ready");
        desk.until("reset after restart", |w| w.prev["resetAt"].is_number())
            .await;
        assert_eq!(desk.worker.prev["resetAt"], reset.effective_at.0 * 1000);
        assert!(desk.worker.prev["account"].is_string());
        put(&web, &home, "/during.txt", b"still syncing").await;
        desk.until("edit during reset", |w| {
            w.items.iter().any(|i| i.path == "during.txt" && i.local)
        })
        .await;
        desk.pause(true).await;
        assert!(desk.call(json!({"action":"cancelReset"})).await.is_err());
        desk.pause(false).await;
        desk.ok(json!({"action":"cancelReset"})).await;
        desk.worker.emit_status(true).unwrap();
        assert!(desk.worker.prev["resetAt"].is_null());
        assert!(web.sync.me().await.unwrap().reset.is_none());
        assert_eq!(desk.reopen().await.worker.phase, "ready");
    });
}

#[test]
fn an_approval_saved_before_the_app_quit_is_not_restricted() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        let mut desk = Desk::open(env, Rc::new(tempfile::tempdir().unwrap())).await;
        desk.sign_in().await;
        let sync = desk.sync();
        sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        approve(&web).await;
        sync.await_enrollment().await.unwrap();
        drop(sync);
        // The profile was never told.
        assert!(!desk.worker.profile().unwrap().has_primary);
        let mut desk = desk.reopen().await;
        desk.sign_in().await;
        assert_eq!(desk.worker.phase, "folder");
        assert!(desk.worker.profile().unwrap().has_primary);
        // The next start opens without signing in.
        let desk = desk.reopen().await;
        assert_eq!(desk.worker.phase, "folder");
    });
}

#[test]
fn an_upgrade_saved_before_the_app_quit_is_not_restricted() {
    run_local(async {
        let (env, web, _home) = environment(true).await;
        let desk = readable(env).await;
        let sync = desk.sync();
        sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        approve(&web).await;
        sync.await_enrollment().await.unwrap();
        drop(sync);
        assert!(!desk.worker.profile().unwrap().has_primary);
        let desk = desk.reopen().await;
        assert_eq!(desk.worker.phase, "ready");
        assert!(desk.worker.profile().unwrap().has_primary);
        assert!(!desk.sync().plaintext_only());
    });
}

#[test]
fn a_lost_connection_after_the_approval_completes_the_pairing() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        let mut desk = Desk::open(env, Rc::new(tempfile::tempdir().unwrap())).await;
        desk.sign_in().await;
        // Nothing is approved yet. The person can try again.
        desk.worker.phase = "pairing";
        desk.worker.pairing = Some(tokio::task::spawn_local(async {}));
        let failed = Notice::Paired(0, Err(Error::Sync(fsync_client::Error::Offline)));
        assert!(desk.worker.notice(failed).await.is_err());
        assert_eq!(desk.worker.phase, "device");

        let sync = desk.sync();
        sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        approve(&web).await;
        sync.await_enrollment().await.unwrap();
        desk.worker.phase = "pairing";
        desk.worker.pairing = Some(tokio::task::spawn_local(async {}));
        let failed = Notice::Paired(0, Err(Error::Sync(fsync_client::Error::Offline)));
        desk.worker.notice(failed).await.unwrap();
        assert_eq!(desk.worker.phase, "folder");
        assert!(desk.worker.profile().unwrap().has_primary);
    });
}

#[test]
fn a_finder_save_finished_during_sign_out_is_reported_and_kept_once() {
    run_local(async {
        use fsync_client::document::Edit;
        let (env, web, home) = environment(false).await;
        let doc = home.doc("/Journal").await.unwrap();
        doc.edit(&[Edit::Splice {
            at: 0,
            delete: 0,
            insert: "Monday.".into(),
        }])
        .await
        .unwrap();
        web.flush().await;
        let mut desk = Desk::pair(env, &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        let node = desk.id("Journal.txt").unwrap();
        let finder = |ticket: &str, query: Value, file: &std::path::Path| json!({"action":"finder","ticket":ticket,"query":query,"file":file});
        let opened = desk.tmp.path().join("opened");
        let fetch = json!({"op":"fetch","node":node,"version":null});
        let got = desk.ok(finder("a", fetch, &opened)).await;
        let version = got["finder"]["item"]["version"].clone();
        assert!(version.is_string(), "{got}");
        let edited = desk.tmp.path().join("edited");
        fs::write(&edited, "Monday. Tuesday.").unwrap();
        let write = json!({"op":"write","node":node,"version":version,"metadata":null});

        let command = serde_json::from_value(finder("b", write.clone(), &edited)).unwrap();
        assert!(desk.worker.handle(901, command).await.unwrap().is_none());
        // The session ends while the save is running.
        desk.worker.creds.requested.set(true);
        desk.worker.maintenance().await.unwrap();
        assert_eq!(desk.worker.phase, "login");
        let reply = desk.reply(901).await.unwrap();
        assert_eq!(reply["finder"]["item"]["id"], json!(node), "{reply}");
        // Requests that changed nothing still ask for the account.
        desk.sign_in().await;
        desk.until("sign in", |w| w.phase == "ready").await;
        let reply = desk.ok(finder("c", write, &edited)).await;
        assert!(reply["finder"]["fault"].is_null(), "{reply}");
        for _ in 0..100 {
            desk.run_for(Duration::from_millis(50)).await;
            web.flush().await;
            if doc.read().await.unwrap().text() != "Monday." {
                break;
            }
        }
        desk.run_for(Duration::from_millis(500)).await;
        web.flush().await;
        assert_eq!(doc.read().await.unwrap().text(), "Monday. Tuesday.");
    });
}

/// Leave this many bytes free in the account.
async fn leave_free(env: &TestEnv, web: &TestDevice, bytes: u64) {
    let used = web.sync.usage().await.unwrap().account.used;
    env.server
        .set_account_quota(web.account().0, used + bytes)
        .await;
}

impl Desk {
    /// The blocked change, once the server refused it.
    async fn blocked(&mut self) -> Value {
        let blocked = |w: &Worker| {
            let rows = w.pending.as_array()?;
            rows.iter().find(|r| r["cancellable"] == true).cloned()
        };
        self.until("blocked upload", |w| blocked(w).is_some()).await;
        blocked(&self.worker).unwrap()
    }

    async fn drained(&mut self) {
        self.until("empty queue", |w| {
            w.session().unwrap().status().pending_batches == 0 && !w.scanning && !w.waiting
        })
        .await;
    }

    /// The content of every file kept outside the visible folder.
    fn recovered(&self) -> Vec<Vec<u8>> {
        let mut out = vec![];
        for entry in fs::read_dir(self.folder()).unwrap() {
            let removed = entry.unwrap().path().join("Recovered");
            for file in fs::read_dir(removed).into_iter().flatten() {
                out.push(fs::read(file.unwrap().path()).unwrap());
            }
        }
        sorted(out)
    }

    fn recovered_names(&self) -> Vec<String> {
        let folder = self.folder().join(crate::disk::PRIVATE).join("Recovered");
        fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

#[test]
fn deleting_a_file_that_does_not_fit_frees_the_queue() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/one.txt", b"one").await;
        let mut desk = Desk::pair(env.clone(), &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        leave_free(&env, &web, 1 << 20).await;
        let video = desk.folder().join("video.bin");
        fs::write(&video, vec![7; 4 << 20]).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        desk.blocked().await;
        fs::write(desk.folder().join("note.txt"), b"small").unwrap();
        desk.ok(json!({"action":"changed"})).await;
        desk.until("queued note", |w| {
            w.items.iter().any(|i| i.path == "note.txt")
        })
        .await;
        assert!(desk.sync().status().pending_batches >= 2);
        fs::remove_file(&video).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        desk.drained().await;
        web.flush().await;
        let note = home.node("/note.txt").await.unwrap().expect("note");
        assert_eq!(note.read_all().await.unwrap(), b"small");
        assert!(home.node("/video.bin").await.unwrap().is_none());
        assert_eq!(fs::read(desk.folder().join("note.txt")).unwrap(), b"small");
        assert_eq!(fs::read(desk.folder().join("one.txt")).unwrap(), b"one");
        assert!(desk.id("video.bin").is_none());
    });
}

#[test]
fn files_queued_behind_a_deleted_one_still_upload() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/one.txt", b"one").await;
        let mut desk = Desk::pair(env.clone(), &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        leave_free(&env, &web, 0).await;
        fs::write(desk.folder().join("a.txt"), b"first").unwrap();
        fs::write(desk.folder().join("b.txt"), b"second").unwrap();
        desk.ok(json!({"action":"changed"})).await;
        desk.blocked().await;
        desk.until("listing", |w| {
            let known = |path| w.items.iter().any(|i| i.path == path);
            known("a.txt") && known("b.txt")
        })
        .await;
        fs::remove_file(desk.folder().join("a.txt")).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        desk.until("cancelled upload", |w| {
            !w.items.iter().any(|i| i.path == "a.txt") && !w.scanning
        })
        .await;
        assert_eq!(fs::read(desk.folder().join("b.txt")).unwrap(), b"second");
        env.server.set_account_quota(web.account().0, 1 << 30).await;
        desk.ok(json!({"action":"retry"})).await;
        desk.drained().await;
        web.flush().await;
        let kept = home.node("/b.txt").await.unwrap().expect("b.txt");
        assert_eq!(kept.read_all().await.unwrap(), b"second");
        assert!(home.node("/a.txt").await.unwrap().is_none());
        assert_eq!(fs::read(desk.folder().join("b.txt")).unwrap(), b"second");
        assert!(desk.recovered().is_empty());
    });
}

#[test]
fn finder_reports_a_catalog_open_failure_and_can_try_again() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/example.txt", b"available").await;
        let mut desk = Desk::online_only(env, &web).await;
        let node = desk.id("example.txt").unwrap();
        let path = desk.worker.data.join("Finder.sqlite3");
        fs::create_dir(&path).unwrap();
        let result = desk
            .ok(json!({
                "action": "finder", "ticket": "open",
                "query": {"op": "item", "node": node}
            }))
            .await;
        assert_eq!(result["finder"]["fault"], "unavailable");
        assert!(desk.worker.finder.is_none());
        fs::remove_dir(&path).unwrap();
        let response = desk.finder(json!({"op":"item","node":node}), None).await;
        assert_eq!(response["name"], "example.txt");
    });
}

#[test]
fn cancelling_a_blocked_upload_keeps_the_local_content() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/report.txt", b"in Drive").await;
        let mut desk = Desk::pair(env.clone(), &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        leave_free(&env, &web, 1 << 20).await;
        let report = desk.folder().join("report.txt");
        let edit = vec![b'e'; 4 << 20];
        fs::write(&report, &edit).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        let row = desk.blocked().await;
        assert_eq!(row["blocked"], "quota_exceeded");
        let cancel = json!({"action":"cancelUpload","intent":row["id"]});
        desk.ok(cancel.clone()).await;
        assert!(desk.call(cancel).await.is_err());
        desk.drained().await;
        desk.until("previous version", |_| {
            fs::read(&report).is_ok_and(|b| b == b"in Drive")
        })
        .await;
        assert!(desk.recovered() == [edit]);

        // A new file goes to Recovered as well, and later uploads continue.
        let video = desk.folder().join("video.bin");
        fs::write(&video, vec![7; 4 << 20]).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        let row = desk.blocked().await;
        desk.ok(json!({"action":"cancelUpload","intent":row["id"]}))
            .await;
        fs::write(desk.folder().join("note.txt"), b"small").unwrap();
        desk.ok(json!({"action":"changed"})).await;
        desk.until("recovered file", |_| !video.exists()).await;
        assert!(desk.recovered().contains(&vec![7; 4 << 20]));
        for _ in 0..100 {
            desk.run_for(Duration::from_millis(100)).await;
            web.flush().await;
            if home.node("/note.txt").await.unwrap().is_some() {
                return;
            }
        }
        panic!("the next upload did not continue");
    });
}

fn noise(seed: u8, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    blake3::Hasher::new()
        .update(&[seed])
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

fn sorted(mut files: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    files.sort();
    files
}

impl Desk {
    /// Nothing is kept offline, as after setup on a phone.
    async fn online_only(env: Rc<TestEnv>, web: &TestDevice) -> Self {
        let mut desk = Self::open(env, Rc::new(tempfile::tempdir().unwrap())).await;
        desk.sign_in().await;
        desk.ok(json!({"action":"pair"})).await;
        approve(web).await;
        desk.until("approval", |w| w.phase == "folder").await;
        desk.choose_folder(false).await;
        desk.until("listing", |w| w.last_good.is_some()).await;
        desk
    }

    async fn finder(&mut self, query: Value, content: Option<&[u8]>) -> Value {
        self.last += 1;
        let file = self.tmp.path().join(format!("request-{}", self.last));
        if let Some(bytes) = content {
            fs::write(&file, bytes).unwrap();
        }
        let ticket = self.last.to_string();
        let file = content.map(|_| file);
        let reply = self
            .ok(json!({"action":"finder","ticket":ticket,"query":query,"file":file}))
            .await;
        assert!(reply["finder"]["fault"].is_null(), "{reply}");
        reply["finder"]["item"].clone()
    }

    async fn create(&mut self, parent: NodeId, name: &str, bytes: &[u8]) -> Value {
        let query = json!({"op":"create","parent":parent,"name":name,"folder":false});
        self.finder(query, Some(bytes)).await
    }

    async fn overwrite(&mut self, item: &Value, bytes: &[u8]) -> Value {
        let query = json!({"op":"write","node":item["id"],"version":item["version"],
            "metadata":null});
        self.finder(query, Some(bytes)).await
    }

    async fn item(&mut self, path: &str) -> Value {
        let node = self.id(path).unwrap();
        self.finder(json!({"op":"item","node":node}), None).await
    }

    async fn cancel(&mut self, row: &Value) -> std::result::Result<Value, String> {
        self.call(json!({"action":"cancelUpload","intent":row["id"]}))
            .await
    }

    async fn queued(&self) -> Vec<u64> {
        let writes = self.sync().pending_writes().await.unwrap();
        writes.iter().map(|(_, w)| w.intent).collect()
    }

    fn history(&self, path: &str) -> Vec<String> {
        let rows = self.worker.db.activity().unwrap();
        let rows = rows.into_iter().filter(|a| a.path == path);
        rows.map(|a| a.kind).collect()
    }
}

#[test]
fn cancelling_an_online_only_save_recovers_every_version() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/report.bin", b"in Drive").await;
        let mut desk = Desk::online_only(env.clone(), &web).await;
        leave_free(&env, &web, 1 << 20).await;
        // A new file, replaced once more while the account is full.
        let (first, second) = (noise(1, 3 << 20), noise(2, 2 << 20));
        let item = desk.create(fsync_tree::ROOT, "new.bin", &first).await;
        let row = desk.blocked().await;
        desk.overwrite(&item, &second).await;
        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == sorted(vec![first.clone(), second.clone()]));
        assert!(desk.queued().await.is_empty());
        // An online-only file goes back to the version in Drive.
        let edit = noise(3, 3 << 20);
        let item = desk.item("report.bin").await;
        desk.overwrite(&item, &edit).await;
        let row = desk.blocked().await;
        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == sorted(vec![first, second, edit]));
        let names = desk.recovered_names();
        assert_eq!(names.iter().filter(|n| n.ends_with(" new.bin")).count(), 2);
        assert_eq!(
            names.iter().filter(|n| n.ends_with(" report.bin")).count(),
            1
        );
        // The next upload empties the queue. It says nothing about the others.
        desk.create(fsync_tree::ROOT, "note.txt", b"small").await;
        desk.until("confirmed upload", |w| {
            let rows = w.db.activity().unwrap();
            rows.iter()
                .any(|a| a.path == "note.txt" && a.kind == "uploaded")
        })
        .await;
        for path in ["new.bin", "report.bin"] {
            let kinds = desk.history(path);
            assert!(kinds.iter().any(|k| k == "cancelled"), "{kinds:?}");
            assert!(kinds.iter().any(|k| k == "removed"), "{kinds:?}");
            let wrong = ["upload", "uploaded", "updated", "noLongerVisible"];
            assert!(!kinds.iter().any(|k| wrong.contains(&&**k)), "{kinds:?}");
        }
        web.flush().await;
        assert!(home.node("/new.bin").await.unwrap().is_none());
        let report = home.node("/report.bin").await.unwrap().unwrap();
        assert_eq!(report.read_all().await.unwrap(), b"in Drive");
    });
}

#[test]
fn cancelling_in_another_space_recovers_the_file() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/one.txt", b"one").await;
        let team = web.sync.space("Team").await.unwrap();
        put(&web, &team, "/plan.bin", b"agreed").await;
        let mut desk = Desk::online_only(env.clone(), &web).await;
        desk.until("team space", |w| {
            w.items.iter().any(|i| i.path == "Team/plan.bin")
        })
        .await;
        let folder = desk.id("Team").unwrap();
        leave_free(&env, &web, 1 << 20).await;
        let (new, edit) = (noise(4, 3 << 20), noise(5, 3 << 20));
        desk.create(folder, "draft.bin", &new).await;
        let row = desk.blocked().await;
        desk.cancel(&row).await.unwrap();
        let item = desk.item("Team/plan.bin").await;
        desk.overwrite(&item, &edit).await;
        let row = desk.blocked().await;
        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == sorted(vec![new, edit]));
        desk.create(folder, "note.txt", b"small").await;
        desk.until("confirmed upload", |w| {
            let rows = w.db.activity().unwrap();
            rows.iter()
                .any(|a| a.path == "Team/note.txt" && a.kind == "uploaded")
        })
        .await;
        for path in ["Team/draft.bin", "Team/plan.bin"] {
            assert_eq!(desk.history(path), ["cancelled"]);
        }
    });
}

#[test]
fn cancelling_a_document_edit_recovers_readable_text() {
    run_local(async {
        use fsync_client::document::Edit;
        let (env, web, home) = environment(false).await;
        let doc = home.doc("/Journal").await.unwrap();
        let start = [Edit::Splice {
            at: 0,
            delete: 0,
            insert: "Monday.".into(),
        }];
        doc.edit(&start).await.unwrap();
        web.flush().await;
        let mut desk = Desk::online_only(env.clone(), &web).await;
        let node = desk.id("Journal.txt").unwrap();
        let version = desk.item("Journal.txt").await["version"].clone();
        let opened = desk
            .ok(json!({"action":"openText","node":node,"version":version}))
            .await;
        leave_free(&env, &web, 0).await;
        let text = format!("Monday. {}", hex::encode(noise(6, 40_000)));
        desk.ok(json!({"action":"saveText","node":node,"token":opened["token"],"text":text}))
            .await;
        let row = desk.blocked().await;
        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == [text.into_bytes()]);
        assert!(desk.recovered_names()[0].ends_with(" Journal.txt"));
        assert_eq!(desk.history("Journal.txt"), ["removed", "cancelled"]);
        assert!(desk.queued().await.is_empty());
        web.flush().await;
        assert_eq!(doc.read().await.unwrap().text(), "Monday.");
    });
}

#[test]
fn cancelling_an_offline_document_edit_keeps_one_copy() {
    run_local(async {
        use fsync_client::document::Edit;
        let (env, web, home) = environment(false).await;
        let doc = home.doc("/Journal").await.unwrap();
        let start = [Edit::Splice {
            at: 0,
            delete: 0,
            insert: "Monday.".into(),
        }];
        doc.edit(&start).await.unwrap();
        web.flush().await;
        let mut desk = Desk::pair(env.clone(), &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        let file = desk.folder().join("Journal.txt");
        assert_eq!(fs::read(&file).unwrap(), b"Monday.");
        leave_free(&env, &web, 0).await;
        let text = format!("Monday. {}", hex::encode(noise(13, 40_000)));
        fs::write(&file, &text).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        let row = desk.blocked().await;
        desk.until("a quiet mirror", |w| !w.scanning && !w.waiting)
            .await;
        desk.cancel(&row).await.unwrap();
        desk.until("previous text", |_| {
            fs::read(&file).is_ok_and(|b| b == b"Monday.")
        })
        .await;
        assert!(desk.recovered() == [text.into_bytes()]);
        assert!(desk.queued().await.is_empty());
        web.flush().await;
        assert_eq!(doc.read().await.unwrap().text(), "Monday.");
    });
}

#[test]
fn a_failed_copy_keeps_the_upload() {
    run_local(async {
        use std::os::unix::fs::PermissionsExt;
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/one.txt", b"one").await;
        let mut desk = Desk::online_only(env.clone(), &web).await;
        leave_free(&env, &web, 1 << 20).await;
        let (first, second) = (noise(7, 3 << 20), noise(8, 2 << 20));
        let item = desk.create(fsync_tree::ROOT, "new.bin", &first).await;
        let row = desk.blocked().await;
        desk.overwrite(&item, &second).await;
        let queue = desk.queued().await;
        assert_eq!(queue.len(), 2);

        let private = desk.folder().join(crate::disk::PRIVATE);
        let recovered = private.join("Recovered");
        let mode = |path: &std::path::Path, bits| {
            fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
        };
        // The content can't be written, then can't be put in its place.
        for path in [&private, &recovered] {
            mode(path, 0o500);
            let error = desk.cancel(&row).await.unwrap_err();
            mode(path, 0o700);
            assert!(!error.is_empty());
            assert_eq!(desk.queued().await, queue);
            assert!(desk.recovered().is_empty());
        }
        // The disk with the offline folder is missing.
        let away = desk.tmp.path().join("Away");
        fs::rename(desk.folder(), &away).unwrap();
        let error = desk.cancel(&row).await.unwrap_err();
        assert!(error.contains("folder"), "{error}");
        fs::rename(&away, desk.folder()).unwrap();
        assert_eq!(desk.queued().await, queue);
        // No partial copy is left, and nothing claims to be cancelled.
        let left = fs::read_dir(&private).unwrap().map(|e| e.unwrap());
        let names: Vec<_> = left.map(|e| e.file_name()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(desk.history("new.bin").iter().all(|k| k == "upload"));

        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == sorted(vec![first, second]));
        assert!(desk.queued().await.is_empty());
    });
}

#[test]
fn content_kept_only_for_recovery_can_be_taken_out() {
    run_local(async {
        use fsync_client::{Delivery, Role, ShareOptions};
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/Folder/plan.txt", b"agreed").await;
        let mut desk = Desk::online_only(env.clone(), &web).await;
        let folder = desk.id("Folder").unwrap();
        leave_free(&env, &web, 1 << 20).await;
        let draft = noise(9, 3 << 20);
        desk.create(folder, "draft.bin", &draft).await;
        desk.blocked().await;
        // The folder becomes a shared space before the file is sent.
        let invite = ShareOptions {
            to_email: "guest@example.org".into(),
            role: Role::Writer,
            with_history: true,
            delivery: Delivery::SelfDelivered,
            expires_in_ms: None,
        };
        home.share("/Folder", invite).await.unwrap();
        web.flush().await;
        env.server.set_account_quota(web.account().0, 1 << 30).await;
        desk.ok(json!({"action":"retry"})).await;
        let stuck = |w: &Worker| {
            let rows = w.pending.as_array()?;
            rows.iter().find(|r| r["recovery"] == true).cloned()
        };
        desk.until("a change kept for recovery", |w| stuck(w).is_some())
            .await;
        let row = stuck(&desk.worker).unwrap();
        assert_eq!(row["cancellable"], true);
        desk.until("a quiet mirror", |w| !w.scanning && !w.refreshing)
            .await;
        // Signing out would delete the only copy.
        let error = desk.call(json!({"action":"disconnect"})).await.unwrap_err();
        assert!(error.contains("Activity"), "{error}");
        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == [draft]);
        assert!(desk.queued().await.is_empty());
        desk.until("a quiet mirror", |w| {
            !w.scanning && !w.refreshing && w.finder_jobs.is_empty()
        })
        .await;
        desk.ok(json!({"action":"disconnect"})).await;
    });
}

#[test]
fn a_paused_download_does_not_prevent_disconnecting() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        put(&web, &home, "/video.bin", &noise(10, 32 << 20)).await;
        let mut desk = Desk::online_only(env, &web).await;
        let gate = desk.worker.network.hold_next_download();
        desk.ok(json!({"action":"select","selection":{"all":true,"exceptions":[]}}))
            .await;
        desk.pause_during_download(gate).await;
        desk.run_for(Duration::from_millis(500)).await;
        assert!(desk.worker.scanning, "the download still waits");
        // These need the finished download, and say how to get there.
        let locate = json!({"action":"locate","path":desk.folder()});
        let error = desk.call(locate).await.unwrap_err();
        assert!(error.starts_with("Resume sync"), "{error}");
        desk.ok(json!({"action":"disconnect"})).await;
        assert_eq!(desk.worker.phase, "disconnected");
        desk.worker.shut_down().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!desk.folder().join("video.bin").exists());
        let private = fs::read_dir(desk.folder().join(crate::disk::PRIVATE)).unwrap();
        assert_eq!(private.count(), 2, "a partial download is left");
    });
}

#[test]
fn an_upload_can_be_cancelled_while_a_download_is_paused() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        let video = noise(11, 32 << 20);
        put(&web, &home, "/video.bin", &video).await;
        let mut desk = Desk::online_only(env.clone(), &web).await;
        leave_free(&env, &web, 1 << 20).await;
        let draft = noise(12, 3 << 20);
        desk.create(fsync_tree::ROOT, "draft.bin", &draft).await;
        let row = desk.blocked().await;
        // The selection can't change with something in the queue.
        let mut profile = desk.worker.profile().unwrap();
        profile.selection.include(desk.id("video.bin").unwrap());
        desk.worker.db.configure(&profile).unwrap();
        let gate = desk.worker.network.hold_next_download();
        desk.worker.schedule(Duration::ZERO);
        desk.pause_during_download(gate).await;
        desk.run_for(Duration::from_millis(500)).await;
        assert!(desk.worker.scanning, "the download still waits");
        let error = desk.call(json!({"action":"disconnect"})).await.unwrap_err();
        assert!(error.contains("Activity"), "{error}");
        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == [draft]);
        assert!(desk.queued().await.is_empty());
        assert!(desk.worker.suspended());
        desk.pause(false).await;
        desk.until("resumed download", |w| {
            w.items.iter().any(|i| i.path == "video.bin" && i.local)
        })
        .await;
        assert!(fs::read(desk.folder().join("video.bin")).unwrap() == video);
    });
}

impl Desk {
    async fn disconnect(&mut self) -> Value {
        self.ok(json!({"action":"disconnect"})).await
    }

    /// Another device removes this one while it still has queued changes.
    async fn remove_from(&mut self, web: &TestDevice) {
        let AccountStatus::Ready { device_id, .. } = self.sync().account_status() else {
            panic!("not enrolled");
        };
        web.sync.devices().revoke(device_id).await.unwrap();
        self.until("removal", |w| w.phase == "removed").await;
    }

    /// Check the promise made before anything is deleted, then disconnect.
    async fn leaves_with(&mut self, files: Vec<Vec<u8>>) {
        let count = files.len();
        self.until("a warning", |w| w.unsaved == Some(count)).await;
        let held = self.disconnect().await;
        assert_eq!(held["held"]["saved"], count, "{held}");
        assert_eq!(held["held"]["failed"], 0, "{held}");
        assert_ne!(self.worker.phase, "disconnected");
        assert!(self.recovered() == sorted(files.clone()));
        self.until("no warning", |w| w.unsaved == Some(0)).await;
        assert_eq!(self.disconnect().await, json!({}));
        assert_eq!(self.worker.phase, "disconnected");
        assert!(self.recovered() == sorted(files), "saved twice");
    }
}

/// Drafts that only the queue has. The account is too full to send them.
async fn unsent(env: &Rc<TestEnv>, web: &TestDevice) -> (Desk, Vec<Vec<u8>>) {
    let mut desk = Desk::online_only(env.clone(), web).await;
    leave_free(env, web, 1 << 20).await;
    let (first, second) = (noise(21, 3 << 20), noise(22, 2 << 20));
    let item = desk.create(fsync_tree::ROOT, "new.bin", &first).await;
    desk.blocked().await;
    desk.overwrite(&item, &second).await;
    desk.until("a quiet worker", |w| {
        !w.scanning && w.finder_jobs.is_empty()
    })
    .await;
    (desk, vec![first, second])
}

#[test]
fn a_removed_device_saves_its_queue_before_disconnecting() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        let (mut desk, files) = unsent(&env, &web).await;
        desk.remove_from(&web).await;
        desk.leaves_with(files).await;
    });
}

#[test]
fn a_removal_and_its_queue_survive_a_relaunch() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        let (mut desk, files) = unsent(&env, &web).await;
        desk.pause(true).await;
        desk.pause(false).await;
        desk.remove_from(&web).await;
        let mut desk = desk.reopen().await;
        assert_eq!(desk.worker.phase, "removed");
        // The app can also stop between the copy and the second attempt.
        desk.until("a warning", |w| w.unsaved == Some(2)).await;
        assert_eq!(desk.disconnect().await["held"]["saved"], 2);
        let mut desk = desk.reopen().await;
        desk.until("a status", |w| w.unsaved == Some(0)).await;
        assert!(desk.recovered() == sorted(files));
        assert_eq!(desk.disconnect().await, json!({}));
        assert_eq!(desk.worker.phase, "disconnected");
    });
}

#[test]
fn an_expired_session_saves_its_queue_and_can_still_send_it() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        let (mut desk, files) = unsent(&env, &web).await;
        desk.worker.creds.requested.set(true);
        desk.until("sign-in", |w| w.phase == "login").await;
        desk.until("a warning", |w| w.unsaved == Some(2)).await;
        assert_eq!(desk.disconnect().await["held"]["saved"], 2);
        assert!(desk.recovered() == sorted(files.clone()));
        // Signing in again instead keeps every change.
        env.server.set_account_quota(web.account().0, 1 << 30).await;
        desk.worker.creds.requested.set(false);
        desk.sign_in().await;
        assert_eq!(desk.worker.phase, "ready");
        // The login reply can arrive before the next maintenance tick.
        assert_eq!(desk.worker.unsaved, None);
        desk.ok(json!({"action":"retry"})).await;
        desk.drained().await;
        web.flush().await;
        let sent = home.node("/new.bin").await.unwrap().unwrap();
        assert!(sent.read_all().await.unwrap() == files[1]);
        assert_eq!(desk.worker.unsaved, None);
    });
}

#[test]
fn a_copy_that_fails_needs_consent_before_disconnecting() {
    run_local(async {
        use std::os::unix::fs::PermissionsExt;
        let (env, web, _home) = environment(false).await;
        let (mut desk, files) = unsent(&env, &web).await;
        desk.remove_from(&web).await;
        let private = desk.folder().join(crate::disk::PRIVATE);
        fs::set_permissions(&private, fs::Permissions::from_mode(0o500)).unwrap();
        let held = desk.disconnect().await;
        assert_eq!(held["held"]["failed"], 2, "{held}");
        assert_eq!(held["held"]["saved"], 0, "{held}");
        assert!(held["held"]["reason"].is_string());
        assert_eq!(desk.worker.phase, "removed");
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        // The queue still has everything, so trying again works.
        assert_eq!(desk.disconnect().await["held"]["saved"], 2);
        assert!(desk.recovered() == sorted(files));

        let (mut desk, _) = unsent(&env, &web).await;
        desk.remove_from(&web).await;
        fs::rename(desk.folder(), desk.tmp.path().join("Away")).unwrap();
        assert_eq!(desk.disconnect().await["held"]["failed"], 2);
        desk.ok(json!({"action":"disconnect","discard":true})).await;
        assert_eq!(desk.worker.phase, "disconnected");
    });
}

#[test]
fn a_connected_device_never_discards_its_queue() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        let (mut desk, _) = unsent(&env, &web).await;
        let leave = json!({"action":"disconnect","discard":true});
        let error = desk.call(leave).await.unwrap_err();
        assert!(error.contains("Activity"), "{error}");
        assert_eq!(desk.queued().await.len(), 2);
    });
}

#[test]
fn an_offline_copy_only_replaces_a_recovered_one_if_it_stays() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        for stays in [true, false] {
            let mut desk = Desk::pair(env.clone(), &web).await;
            desk.worker.keeps_folder = stays;
            desk.until("mirror", |w| w.last_good.is_some()).await;
            leave_free(&env, &web, 1 << 20).await;
            let draft = noise(23, 3 << 20);
            fs::write(desk.folder().join("draft.bin"), &draft).unwrap();
            desk.ok(json!({"action":"changed"})).await;
            desk.blocked().await;
            desk.until("a quiet worker", |w| !w.scanning && !w.refreshing)
                .await;
            desk.remove_from(&web).await;
            if stays {
                assert_eq!(desk.disconnect().await, json!({}));
                assert!(desk.recovered().is_empty());
                assert!(fs::read(desk.folder().join("draft.bin")).unwrap() == draft);
            } else {
                desk.leaves_with(vec![draft]).await;
            }
            env.server.set_account_quota(web.account().0, 1 << 30).await;
        }
    });
}

#[test]
fn cancelling_a_new_file_while_paused_recovers_it_at_once() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        let mut desk = Desk::pair(env.clone(), &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        leave_free(&env, &web, 1 << 20).await;
        let folder = desk.folder().join("Trip");
        fs::create_dir(&folder).unwrap();
        let video = noise(24, 3 << 20);
        fs::write(folder.join("video.bin"), &video).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        let row = desk.blocked().await;
        desk.until("a quiet worker", |w| !w.scanning && !w.refreshing)
            .await;
        desk.pause(true).await;
        desk.cancel(&row).await.unwrap();
        // Disconnecting is possible from here on, and deletes the folder on iOS.
        assert!(desk.recovered() == [video.clone()]);
        assert!(!folder.join("video.bin").exists());
        assert!(desk.queued().await.is_empty());
        desk.pause(false).await;
        desk.until("a finished pass", |w| w.last_good.is_some() && !w.scanning)
            .await;
        desk.drained().await;
        web.flush().await;
        assert!(home.node("/Trip/video.bin").await.unwrap().is_none());
        assert!(desk.recovered().contains(&video));
    });
}

#[test]
fn a_repeated_cancel_gets_the_same_answer_while_other_work_continues() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        let (mut desk, files) = unsent(&env, &web).await;
        let intent = desk.queued().await[0];
        for id in [901, 902] {
            let cancel = Command::CancelUpload { intent };
            assert!(desk.worker.handle(id, cancel).await.unwrap().is_none());
        }
        assert!(desk.worker.exporting.is_some());
        desk.worker.emit_status(true).unwrap();
        assert_eq!(desk.worker.prev["cancelling"], json!([intent]));
        let error = desk
            .worker
            .handle(903, Command::Disconnect { discard: false });
        assert!(
            error
                .await
                .unwrap_err()
                .public()
                .contains("Recovered Files")
        );
        desk.output.0.borrow_mut().clear();
        // Commands in the same space don't wait for the copy.
        let folder = json!({"action":"createFolder","parent":fsync_tree::ROOT,"name":"Trip"});
        let folder: Command = serde_json::from_value(folder).unwrap();
        desk.worker.handle(904, folder).await.unwrap();
        assert!(desk.worker.exporting.is_some(), "the copy finished first");
        for id in [901, 902] {
            assert_eq!(desk.reply(id).await, Ok(json!({})));
        }
        assert_eq!(desk.worker.prev["cancelling"], json!([]));
        assert!(desk.recovered() == sorted(files));
    });
}

#[test]
fn a_removed_device_saves_document_text() {
    run_local(async {
        let (env, web, home) = environment(false).await;
        home.doc("/Journal").await.unwrap();
        web.flush().await;
        let mut desk = Desk::online_only(env.clone(), &web).await;
        let node = desk.id("Journal.txt").unwrap();
        let version = desk.item("Journal.txt").await["version"].clone();
        let opened = desk
            .ok(json!({"action":"openText","node":node,"version":version}))
            .await;
        leave_free(&env, &web, 0).await;
        let text = hex::encode(noise(25, 40_000));
        desk.ok(json!({"action":"saveText","node":node,"token":opened["token"],"text":text}))
            .await;
        desk.blocked().await;
        desk.until("a quiet worker", |w| !w.scanning && !w.refreshing)
            .await;
        desk.remove_from(&web).await;
        let mut desk = desk.reopen().await;
        desk.leaves_with(vec![text.into_bytes()]).await;
        assert!(desk.recovered_names()[0].ends_with(" Journal.txt"));
    });
}

#[test]
fn cancelling_a_new_file_edited_since_keeps_both_versions() {
    run_local(async {
        let (env, web, _home) = environment(false).await;
        let mut desk = Desk::pair(env.clone(), &web).await;
        desk.until("mirror", |w| w.last_good.is_some()).await;
        leave_free(&env, &web, 1 << 20).await;
        let file = desk.folder().join("draft.bin");
        let queued = noise(26, 3 << 20);
        fs::write(&file, &queued).unwrap();
        desk.ok(json!({"action":"changed"})).await;
        let row = desk.blocked().await;
        desk.until("a quiet worker", |w| !w.scanning && !w.refreshing)
            .await;
        desk.pause(true).await;
        fs::write(&file, b"edited later").unwrap();
        desk.cancel(&row).await.unwrap();
        assert!(desk.recovered() == [queued]);
        assert_eq!(fs::read(&file).unwrap(), b"edited later");
        assert!(desk.queued().await.is_empty());
    });
}
