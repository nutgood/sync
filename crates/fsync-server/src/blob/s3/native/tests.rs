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
    /// Reads the plus sign of an encoded space literally.
    literal_plus: bool,
    listed: AtomicUsize,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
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
            let query = if self.literal_plus {
                query.replace('+', "%2B")
            } else {
                query.to_owned()
            };
            let prefix = reqwest::Url::parse(&format!("http://bucket/?{query}"))
                .unwrap()
                .query_pairs()
                .find(|(k, _)| k == "prefix")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            let rows: Vec<_> = objects
                .iter()
                .filter(|(key, _)| key.starts_with(&prefix))
                .map(|(key, body)| {
                    format!(
                        "<Contents><Key>{}</Key><LastModified>2024-01-01T00:00:00.000Z</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",
                        escape(key),
                        tag(body),
                        body.len()
                    )
                })
                .collect();
            self.listed.fetch_add(rows.len(), Ordering::SeqCst);
            return format!(
                "<?xml version=\"1.0\"?><ListBucketResult><IsTruncated>false</IsTruncated>{}</ListBucketResult>",
                rows.concat()
            )
            .into_response();
        }
        let path = Path::from_url_path(uri.path()).unwrap();
        let key = path.as_ref().strip_prefix("sync-test/").unwrap().to_owned();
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
    let keys = Keys::open(store.for_space(&[7; 16]), None, None, scratch)
        .await
        .unwrap();
    (dir, keys)
}

#[tokio::test]
async fn child_checks_list_one_folder_and_never_misread_a_prefix() {
    for literal_plus in [false, true] {
        let bucket = Arc::new(Bucket {
            literal_plus,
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
        let (all, few) = if literal_plus { (107, 6) } else { (0, 0) };
        assert_eq!(count("not there").await, (Ok(()), all));
        assert_eq!(count("plain/not there").await, (Ok(()), few));
        for folder in ["My report + (é)", "plain/50% off", "plain"] {
            let (result, _) = count(folder).await;
            assert_eq!(result, Err(Failure::Collision), "{folder}");
        }
        assert_eq!(
            keys.wire.exact_prefixes.get().copied(),
            Some(!literal_plus),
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
