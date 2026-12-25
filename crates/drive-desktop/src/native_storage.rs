//! A disposable Drive server, its bundled desktop worker and a separate
//! S3 writer. The desktop only receives the HTTP origin and a test identity.
use super::*;
use fsync_client::{Confidentiality, Space, Sync};
use fsync_server::blob::S3Config;
use futures::TryStreamExt;
use object_store::{
    ObjectStore, ObjectStoreExt,
    aws::{AmazonS3, AmazonS3Builder},
    path::Path as ObjectPath,
};
use std::path::PathBuf;
use tokio::{
    io::{AsyncWriteExt, Lines},
    process::{Child, ChildStdout},
    time::{Instant, sleep},
};

const FILE: &str = "Reports/April.txt";
const PRIVATE_NAME: &str = "Personal-notebook.txt";
const PRIVATE_BYTES: &[u8] = b"confidential notebook entry only for the original devices";
const WAIT: Duration = Duration::from_secs(65);

struct Bucket {
    store: AmazonS3,
    prefix: String,
}

impl Bucket {
    fn configure(base: &Path) -> Self {
        let mut s3 = None;
        S3Config::apply_env(&mut s3, |name| {
            let suffix = name.strip_prefix("FSYNC_S3_")?;
            env::var(format!("FSYNC_TEST_S3_{suffix}")).ok()
        })
        .unwrap();
        let mut config = s3.expect("run scripts/demo-space-storage.py");
        assert_eq!(config.bucket, "drill-test", "use only a test bucket");
        assert_eq!(config.prefix, "testing", "use only a test prefix");
        config.prefix = format!("testing/desktop-{}", hex::encode(random::<16>().unwrap()));
        config.sqlite = false; // the named pool has no stand-alone database
        let secret = |path: &Option<PathBuf>| {
            fs::read_to_string(path.as_ref().unwrap())
                .unwrap()
                .trim()
                .to_owned()
        };
        let store = AmazonS3Builder::new()
            .with_endpoint(config.endpoint.as_ref().unwrap())
            .with_bucket_name(&config.bucket)
            .with_region(&config.region)
            .with_allow_http(config.allow_http)
            .with_access_key_id(secret(&config.access_key_id_file))
            .with_secret_access_key(secret(&config.secret_access_key_file))
            .build()
            .unwrap();
        let definition = format!(
            r#"[defaults]
plaintext = {{ pool = "demo", layout = "native" }}
e2ee = {{ pool = "demo", layout = "native" }}
[pools.demo]
driver = "s3"
[pools.demo.config]
{}"#,
            toml::to_string(&config).unwrap()
        );
        fs::write(base.join("storage.toml"), definition).unwrap();
        Self {
            store,
            prefix: config.prefix,
        }
    }

    fn key(&self, space: &Space, name: &str) -> ObjectPath {
        ObjectPath::parse(format!(
            "{}/spaces/{}/files/{name}",
            self.prefix,
            space.id()
        ))
        .unwrap()
    }

    async fn get(&self, key: &ObjectPath) -> Vec<u8> {
        self.store
            .get(key)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec()
    }

    async fn verify_vault(&self, vault: &Space) {
        let node = vault
            .node(&format!("/{PRIVATE_NAME}"))
            .await
            .unwrap()
            .unwrap();
        let filename = node.protected_filename().unwrap();
        let key = self.key(vault, &filename);
        let prefix = ObjectPath::parse(format!("{}/spaces/{}", self.prefix, vault.id())).unwrap();
        let mut objects = self.store.list(Some(&prefix));
        let mut seen = 0;
        while let Some(obj) = objects.try_next().await.unwrap() {
            if obj.location.as_ref().contains("/files/") {
                assert_eq!(obj.location, key);
                seen += 1;
            }
            assert!(!obj.location.as_ref().contains(PRIVATE_NAME));
            let wire = self.get(&obj.location).await;
            for needle in [PRIVATE_NAME.as_bytes(), PRIVATE_BYTES] {
                assert!(!wire.windows(needle.len()).any(|window| window == needle));
            }
        }
        assert_eq!(seen, 1);
        let sealed = self.get(&key).await;
        let mut verified = Vec::new();
        node.read_protected_to(&sealed, &mut verified)
            .await
            .unwrap();
        assert_eq!(verified, PRIVATE_BYTES);
    }
}

async fn start(base: &Path, previous: Option<&str>) -> (Child, String, Option<String>) {
    let address = previous
        .map(|origin| origin.strip_prefix("http://").unwrap())
        .unwrap_or("127.0.0.1:0");
    let mut child = isolated("DRIVE_BIN")
        .arg("--data")
        .arg(base.join("server"))
        .arg("--web")
        .arg(base.join("web"))
        .args(["--listen", address])
        .env("FSYNC_ALLOW_PLAINTEXT", "true")
        .env("FSYNC_PLAINTEXT_LOGIN", "false")
        .env("FSYNC_HOME_CONFIDENTIALITY", "plaintext")
        .env("FSYNC_STORAGE_FILE", base.join("storage.toml"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    loop {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("disposable test server exited");
        if let Some(origin) = previous {
            if line.contains("listening at") && line.contains(origin) {
                return (child, origin.to_owned(), None);
            }
        } else if let Some((origin, code)) = line.split_once("/#setup=") {
            assert!(origin.starts_with("http://127.0.0.1:"));
            return (child, origin.to_owned(), Some(code.to_owned()));
        }
    }
}

struct Desktop {
    child: Child,
    output: Lines<BufReader<ChildStdout>>,
    status: Value,
    items: Vec<Value>,
    next: u64,
}

impl Desktop {
    async fn open(base: &Path, key: &str) -> Self {
        let mut child = isolated("DRIVE_DESKTOP_BIN")
            .arg(base.join("Mac"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut mac = Self {
            child,
            output,
            status: Value::Null,
            items: Vec::new(),
            next: 0,
        };
        mac.call("unlock", json!({"key":key,"label":"Studio Mac"}))
            .await;
        mac
    }

    async fn call(&mut self, action: &str, mut args: Value) -> Value {
        self.next += 1;
        args["id"] = json!(self.next);
        args["action"] = json!(action);
        let mut bytes = serde_json::to_vec(&args).unwrap();
        bytes.push(b'\n');
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&bytes)
            .await
            .unwrap();
        loop {
            let line = self
                .output
                .next_line()
                .await
                .unwrap()
                .expect("desktop exited");
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["event"] == "status" {
                self.status = value;
            } else if value["event"] == "library" {
                if value["first"] == true {
                    self.items.clear();
                }
                self.items
                    .extend_from_slice(value["items"].as_array().unwrap());
            } else if value["id"] == self.next {
                assert!(value["error"].is_null(), "{action}: {}", value["error"]);
                return value["result"].clone();
            }
        }
    }

    async fn poll(&mut self, label: &str, done: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            self.call("activity", json!({})).await;
            if done(&self.status) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{label} timed out in {} / {} with {} pending: {}",
                self.status["phase"],
                self.status["state"],
                self.status["pending"],
                self.status["detail"]
            );
            sleep(Duration::from_millis(200)).await;
        }
    }

    async fn close(mut self) {
        drop(self.child.stdin.take());
        let status = timeout(Duration::from_secs(12), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
    }
}

async fn published(space: &Space) {
    let deadline = Instant::now() + WAIT;
    loop {
        space.flush().await.unwrap();
        let status = space.storage_status().await.unwrap();
        if status.state == fsync_client::Publication::Published
            && status.published == Some(status.head)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "publication stalled: {:?}, {:?}",
            status.state,
            status.reason
        );
        sleep(Duration::from_millis(300)).await;
    }
}

async fn provision(owner: &Sync, bucket: &Bucket) -> (Space, Space) {
    let home = owner
        .home(client::HOME, Confidentiality::Plaintext)
        .await
        .unwrap();
    assert_eq!(home.confidentiality().unwrap(), Confidentiality::Plaintext);
    let vault = owner
        .create_space_with_confidentiality("Vault", Confidentiality::E2ee)
        .await
        .unwrap();
    home.put(
        &format!("/{FILE}"),
        PutSource::Bytes(b"Initial proposal".to_vec()),
        Default::default(),
    )
    .await
    .unwrap();
    vault
        .put(
            &format!("/{PRIVATE_NAME}"),
            PutSource::Bytes(PRIVATE_BYTES.to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
    owner.flush().await.unwrap();
    home.enable_native().await.unwrap();
    published(&home).await;
    published(&vault).await;
    assert_eq!(
        bucket.get(&bucket.key(&home, FILE)).await,
        b"Initial proposal"
    );
    bucket.verify_vault(&vault).await;
    println!("Verified the plaintext S3 home and the encrypted vault on the same account.");
    (home, vault)
}

async fn run_storage() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let folder = base.join("Drive");
    let path = folder.join(FILE);
    let web = base.join("web");
    fs::create_dir_all(web.join("assets")).unwrap();
    fs::write(
        web.join("index.html"),
        r#"<meta name="sync-api" content="">"#,
    )
    .unwrap();
    let bucket = Bucket::configure(&base);
    let (mut server, api, invite) = start(&base, None).await;
    let (owner, user, password, recovery) = signup(&base, &api, &invite.unwrap()).await;
    let (home, vault) = provision(&owner, &bucket).await;
    let report = home.node(&format!("/{FILE}")).await.unwrap().unwrap();
    let key = hex::encode(random::<32>().unwrap());
    let mut mac = Desktop::open(&base, &key).await;
    mac.call("inspect", json!({"drive":api})).await;
    mac.call("password", json!({"username":user,"password":password}))
        .await;
    assert_eq!(mac.status["phase"], "storage");
    mac.call("openReadable", json!({})).await;
    assert_eq!(mac.status["phase"], "device");
    mac.call("recover", json!({"key":recovery})).await;
    mac.call(
        "configure",
        json!({"path":folder, "selection":{"all":true,"exceptions":[]}}),
    )
    .await;
    mac.poll("initial files", |s| {
        s["state"] == "synced" && path.is_file()
    })
    .await;
    assert_eq!(fs::read(&path).unwrap(), b"Initial proposal");
    let vault_root = mac
        .items
        .iter()
        .find(|item| item["path"] == "Vault")
        .unwrap()["id"]
        .clone();
    let vault_info = mac.call("storageStatus", json!({"node":vault_root})).await;
    assert_eq!(vault_info["publication"]["confidentiality"], "e2ee");
    assert_eq!(vault_info["publication"]["space_id"], json!(vault.id()));
    let vault_file = mac
        .items
        .iter()
        .find(|item| item["path"] == format!("Vault/{PRIVATE_NAME}"))
        .unwrap()["id"]
        .clone();
    let copy = base.join("opened-from-vault.txt");
    mac.call("download", json!({"node":vault_file,"destination":copy}))
        .await;
    assert_eq!(fs::read(copy).unwrap(), PRIVATE_BYTES);
    println!("The desktop recovered its keys, opened the vault and verified the original file.");
    for pass in 1..=2 {
        let local = format!("Mac proposal {pass}");
        let external = format!("Archive proposal {pass}");
        let external_key = bucket.key(&home, FILE);
        server.kill().await.unwrap();
        fs::write(&path, &local).unwrap();
        mac.call("changed", json!({})).await;
        mac.poll("durable offline edit", |s| {
            s["pending"].as_u64().is_some_and(|n| n > 0) && s["busy"] == false
        })
        .await;
        mac.close().await;
        println!(
            "Pass {pass} · Stopped Sync, edited on the desktop and quit with an outstanding revision."
        );
        bucket
            .store
            .put(&external_key, external.clone().into_bytes().into())
            .await
            .unwrap();
        server = start(&base, Some(&api)).await.0;
        let deadline = Instant::now() + WAIT;
        loop {
            owner.flush().await.unwrap();
            if report.read_all().await.unwrap() == external.as_bytes() {
                break;
            }
            assert!(Instant::now() < deadline, "external update not imported");
            sleep(Duration::from_millis(300)).await;
        }
        println!(
            "Pass {pass} · Restarted Sync and imported a competing change written directly to the ordinary S3 key."
        );
        mac = Desktop::open(&base, &key).await;
        mac.call("refresh", json!({})).await;
        mac.poll("conflict upload", |s| {
            s["online"] == true && s["busy"] == false && s["pending"] == 0
        })
        .await;
        let versions = mac.call("history", json!({"node":report.id()})).await;
        let heads: Vec<_> = versions["versions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["head"] == true)
            .map(|v| v["id"].clone())
            .collect();
        assert_eq!(heads.len(), 2, "expected the two concurrent versions");
        let mut selected = None;
        let mut found_external = false;
        for (i, version) in heads.iter().enumerate() {
            let dest = base.join(format!("pass-{pass}-{i}.txt"));
            mac.call(
                "download",
                json!({"node":report.id(),"destination":dest,"version":version}),
            )
            .await;
            let text = fs::read_to_string(dest).unwrap();
            if text == local {
                selected = Some(version);
            }
            if text == external {
                found_external = true;
            }
        }
        assert!(found_external);
        let restore = selected.expect("offline version must be preserved");
        println!(
            "Pass {pass} · Downloaded and compared the bytes of both desktop history entries."
        );
        mac.poll("ready to restore", |s| {
            s["busy"] == false && s["pending"] == 0
        })
        .await;
        mac.call(
            "restoreVersion",
            json!({"node":report.id(),"version":restore,"heads":heads}),
        )
        .await;
        mac.poll("restored version", |s| {
            s["busy"] == false && s["pending"] == 0
        })
        .await;
        owner.flush().await.unwrap();
        assert_eq!(report.conflicts().await.unwrap().len(), 1);
        assert_eq!(report.read_all().await.unwrap(), local.as_bytes());
        published(&home).await;
        assert_eq!(bucket.get(&external_key).await, local.as_bytes());
        bucket.verify_vault(&vault).await;
        mac.poll("mirror after restore", |s| {
            s["busy"] == false && fs::read(&path).is_ok_and(|v| v == local.as_bytes())
        })
        .await;
        println!(
            "Pass {pass} · Restored the desktop edit. Drive, the desktop and Reports/April.txt in S3 agree. The vault remains opaque."
        );
    }
    mac.close().await;
    owner.shutdown();
    server.kill().await.unwrap();
}

#[test]
#[ignore = "run scripts/demo-space-storage.py with a fresh RustFS bucket"]
fn native_desktop_s3() {
    fsync_e2e::run_local(async {
        timeout(Duration::from_secs(480), run_storage())
            .await
            .expect("native storage demo timeout");
    });
}
