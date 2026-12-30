//! Finder requests through the real command and notice loop.
use super::*;
use crate::{finder::Query, mirror::tests::Setup};
use fsync_tree::ROOT;

type Notices = mpsc::UnboundedReceiver<Notice>;

#[derive(Clone, Default)]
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
impl Output {
    fn reply(&self, id: u64) -> Option<Value> {
        self.0
            .borrow()
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .find(|v| v["id"] == id)
    }
}

fn ready(s: &Setup) -> (Worker, Notices, Output) {
    let (tx, rx) = mpsc::unbounded_channel();
    let output = Output::default();
    let mut worker = Worker::new(s.data(), tx, Box::new(output.clone())).unwrap();
    worker.conn = Some(s.mac.sync.clone());
    worker.home = Some(s.mirror.space.clone());
    worker.key = Some(Zeroizing::new([0; 32]));
    worker.phase = "ready";
    (worker, rx, output)
}

async fn next(rx: &mut Notices) -> Notice {
    tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .expect("the worker went quiet")
        .unwrap()
}

/// Handle notices until `done`. Returns immediately if it already holds.
async fn until(worker: &mut Worker, rx: &mut Notices, done: impl Fn(&Worker) -> bool) {
    while !done(worker) {
        let notice = next(rx).await;
        worker.notice(notice).await.unwrap();
    }
}

fn finder(ticket: &str, query: Value, file: Option<PathBuf>) -> Command {
    Command::Finder {
        ticket: ticket.into(),
        query: serde_json::from_value::<Query>(query).unwrap(),
        file,
    }
}

#[test]
fn finder_works_while_a_location_is_being_added() {
    fsync_e2e::run_local(async {
        let s = Setup::new().await;
        s.put("/notes.md", b"before").await;
        s.settle().await;
        let (mut worker, mut rx, output) = ready(&s);
        let base = s.data().parent().unwrap().to_owned();
        let movie = base.join("movie.mov");
        fs::write(&movie, vec![7; 3 << 20]).unwrap();
        let preview = Command::PreviewLocation { path: movie };
        assert!(worker.handle(1, preview).await.unwrap().is_none());
        until(&mut worker, &mut rx, |w| !w.linking).await;
        let token = output.reply(1).unwrap()["result"]["token"].clone();
        let add = Command::AddLocation {
            token: token.as_str().unwrap().into(),
            name: "movie.mov".into(),
        };
        assert!(worker.handle(2, add).await.unwrap().is_none());
        assert!(worker.linking);

        // Set the end of the upload aside, so it stays in progress.
        let mut held = None;
        let page = json!({"op":"page","parent":ROOT});
        assert!(
            worker
                .handle(3, finder("list", page, None))
                .await
                .unwrap()
                .is_none()
        );
        while output.reply(3).is_none() {
            match next(&mut rx).await {
                linked @ Notice::Linked(..) => held = Some(linked),
                other => worker.notice(other).await.unwrap(),
            }
        }
        let listed = output.reply(3).unwrap()["result"]["finder"].clone();
        let item = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == "notes.md")
            .unwrap()
            .clone();
        // A remote edit must wake the Finder working set before the
        // location and its following scan have finished.
        worker.emit_status(true).unwrap();
        let revision = worker.prev["finderRevision"].clone();
        let mut events = s.mac.sync.events();
        s.put("/notes.md", b"on the web").await;
        s.mac.flush().await;
        let update = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let e = events.next().await.unwrap();
                if matches!(&e, Event::SpaceUpdated {space, ..} if *space == s.mirror.space.id()) {
                    break e;
                }
            }
        })
        .await
        .unwrap();
        worker.notice(Notice::Event(update)).await.unwrap();
        worker.emit_status(false).unwrap();
        assert_ne!(worker.prev["finderRevision"], revision);
        let download = base.join("download");
        let fetch = json!({"op":"fetch","node":item["id"],"version":null});
        assert!(
            worker
                .handle(6, finder("updated", fetch, Some(download.clone())))
                .await
                .unwrap()
                .is_none()
        );
        while output.reply(6).is_none() {
            match next(&mut rx).await {
                linked @ Notice::Linked(..) => held = Some(linked),
                other => worker.notice(other).await.unwrap(),
            }
        }
        let fetched = output.reply(6).unwrap()["result"]["finder"].clone();
        assert!(fetched["fault"].is_null(), "{fetched}");
        assert_ne!(fetched["item"]["version"], item["version"]);
        assert_eq!(fs::read(download).unwrap(), b"on the web");
        assert!(worker.linking);
        let item = &fetched["item"];

        let edited = base.join("edited");
        fs::write(&edited, b"after").unwrap();
        let write = json!({"op":"write","node":item["id"],"version":item["version"],
            "metadata":item["metadata"]});
        assert!(
            worker
                .handle(4, finder("save", write, Some(edited)))
                .await
                .unwrap()
                .is_none()
        );
        while output.reply(4).is_none() {
            match next(&mut rx).await {
                linked @ Notice::Linked(..) => held = Some(linked),
                other => worker.notice(other).await.unwrap(),
            }
        }
        assert!(worker.linking);
        let saved = output.reply(4).unwrap()["result"]["finder"].clone();
        assert!(saved["fault"].is_null(), "{saved}");
        assert_eq!(saved["item"]["size"], 5);
        // Everything else still waits for the location.
        assert!(worker.handle(5, Command::Pause { on: true }).await.is_err());
        if let Some(linked) = held {
            worker.notice(linked).await.unwrap();
        }
        until(&mut worker, &mut rx, |w| !w.linking).await;
        assert!(output.reply(2).unwrap()["result"]["node"].is_string());
        s.mac.flush().await;
        s.web.flush().await;
        let node = s.other.node("/notes.md").await.unwrap().unwrap();
        assert_eq!(node.read_all().await.unwrap(), b"after");
    });
}

#[test]
fn a_lost_finder_reply_does_not_duplicate_activity() {
    fsync_e2e::run_local(async {
        let s = Setup::new().await;
        let (mut worker, mut rx, output) = ready(&s);
        let file = s.data().parent().unwrap().join("incoming");
        let create = json!({"op":"create","parent":ROOT,"name":"notes.md","folder":false});
        fs::write(&file, b"first").unwrap();
        for id in 1..=2 {
            worker
                .handle(
                    id,
                    finder(&id.to_string(), create.clone(), Some(file.clone())),
                )
                .await
                .unwrap();
            until(&mut worker, &mut rx, |_| output.reply(id).is_some()).await;
        }
        let reply = |id| output.reply(id).unwrap()["result"]["finder"].clone();
        let first = reply(1);
        assert!(first["item"]["version"].is_string(), "{first}");
        assert_eq!(reply(2), first);
        let uploads = |worker: &Worker| {
            worker
                .db
                .activity()
                .unwrap()
                .into_iter()
                .filter(|e| e.detail == "Finder" && e.kind.starts_with("upload"))
                .count()
        };
        assert_eq!(uploads(&worker), 1);

        let item = &first["item"];
        let query = json!({"op":"write","node":item["id"],"version":item["version"]});
        for (id, contents) in [(3, "next"), (4, "next"), (5, "more")] {
            fs::write(&file, contents).unwrap();
            worker
                .handle(
                    id,
                    finder(&id.to_string(), query.clone(), Some(file.clone())),
                )
                .await
                .unwrap();
            until(&mut worker, &mut rx, |_| output.reply(id).is_some()).await;
            assert!(reply(id)["fault"].is_null(), "{}", reply(id));
        }
        assert_eq!(reply(3), reply(4));
        assert_ne!(reply(4)["item"]["version"], reply(5)["item"]["version"]);
        assert_eq!(uploads(&worker), 3);
    });
}

#[test]
fn a_confirmed_create_is_never_replaced_by_the_next_one() {
    fsync_e2e::run_local(async {
        let s = Setup::new().await;
        let (mut worker, mut rx, output) = ready(&s);
        let file = s.data().parent().unwrap().join("incoming");
        let create = json!({"op":"create","parent":ROOT,"name":"Report.pdf","folder":false,
            "source":"local"});
        let reply = |id| output.reply(id).unwrap()["result"]["finder"].clone();
        fs::write(&file, "first").unwrap();
        worker
            .handle(1, finder("1", create.clone(), Some(file.clone())))
            .await
            .unwrap();
        until(&mut worker, &mut rx, |_| output.reply(1).is_some()).await;
        let first = reply(1);
        let received = json!({"op":"received","node":first["item"]["id"],
            "receipt":first["receipt"]});
        worker.handle(2, finder("2", received, None)).await.unwrap();
        until(&mut worker, &mut rx, |_| output.reply(2).is_some()).await;
        assert_eq!(reply(2), json!({}));
        let entries = worker.db.activity().unwrap().len();
        fs::write(&file, "another").unwrap();
        worker
            .handle(3, finder("3", create, Some(file)))
            .await
            .unwrap();
        until(&mut worker, &mut rx, |_| output.reply(3).is_some()).await;
        assert_eq!(reply(3), json!({"fault":"collision"}));
        assert_eq!(worker.db.activity().unwrap().len(), entries);
        s.mac.flush().await;
        s.web.flush().await;
        let node = s.other.node("/Report.pdf").await.unwrap().unwrap();
        assert_eq!(node.read_all().await.unwrap(), b"first");
    });
}

/// Fill the account from this Mac until a new file cannot be sent.
async fn full(s: &Setup, worker: &mut Worker, rx: &mut Notices) -> (u64, u64) {
    s.put("/old.bin", &noise(1, 400_000)).await;
    s.mac.flush().await;
    let used = s.mac.sync.usage().await.unwrap().account.used;
    s.env
        .server
        .set_account_quota(s.mac.account().0, used + 10_000)
        .await;
    let file = s.data().parent().unwrap().join("new.bin");
    fs::write(&file, noise(2, 300_000)).unwrap();
    let create = json!({"op":"create","parent":ROOT,"name":"new.bin","folder":false});
    worker
        .handle(1, finder("new", create, Some(file)))
        .await
        .unwrap();
    until(worker, rx, |w| w.finder_jobs.is_empty()).await;
    assert!(!worker.awaits_space());
    worker.refresh(false).unwrap();
    until(worker, rx, |w| !w.refreshing && w.usage.is_some()).await;
    assert!(worker.awaits_space());
    worker.usage.unwrap()
}

fn noise(seed: u8, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    blake3::Hasher::new()
        .update(&[seed])
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

#[test]
fn emptying_trash_reports_the_free_space_and_sends_what_waited_for_it() {
    fsync_e2e::run_local(async {
        let s = Setup::new().await;
        let (mut worker, mut rx, _) = ready(&s);
        let before = full(&s, &mut worker, &mut rx).await;
        s.other
            .node("/old.bin")
            .await
            .unwrap()
            .unwrap()
            .delete()
            .await
            .unwrap();
        s.web.flush().await;
        s.mac.try_flush().await.ok();
        let trash = worker.handle(2, Command::Trash).await.unwrap().unwrap();
        let preview = Command::PreviewTrash {
            node: None,
            snapshot: trash["snapshot"].as_str().unwrap().into(),
        };
        let plan = worker.handle(3, preview).await.unwrap().unwrap();
        let discard = Command::DiscardTrash {
            confirmation: plan["deletion"]["confirmation"].as_str().unwrap().into(),
        };
        worker.handle(4, discard).await.unwrap().unwrap();
        // The first attempt comes before the server has credited the space.
        until(&mut worker, &mut rx, |w| !w.refreshing).await;
        s.env.server.run_maintenance_once().await;
        let deadline = Instant::now() + Duration::from_secs(20);
        while worker.refreshing || worker.awaits_space() || worker.usage == Some(before) {
            assert!(Instant::now() < deadline, "the write still waits");
            worker.watch_usage().unwrap();
            let step = Duration::from_millis(100);
            if let Ok(Some(notice)) = tokio::time::timeout(step, rx.recv()).await {
                worker.notice(notice).await.unwrap();
            }
        }
        let after = worker.usage.unwrap();
        assert!(after.0 < before.0, "{after:?} {before:?}");
        s.web.flush().await;
        let sent = s.other.node("/new.bin").await.unwrap().unwrap();
        assert_eq!(sent.read_all().await.unwrap(), noise(2, 300_000));
    });
}

#[test]
fn space_freed_elsewhere_is_noticed_while_something_waits_for_it() {
    fsync_e2e::run_local(async {
        let s = Setup::new().await;
        let (mut worker, mut rx, _) = ready(&s);
        let (used, quota) = full(&s, &mut worker, &mut rx).await;
        // Nothing changed yet. A reading alone must not start a retry.
        worker.usage_poll_due();
        worker.watch_usage().unwrap();
        let notice = next(&mut rx).await;
        assert!(matches!(notice, Notice::Usage(..)));
        worker.notice(notice).await.unwrap();
        assert!(!worker.refreshing);
        // The next reading is not due yet.
        worker.watch_usage().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), rx.recv())
                .await
                .is_err()
        );
        s.env
            .server
            .set_account_quota(s.mac.account().0, quota + 1_000_000)
            .await;
        worker.usage_poll_due();
        worker.watch_usage().unwrap();
        until(&mut worker, &mut rx, |w| !w.refreshing && !w.awaits_space()).await;
        assert_eq!(worker.usage.unwrap(), (used, quota + 1_000_000));
        s.web.flush().await;
        assert!(s.other.node("/new.bin").await.unwrap().is_some());
        // An idle account is never polled.
        worker.usage_poll_due();
        while tokio::time::timeout(Duration::from_millis(300), rx.recv())
            .await
            .is_ok()
        {}
        worker.watch_usage().unwrap();
        assert!(rx.try_recv().is_err());
    });
}
