//! Shared helpers for the HTTP integration tests: an in-process `TestServer`, an HTTP
//! client, and client-side protocol steps built only from the public proto/crypto APIs
//! (account chains, sessions, request MACs).
#![allow(dead_code)]

use fsync_crypto::kem::{KemCiphertext, KemKeyPair};
use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::{SessionTranscript, body_hash, session_key, sign_session};
use fsync_crypto::sig::SigKeyPair;
use fsync_crypto::wrap::KEM_WRAP_LEN;
use fsync_proto::chain::{
    AddKeyBody, ChainBody, ChainEntry, CreateBody, DeviceKeys, EnrollDeviceBody, HolderGrant,
    PrimaryKey, RegisterMachineBody, RemoveDeviceBody, RevokeMachineBody, Signer,
};
use fsync_proto::codec::{Bytes as CBytes, Encode};
use fsync_proto::ids::{self, AccountId, DeviceId, Hash32, KeyId};
use fsync_proto::json::{b64_decode, b64_encode};
use fsync_server::testing::{TestOptions, TestServer};
use reqwest::Method;
use serde_json::{Value, json};

/// A device with fresh keys.
pub struct Dev {
    pub sig: SigKeyPair,
    pub kem: KemKeyPair,
    pub id: [u8; 16],
}

impl Dev {
    pub fn new() -> Dev {
        let sig = SigKeyPair::generate().unwrap();
        let kem = KemKeyPair::generate().unwrap();
        let id = ids::device_id(sig.public_key().as_bytes(), kem.public_key().as_bytes()).0;
        Dev { sig, kem, id }
    }

    pub fn keys(&self, label: &str) -> DeviceKeys {
        DeviceKeys {
            label: label.into(),
            device_id: DeviceId(self.id),
            dkem_public: CBytes(self.kem.public_key().as_bytes().to_vec()),
            dsig_public: CBytes(self.sig.public_key().as_bytes().to_vec()),
        }
    }
}

pub fn fake_kem_wrap() -> CBytes {
    let mut v = vec![0x5a; KEM_WRAP_LEN];
    v[0] = 1;
    CBytes(v)
}

/// A person or machine account as the client knows it.
pub struct Acct {
    pub id: [u8; 32],
    pub email: String,
    pub dev: Dev,
    pub primary: KemKeyPair,
    pub master: Option<SigKeyPair>,
    pub entry0: Vec<u8>,
    pub len: u32,
    pub head: [u8; 32],
}

impl Acct {
    pub fn person(email: &str) -> Acct {
        let dev = Dev::new();
        let primary = KemKeyPair::generate().unwrap();
        let master = SigKeyPair::generate().unwrap();
        let e0 = entry0(&dev, &primary, Some(&master), None);
        let id = ids::account_id_of_bytes(&e0).0;
        Acct {
            id,
            email: email.into(),
            dev,
            primary,
            master: Some(master),
            head: ids::chain_entry_hash(&e0).0,
            entry0: e0,
            len: 1,
        }
    }

    pub fn hex(&self) -> String {
        hex::encode(self.id)
    }

    pub fn primary_key_id(&self) -> KeyId {
        ids::key_id(self.primary.public_key().as_bytes())
    }

    /// Builds entry `len` with `body`, signed by `signer`.
    pub fn entry(&self, body: ChainBody, signer: Signer, key: &SigKeyPair) -> Vec<u8> {
        let mut e = ChainEntry {
            n: self.len,
            sig: CBytes::default(),
            body,
            prev: Hash32(self.head),
            suite: 1,
            signer,
            account_id: AccountId(self.id),
        };
        e.sign(key).unwrap();
        e.to_cbor()
    }

    /// Records an accepted entry.
    pub fn accepted(&mut self, bytes: &[u8]) {
        self.len += 1;
        self.head = ids::chain_entry_hash(bytes).0;
    }
}

/// Entry 0 for a new account.
pub fn entry0(
    dev: &Dev,
    primary: &KemKeyPair,
    master: Option<&SigKeyPair>,
    machine_owner: Option<[u8; 32]>,
) -> Vec<u8> {
    let pp = primary.public_key().as_bytes().to_vec();
    let body = CreateBody {
        device: dev.keys("first"),
        primary: PrimaryKey {
            key_id: ids::key_id(&pp),
            public: CBytes(pp),
        },
        machine_owner: machine_owner.map(AccountId),
        master_public: master.map(|m| CBytes(m.public_key().as_bytes().to_vec())),
        master_kem_public: master.map(|_| {
            CBytes(
                KemKeyPair::generate()
                    .unwrap()
                    .public_key()
                    .as_bytes()
                    .to_vec(),
            )
        }),
    };
    let mut e = ChainEntry {
        n: 0,
        sig: CBytes::default(),
        signer: Signer::Device(DeviceId(dev.id)),
        body: ChainBody::Create(body),
        prev: Hash32::default(),
        suite: 1,
        account_id: AccountId::default(),
    };
    e.sign(&dev.sig).unwrap();
    e.to_cbor()
}

pub fn add_key_body(holder: &[u8; 16]) -> ChainBody {
    let k = KemKeyPair::generate().unwrap();
    let public = k.public_key().as_bytes().to_vec();
    ChainBody::AddKey(AddKeyBody {
        label: "app".into(),
        grants: vec![HolderGrant {
            device_id: DeviceId(*holder),
            wrapped_private: fake_kem_wrap(),
        }],
        key_id: ids::key_id(&public),
        public: CBytes(public),
        recoverable: false,
        wrapped_to_primary: None,
    })
}

pub fn enroll_body(dev: &Dev) -> ChainBody {
    ChainBody::EnrollDevice(EnrollDeviceBody {
        device: dev.keys("second"),
        grants: vec![],
        client_id: "app".into(),
    })
}

pub fn register_machine_body(machine: [u8; 32]) -> ChainBody {
    ChainBody::RegisterMachine(RegisterMachineBody {
        label: "bot".into(),
        account_id: AccountId(machine),
    })
}

pub fn revoke_machine_body(machine: [u8; 32]) -> ChainBody {
    ChainBody::RevokeMachine(RevokeMachineBody {
        account_id: AccountId(machine),
    })
}

pub fn remove_device_body(d: [u8; 16]) -> ChainBody {
    ChainBody::RemoveDevice(RemoveDeviceBody {
        device_id: DeviceId(d),
    })
}

/// An open session.
pub struct Sess {
    pub token: String,
    pub key: SessionKey,
    pub expires_at: String,
}

/// A buffered response.
pub struct R {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub body: Vec<u8>,
}

impl R {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub fn code(&self) -> String {
        self.json()["code"].as_str().unwrap_or("").to_string()
    }

    pub fn header(&self, h: &str) -> Option<String> {
        self.headers.get(h).map(|v| v.to_str().unwrap().to_string())
    }

    /// The `type` of a problem document.
    pub fn problem_type(&self) -> String {
        let v: Value = serde_json::from_slice(&self.body).unwrap();
        v["type"].as_str().unwrap().to_string()
    }

    #[track_caller]
    pub fn expect(&self, status: u16, code: &str) {
        assert_eq!(
            (self.status, self.code().as_str()),
            (status, code),
            "body: {}",
            String::from_utf8_lossy(&self.body)
        );
        if status >= 400 {
            assert_eq!(
                self.header("content-type").as_deref(),
                Some("application/problem+json")
            );
        }
    }

    #[track_caller]
    pub fn ok(&self) -> Value {
        assert!(
            (200..300).contains(&self.status),
            "status {} body {}",
            self.status,
            String::from_utf8_lossy(&self.body)
        );
        self.json()
    }
}

/// The harness: a test server plus an HTTP client.
pub struct H {
    pub srv: TestServer,
    pub http: reqwest::Client,
}

impl H {
    pub async fn start() -> H {
        Self::start_with(TestOptions::default()).await
    }

    pub fn cluster_options() -> TestOptions {
        use fsync_server::{Config, DatabaseConfig, blob::S3Config};
        let mut s3 = None;
        S3Config::apply_env(&mut s3, |name| {
            let suffix = name.strip_prefix("FSYNC_S3_")?;
            std::env::var(format!("FSYNC_TEST_S3_{suffix}")).ok()
        })
        .unwrap();
        let s3 = s3.expect("set FSYNC_TEST_S3_BUCKET and credentials");
        assert!(
            std::env::var("FSYNC_TEST_S3_PREFIX")
                .is_ok_and(|v| !v.trim_matches('/').trim().is_empty())
                && !s3.prefix.is_empty(),
            "supply a disposable FSYNC_TEST_S3_PREFIX"
        );
        let mut cfg = Config {
            cluster: true,
            s3: Some(s3),
            ..Default::default()
        };
        if let Some(path) = std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE") {
            assert!(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").is_none(),
                "select one test backend"
            );
            cfg.foundationdb.cluster_file = Some(path.into());
            cfg.foundationdb.prefix =
                Some(std::env::var("FSYNC_TEST_FDB_PREFIX").expect("supply a fresh FDB subspace"));
        } else {
            cfg.database = DatabaseConfig {
                url_file: Some(
                    std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                        .unwrap()
                        .into(),
                ),
                ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
                ..Default::default()
            };
        }
        TestOptions {
            config: Some(cfg),
            ..Default::default()
        }
    }

    /// Independent listeners, pools and clients against one disposable store.
    pub async fn cluster_pair() -> (H, H) {
        let opts = Self::cluster_options();
        (H::start_with(opts.clone()).await, H::start_with(opts).await)
    }

    pub async fn start_with(opts: TestOptions) -> H {
        let srv = TestServer::start(opts).await;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        H { srv, http }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.srv.url, path)
    }

    pub fn now_ms(&self) -> i64 {
        use fsync_server::Clock;
        self.srv.clock.now_ms()
    }

    pub fn advance_secs(&self, s: u64) {
        self.srv.clock.advance(std::time::Duration::from_secs(s));
    }

    pub async fn send(&self, rb: reqwest::RequestBuilder) -> R {
        let r = rb.send().await.unwrap();
        let status = r.status().as_u16();
        let headers = r.headers().clone();
        let body = r.bytes().await.unwrap().to_vec();
        R {
            status,
            headers,
            body,
        }
    }

    pub async fn get(&self, path: &str) -> R {
        self.send(self.http.get(self.url(path))).await
    }

    pub async fn post_json(&self, path: &str, v: &Value) -> R {
        self.send(self.http.post(self.url(path)).json(v)).await
    }

    /// A Session-level request (S-7.3 headers) with an explicit timestamp.
    pub fn signed_at(
        &self,
        s: &Sess,
        method: Method,
        target: &str,
        body: Vec<u8>,
        ctype: Option<&str>,
        ts: u64,
    ) -> reqwest::RequestBuilder {
        let mac = s
            .key
            .request_mac(method.as_str(), target, &body_hash(&body), ts);
        let mut rb = self
            .http
            .request(method, self.url(target))
            .header("authorization", format!("FSync {}", s.token))
            .header("fsync-timestamp", ts.to_string())
            .header("fsync-mac", b64_encode(&mac));
        if let Some(c) = ctype {
            rb = rb.header("content-type", c);
        }
        rb.body(body)
    }

    pub fn ts(&self) -> u64 {
        (self.now_ms() / 1000) as u64
    }

    pub async fn sreq(
        &self,
        s: &Sess,
        method: Method,
        target: &str,
        body: Vec<u8>,
        ctype: Option<&str>,
    ) -> R {
        let rb = self.signed_at(s, method, target, body, ctype, self.ts());
        self.send(rb).await
    }

    pub async fn sget(&self, s: &Sess, target: &str) -> R {
        self.sreq(s, Method::GET, target, Vec::new(), None).await
    }

    pub async fn sjson(&self, s: &Sess, method: Method, target: &str, v: &Value) -> R {
        self.sreq(
            s,
            method,
            target,
            serde_json::to_vec(v).unwrap(),
            Some("application/json"),
        )
        .await
    }

    pub async fn sdelete(&self, s: &Sess, target: &str) -> R {
        self.sreq(s, Method::DELETE, target, Vec::new(), None).await
    }

    pub async fn scbor(&self, s: &Sess, target: &str, body: Vec<u8>) -> R {
        self.sreq(s, Method::POST, target, body, Some("application/cbor"))
            .await
    }

    /// `POST /v1/accounts/{id}/chain` with an ID token header.
    pub async fn chain_append_idtoken(&self, account: &[u8; 32], token: &str, body: Vec<u8>) -> R {
        self.send(
            self.http
                .post(self.url(&format!("/v1/accounts/{}/chain", hex::encode(account))))
                .header("fsync-id-token", token)
                .header("content-type", "application/cbor")
                .body(body),
        )
        .await
    }

    /// Creates a person account for `email` (POST /v1/accounts).
    pub async fn create_person(&self, email: &str) -> Acct {
        let acct = Acct::person(email);
        self.register(&acct).await;
        acct
    }

    pub async fn register(&self, acct: &Acct) {
        let r = self
            .post_json(
                "/v1/accounts",
                &json!({
                    "id_token": self.srv.issue_id_token(&acct.email),
                    "entry": b64_encode(&acct.entry0),
                    "master_blob": b64_encode(b"wrapped primary key"),
                }),
            )
            .await;
        let v = r.ok();
        assert_eq!(v["account_id"], acct.hex());
    }

    /// `POST /v1/sessions` for (`acct`, `dev`) with an optional ID token. Returns the raw
    /// response.
    pub async fn session_create(
        &self,
        account: &[u8; 32],
        dev: &[u8; 16],
        id_token: Option<String>,
        nonce: [u8; 32],
    ) -> R {
        let mut v = json!({
            "account_id": hex::encode(account),
            "device_id": hex::encode(dev),
            "client_nonce": b64_encode(&nonce),
        });
        if let Some(t) = id_token {
            v["id_token"] = Value::String(t);
        }
        self.post_json("/v1/sessions", &v).await
    }

    /// The device's proof signature for a created session.
    pub fn prove_sig(
        &self,
        account: &[u8; 32],
        dev: &Dev,
        created: &Value,
        nonce: [u8; 32],
    ) -> (String, SessionKey) {
        let ct = KemCiphertext::from_bytes(
            &b64_decode(created["kem_ciphertext"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        let server_nonce: [u8; 32] = b64_decode(created["server_nonce"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let t = SessionTranscript {
            api: &self.srv.url,
            account_id: *account,
            device_id: dev.id,
            kem_ciphertext: &ct,
            client_nonce: nonce,
            server_nonce,
        };
        let sig = sign_session(&dev.sig, &t).unwrap();
        let ss = dev.kem.decapsulate(&ct).unwrap();
        let key = session_key(&ss, account, &dev.id, &nonce, &server_nonce);
        (b64_encode(sig.as_bytes()), key)
    }

    /// Full session establishment (create + prove).
    pub async fn session_for(
        &self,
        account: &[u8; 32],
        dev: &Dev,
        id_token: Option<String>,
    ) -> Sess {
        let nonce: [u8; 32] = rand32();
        let created = self
            .session_create(account, &dev.id, id_token, nonce)
            .await
            .ok();
        let (sig, key) = self.prove_sig(account, dev, &created, nonce);
        let sid = created["session_id"].as_str().unwrap().to_string();
        let r = self
            .post_json(&format!("/v1/sessions/{sid}/prove"), &json!({ "sig": sig }))
            .await;
        let v = r.ok();
        Sess {
            token: v["session_token"].as_str().unwrap().into(),
            key,
            expires_at: v["expires_at"].as_str().unwrap().into(),
        }
    }

    pub async fn session(&self, a: &Acct) -> Sess {
        let t = self.srv.issue_id_token(&a.email);
        self.session_for(&a.id, &a.dev, Some(t)).await
    }

    /// Appends `bytes` with a session and records it.
    pub async fn append(&self, s: &Sess, a: &mut Acct, bytes: Vec<u8>) -> R {
        let r = self
            .scbor(s, &format!("/v1/accounts/{}/chain", a.hex()), bytes.clone())
            .await;
        if r.status == 200 {
            a.accepted(&bytes);
        }
        r
    }

    /// Creates a machine account owned by `owner` (register-machine + POST /v1/accounts).
    pub async fn create_machine(&self, owner: &mut Acct, owner_sess: &Sess) -> Acct {
        let dev = Dev::new();
        let primary = KemKeyPair::generate().unwrap();
        let e0 = entry0(&dev, &primary, None, Some(owner.id));
        let mid = ids::account_id_of_bytes(&e0).0;
        let reg = owner.entry(
            register_machine_body(mid),
            Signer::Device(DeviceId(owner.dev.id)),
            &owner.dev.sig,
        );
        self.append(owner_sess, owner, reg).await.ok();
        let r = self
            .sjson(
                owner_sess,
                Method::POST,
                "/v1/accounts",
                &json!({"kind": "machine", "entry": b64_encode(&e0)}),
            )
            .await;
        assert_eq!(r.ok()["account_id"], hex::encode(mid));
        Acct {
            id: mid,
            email: String::new(),
            dev,
            primary,
            master: None,
            head: ids::chain_entry_hash(&e0).0,
            entry0: e0,
            len: 1,
        }
    }
}

pub fn rand32() -> [u8; 32] {
    fsync_crypto::rng::random32().unwrap()
}

/// Occupies the database's writer until dropped.
pub struct HeldWriter {
    _release: std::sync::mpsc::Sender<()>,
}

impl H {
    pub fn host(&self) -> &str {
        self.srv.url.trim_start_matches("http://")
    }

    /// A signed request on its own connection, which the caller may close at any time.
    /// `headers` are extra header lines.
    pub async fn raw(
        &self,
        s: &Sess,
        method: &str,
        target: &str,
        body: &[u8],
        headers: &str,
    ) -> tokio::net::TcpStream {
        self.raw_part(s, method, target, body, headers, body.len())
            .await
    }

    /// Like [`Self::raw`], sending only the first `sent` bytes of the body.
    pub async fn raw_part(
        &self,
        s: &Sess,
        method: &str,
        target: &str,
        body: &[u8],
        headers: &str,
        sent: usize,
    ) -> tokio::net::TcpStream {
        use tokio::io::AsyncWriteExt;
        let ts = self.ts();
        let mac = s.key.request_mac(method, target, &body_hash(body), ts);
        let mut request = format!(
            "{method} {target} HTTP/1.1\r\nhost: {}\r\nauthorization: FSync {}\r\n\
             fsync-timestamp: {ts}\r\nfsync-mac: {}\r\ncontent-length: {}\r\n{headers}\r\n\r\n",
            self.host(),
            s.token,
            b64_encode(&mac),
            body.len(),
        )
        .into_bytes();
        request.extend_from_slice(&body[..sent]);
        let mut conn = tokio::net::TcpStream::connect(self.host()).await.unwrap();
        conn.write_all(&request).await.unwrap();
        conn
    }

    /// Needs a multi-threaded runtime.
    pub async fn hold_writer(&self) -> HeldWriter {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (started, wait) = tokio::sync::oneshot::channel();
        let mut started = Some(started);
        let meta = self.srv.server().state().meta.clone();
        tokio::spawn(fsync_server::run_write(meta, move |_| {
            if let Some(started) = started.take() {
                let _ = started.send(());
            }
            let _ = released.recv();
            Ok::<_, fsync_server::ApiError>(())
        }));
        wait.await.unwrap();
        HeldWriter { _release: release }
    }
}
