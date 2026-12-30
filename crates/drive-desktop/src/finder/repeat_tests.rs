//! A save that reached Drive must never look like a failed one.
use super::*;
use crate::client::{HOME, NAMESPACE};
use fsync_client::{KeyChoice, PutSource, document::Edit};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, run_local};
use std::fs;
use tempfile::TempDir;

struct Setup {
    tmp: TempDir,
    _env: TestEnv,
    web: TestDevice,
    mac: TestDevice,
    other: Space,
    space: Space,
    finder: Finder,
}

impl Setup {
    async fn new() -> Self {
        let env = TestEnv::default_env().await;
        let opts = DeviceOpts {
            namespace: NAMESPACE.into(),
            run: false,
            compact_pages: true,
            ..Default::default()
        };
        let person = env.person("desk@example.org");
        let web = env.account(&person, "Web", opts.clone()).await;
        let other = web.sync.space(HOME).await.unwrap();
        web.flush().await;
        let mac = env
            .second_device(&web, "Mac", opts, KeyChoice::Primary)
            .await;
        mac.flush().await;
        let space = mac.sync.space(HOME).await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("Data")).unwrap();
        let data = tmp.path().join("Data");
        let finder = Finder::open(&data, mac.sync.clone(), space.clone()).unwrap();
        Self {
            tmp,
            _env: env,
            web,
            mac,
            other,
            space,
            finder,
        }
    }

    /// Quit and reopen the service. Only the database carries over.
    fn restart(&mut self) {
        let data = self.tmp.path().join("Data");
        self.finder = Finder::open(&data, self.mac.sync.clone(), self.space.clone()).unwrap();
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.tmp.path().join(name);
        fs::write(&path, text).unwrap();
        path
    }

    async fn call(&self, query: Value, path: Option<PathBuf>) -> Value {
        self.finder
            .run(
                serde_json::from_value(query).unwrap(),
                path,
                self.mac.sync.transfer(),
            )
            .await
            .unwrap_or_else(|e| failure(&e))
    }

    async fn settle(&self) {
        self.web.flush().await;
        self.mac.flush().await;
        self.web.flush().await;
    }

    async fn item(&self, name: &str) -> Value {
        let page = self.call(json!({"op":"page","parent":ROOT}), None).await;
        let items = page["items"].as_array().unwrap();
        items
            .iter()
            .find(|i| i["name"] == name)
            .unwrap_or_else(|| panic!("no {name}"))
            .clone()
    }

    /// Someone else changes the file. Returns once this Mac knows.
    async fn remote(&self, path: &str, text: &str) {
        self.settle().await;
        let source = PutSource::Bytes(text.into());
        self.other
            .put(path, source, Default::default())
            .await
            .unwrap();
        self.settle().await;
    }

    async fn stored(&self, path: &str) -> String {
        self.settle().await;
        let node = self.other.node(path).await.unwrap().unwrap();
        String::from_utf8(node.read_all().await.unwrap()).unwrap()
    }

    /// Download the item as Finder does before opening it.
    async fn fetch(&self, item: &Value, to: &str) -> String {
        let path = self.tmp.path().join(to);
        let fetch = json!({"op":"fetch","node":item["id"],"version":item["version"]});
        let got = self.call(fetch, Some(path.clone())).await;
        assert!(got["fault"].is_null(), "{got}");
        fs::read_to_string(path).unwrap()
    }

    /// As [`Self::fetch`], but return the reply before Finder has anything.
    async fn download(&self, item: &Value) -> Value {
        let path = self.tmp.path().join("staged");
        let _ = fs::remove_file(&path);
        let fetch =
            json!({"op":"fetch","node":item["id"],"version":item["version"],"confirm":true});
        let got = self.call(fetch, Some(path)).await;
        assert!(got["fault"].is_null(), "{got}");
        got
    }

    fn started(&self, item: &Value, text: &str, from: Option<Frontier>) {
        let request = Request::Write(
            serde_json::from_value(item["id"].clone()).unwrap(),
            serde_json::from_value(item["version"].clone()).unwrap(),
        );
        let hash = blake3::hash(text.as_bytes()).into();
        let entry = Entry {
            from,
            ..Entry::new(hash, Saved::Started)
        };
        self.finder.saves.record(request, &entry).unwrap();
    }

    async fn count(&self) -> usize {
        let page = self.call(json!({"op":"page","parent":ROOT}), None).await;
        page["items"].as_array().unwrap().len()
    }
}

fn write(item: &Value) -> Value {
    json!({"op":"write","node":item["id"],"version":item["version"],"metadata":item["metadata"]})
}

/// `source` stands for the identifier macOS gives a new local file.
fn create(name: &str, source: &str) -> Value {
    json!({"op":"create","parent":ROOT,"name":name,"folder":false,"source":source})
}

fn received(reply: &Value) -> Value {
    json!({"op":"received","node":reply["item"]["id"],"receipt":reply["receipt"]})
}

fn deliver(reply: &Value) -> Value {
    json!({"op":"deliver","node":reply["item"]["id"],"receipt":reply["receipt"]})
}

fn insert(text: &str) -> [Edit; 1] {
    [Edit::Splice {
        at: 0,
        delete: 0,
        insert: text.into(),
    }]
}

#[test]
fn a_repeated_document_save_adds_its_text_once() {
    run_local(async {
        let mut s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.settle().await;
        let item = s.item("Journal.txt").await;
        let opened = s.tmp.path().join("opened");
        let fetch = json!({"op":"fetch","node":item["id"],"version":item["version"]});
        s.call(fetch, Some(opened.clone())).await;
        assert_eq!(fs::read(&opened).unwrap(), b"Monday.");

        let edited = s.file("edited", "Monday. Tuesday.");
        let first = s.call(write(&item), Some(edited.clone())).await;
        assert_eq!(first["refetch"], false, "{first}");
        // The reply was lost, someone else typed and the app was restarted.
        s.settle().await;
        doc.edit(&insert("Week 1. ")).await.unwrap();
        s.settle().await;
        s.restart();
        let again = s.call(write(&item), Some(edited.clone())).await;
        assert_eq!(again["item"]["id"], item["id"], "{again}");
        assert_eq!(again["refetch"], true);
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), "Week 1. Monday. Tuesday.");

        // The app stopped before it learned the outcome of the first save.
        let request = Request::Write(
            serde_json::from_value(item["id"].clone()).unwrap(),
            serde_json::from_value(item["version"].clone()).unwrap(),
        );
        let hash: [u8; 32] = blake3::hash(b"Monday. Tuesday.").into();
        s.finder
            .saves
            .record(request, &Entry::new(hash, Saved::Started))
            .unwrap();
        let unknown = s.call(write(&item), Some(edited)).await;
        assert_eq!(unknown["fault"], "stale");
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), "Week 1. Monday. Tuesday.");
        // Nothing was committed here, so this one is saved.
        let item = s.item("Journal.txt").await;
        let fetch = json!({"op":"fetch","node":item["id"],"version":item["version"]});
        s.call(fetch, Some(s.tmp.path().join("opened again"))).await;
        let request = Request::Write(
            serde_json::from_value(item["id"].clone()).unwrap(),
            serde_json::from_value(item["version"].clone()).unwrap(),
        );
        let text = "Week 1. Monday. Tuesday. Wednesday.";
        let hash: [u8; 32] = blake3::hash(text.as_bytes()).into();
        s.finder
            .saves
            .record(request, &Entry::new(hash, Saved::Started))
            .unwrap();
        let saved = s.call(write(&item), Some(s.file("edited", text))).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), text);
    })
}

#[test]
fn typing_elsewhere_during_a_save_is_no_conflict() {
    run_local(async {
        let s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Notes.")).await.unwrap();
        s.settle().await;
        let typist = s.space.doc("/Journal").await.unwrap();
        for n in 0..8 {
            let opened = s.tmp.path().join(format!("opened {n}"));
            let item = s.item("Journal.txt").await;
            let fetch = json!({"op":"fetch","node":item["id"],"version":item["version"]});
            assert!(s.call(fetch, Some(opened.clone())).await["fault"].is_null());
            let text = fs::read_to_string(&opened).unwrap() + &format!(" Line {n}.");
            let file = s.file("edited", &text);
            // Edit at every step of the save until it returns.
            let typing = async {
                loop {
                    typist.edit(&insert(".")).await.unwrap();
                    tokio::task::yield_now().await;
                }
            };
            let saved = tokio::select! {
                saved = s.call(write(&item), Some(file)) => saved,
                () = typing => unreachable!(),
            };
            assert!(saved["fault"].is_null(), "save {n}: {saved}");
            assert_eq!(saved["item"]["id"], item["id"]);
        }
        s.settle().await;
        let text = doc.read().await.unwrap().text();
        for n in 0..8 {
            assert_eq!(text.matches(&format!("Line {n}.")).count(), 1, "{text}");
        }
    })
}

#[test]
fn a_repeated_file_request_returns_the_first_result() {
    run_local(async {
        let mut s = Setup::new().await;
        s.other
            .put(
                "/plan.md",
                PutSource::Bytes(b"one".to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
        s.settle().await;
        let item = s.item("plan.md").await;
        let edited = s.file("edited", "two");
        let first = s.call(write(&item), Some(edited.clone())).await;
        assert_eq!(first["refetch"], false, "{first}");
        let again = s.call(write(&item), Some(edited.clone())).await;
        assert_eq!(again, first);
        s.settle().await;
        s.other
            .put(
                "/plan.md",
                PutSource::Bytes(b"from the web".to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
        s.settle().await;
        s.restart();
        let later = s.call(write(&item), Some(edited.clone())).await;
        assert_eq!(later["refetch"], true, "{later}");
        assert_ne!(later["item"]["version"], first["item"]["version"]);

        // An edit that was cancelled before it was sent is saved again.
        let item = s.item("plan.md").await;
        s.fetch(&item, "current").await;
        s.mac.net.set_offline(true);
        let saved = s.call(write(&item), Some(edited.clone())).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        for w in s.space.pending().await.unwrap() {
            s.space.cancel_pending(w.intent).await.unwrap();
        }
        s.mac.net.set_offline(false);
        let saved = s.call(write(&item), Some(edited)).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        s.settle().await;
        let node = s.other.node("/plan.md").await.unwrap().unwrap();
        assert_eq!(node.read_all().await.unwrap(), b"two");
    })
}

#[test]
fn a_repeated_create_returns_the_same_item() {
    run_local(async {
        let mut s = Setup::new().await;
        let file = s.file("new", "contents");
        let create = json!({"op":"create","parent":ROOT,"name":"New.md","folder":false});
        let folder = json!({"op":"create","parent":ROOT,"name":"Stories","folder":true});
        let first = s.call(create.clone(), Some(file.clone())).await;
        let dir = s.call(folder.clone(), None).await;
        s.restart();
        assert_eq!(s.call(create.clone(), Some(file.clone())).await, first);
        assert_eq!(s.call(folder.clone(), None).await, dir);
        assert_eq!(s.count().await, 2);
        // Without a record of the first request, equal content is enough.
        fs::remove_dir_all(s.tmp.path().join("Data")).unwrap();
        fs::create_dir(s.tmp.path().join("Data")).unwrap();
        s.restart();
        assert_eq!(
            s.call(create.clone(), Some(file.clone())).await["item"]["id"],
            first["item"]["id"]
        );
        assert_eq!(s.call(folder, None).await["fault"], "collision");

        // The name is free again after a rename. This is a new file.
        let item = s.item("New.md").await;
        let rename = json!({"op":"move","node":item["id"],"parent":ROOT,"name":"Old.md",
            "metadata":item["metadata"]});
        let moved = s.call(rename.clone(), None).await;
        assert_eq!(moved["item"]["name"], "Old.md");
        assert_eq!(s.call(rename, None).await["item"], moved["item"]);
        let second = s.call(create, Some(file)).await;
        assert_ne!(second["item"]["id"], first["item"]["id"]);
        assert_eq!(s.count().await, 3);
    })
}

#[test]
fn a_document_save_continues_the_one_whose_reply_was_lost() {
    run_local(async {
        let mut s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.settle().await;
        let item = s.item("Journal.txt").await;
        s.fetch(&item, "opened").await;
        for text in [
            "Monday. Tuesday.",
            "Monday. Tuesday. Wednesday.",
            // The user can also return to an earlier text.
            "Monday. Tuesday.",
            "Monday.",
            "Monday. Friday.",
        ] {
            let saved = s.call(write(&item), Some(s.file("edited", text))).await;
            assert_eq!(saved["refetch"], false, "{saved}");
            s.settle().await;
            assert_eq!(doc.read().await.unwrap().text(), text);
            s.restart();
        }
        // Someone else's text stays, and is not taken for this Mac's.
        doc.edit(&insert("Week 1. ")).await.unwrap();
        s.settle().await;
        let edited = s.file("edited", "Monday. Friday. Sunday.");
        let saved = s.call(write(&item), Some(edited)).await;
        assert_eq!(saved["refetch"], true, "{saved}");
        s.settle().await;
        let merged = "Week 1. Monday. Friday. Sunday.";
        assert_eq!(doc.read().await.unwrap().text(), merged);
        assert_eq!(s.count().await, 1);

        // A download that breaks off leaves the previous text on this Mac.
        let taken = s.file("taken", "");
        let fetch = json!({"op":"fetch","node":item["id"],"version":saved["item"]["version"]});
        assert!(!s.call(fetch, Some(taken)).await["fault"].is_null());
        let edited = s.file("edited", "Monday. Friday. Sunday. Rest.");
        let next = s.call(write(&saved["item"]), Some(edited)).await;
        assert!(next["fault"].is_null(), "{next}");
        s.settle().await;
        let merged = "Week 1. Monday. Friday. Sunday. Rest.";
        assert_eq!(doc.read().await.unwrap().text(), merged);
        // After a download the same version starts from the merged text.
        let current = s.item("Journal.txt").await;
        assert_eq!(s.fetch(&current, "merged").await, merged);
        let edited = s.file("edited", "Monday. Friday.");
        s.call(write(&current), Some(edited)).await;
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), "Monday. Friday.");
    })
}

#[test]
fn a_document_save_continues_one_that_was_interrupted() {
    run_local(async {
        let mut s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.settle().await;
        let item = s.item("Journal.txt").await;
        s.fetch(&item, "opened").await;
        let opened = doc.read().await.unwrap().frontier;
        // The interrupted save never reached the document.
        s.started(&item, "Monday. Tuesday.", Some(opened.clone()));
        s.restart();
        let edited = s.file("edited", "Monday. Tuesday. Wednesday.");
        let saved = s.call(write(&item), Some(edited)).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        s.settle().await;
        let text = "Monday. Tuesday. Wednesday.";
        assert_eq!(doc.read().await.unwrap().text(), text);
        // This one did, although nobody noted that.
        s.started(&item, text, Some(opened.clone()));
        s.restart();
        let text = "Monday. Tuesday. Wednesday. Thursday.";
        let saved = s.call(write(&item), Some(s.file("edited", text))).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), text);
        // With someone else's text in between, only a copy is safe.
        s.started(&item, text, Some(opened));
        doc.edit(&insert("Week 1. ")).await.unwrap();
        s.settle().await;
        s.restart();
        let edited = s.file("edited", "Monday. Tuesday. Wednesday. Thursday. Friday.");
        let unknown = s.call(write(&item), Some(edited.clone())).await;
        assert_eq!(unknown["fault"], "stale");
        // Until Finder downloads the current text, that stays true.
        let held = json!({"op":"item","node":item["id"],"version":item["version"]});
        let current = s.call(held, None).await;
        assert_eq!(current["refetch"], true);
        let again = s.call(write(&current["item"]), Some(edited)).await;
        assert_eq!(again["fault"], "stale");
        s.settle().await;
        let merged = format!("Week 1. {text}");
        assert_eq!(doc.read().await.unwrap().text(), merged);
        assert_eq!(s.fetch(&current["item"], "merged").await, merged);
        let edited = s.file("edited", &format!("{merged} Friday."));
        let saved = s.call(write(&current["item"]), Some(edited)).await;
        assert_eq!(saved["refetch"], false, "{saved}");
    })
}

#[test]
fn a_refused_document_save_forgets_nothing_about_the_one_before() {
    run_local(async {
        let s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.settle().await;
        let item = s.item("Journal.txt").await;
        s.fetch(&item, "opened").await;
        s.call(write(&item), Some(s.file("edited", "Monday. Tuesday.")))
            .await;
        s.settle().await;
        let mut left = fsync_client::document::MAX_TEXT_BYTES - 100;
        while left > 0 {
            let part = left.min(32 * 1024);
            doc.edit(&insert(&"a".repeat(part))).await.unwrap();
            left -= part;
        }
        s.settle().await;
        let edited = s.file("edited", &format!("Monday. Tuesday.{}", "b".repeat(200)));
        let refused = s.call(write(&item), Some(edited)).await;
        assert_eq!(refused["fault"], "size");
        let edited = s.file("edited", "Monday. Tuesday. Rest.");
        let saved = s.call(write(&item), Some(edited)).await;
        assert_eq!(saved["refetch"], true, "{saved}");
        s.settle().await;
        let text = doc.read().await.unwrap().text();
        assert_eq!(text.trim_start_matches('a'), "Monday. Tuesday. Rest.");
    })
}

#[test]
fn a_file_save_continues_only_this_macs_own_last_save() {
    run_local(async {
        let mut s = Setup::new().await;
        s.remote("/plan.md", "one").await;
        let item = s.item("plan.md").await;
        for text in ["two", "two and three", "two"] {
            let saved = s.call(write(&item), Some(s.file("edited", text))).await;
            assert_eq!(saved["refetch"], false, "{saved}");
            assert_eq!(s.stored("/plan.md").await, text);
            s.restart();
        }
        assert_eq!(s.count().await, 1);
        let node = s.other.node("/plan.md").await.unwrap().unwrap();
        assert_eq!(node.versions().await.unwrap().len(), 4);

        // Someone else edits the file and restores exactly these contents.
        // It is still their version, not the one this Mac saved.
        s.remote("/plan.md", "from the web").await;
        let newer = s.file("newer", "two and four");
        let refused = s.call(write(&item), Some(newer.clone())).await;
        assert_eq!(refused["fault"], "stale");
        s.remote("/plan.md", "two").await;
        let refused = s.call(write(&item), Some(newer)).await;
        assert_eq!(refused["fault"], "stale");
        assert_eq!(s.stored("/plan.md").await, "two");

        // The same holds if they happened to save the same contents first.
        let item = s.item("plan.md").await;
        s.remote("/plan.md", "same").await;
        let same = s.call(write(&item), Some(s.file("edited", "same"))).await;
        assert_eq!(same["refetch"], false, "{same}");
        let newer = s.file("newer", "same but newer");
        let refused = s.call(write(&item), Some(newer)).await;
        assert_eq!(refused["fault"], "stale");
        assert_eq!(s.stored("/plan.md").await, "same");
    })
}

#[test]
fn a_create_continues_only_this_macs_own_file() {
    run_local(async {
        let mut s = Setup::new().await;
        let create = create("New.md", "local 1");
        let first = s.call(create.clone(), Some(s.file("new", "draft"))).await;
        s.restart();
        let newer = s.file("newer", "draft and more");
        let again = s.call(create.clone(), Some(newer.clone())).await;
        assert_eq!(again["item"]["id"], first["item"]["id"], "{again}");
        assert_eq!(again["refetch"], false);
        assert_eq!(s.stored("/New.md").await, "draft and more");
        assert_eq!(s.count().await, 1);

        // A folder never takes the place of a file.
        let folder = json!({"op":"create","parent":ROOT,"name":"new.md","folder":true});
        assert_eq!(s.call(folder, None).await["fault"], "collision");

        // Someone else restores the same contents. The file is theirs now.
        s.remote("/New.md", "from the web").await;
        s.remote("/New.md", "draft and more").await;
        let other = s.file("other", "something else");
        let refused = s.call(create.clone(), Some(other)).await;
        assert_eq!(refused["fault"], "collision");
        assert_eq!(s.stored("/New.md").await, "draft and more");
    })
}

#[test]
fn a_repeated_create_after_a_remote_edit_protects_that_edit() {
    run_local(async {
        let mut s = Setup::new().await;
        let create = json!({"op":"create","parent":ROOT,"name":"Plan.md","folder":false});
        let file = s.file("new", "draft");
        s.call(create.clone(), Some(file.clone())).await;
        s.remote("/Plan.md", "from the web").await;
        s.restart();
        let again = s.call(create, Some(file)).await;
        assert_eq!(again["refetch"], true, "{again}");
        assert_eq!(again["item"]["version"], s.item("Plan.md").await["version"]);
        // The user saves the old contents before the download.
        s.restart();
        let edited = s.file("edited", "draft and more");
        let refused = s.call(write(&again["item"]), Some(edited.clone())).await;
        assert_eq!(refused["fault"], "stale");
        assert_eq!(s.stored("/Plan.md").await, "from the web");
        // The same version is a valid base once Finder has its contents.
        assert_eq!(s.fetch(&again["item"], "got").await, "from the web");
        let saved = s.call(write(&again["item"]), Some(edited)).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        assert_eq!(s.stored("/Plan.md").await, "draft and more");
    })
}

#[test]
fn describing_a_newer_version_requires_a_download() {
    run_local(async {
        let s = Setup::new().await;
        s.remote("/plan.md", "one").await;
        let old = s.item("plan.md").await;
        let held = |v: &Value| json!({"op":"item","node":old["id"],"version":v["version"].clone()});
        assert_eq!(s.call(held(&old), None).await["refetch"], false);
        // The rename arrives, its reply doesn't, and someone edits the file.
        let rename = json!({"op":"move","node":old["id"],"parent":ROOT,"name":"Plans.md",
            "metadata":old["metadata"],"version":old["version"]});
        let moved = s.call(rename.clone(), None).await;
        assert_eq!(moved["refetch"], false, "{moved}");
        s.remote("/Plans.md", "from the web").await;
        let again = s.call(rename, None).await;
        assert_eq!(again["refetch"], true, "{again}");
        assert_ne!(again["item"]["version"], old["version"]);
        let edited = s.file("edited", "one and two");
        let refused = s.call(write(&again["item"]), Some(edited.clone())).await;
        assert_eq!(refused["fault"], "stale");
        assert_eq!(s.call(held(&again["item"]), None).await["refetch"], true);
        s.fetch(&again["item"], "got").await;
        assert_eq!(s.call(held(&again["item"]), None).await["refetch"], false);

        // This Mac's own save needs no download, even if its reply was lost.
        let saved = s.call(write(&again["item"]), Some(edited)).await;
        let current = s.call(held(&again["item"]), None).await;
        assert_eq!(current["item"]["version"], saved["item"]["version"]);
        assert_eq!(current["refetch"], false);
        // Finder asks without a version when it holds no contents.
        s.remote("/Plans.md", "later").await;
        let plain = json!({"op":"item","node":old["id"]});
        assert_eq!(s.call(plain, None).await["refetch"], false);
    })
}

#[test]
fn a_download_that_never_reached_finder_protects_the_remote_edit() {
    run_local(async {
        let mut s = Setup::new().await;
        s.remote("/plan.md", "one").await;
        let old = s.item("plan.md").await;
        // Nothing older is known to be in Finder, so there is nothing to
        // confirm.
        assert!(s.download(&old).await["receipt"].is_null());
        s.remote("/plan.md", "from the web").await;
        let held = json!({"op":"item","node":old["id"],"version":old["version"]});
        let current = s.call(held.clone(), None).await;
        assert_eq!(current["refetch"], true);
        let edited = s.file("edited", "one and two");
        // The helper has the bytes. Copying them to Finder fails or is
        // cancelled, once before and once after the last check.
        for delivering in [false, true] {
            let got = s.download(&current["item"]).await;
            assert!(got["receipt"].is_string(), "{got}");
            if delivering {
                assert_eq!(s.call(deliver(&got), None).await, json!({}));
            }
            s.restart();
            let refused = s.call(write(&current["item"]), Some(edited.clone())).await;
            assert_eq!(refused["fault"], "stale");
            assert_eq!(s.stored("/plan.md").await, "from the web");
        }
        let got = s.download(&current["item"]).await;
        s.call(received(&got), None).await;
        let saved = s.call(write(&current["item"]), Some(edited)).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        assert_eq!(s.stored("/plan.md").await, "one and two");
        assert_eq!(s.count().await, 1);
    })
}

#[test]
fn a_late_receipt_never_vouches_for_a_newer_version() {
    run_local(async {
        let s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.remote("/plan.md", "one").await;
        for name in ["plan.md", "Journal.txt"] {
            let old = s.item(name).await;
            let edit = async |text: &str| {
                if name == "plan.md" {
                    s.remote("/plan.md", text).await;
                } else {
                    // Finder holds a text that Drive can't tell.
                    doc.edit(&insert(text)).await.unwrap();
                    s.settle().await;
                }
            };
            edit("second. ").await;
            let held =
                |v: &Value| json!({"op":"item","node":old["id"],"version":v["version"].clone()});
            let second = s.call(held(&old), None).await;
            assert_eq!(second["refetch"], true, "{second}");
            let got = s.download(&second["item"]).await;
            edit("third. ").await;
            let third = s.call(held(&second["item"]), None).await;
            assert_eq!(third["refetch"], true, "{third}");
            s.call(deliver(&got), None).await;
            s.call(received(&got), None).await;
            let edited = s.file("edited", "my own text");
            let refused = s.call(write(&third["item"]), Some(edited)).await;
            assert_eq!(refused["fault"], "stale", "{name}");
        }
        assert_eq!(s.stored("/plan.md").await, "third. ");
        let text = doc.read().await.unwrap().text();
        assert_eq!(text, "third. second. Monday.");
    })
}

#[test]
fn an_interrupted_document_download_leaves_the_previous_text_as_base() {
    run_local(async {
        let mut s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.settle().await;
        let item = s.item("Journal.txt").await;
        let got = s.download(&item).await;
        s.call(deliver(&got), None).await;
        // Finder had no other text, so a lost receipt changes nothing.
        s.restart();
        doc.edit(&insert("Week 1. ")).await.unwrap();
        s.settle().await;
        let saved = s
            .call(write(&item), Some(s.file("edited", "Monday. Tuesday.")))
            .await;
        assert_eq!(saved["refetch"], true, "{saved}");
        // The copy to Finder breaks off. A restart forgets no part of it.
        let current = saved["item"].clone();
        s.download(&current).await;
        s.restart();
        let edited = s.file("edited", "Monday. Tuesday. Wednesday.");
        let saved = s.call(write(&current), Some(edited)).await;
        assert!(saved["fault"].is_null(), "{saved}");
        s.settle().await;
        let text = "Week 1. Monday. Tuesday. Wednesday.";
        assert_eq!(doc.read().await.unwrap().text(), text);

        // Now it stops at the moment of the handover. Finder may have either
        // text, and taking the wrong one would remove or repeat a part.
        let held =
            |v: &Value| json!({"op":"item","node":item["id"],"version":v["version"].clone()});
        let listed = s.call(held(&saved["item"]), None).await;
        assert_eq!(listed["refetch"], true, "{listed}");
        let current = listed["item"].clone();
        let got = s.download(&current).await;
        s.call(deliver(&got), None).await;
        s.restart();
        for text in [
            "Monday. Tuesday. Wednesday. Rest.",
            &format!("{text} Rest."),
        ] {
            let refused = s.call(write(&current), Some(s.file("edited", text))).await;
            assert_eq!(refused["fault"], "stale");
        }
        assert_eq!(s.call(held(&current), None).await["refetch"], true);
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), text);
        let got = s.download(&current).await;
        s.call(deliver(&got), None).await;
        s.call(received(&got), None).await;
        s.restart();
        let edited = s.file("edited", &format!("{text} Rest."));
        let saved = s.call(write(&current), Some(edited)).await;
        assert_eq!(saved["refetch"], false, "{saved}");
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), format!("{text} Rest."));
        assert_eq!(s.count().await, 1);
    })
}

#[test]
fn another_file_with_a_used_name_never_replaces_the_first() {
    run_local(async {
        let mut s = Setup::new().await;
        for (n, how) in [
            "received", "stopped", "invalid", "readonly", "item", "fetch",
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("Report {n}.pdf");
            let path = format!("/{name}");
            let first = s
                .call(create(&name, "local 1"), Some(s.file("new", "first")))
                .await;
            assert!(first["receipt"].is_string(), "{first}");
            let id = &first["item"]["id"];
            let mut source = "local 2";
            // Drive refuses the first two moves, so the name stays in use.
            let rename = |name: &str| {
                json!({"op":"move","node":id,"parent":ROOT,"name":name,
                "metadata":first["item"]["metadata"],"version":first["item"]["version"]})
            };
            match how {
                "received" => {
                    assert_eq!(s.call(received(&first), None).await, json!({}));
                }
                // The reply arrived, but nothing after it. Only the file's
                // identity can tell.
                "stopped" => {}
                "invalid" => {
                    let moved = s.call(rename("a\\b.pdf"), None).await;
                    assert_eq!(moved["fault"], "invalid");
                    source = "local 1";
                }
                "readonly" => {
                    let mut query = rename(&name);
                    query["parent"] = id.clone();
                    assert_eq!(s.call(query, None).await["fault"], "readonly");
                    source = "local 1";
                }
                "item" => {
                    s.call(json!({"op":"item","node":id}), None).await;
                    source = "local 1";
                }
                _ => {
                    s.fetch(&first["item"], &format!("got {n}")).await;
                    source = "local 1";
                }
            }
            s.restart();
            let new = Some(s.file("newer", "second, unrelated"));
            let refused = s.call(create(&name, source), new.clone()).await;
            assert_eq!(refused, fault("collision"), "{how}");
            assert_eq!(s.stored(&path).await, "first", "{how}");
            // Both exist once the pending rename of the first one arrives.
            let item = s.item(&name).await;
            let old = format!("Report old {n}.pdf");
            let mut rename = rename(&old);
            rename["metadata"] = item["metadata"].clone();
            assert_eq!(s.call(rename, None).await["item"]["id"], *id);
            let second = s.call(create(&name, source), new).await;
            assert_ne!(second["item"]["id"], *id, "{second}");
            assert_eq!(s.stored(&path).await, "second, unrelated");
            assert_eq!(s.stored(&format!("/{old}")).await, "first");
            assert_eq!(s.count().await, 2 * (n + 1));
        }
    })
}

#[test]
fn an_equal_file_or_folder_is_new_once_finder_has_the_first() {
    run_local(async {
        let mut s = Setup::new().await;
        for folder in [false, true] {
            let create = |source: &str| json!({"op":"create","parent":ROOT,"name":"Same","folder":folder,"source":source});
            let file = || (!folder).then(|| s.file("same", "equal"));
            let first = s.call(create("local 1"), file()).await;
            let id = first["item"]["id"].clone();
            // Without a receipt this may be the first request again.
            let again = s.call(create("local 2"), file()).await;
            assert_eq!(again, first);
            s.call(received(&first), None).await;
            // macOS can still repeat it, for example after a crash.
            let again = s.call(create("local 1"), file()).await;
            assert_eq!(again["item"]["id"], id, "{again}");
            assert!(again["receipt"].is_null());
            // Finder replaced the item and sent the new one first. Answering
            // with the old ID would move the new one to the trash.
            let refused = s.call(create("local 2"), file()).await;
            assert_eq!(refused, fault("collision"));
            let item = s.item("Same").await;
            let delete = json!({"op":"delete","node":id,"metadata":item["metadata"]});
            assert_eq!(s.call(delete, None).await, json!({}));
            let second = s.call(create("local 2"), file()).await;
            assert_ne!(second["item"]["id"], id);
            assert_eq!(s.count().await, 1);
            let item = s.item("Same").await;
            let delete = json!({"op":"delete","node":item["id"],"metadata":item["metadata"]});
            s.call(delete, None).await;
            s.restart();
        }
    })
}

/// An extension from before the update sends no source.
#[test]
fn a_create_without_a_source_never_replaces_contents() {
    run_local(async {
        let s = Setup::new().await;
        let create = json!({"op":"create","parent":ROOT,"name":"New.md","folder":false});
        let first = s.call(create.clone(), Some(s.file("new", "draft"))).await;
        assert!(first["receipt"].is_null(), "{first}");
        let again = s.call(create.clone(), Some(s.file("new", "draft"))).await;
        assert_eq!(again, first);
        let other = s.file("other", "something else");
        let refused = s.call(create, Some(other)).await;
        assert_eq!(refused, fault("collision"));
        assert_eq!(s.stored("/New.md").await, "draft");
    })
}

/// Finder can know the current name and date of a file, and still show the
/// contents of an earlier version.
#[test]
fn a_rename_never_vouches_for_contents_finder_has_not_downloaded() {
    run_local(async {
        let mut s = Setup::new().await;
        s.remote("/plan.md", "one").await;
        let old = s.item("plan.md").await;
        s.remote("/plan.md", "from the web").await;
        let current = s.item("plan.md").await;
        let rename = json!({"op":"move","node":old["id"],"parent":ROOT,"name":"Plans.md",
            "metadata":current["metadata"],"version":old["version"]});
        let moved = s.call(rename, None).await;
        assert_eq!(moved["item"]["name"], "Plans.md", "{moved}");
        assert_eq!(moved["item"]["version"], current["version"]);
        assert_eq!(moved["refetch"], true, "{moved}");
        s.restart();
        let edited = s.file("edited", "one and two");
        let refused = s.call(write(&moved["item"]), Some(edited.clone())).await;
        assert_eq!(refused["fault"], "stale");
        assert_eq!(s.stored("/Plans.md").await, "from the web");
        assert_eq!(s.fetch(&moved["item"], "got").await, "from the web");

        // With the current contents, or none, there is nothing to download.
        let item = s.item("Plans.md").await;
        let mut rename = json!({"op":"move","node":item["id"],"parent":ROOT,"name":"Plan.md",
            "metadata":item["metadata"],"version":item["version"]});
        let moved = s.call(rename.clone(), None).await;
        assert_eq!(moved["refetch"], false, "{moved}");
        rename.as_object_mut().unwrap().remove("version");
        rename["name"] = "Plans.md".into();
        rename["metadata"] = moved["item"]["metadata"].clone();
        assert_eq!(s.call(rename, None).await["refetch"], false);
        let item = s.item("Plans.md").await;
        let saved = s.call(write(&item), Some(edited)).await;
        assert_eq!(saved["refetch"], false, "{saved}");

        // A document merges from the text that Finder holds.
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.settle().await;
        let old = s.item("Journal.txt").await;
        s.fetch(&old, "opened").await;
        doc.edit(&insert("Week 1. ")).await.unwrap();
        s.settle().await;
        let current = s.item("Journal.txt").await;
        let rename = json!({"op":"move","node":old["id"],"parent":ROOT,"name":"Diary.txt",
            "metadata":current["metadata"],"version":old["version"]});
        let moved = s.call(rename, None).await;
        assert_eq!(moved["refetch"], true, "{moved}");
        let edited = s.file("edited", "Monday. Tuesday.");
        let saved = s.call(write(&moved["item"]), Some(edited)).await;
        assert!(saved["fault"].is_null(), "{saved}");
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), "Week 1. Monday. Tuesday.");
    })
}

#[test]
fn identical_requests_at_the_same_moment_have_one_effect() {
    run_local(async {
        let s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.remote("/plan.md", "one").await;
        let edited = s.file("edited", "Monday. Tuesday.");
        for name in ["Journal.txt", "plan.md"] {
            let item = s.item(name).await;
            let (a, b, c) = tokio::join!(
                s.call(write(&item), Some(edited.clone())),
                s.call(write(&item), Some(edited.clone())),
                s.call(write(&item), Some(edited.clone())),
            );
            assert_eq!(a["refetch"], false, "{a}");
            assert_eq!((&a, &a), (&b, &c));
        }
        assert_eq!(s.stored("/plan.md").await, "Monday. Tuesday.");
        assert_eq!(doc.read().await.unwrap().text(), "Monday. Tuesday.");
        let node = s.other.node("/plan.md").await.unwrap().unwrap();
        assert_eq!(node.versions().await.unwrap().len(), 2);

        let create = |name: &str| json!({"op":"create","parent":ROOT,"name":name,"folder":false});
        let (a, b, other) = tokio::join!(
            s.call(create("New.md"), Some(edited.clone())),
            s.call(create("New.md"), Some(edited.clone())),
            s.call(create("Other.md"), Some(edited.clone())),
        );
        assert!(a["fault"].is_null(), "{a}");
        assert_eq!(a["item"]["id"], b["item"]["id"]);
        assert_ne!(a["item"]["id"], other["item"]["id"]);
        // Finder compares names without case, so this is the same place.
        let folder = |name: &str| json!({"op":"create","parent":ROOT,"name":name,"folder":true});
        let (a, b) = tokio::join!(
            s.call(folder("Stories"), None),
            s.call(folder("stories"), None)
        );
        assert!(a["fault"].is_null(), "{a}");
        assert_eq!(b["fault"], "collision");
        assert_eq!(s.count().await, 5);

        let item = s.item("New.md").await;
        let rename = json!({"op":"move","node":item["id"],"parent":ROOT,"name":"Old.md",
            "metadata":item["metadata"],"version":item["version"]});
        let (a, b) = tokio::join!(s.call(rename.clone(), None), s.call(rename, None));
        assert_eq!(a["item"]["name"], "Old.md");
        assert_eq!(a, b);
        let delete =
            json!({"op":"delete","node":item["id"],"metadata":a["item"]["metadata"].clone()});
        let (a, b) = tokio::join!(s.call(delete.clone(), None), s.call(delete, None));
        assert_eq!((a, b), (json!({}), json!({})));
        assert_eq!(s.count().await, 4);
        assert_eq!(s.finder.turns.len(), 0);
    })
}

#[test]
fn a_newer_save_waits_for_the_one_before() {
    run_local(async {
        let s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&insert("Monday.")).await.unwrap();
        s.remote("/plan.md", "one").await;
        let first = s.file("first", "Monday. Tuesday.");
        let second = s.file("second", "Monday. Tuesday. Wednesday.");
        for name in ["Journal.txt", "plan.md"] {
            let item = s.item(name).await;
            let (a, b) = tokio::join!(
                s.call(write(&item), Some(first.clone())),
                s.call(write(&item), Some(second.clone())),
            );
            assert!(a["fault"].is_null(), "{a}");
            assert_eq!(b["refetch"], false, "{b}");
        }
        let text = "Monday. Tuesday. Wednesday.";
        assert_eq!(s.stored("/plan.md").await, text);
        assert_eq!(doc.read().await.unwrap().text(), text);
        assert_eq!(s.count().await, 2);

        // A cancelled request gives its place to the next one.
        let item = s.item("plan.md").await;
        let transfer = s.mac.sync.transfer();
        transfer.cancel();
        let query = || serde_json::from_value(write(&item)).unwrap();
        let (a, b) = tokio::join!(
            s.finder.run(query(), Some(first.clone()), transfer),
            s.call(write(&item), Some(first.clone())),
        );
        assert_eq!(failure(&a.unwrap_err()), fault("cancelled"));
        assert_eq!(b["refetch"], false, "{b}");
        assert_eq!(s.finder.turns.len(), 0);
    })
}
