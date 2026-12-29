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

    async fn count(&self) -> usize {
        let page = self.call(json!({"op":"page","parent":ROOT}), None).await;
        page["items"].as_array().unwrap().len()
    }
}

fn write(item: &Value) -> Value {
    json!({"op":"write","node":item["id"],"version":item["version"],"metadata":item["metadata"]})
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
            .record(request, &hash, &Saved::Started)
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
            .record(request, &hash, &Saved::Started)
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
        // A different edit from the old base is still a conflict.
        let other = s.file("other", "three");
        assert_eq!(s.call(write(&item), Some(other)).await["fault"], "stale");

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
        let other = s.file("other", "something else");
        assert_eq!(
            s.call(create.clone(), Some(other)).await["fault"],
            "collision"
        );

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
