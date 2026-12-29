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
        // Aborted tasks release their replica handles on the next poll.
        tokio::time::sleep(Duration::from_millis(50)).await;
        change(&tmp.path().join("Data"));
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
        let start = desk.worker.network.totals().1;
        assert!(desk.worker.handle(900, command).await.unwrap().is_none());
        while desk.worker.network.totals().1 < start + (1 << 20) {
            tokio::task::yield_now().await;
        }
        desk.pause(true).await;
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
        out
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
