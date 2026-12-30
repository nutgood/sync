//! Prefix listings against a small in-memory bucket with real HTTP requests.
use super::*;
use crate::SqliteStore;
use axum::{
    Router,
    body::Bytes as Body,
    http::{HeaderMap, Uri},
    response::{IntoResponse, Response},
};
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Default)]
struct Bucket {
    objects: Mutex<BTreeMap<String, Body>>,
    /// Looks for a plus sign in place of each space in a prefix.
    misread_spaces: bool,
    listed: AtomicUsize,
    /// Rows in one page of a listing, or all of them.
    page: Option<usize>,
    /// Listings to refuse before answering again.
    outages: AtomicUsize,
    /// Answer every listing with this document.
    broken: Mutex<Option<&'static str>>,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\r', "&#13;")
}

fn tag(body: &Body) -> String {
    format!("\"{}\"", &blake3::hash(body).to_hex()[..32])
}

impl Bucket {
    fn answer(&self, method: Method, uri: &Uri, headers: &HeaderMap, body: Body) -> Response {
        const DATE: &str = "Mon, 01 Jan 2024 00:00:00 GMT";
        let mut objects = self.objects.lock().unwrap();
        let query = uri.query().unwrap_or_default();
        if query.contains("list-type=2") {
            assert_eq!(uri.path(), "/sync-test");
            assert!(headers.contains_key("authorization"));
            // The lock on the objects makes this a single step.
            let outages = self.outages.load(Ordering::SeqCst);
            if outages > 0 {
                self.outages.store(outages - 1, Ordering::SeqCst);
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if let Some(document) = *self.broken.lock().unwrap() {
                return document.into_response();
            }
            let url = reqwest::Url::parse(&format!("http://bucket/?{query}")).unwrap();
            let param = |name| {
                url.query_pairs()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())
            };
            let mut prefix = param("prefix").unwrap_or_default();
            if self.misread_spaces {
                prefix = prefix.replace(' ', "+");
            }
            let start = param("continuation-token")
                .map(|t| t.strip_prefix("next+/ =").unwrap().parse().unwrap())
                .unwrap_or(0);
            let matching: Vec<_> = objects
                .iter()
                .filter(|(key, _)| key.starts_with(&prefix))
                .collect();
            let end = self
                .page
                .map_or(matching.len(), |n| matching.len().min(start + n));
            let rows: Vec<_> = matching[start..end]
                .iter()
                .map(|(key, body)| {
                    format!(
                        "<Contents><Key>{}</Key><LastModified>2024-01-01T00:00:00.000Z</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",
                        escape(key),
                        escape(&tag(body)),
                        body.len()
                    )
                })
                .collect();
            self.listed.fetch_add(rows.len(), Ordering::SeqCst);
            let more = if end < matching.len() {
                format!(
                    "<IsTruncated>true</IsTruncated><NextContinuationToken>next+/ ={end}</NextContinuationToken>"
                )
            } else {
                "<IsTruncated>false</IsTruncated>".into()
            };
            return format!(
                "<?xml version=\"1.0\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{more}{}</ListBucketResult>",
                rows.concat()
            )
            .into_response();
        }
        let path = Path::from_url_path(uri.path()).unwrap();
        let mut key = path.as_ref().strip_prefix("sync-test/").unwrap().to_owned();
        if uri.path().ends_with('/') {
            // The request names another object than the one without a slash.
            key.push('/');
            let signature = headers["authorization"].to_str().unwrap();
            assert!(signature.contains("SignedHeaders=host;if-match;"));
        }
        let current = objects.get(&key).cloned();
        let matches = |name| headers.get(name).map(|v| v.to_str().unwrap().to_owned());
        if (matches(IF_NONE_MATCH).is_some() && current.is_some())
            || matches(IF_MATCH).is_some_and(|m| current.as_ref().map(tag) != Some(m))
        {
            return StatusCode::PRECONDITION_FAILED.into_response();
        }
        if method == Method::PUT {
            let tag = tag(&body);
            objects.insert(key, body);
            return [("etag", tag)].into_response();
        }
        if method == Method::DELETE {
            objects.remove(&key);
            return StatusCode::NO_CONTENT.into_response();
        }
        match current {
            None => StatusCode::NOT_FOUND.into_response(),
            Some(body) => {
                let headers = [("etag", tag(&body)), ("last-modified", DATE.into())];
                (headers, body).into_response()
            }
        }
    }
}

async fn open(bucket: Arc<Bucket>) -> (tempfile::TempDir, Keys) {
    open_at(bucket, None).await
}

async fn open_at(bucket: Arc<Bucket>, source: Option<&str>) -> (tempfile::TempDir, Keys) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let credentials = dir.path().join("dummy");
    std::fs::write(&credentials, "dummy").unwrap();
    let cfg = S3Config {
        endpoint: Some(format!("http://{}", listener.local_addr().unwrap())),
        bucket: "sync-test".into(),
        prefix: "test".into(),
        auth: S3Auth::Files,
        access_key_id_file: Some(credentials.clone()),
        secret_access_key_file: Some(credentials),
        allow_http: true,
        ..Default::default()
    };
    let app = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Body| async move {
            bucket.answer(method, &uri, &headers, body)
        },
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let db = Arc::new(SqliteStore::open(dir.path().join("store.sqlite")).unwrap());
    let store = S3BlobStore::named(&cfg, db, b"native-test".to_vec(), false)
        .await
        .unwrap();
    let scratch = tempfile::tempdir_in(dir.path()).unwrap();
    let space = store.for_space(&[7; 16]);
    let keys = Keys::open(space, Known::First(0), source, scratch)
        .await
        .unwrap();
    (dir, keys)
}

#[tokio::test]
async fn child_checks_list_one_folder_and_never_misread_a_prefix() {
    for misread_spaces in [false, true] {
        let bucket = Arc::new(Bucket {
            misread_spaces,
            ..Default::default()
        });
        let (_dir, keys) = open(bucket.clone()).await;
        let add = |path: String| {
            let key = format!("{}/{path}", keys.files);
            bucket.objects.lock().unwrap().insert(key, Body::new());
        };
        for i in 0..100 {
            add(format!("other/item-{i}"));
        }
        for i in 0..5 {
            add(format!("plain/item-{i}"));
        }
        for name in ["My report + (é)/a & b.txt", "plain/50% off/x"] {
            add(name.into());
        }
        let count = async |path: &str| {
            bucket.listed.store(0, Ordering::SeqCst);
            let result = keys.confirm_missing(path).await;
            (result, bucket.listed.load(Ordering::SeqCst))
        };
        // Learn once what this provider supports.
        let _ = count("first use").await;
        assert_eq!(count("missing").await, (Ok(()), 0));
        // An unreliable prefix falls back to the closest plain folder.
        let (all, few) = if misread_spaces { (107, 6) } else { (0, 0) };
        assert_eq!(count("not there").await, (Ok(()), all));
        assert_eq!(count("plain/not there").await, (Ok(()), few));
        for folder in ["My report + (é)", "plain/50% off", "plain"] {
            let (result, _) = count(folder).await;
            assert_eq!(result, Err(Failure::Collision), "{folder}");
        }
        assert_eq!(
            keys.wire.exact_prefixes.get().copied(),
            Some(!misread_spaces),
            "the probe decides"
        );
        assert!(
            !bucket
                .objects
                .lock()
                .unwrap()
                .keys()
                .any(|k| k.contains("/checks/")),
            "no probe is left behind"
        );
    }
}

#[test]
fn unusable_keys_never_hide_or_remove_their_neighbors() {
    let prefix = Path::from("team");
    let mut listing = Listing::default();
    for (path, etag, is_dir) in [
        ("a", Some("\"1\""), false),
        ("a/b", Some("\"2\""), false),
        ("bad\\name/x", Some("\"3\""), false),
        ("docs/bad\\name", Some("\"4\""), false),
        ("docs/ok", Some("\"5\""), false),
        ("odd/bad\\name", Some("\"6\""), false),
        ("untagged", None, false),
        ("docs", None, true),
        ("empty", None, true),
    ] {
        let object = Object {
            key: format!("team/{path}"),
            size: 1,
            tag: etag.map(str::to_owned),
        };
        insert(&mut listing, &prefix, object, is_dir, None).unwrap();
    }
    listing.prune();
    assert_eq!(
        listing.files.keys().collect::<Vec<_>>(),
        ["docs", "docs/ok", "empty", "odd"]
    );
    assert_eq!(
        listing.problems.issues().collect::<Vec<_>>(),
        [
            ("a", Failure::Collision),
            ("bad\\name/x", Failure::Name),
            ("docs/bad\\name", Failure::Name),
            ("odd/bad\\name", Failure::Name),
            ("untagged", Failure::Unsupported),
        ]
    );
    assert!(listing.unnamed.contains("\"4\""));
    assert!(listing.complete().is_err());
}

impl Bucket {
    fn with(page: Option<usize>, keys: &[(&str, &'static str)]) -> Arc<Self> {
        let objects = keys
            .iter()
            .map(|(key, body)| ((*key).to_owned(), Body::from_static(body.as_bytes())))
            .collect();
        Arc::new(Self {
            objects: Mutex::new(objects),
            page,
            ..Default::default()
        })
    }

    fn has(&self, key: &str) -> bool {
        self.objects.lock().unwrap().contains_key(key)
    }

    fn put(&self, key: &str, body: &'static str) {
        let mut objects = self.objects.lock().unwrap();
        objects.insert(key.into(), Body::from_static(body.as_bytes()));
    }
}

fn names(listing: &Listing) -> Vec<(&str, bool)> {
    let files = listing.files.iter();
    files.map(|(path, r)| (path.as_str(), r.folder)).collect()
}

#[tokio::test]
async fn console_folders_import_as_folders() {
    // Every page boundary has to give the same tree.
    for page in [None, Some(1), Some(2)] {
        let bucket = Bucket::with(
            page,
            &[
                ("studio/archive/", ""),
                ("studio/archive/Empty/", ""),
                ("studio/archive/Reports/", ""),
                ("studio/archive/Reports/2024 + (é) & co/", ""),
                ("studio/archive/Reports/x.pdf", "report"),
                ("studio/archive/none.txt", ""),
                ("studio/archive-other/y", "outside"),
            ],
        );
        let (_dir, keys) = open_at(bucket.clone(), Some("studio/archive")).await;
        let watch = Watch::default();
        bucket.outages.store(1, Ordering::SeqCst);
        let listing = keys.list(Some(&watch)).await.unwrap();
        assert!(listing.is_complete());
        assert_eq!(
            names(&listing),
            [
                ("Empty", true),
                ("Reports", true),
                ("Reports/2024 + (é) & co", true),
                ("Reports/x.pdf", false),
                // An empty file is not a folder without the slash.
                ("none.txt", false),
            ]
        );
        let tally = watch.tally();
        assert_eq!((tally.files, tally.folders, tally.bytes), (2, 3, 6));
        for path in ["Reports/x.pdf", "none.txt"] {
            keys.read(path, &listing.files[path]).await.unwrap();
        }
    }
}

#[tokio::test]
async fn unusable_keys_are_reported_beside_a_usable_tree() {
    let bucket = Bucket::with(
        Some(3),
        &[
            ("team//x", "leading"),
            ("team/x", "ordinary"),
            ("team/docs//deep", "double"),
            ("team/docs/../up", "relative"),
            ("team/docs/ok", "fine"),
            ("team/docs/line\rbreak", "control"),
            ("team/gone//", ""),
            ("team/payload/", "not a folder marker"),
            ("team/payload/inside", "fine too"),
            ("team/spaced/ ", ""),
            ("team/both", "a file"),
            ("team/both/", ""),
        ],
    );
    let (_dir, keys) = open_at(bucket.clone(), Some("team")).await;
    let listing = keys.list(None).await.unwrap();
    assert_eq!(
        names(&listing),
        [
            ("docs", true),
            ("docs/ok", false),
            ("gone", true),
            ("payload", true),
            ("payload/inside", false),
            ("spaced", true),
            // Trailing whitespace belongs to the name.
            ("spaced/ ", false),
            ("x", false),
        ]
    );
    assert_eq!(
        listing.problems.issues().collect::<Vec<_>>(),
        [
            ("/x", Failure::Name),
            ("both", Failure::Collision),
            ("docs/../up", Failure::Name),
            ("docs//deep", Failure::Name),
            ("docs/line\\rbreak", Failure::Name),
            ("gone//", Failure::Name),
            ("payload/", Failure::Unsupported),
        ]
    );
    // Folders holding something unusable are never taken for empty ones.
    for folder in ["docs", "gone", "payload"] {
        assert!(listing.problems.below(folder), "{folder}");
        assert!(!listing.problems.covers(folder), "{folder}");
        let expected = (&listing.files[folder], [0; 32]);
        let removed = keys.change(folder, Some(expected), None).await;
        assert_eq!(removed, Err(Failure::Changed), "{folder}");
    }
    assert!(bucket.has("team/payload/"));
    // A renamed file can be recognized, an empty marker says nothing.
    assert!(listing.unnamed.contains(&tag(&"double".into())));
    assert!(!listing.unnamed.contains(&tag(&Body::new())));
    // An import needs the complete tree and names the reason.
    let review = keys.list(Some(&Watch::default())).await;
    assert_eq!(review, Err(Failure::Name));
    // Contents in the marker of the root are not skipped in silence.
    bucket.put("team/", "unexpected");
    let listing = keys.list(None).await.unwrap();
    let issues: Vec<_> = listing.problems.issues().collect();
    assert_eq!(issues[0], ("/", Failure::Unsupported));
}

#[tokio::test]
async fn only_an_empty_private_marker_can_yield_to_a_file() {
    let bucket = Bucket::with(Some(2), &[]);
    let (_dir, keys) = open_at(bucket.clone(), Some("team")).await;
    let private = |path| format!("{}/{path}", keys.dirs);
    for path in ["ok", "public", "child", "nested", "bad", "changed", "late"] {
        keys.mkdir(path).await.unwrap();
        bucket.put(&format!("team/{path}"), "data");
    }
    bucket.put("team/public/", "");
    bucket.put("team/child/sub", "child");
    bucket.put(&private("nested/sub"), "");
    bucket.put(&private("bad"), "unexpected");
    let listing = keys.list(None).await.unwrap();
    for path in ["public", "child", "nested", "bad"] {
        assert!(listing.problems.covers(path), "{path}");
        assert!(!listing.markers.contains_key(path));
        assert!(bucket.has(&private(path)));
    }
    assert!(!listing.is_complete());
    // A concurrent change between listing and the point check must
    // prevent retirement, even if it only added a child.
    bucket.put("team/late/new", "new");
    bucket.put(&private("changed"), "updated");
    for path in ["ok", "late", "changed"] {
        let item = &listing.files[path];
        let tag = &listing.markers[path];
        assert!(!item.folder);
        if path == "ok" {
            keys.confirm(path, Some(item), Some(tag), false)
                .await
                .unwrap();
            assert!(bucket.has(&private(path)));
        }
        let result = keys.confirm(path, Some(item), Some(tag), true).await;
        assert_eq!(result.is_ok(), path == "ok", "{path}: {result:?}");
        assert_eq!(bucket.has(&private(path)), path != "ok");
        assert!(bucket.has(&format!("team/{path}")));
    }
}

#[tokio::test]
async fn removing_a_folder_removes_its_marker_and_nothing_else() {
    let bucket = Bucket::with(
        None,
        &[
            ("team/", ""),
            ("team/Old files (1)/", ""),
            ("team/Old files (1)-2/", ""),
            ("team/full/", ""),
            ("team/full/new", "just added"),
        ],
    );
    let (_dir, keys) = open_at(bucket.clone(), Some("team")).await;
    let folder = directory();
    let remove = async |path| keys.change(path, Some((&folder, [0; 32])), None).await;
    // The marker alone means that the name is in use.
    for path in ["Old files (1)", "full"] {
        assert_eq!(keys.confirm_missing(path).await, Err(Failure::Collision));
        assert_eq!(keys.mkdir(path).await, Err(Failure::Collision));
    }
    assert_eq!(remove("full").await, Err(Failure::Changed));
    assert_eq!(remove("Old files (1)").await, Ok(None));
    assert_eq!(keys.confirm_missing("Old files (1)").await, Ok(()));
    let listing = keys.list(None).await.unwrap();
    assert_eq!(
        names(&listing),
        [
            ("Old files (1)-2", true),
            ("full", true),
            ("full/new", false)
        ]
    );
    assert!(bucket.has("team/") && bucket.has("team/full/"));

    // Someone replaced the marker after it was listed.
    let key = keys.files.clone().join("full");
    let stale = tag(&Body::from_static(b"earlier"));
    let removed = keys.wire.remove_marker(&key, &stale).await;
    assert_eq!(removed, Err(Failure::Changed));
    assert!(bucket.has("team/full/"));

    // Sync's own marker and a foreign one can exist for the same folder.
    keys.mkdir("mine").await.unwrap();
    bucket.put("team/mine/", "");
    assert_eq!(remove("mine").await, Ok(None));
    assert!(!keys.list(None).await.unwrap().files.contains_key("mine"));
}

#[tokio::test]
async fn an_incomplete_listing_is_never_an_empty_tree() {
    let bucket = Bucket::with(None, &[("team/a", "1")]);
    let (_dir, keys) = open_at(bucket.clone(), Some("team")).await;
    const ROW: &str = "<ListBucketResult><Contents><Key>team/a</Key><Size>1</Size></Contents>";
    for document in [
        "",
        "<html><body>Sign in</body></html>",
        "<Error><Code>SlowDown</Code></Error>",
        "<ListBucketResult>",
        ROW,
        "<ListBucketResult/><ListBucketResult/>",
        "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
        "<ListBucketResult><Contents><Size>1</Size></Contents></ListBucketResult>",
        "<ListBucketResult><Contents><Key>elsewhere/a</Key><Size>1</Size></Contents></ListBucketResult>",
        // The same page over and over.
        "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>1</NextContinuationToken></ListBucketResult>",
    ] {
        *bucket.broken.lock().unwrap() = Some(document);
        assert_eq!(
            keys.list(None).await,
            Err(Failure::Incomplete),
            "{document}"
        );
        let missing = keys.confirm_missing("b").await;
        assert_eq!(missing, Err(Failure::Incomplete), "{document}");
    }
    *bucket.broken.lock().unwrap() = None;
    assert_eq!(names(&keys.list(None).await.unwrap()), [("a", false)]);
}

#[test]
fn listed_keys_are_read_exactly() {
    let page = raw::parse(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<s3:ListBucketResult xmlns:s3=\"x\">
          <s3:Prefix> a/ </s3:Prefix><s3:Extra><s3:Key>no</s3:Key></s3:Extra>
          <s3:Contents>
            <s3:Key> a/&amp;&#x20;&#8364;<![CDATA[<b>&amp;]]>/ </s3:Key>
            <s3:Owner><s3:ID>me</s3:ID></s3:Owner><s3:Size> 7 </s3:Size>
            <s3:ETag>&quot;1&quot;</s3:ETag>
          </s3:Contents>
          <s3:Contents><s3:Size>0</s3:Size><s3:Key>a/</s3:Key></s3:Contents>
          <s3:NextContinuationToken/><s3:IsTruncated>false</s3:IsTruncated>
        </s3:ListBucketResult>\n"
            .as_bytes(),
    )
    .unwrap();
    let object = |key: &str, size, tag: Option<&str>| Object {
        key: key.into(),
        size,
        tag: tag.map(Into::into),
    };
    assert_eq!(
        page.objects,
        [
            object(" a/& \u{20ac}<b>&amp;/ ", 7, Some("\"1\"")),
            object("a/", 0, None),
        ]
    );
    assert_eq!(page.next, None);
}
