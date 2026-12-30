//! Saves that race other devices, and files that can never be saved.
use super::*;
use crate::mirror::tests::Setup;
use fsync_client::document::{Document, Edit, MAX_TEXT_BYTES};
use fsync_e2e::run_local;
use std::{
    cell::{Cell, RefCell},
    fs,
    future::Future,
    pin::Pin,
};

type Step = Rc<dyn Fn() -> Pin<Box<dyn Future<Output = ()>>>>;

/// Runs between storing an edit and reporting it.
#[derive(Clone, Default)]
pub(super) struct Interrupt(Rc<RefCell<Option<(&'static str, Step)>>>);

impl Finder {
    pub(super) async fn interrupted(&self, stage: &str) {
        let step = self.interrupt.0.borrow().clone();
        if let Some((at, step)) = step
            && at == stage
        {
            step().await;
        }
    }

    fn interrupt(&self, stage: &'static str, step: Option<Step>) {
        *self.interrupt.0.borrow_mut() = step.map(|step| (stage, step));
    }

    async fn ask(&self, query: Value, file: Option<PathBuf>) -> Value {
        let transfer = self.sync.transfer();
        self.run(serde_json::from_value(query).unwrap(), file, transfer)
            .await
            .unwrap_or_else(|e| failure(&e))
    }

    async fn write(&self, item: &Value, file: &Path, body: &[u8]) -> Value {
        fs::write(file, body).unwrap();
        let query = json!({"op":"write","node":item["id"],"version":item["version"],
            "metadata":item["metadata"]});
        self.ask(query, Some(file.to_owned())).await
    }

    async fn root(&self) -> Vec<Value> {
        let page = self.ask(json!({"op":"page","parent":ROOT}), None).await;
        page["items"].as_array().unwrap().clone()
    }
}

fn insert(text: &str) -> [Edit; 1] {
    [Edit::Splice {
        at: 0,
        delete: 0,
        insert: text.into(),
    }]
}

async fn opened(s: &Setup, name: &str, text: &str) -> (Finder, Document) {
    let doc = s.other.doc(name).await.unwrap();
    doc.edit(&insert(text)).await.unwrap();
    s.web.flush().await;
    s.mac.flush().await;
    let finder = Finder::open(&s.data(), s.mac.sync.clone(), s.mirror.space.clone()).unwrap();
    (finder, doc)
}

/// Another device types between the listing and the text read back, `times`
/// times in a row.
fn typing(s: &Rc<Setup>, doc: &Document, times: usize) -> Step {
    let (s, doc, left) = (s.clone(), doc.clone(), Rc::new(Cell::new(times)));
    Rc::new(move || {
        let (s, doc, left) = (s.clone(), doc.clone(), left.clone());
        Box::pin(async move {
            if left.get() > 0 {
                left.set(left.get() - 1);
                doc.edit(&insert("+")).await.unwrap();
                s.web.flush().await;
                s.mac.flush().await;
            }
        })
    })
}

#[test]
fn a_stored_document_edit_is_never_reported_as_a_conflict() {
    run_local(async {
        // One interruption settles on the next look. Constant typing doesn't.
        for times in [1, usize::MAX] {
            let s = Rc::new(Setup::new().await);
            let (finder, doc) = opened(&s, "/Notes.txt", "Draft").await;
            let item = finder.root().await.remove(0);
            let file = s.data().parent().unwrap().join("save");
            finder.interrupt("listed", Some(typing(&s, &doc, times)));
            let saved = finder.write(&item, &file, b"Draft plan").await;
            finder.interrupt("listed", None);
            assert!(saved["fault"].is_null(), "{saved}");
            assert_eq!(saved["refetch"], true);
            assert_eq!(saved["item"]["id"], item["id"]);
            // The editor still shows its own text and saves once more before
            // Finder downloads the merged document.
            let next = finder
                .write(&saved["item"], &file, b"Draft plan for May")
                .await;
            assert!(next["fault"].is_null(), "{next}");
            s.mac.flush().await;
            s.web.flush().await;
            let text = doc.read().await.unwrap().text();
            assert_eq!(text.trim_start_matches('+'), "Draft plan for May");
            assert!(text.starts_with('+'), "{text}");
            assert_eq!(finder.root().await.len(), 1);
        }
    });
}

#[test]
fn an_undisturbed_document_edit_needs_no_download() {
    run_local(async {
        let s = Setup::new().await;
        let (finder, doc) = opened(&s, "/Notes.txt", "Draft").await;
        let item = finder.root().await.remove(0);
        let file = s.data().parent().unwrap().join("save");
        let saved = finder.write(&item, &file, b"Draft plan").await;
        assert_eq!(saved["refetch"], false);
        assert_eq!(saved["item"]["size"], 10);
        assert_ne!(saved["item"]["version"], item["version"]);
        s.mac.flush().await;
        s.web.flush().await;
        assert_eq!(doc.read().await.unwrap().text(), "Draft plan");
    });
}

#[test]
fn a_stored_file_is_reported_even_if_the_listing_cannot_be_updated() {
    run_local(async {
        let s = Rc::new(Setup::new().await);
        s.put("/photo.raw", b"first").await;
        s.mac.flush().await;
        let finder = Finder::open(&s.data(), s.mac.sync.clone(), s.mirror.space.clone()).unwrap();
        let item = finder.root().await.remove(0);
        let file = s.data().parent().unwrap().join("save");
        let index = s.data().join("Finder.sqlite3");
        let rename = |from: &'static str, to: &'static str| {
            let db = rusqlite::Connection::open(&index).unwrap();
            db.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
                .unwrap();
        };
        let path = index.clone();
        finder.interrupt(
            "stored",
            Some(Rc::new(move || {
                let path = path.clone();
                Box::pin(async move {
                    let db = rusqlite::Connection::open(path).unwrap();
                    db.execute_batch("ALTER TABLE items RENAME TO away")
                        .unwrap();
                })
            })),
        );
        let saved = finder.write(&item, &file, b"second version").await;
        finder.interrupt("stored", None);
        rename("away", "items");
        assert!(saved["fault"].is_null(), "{saved}");
        assert_eq!(saved["refetch"], false);
        assert_eq!(saved["item"]["size"], 14);
        let current = finder
            .ask(json!({"op":"item","node":item["id"]}), None)
            .await;
        assert_eq!(current["item"]["version"], saved["item"]["version"]);
        // The reported version is a valid base for the next save.
        let next = finder.write(&saved["item"], &file, b"third").await;
        assert!(next["fault"].is_null(), "{next}");
        assert_eq!(finder.root().await.len(), 1);
    });
}

#[test]
fn unusable_document_text_names_its_cause_and_changes_nothing() {
    run_local(async {
        let s = Setup::new().await;
        let (finder, doc) = opened(&s, "/Notes.txt", "Draft").await;
        let item = finder.root().await.remove(0);
        let file = s.data().parent().unwrap().join("save");
        let long = vec![b'a'; MAX_TEXT_BYTES + 1];
        let huge = vec![b'a'; 2 * MAX_TEXT_BYTES + 3];
        for (body, cause) in [
            (&b"caf\xe9"[..], "encoding"),
            (b"nul \0", "encoding"),
            (&long, "size"),
            (&huge, "size"),
        ] {
            assert_eq!(finder.write(&item, &file, body).await, fault(cause));
        }
        s.mac.flush().await;
        s.web.flush().await;
        assert_eq!(doc.read().await.unwrap().text(), "Draft");
        assert_eq!(finder.root().await[0]["version"], item["version"]);
        // The same file can be saved once the text is valid.
        let saved = finder.write(&item, &file, "café".as_bytes()).await;
        assert_eq!(saved["refetch"], false);
    });
}

#[test]
fn finder_distinguishes_local_capacity_account_keys_and_name_conflicts() {
    use fsync_client::{Error as E, StoreError};
    for kind in [
        std::io::ErrorKind::StorageFull,
        std::io::ErrorKind::QuotaExceeded,
    ] {
        let local = Error::Io(kind.into());
        assert_eq!(failure(&local), fault("diskFull"));
        assert!(local.public().contains("on this device"));
    }
    let full = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
    assert_eq!(
        failure(&Error::Index(rusqlite::Error::SqliteFailure(full, None))),
        fault("diskFull")
    );
    for (error, expected) in [
        (E::Host(fsync_client::HostError::StorageFull), "diskFull"),
        (E::Store(StoreError::QuotaExceeded), "diskFull"),
        (E::QuotaExceeded, "quota"),
        (E::KeyUnavailable, "key"),
        (E::NoAccount, "account"),
        (E::Offline, "unavailable"),
        (
            E::InvalidArgument("an item with that name already exists".into()),
            "collision",
        ),
        (
            E::InvalidArgument("destination is not a live folder".into()),
            "stale",
        ),
    ] {
        assert_eq!(failure(&Error::Sync(error)), fault(expected));
    }
}
