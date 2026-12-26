use super::*;
use crate::{Config, DatabaseConfig, SqliteStore};
use object_store::memory::InMemory;
use std::path::PathBuf;

fn config() -> S3Config {
    S3Config {
        bucket: "sync-test".into(),
        prefix: "test/v1".into(),
        auth: S3Auth::Files,
        access_key_id_file: Some("access".into()),
        secret_access_key_file: Some("secret".into()),
        ..Default::default()
    }
}

fn memory_db() -> (tempfile::TempDir, Arc<dyn MetaStore>) {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteStore::open(dir.path().join("store.sqlite")).unwrap();
    (dir, Arc::new(db))
}

#[test]
fn s3_rejects_unsafe_or_incomplete_configuration() {
    let mut cfg = config();
    cfg.validate().unwrap();
    cfg.allow_http = true;
    for endpoint in [
        "http://store.example.org",
        "http://localhost.example.org",
        "https://id:secret@store.example.org",
        "https://store.example.org/bucket",
        "https://store.example.org?a=1",
        "http://[::2]",
    ] {
        cfg.endpoint = Some(endpoint.into());
        assert!(cfg.validate().is_err(), "{endpoint}");
        assert!(!format!("{cfg:?}").contains(endpoint));
    }
    cfg.endpoint = Some("http://127.0.0.1:9000".into());
    cfg.validate().unwrap();
    cfg.allow_http = false;
    assert!(cfg.validate().is_err());
    cfg.endpoint = None;
    for bad in [
        "",
        "foo/../bar",
        "bucket//bar",
        ".",
        "../",
        "//",
        "a%2fb",
        "a\\b",
        "a?b",
    ] {
        cfg.prefix = bad.into();
        assert!(cfg.validate().is_err(), "{bad}");
    }
    cfg.prefix = "sync".into();
    cfg.auth = S3Auth::Instance;
    assert!(cfg.validate().is_err());
    cfg.auth = S3Auth::Files;
    cfg.secret_access_key_file = None;
    assert!(cfg.validate().is_err());
    let mut optional = None;
    S3Config::apply_env(&mut optional, |k| {
        (k == "AWS_ROLE_ARN").then(|| "arn".into())
    })
    .unwrap();
    assert!(optional.is_none());
    S3Config::apply_env(&mut optional, |k| match k {
        "FSYNC_S3_BUCKET" => Some("test-app".into()),
        "FSYNC_S3_AUTH" => Some("web-identity".into()),
        "AWS_ROLE_ARN" => Some("arn".into()),
        "AWS_WEB_IDENTITY_TOKEN_FILE" => Some("projected".into()),
        _ => None,
    })
    .unwrap();
    optional.as_ref().unwrap().validate().unwrap();
    let mut c = Config {
        s3: optional,
        ..Default::default()
    };
    assert!(c.validate().is_err());
    c.database.url = Some("postgresql://localhost/db".into());
    c.require_nfs = true;
    assert!(c.validate().is_err());
    c.require_nfs = false;
    c.validate().unwrap();
}

async fn check_operations(s: &dyn BlobStore) {
    let key = BlobKey(crate::ids::random_bytes().unwrap());
    assert_eq!(s.len(key).await.unwrap(), None);
    assert!(matches!(
        s.get_range(key, 0, 2).await,
        Err(BlobError::NotFound)
    ));
    s.check().await.unwrap();
    let bytes = Bytes::from_static(b"only encrypted bytes go here");
    let (a, b) = tokio::join!(s.put(key, bytes.clone()), s.put(key, bytes.clone()));
    a.unwrap();
    b.unwrap();
    assert_eq!(s.len(key).await.unwrap(), Some(bytes.len() as u64));
    assert!(s.put(key, Bytes::from(vec![1; bytes.len()])).await.is_err());
    assert_eq!(s.get_range(key, 5, 9).await.unwrap(), &bytes[5..14]);
    assert_eq!(
        s.get_range(key, 0, bytes.len() as u64).await.unwrap(),
        bytes
    );
    assert!(
        s.get_range(key, bytes.len() as u64, 0)
            .await
            .unwrap()
            .is_empty()
    );
    for (offset, len) in [(u64::MAX, 1), (100, 0), (26, 10), (101, 1)] {
        assert!(matches!(
            s.get_range(key, offset, len).await,
            Err(BlobError::Range)
        ));
    }
    s.delete(key).await.unwrap();
    s.delete(key).await.unwrap();
    assert_eq!(s.len(key).await.unwrap(), None);
}

#[tokio::test]
async fn immutable_objects_ranges_and_idempotent_deletion() {
    let (_dir, db) = memory_db();
    let s = S3BlobStore::attach(&config(), db, Arc::new(InMemory::new()))
        .await
        .unwrap();
    check_operations(&s).await;
}

#[tokio::test]
async fn concurrent_first_attach_and_marker_loss() {
    let (_dir, db) = memory_db();
    let cfg = config();
    let store = Arc::new(InMemory::new());
    let (a, b) = tokio::join!(
        S3BlobStore::attach(&cfg, db.clone(), store.clone()),
        S3BlobStore::attach(&cfg, db.clone(), store.clone())
    );
    let first = a.unwrap();
    assert_eq!(first.identity, b.unwrap().identity);
    let (_other, other) = memory_db();
    assert!(
        S3BlobStore::attach(&cfg, other.clone(), store.clone())
            .await
            .is_err()
    );
    assert!(
        run_read(other, |tx| tx.get(Table::Host, volume::ID))
            .await
            .unwrap()
            .is_none()
    );
    let different = S3Config {
        prefix: "other".into(),
        ..cfg.clone()
    };
    assert!(
        S3BlobStore::attach(&different, db.clone(), store.clone())
            .await
            .is_err()
    );
    let marker = first.prefix.clone().join(MARKER);
    store.delete(&marker).await.unwrap();
    assert!(first.check().await.is_err());
    assert!(
        S3BlobStore::attach(&cfg, db.clone(), store.clone())
            .await
            .is_err()
    );
    assert!(matches!(
        store.head(&marker).await,
        Err(Error::NotFound { .. })
    ));
    store
        .put(&marker, vec![9; first.identity.len()].into())
        .await
        .unwrap();
    assert!(first.check().await.is_err());
    assert!(
        S3BlobStore::attach(&cfg, db.clone(), store.clone())
            .await
            .is_err()
    );
    store
        .put(&marker, first.identity.clone().into())
        .await
        .unwrap();
    first.check().await.unwrap();
    run_write(db, |tx| tx.delete(Table::Host, volume::ID))
        .await
        .unwrap();
    assert!(first.check().await.is_err());
}

#[tokio::test]
async fn interrupted_first_attach_only_resumes_at_original_destination() {
    let cfg = config();
    let scope = blake3::hash(b"\nus-east-1\nsync-test\ntest/v1");
    let id = [0x7a; 32];
    for put_done in [false, true] {
        let (_temp, db) = memory_db();
        let store = Arc::new(InMemory::new());
        let pending = [PENDING, scope.as_bytes(), &id].concat();
        run_write(db.clone(), move |tx| {
            tx.put(Table::Host, volume::ID, &pending)
        })
        .await
        .unwrap();
        let other = S3Config {
            prefix: "other".into(),
            ..cfg.clone()
        };
        assert!(
            S3BlobStore::attach(&other, db.clone(), store.clone())
                .await
                .is_err()
        );
        assert!(store.list(None).next().await.is_none());
        if put_done {
            store
                .put(
                    &Path::from("test/v1/sync-volume"),
                    [TAG, &id].concat().into(),
                )
                .await
                .unwrap();
        }
        let a = S3BlobStore::attach(&cfg, db.clone(), store.clone())
            .await
            .unwrap();
        a.check().await.unwrap();
        assert_eq!(a.identity, [TAG, &id].concat());
        assert!(
            S3BlobStore::attach(&cfg, db.clone(), store.clone())
                .await
                .is_ok()
        );
    }
}

#[test]
fn local_s3_metadata_requires_explicit_consent_and_a_fresh_directory() {
    let temp = tempfile::tempdir().unwrap();
    let mut cfg = Config {
        data_dir: temp.path().to_owned(),
        s3: Some(config()),
        ..Default::default()
    };
    assert!(cfg.validate_metadata().is_err());
    S3Config::apply_env(&mut cfg.s3, |k| {
        (k == "FSYNC_S3_SQLITE").then(|| "true".into())
    })
    .unwrap();
    cfg.validate_metadata().unwrap();
    cfg.cluster = true;
    assert!(cfg.validate_metadata().is_err());
    cfg.cluster = false;
    cfg.database.url = Some("host=localhost dbname=sync".into());
    assert!(cfg.validate_metadata().is_err());
    cfg.database = DatabaseConfig::default();
    std::fs::write(cfg.meta_path(), b"existing").unwrap();
    assert!(volume::check_scratch(&cfg).is_err());
    std::fs::remove_file(cfg.meta_path()).unwrap();
    volume::check_scratch(&cfg).unwrap();
    std::fs::write(cfg.meta_path(), b"paired").unwrap();
    volume::check_scratch(&cfg).unwrap();
    cfg.s3.as_mut().unwrap().sqlite = false;
    assert!(volume::check_scratch(&cfg).is_err());
    assert_eq!(std::fs::read(cfg.meta_path()).unwrap(), b"paired");
}

#[tokio::test]
async fn copied_sqlite_metadata_cannot_fall_back_to_empty_file_storage() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Config {
        data_dir: temp.path().to_owned(),
        ..Default::default()
    };
    let db = Arc::new(SqliteStore::open(cfg.meta_path()).unwrap());
    S3BlobStore::attach(&config(), db, Arc::new(InMemory::new()))
        .await
        .unwrap();
    assert!(crate::open_metadata(&cfg).await.is_err());
    assert!(!cfg.blobs_dir().exists());
}

#[test]
fn scratch_directory_cannot_import_a_file_backend() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Config {
        data_dir: temp.path().to_owned(),
        ..Default::default()
    };
    for entry in ["blobs", "meta.sqlite3", "drive.sqlite3", "postgres-volume"] {
        std::fs::write(temp.path().join(entry), b"x").unwrap();
        assert!(volume::check_scratch(&cfg).is_err(), "{entry}");
        std::fs::remove_file(temp.path().join(entry)).unwrap();
    }
    volume::check_scratch(&cfg).unwrap();
    assert!(cfg.data_dir.join("s3-scratch").exists());
}

// Supply a dedicated, empty test database and prefix. This exercises actual
// signed requests and multiple independent connections to the same storage.
#[tokio::test]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE and FSYNC_TEST_S3_*"]
async fn live_postgres_and_s3() {
    let db = DatabaseConfig {
        url_file: Some(PathBuf::from(
            std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").unwrap(),
        )),
        ..Default::default()
    };
    shared_storage(Config {
        database: db,
        ..Default::default()
    })
    .await;
}

#[cfg(feature = "foundationdb")]
#[tokio::test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE and FSYNC_TEST_S3_*"]
async fn live_foundationdb_and_s3() {
    let mut cfg = Config::default();
    cfg.foundationdb.cluster_file = Some(
        std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
            .unwrap()
            .into(),
    );
    cfg.foundationdb.prefix = Some(hex::encode(crate::ids::random_bytes::<8>().unwrap()));
    cfg.foundationdb
        .wait_for_cluster(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    // A single API can keep blobs on a volume. Multiple APIs must share S3.
    cfg.validate().unwrap();
    let mut cluster = cfg.clone();
    cluster.cluster = true;
    cluster.foundationdb.live_addr = Some("127.0.0.1:7100".parse().unwrap());
    let error = cluster.validate().unwrap_err();
    assert!(error.to_string().contains("requires S3"), "{error}");
    cfg.database.url = Some("host=localhost".into());
    assert!(cfg.validate_metadata().is_err());
    cfg.database = DatabaseConfig::default();
    shared_storage(cfg).await;
}

async fn shared_storage(mut cfg: Config) {
    S3Config::apply_env(&mut cfg.s3, |name| {
        let suffix = name.strip_prefix("FSYNC_S3_")?;
        std::env::var(format!("FSYNC_TEST_S3_{suffix}")).ok()
    })
    .unwrap();
    assert!(cfg.s3.is_some(), "set FSYNC_TEST_S3_BUCKET and credentials");
    let temp = tempfile::tempdir().unwrap();
    cfg.data_dir = temp.path().join("a");
    cfg.validate().unwrap();
    let (_, store) = crate::open_backends(&cfg).await.unwrap();
    check_operations(store.as_ref()).await;
    let mut second = cfg.clone();
    second.data_dir = temp.path().join("b");
    let (_, other) = crate::open_backends(&second).await.unwrap();
    let key = BlobKey(crate::ids::random_bytes().unwrap());
    let bytes = Bytes::from_static(b"read from an independent replica");
    store.put(key, bytes.clone()).await.unwrap();
    assert_eq!(
        other.get_range(key, 0, bytes.len() as u64).await.unwrap(),
        bytes
    );
    other.delete(key).await.unwrap();
    assert_eq!(store.len(key).await.unwrap(), None);
    second.s3.as_mut().unwrap().prefix.push_str("-wrong");
    assert!(crate::open_backends(&second).await.is_err());
    second.s3 = None;
    assert!(crate::open_backends(&second).await.is_err());
}

#[tokio::test]
async fn batch_deletion_keeps_other_generations_and_can_be_disabled() {
    let (_dir, db) = memory_db();
    let store = Arc::new(InMemory::new());
    let cfg = config();
    let s = S3BlobStore::attach(&cfg, db.clone(), store.clone())
        .await
        .unwrap();
    let [a, b, keep] = [1, 2, 3].map(|n| BlobKey([n; 32]));
    for obj in [a, b, keep] {
        s.put(obj, Bytes::from_static(b"data")).await.unwrap();
    }
    let mut deleted = s.bulk_delete().unwrap().delete_many(vec![b, a, b]).await;
    deleted.sort_unstable();
    assert_eq!(deleted, [a, b]);
    assert_eq!(s.len(a).await.unwrap(), None);
    assert_eq!(s.len(b).await.unwrap(), None);
    assert_eq!(s.len(keep).await.unwrap(), Some(4));
    let mut current = Some(cfg);
    S3Config::apply_env(&mut current, |var| {
        (var == "FSYNC_S3_BULK_DELETE").then(|| "false".into())
    })
    .unwrap();
    let s = S3BlobStore::attach(current.as_ref().unwrap(), db, store)
        .await
        .unwrap();
    assert!(s.bulk_delete().is_none());
    s.delete(keep).await.unwrap();
    assert_eq!(s.len(keep).await.unwrap(), None);
}

#[tokio::test]
async fn bulk_deletion_requires_a_complete_receipt() {
    use axum::{Router, routing::post};
    use std::sync::Mutex;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (dir, db) = memory_db();
    let credentials = dir.path().join("dummy");
    std::fs::write(&credentials, "dummy").unwrap();
    let cfg = S3Config {
        endpoint: Some(format!("http://{}", listener.local_addr().unwrap())),
        access_key_id_file: Some(credentials.clone()),
        secret_access_key_file: Some(credentials),
        allow_http: true,
        ..config()
    };
    let store = S3BlobStore {
        native: None,
        objects: Arc::new(cfg.client().await.unwrap()),
        prefix: Path::from(cfg.prefix),
        slots: Arc::new(Semaphore::new(1)),
        volume_key: volume::ID.into(),
        marker: Path::from(MARKER),
        bulk_delete: true,
        db,
        identity: Bytes::new(),
    };
    let receipt = Arc::new(Mutex::new(String::new()));
    let next = receipt.clone();
    let app = Router::new().fallback(post(move || async move { next.lock().unwrap().clone() }));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (a, b) = (BlobKey([1; 32]), BlobKey([2; 32]));
    let (ka, kb) = (store.path(a), store.path(b));
    let da = format!("<Deleted><Key>{ka}</Key></Deleted>");
    let db = format!("<Deleted><Key>{kb}</Key></Deleted>");
    let eb = format!("<Error><Key>{kb}</Key><Code>Denied</Code><Message>denied</Message></Error>");
    let reply = |body: &str| {
        format!(
            r#"<?xml version="1.0"?><DeleteResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">{body}</DeleteResult>"#
        )
    };
    for (case, body, expected) in [
        ("reordered", reply(&format!("{db}{da}")), vec![a, b]),
        ("partial failure", reply(&format!("{eb}{da}")), vec![a]),
        ("omission", reply(&da), vec![]),
        ("quiet", reply(""), vec![]),
        ("duplicate", reply(&format!("{da}{db}{db}")), vec![]),
        ("overlap", reply(&format!("{da}{db}{eb}")), vec![]),
        (
            "foreign",
            reply(&format!("{da}{db}<Deleted><Key>other</Key></Deleted>")),
            vec![],
        ),
        (
            "wrong root",
            format!("<Unexpected>{da}{db}</Unexpected>"),
            vec![],
        ),
        (
            "trailing root",
            format!("{}<Extra/>", reply(&format!("{da}{db}"))),
            vec![],
        ),
        ("truncated", format!("<DeleteResult>{da}{db}"), vec![]),
        (
            "oversize",
            reply(&format!("{da}{db}{}", " ".repeat(2 * 1024 * 1024))),
            vec![],
        ),
    ] {
        *receipt.lock().unwrap() = body;
        let mut done = store.bulk_delete().unwrap().delete_many(vec![a, b]).await;
        done.sort_unstable();
        assert_eq!(done, expected, "{case}");
    }
    task.abort();
}
