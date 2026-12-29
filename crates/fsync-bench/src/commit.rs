//! Write rate of one space's log (prolly-tree.md PT-11.6 W3, W4; M4).
//!
//! W3 drives the server's batch-append path in process through
//! `fsync_server::testing::commit_batch` (server.md S-16.1, PT-13 S5) on a server built
//! with `Server::new(cfg, ServerDeps::from_config(&cfg))` in a chosen directory (SQLite +
//! local files), with real composite signatures and ops of 256-byte `ct`; also over HTTP
//! on localhost (session request MACs). W4 runs the spec 6.5 client checks (head chain,
//! signature, roles, keyring anchors, device sequence, seen head, epoch) over the
//! committed batches.
//!
//! Accounts, sessions and the space are set up through the real HTTP API with the bundled
//! dev OIDC issuer (S-13.1).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fsync_crypto::kem::{KemCiphertext, KemKeyPair};
use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::{SessionTranscript, body_hash, session_key, sign_session};
use fsync_crypto::sig::{SigKeyPair, SigPublicKey};
use fsync_crypto::wrap::{KEM_WRAP_LEN, SYM_WRAP_LEN};
use fsync_proto::chain::state::AccountState;
use fsync_proto::chain::{ChainBody, ChainEntry, CreateBody, DeviceKeys, PrimaryKey, Signer};
use fsync_proto::codec::{Bytes as CBytes, Encode, from_slice};
use fsync_proto::ids::{
    self, AccountId, DeviceId, HEAD_0, Hash32, Head, MemberId, NodeTag, SpaceId,
};
use fsync_proto::json::{b64_decode, b64_encode};
use fsync_proto::keyring::state::{AtMinChainLen, KeyringState, SignerLookup};
use fsync_proto::keyring::{
    EpochBody, GenesisBody, KeyringBody, KeyringEntry, MemberKind, MemberRecord, MemberWrap, Role,
};
use fsync_proto::log::{
    Batch, BatchError, MAX_BATCH_BYTES, check_anchors, check_device_seq, check_epoch, check_head,
    check_seen, verify_batch_static,
};
use fsync_proto::op::{OpEnvelope, OpPlain};
use fsync_server::{Server, ServerDeps, StaticManifestFetcher, config::Config};
use rayon::prelude::*;
use serde_json::{Value, json};

use crate::BenchError;
use crate::results::{CommitPlan, CommitRec};
use crate::stats::Dist;

/// Bytes of every op's `ct` (PT-11.6 "ops of 256 B"; E-9.4 padding makes 256 the minimum).
pub const OP_CT: usize = 256;

fn srv<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> BenchError + '_ {
    move |e| BenchError::Server(format!("{what}: {e}"))
}

/// Options of the commit benchmark.
#[derive(Clone, Debug)]
pub struct CommitOpts {
    /// Server data directory (created).
    pub dir: PathBuf,
    /// Seconds per point (PT-11.6: 60).
    pub seconds: f64,
    /// Ops per batch (PT-11.6: 1, 16, 256 and the largest batch under 1 MiB).
    pub sizes: Vec<u64>,
    /// Concurrent writer devices (PT-11.6: 1 and 8).
    pub writers: Vec<u64>,
    /// Log prefill for the second round (PT-11.6: 10^6 batches; 0 skips the round).
    pub prefill: u64,
    /// If set, the prefill commits run with the server's data directory moved here (a
    /// tmpfs, where `fsync` is free); the directory is moved back to `dir` before the
    /// second round is measured. The log content is the same either way.
    pub prefill_dir: Option<PathBuf>,
    /// Ops per batch of the HTTP points (PT-11.6: 16 and 256).
    pub http_sizes: Vec<u64>,
    /// Batches verified per point by W4 (capped to bound memory).
    pub verify_cap: usize,
}

/// A device with keys.
struct Dev {
    sig: SigKeyPair,
    kem: KemKeyPair,
    id: [u8; 16],
}

impl Dev {
    fn new() -> Result<Dev, BenchError> {
        let sig = SigKeyPair::generate().map_err(srv("keygen"))?;
        let kem = KemKeyPair::generate().map_err(srv("keygen"))?;
        let id = ids::device_id(sig.public_key().as_bytes(), kem.public_key().as_bytes()).0;
        Ok(Dev { sig, kem, id })
    }
}

/// A person account and its session.
struct Acct {
    id: [u8; 32],
    email: String,
    dev: Dev,
    primary: KemKeyPair,
    entry0: Vec<u8>,
    sess: Option<(String, SessionKey)>,
    device_seq: u64,
}

fn fake_kem_wrap() -> CBytes {
    let mut v = vec![0x5a; KEM_WRAP_LEN];
    v[0] = 1;
    CBytes(v)
}

fn sym(fill: u8) -> [u8; SYM_WRAP_LEN] {
    let mut v = [fill; SYM_WRAP_LEN];
    v[0] = 1;
    v
}

/// Entry 0 of a person account (CreateBody with a master key).
fn entry0(dev: &Dev, primary: &KemKeyPair) -> Result<Vec<u8>, BenchError> {
    let master = SigKeyPair::generate().map_err(srv("keygen"))?;
    let master_kem = KemKeyPair::generate().map_err(srv("keygen"))?;
    let pp = primary.public_key().as_bytes().to_vec();
    let body = CreateBody {
        device: DeviceKeys {
            label: "bench".into(),
            device_id: DeviceId(dev.id),
            dkem_public: CBytes(dev.kem.public_key().as_bytes().to_vec()),
            dsig_public: CBytes(dev.sig.public_key().as_bytes().to_vec()),
        },
        primary: PrimaryKey {
            key_id: ids::key_id(&pp),
            public: CBytes(pp),
        },
        machine_owner: None,
        master_public: Some(CBytes(master.public_key().as_bytes().to_vec())),
        master_kem_public: Some(CBytes(master_kem.public_key().as_bytes().to_vec())),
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
    e.sign(&dev.sig).map_err(srv("sign entry 0"))?;
    Ok(e.to_cbor())
}

/// A running server: the handle, its shutdown trigger and its serve task.
struct Running {
    server: Server,
    shutdown: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

/// The running server plus HTTP client and the benchmark space.
struct Bench {
    run: Option<Running>,
    /// Current data directory.
    dir: PathBuf,
    /// Listen address (kept across [`relocate`](Bench::relocate): `public_url` is signed
    /// into sessions and is the dev issuer's URL).
    addr: std::net::SocketAddr,
    url: String,
    http: reqwest::Client,
    /// Writer devices (writer 0 is the owner).
    accts: Vec<Acct>,
    /// Reader members (tests of spec 6.5 step 3).
    readers: Vec<Acct>,
    space: [u8; 16],
    keyring: Vec<Vec<u8>>,
    /// Batches committed so far (log length).
    seq: u64,
}

fn http_client() -> Result<reqwest::Client, BenchError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(64)
        .build()
        .map_err(srv("http client"))
}

/// Starts a server on `dir` listening on `listener`, with public URL `url`.
async fn open_server(
    dir: &std::path::Path,
    listener: tokio::net::TcpListener,
    url: &str,
) -> Result<Running, BenchError> {
    std::fs::create_dir_all(dir)?;
    let mut cfg = Config {
        listen: listener.local_addr()?,
        public_url: url.into(),
        data_dir: dir.to_path_buf(),
        ..Config::default()
    };
    cfg.oidc.dev_issuer = true;
    cfg.rate_limit.enabled = false;
    cfg.workers.enabled = false;
    cfg.truncation.enabled = false;
    let mut deps = ServerDeps::from_config(&cfg).await.map_err(srv("deps"))?;
    deps.manifests = Arc::new(StaticManifestFetcher::new());
    let server = Server::new(cfg, deps).await.map_err(srv("server"))?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.clone().serve(listener, async move {
        let _ = rx.await;
    }));
    Ok(Running {
        server,
        shutdown: tx,
        task,
    })
}

/// Copies the server data directory `from` into `to` (which must not exist), leaving out
/// SQLite's `-shm` index (rebuilt from the WAL on open).
fn copy_data_dir(from: &std::path::Path, to: &std::path::Path) -> Result<(), BenchError> {
    std::fs::create_dir(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        let dst = to.join(&name);
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_data_dir(&e.path(), &dst)?;
        } else if ty.is_file() && !name.to_string_lossy().ends_with("-shm") {
            std::fs::copy(e.path(), &dst)?;
        }
    }
    Ok(())
}

impl Bench {
    async fn start(
        dir: &std::path::Path,
        writers: usize,
        readers: usize,
    ) -> Result<Bench, BenchError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let url = format!("http://127.0.0.1:{}", addr.port());
        let run = open_server(dir, listener, &url).await?;
        let mut b = Bench {
            run: Some(run),
            dir: dir.to_path_buf(),
            addr,
            url,
            http: http_client()?,
            accts: Vec::new(),
            readers: Vec::new(),
            space: [0; 16],
            keyring: Vec::new(),
            seq: 0,
        };
        for w in 0..writers {
            let a = b.create_person(&format!("writer{w}@bench.example")).await?;
            b.accts.push(a);
        }
        for r in 0..readers {
            let a = b.create_person(&format!("reader{r}@bench.example")).await?;
            b.readers.push(a);
        }
        for w in 0..writers {
            let s = b.session(w).await?;
            b.accts[w].sess = Some(s);
        }
        b.create_space().await?;
        let owner = b.accts[0].id;
        b.set_quota(owner, u64::MAX / 4).await?;
        Ok(b)
    }

    fn server(&self) -> Result<&Server, BenchError> {
        self.run
            .as_ref()
            .map(|r| &r.server)
            .ok_or_else(|| BenchError::Server("server stopped".into()))
    }

    /// Stops the server, moves its data directory to `to` (which must not exist) and
    /// restarts it there on the same address. Checks that the log head survived.
    async fn relocate(&mut self, to: &std::path::Path) -> Result<(), BenchError> {
        if to.exists() {
            return Err(BenchError::Usage(format!(
                "{} already exists",
                to.display()
            )));
        }
        let head = head_at(self, self.seq).await?;
        self.stop_wait().await?;
        // Connections can outlive the server handle briefly (blocking tasks finishing);
        // SQLite removes the WAL when the last one closes, and copying before that could
        // miss its final checkpoint.
        let wal = self.dir.join("meta.sqlite3-wal");
        let t = Instant::now();
        while wal.exists() {
            if t.elapsed() > Duration::from_secs(300) {
                return Err(BenchError::Server(
                    "database still open 300 s after shutdown".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        copy_data_dir(&self.dir, to)?;
        std::fs::remove_dir_all(&self.dir)?;
        self.dir = to.to_path_buf();
        let listener = tokio::net::TcpListener::bind(self.addr).await?;
        self.run = Some(open_server(&self.dir, listener, &self.url).await?);
        // Pooled connections went to the old listener.
        self.http = http_client()?;
        if head_at(self, self.seq).await? != head {
            return Err(BenchError::Check("log head changed by relocation".into()));
        }
        Ok(())
    }

    /// Stops serving and drops the server (closing its database).
    async fn stop_wait(&mut self) -> Result<(), BenchError> {
        if let Some(r) = self.run.take() {
            let _ = r.shutdown.send(());
            r.task
                .await
                .map_err(srv("serve task"))?
                .map_err(srv("serve"))?;
            drop(r.server);
        }
        Ok(())
    }

    fn id_token(&self, email: &str) -> Result<String, BenchError> {
        let d = self
            .server()?
            .state()
            .dev_issuer
            .as_deref()
            .ok_or_else(|| BenchError::Server("dev issuer disabled".into()))?;
        d.mint(
            email,
            fsync_server::oidc_dev::TEST_CLIENT_ID,
            true,
            fsync_server::oidc_dev::ID_TOKEN_TTL_SECS,
            None,
        )
        .map_err(srv("mint id token"))
    }

    async fn post_json(&self, path: &str, v: &Value) -> Result<Value, BenchError> {
        let r = self
            .http
            .post(format!("{}{}", self.url, path))
            .json(v)
            .send()
            .await
            .map_err(srv(path))?;
        let status = r.status();
        let body = r.bytes().await.map_err(srv(path))?;
        if !status.is_success() {
            return Err(BenchError::Server(format!(
                "{path}: {status}: {}",
                String::from_utf8_lossy(&body)
            )));
        }
        serde_json::from_slice(&body).map_err(BenchError::from)
    }

    async fn create_person(&self, email: &str) -> Result<Acct, BenchError> {
        let dev = Dev::new()?;
        let primary = KemKeyPair::generate().map_err(srv("keygen"))?;
        let e0 = entry0(&dev, &primary)?;
        let v = self
            .post_json(
                "/v1/accounts",
                &json!({
                    "id_token": self.id_token(email)?,
                    "entry": b64_encode(&e0),
                    "master_blob": b64_encode(b"wrapped primary key"),
                }),
            )
            .await?;
        let id = ids::account_id_of_bytes(&e0).0;
        if v["account_id"] != hex::encode(id) {
            return Err(BenchError::Server("account id mismatch".into()));
        }
        Ok(Acct {
            id,
            email: email.into(),
            dev,
            primary,
            entry0: e0,
            sess: None,
            device_seq: 0,
        })
    }

    async fn session(&self, w: usize) -> Result<(String, SessionKey), BenchError> {
        let a = &self.accts[w];
        let nonce = fsync_crypto::rng::random32().map_err(srv("rng"))?;
        let created = self
            .post_json(
                "/v1/sessions",
                &json!({
                    "account_id": hex::encode(a.id),
                    "device_id": hex::encode(a.dev.id),
                    "client_nonce": b64_encode(&nonce),
                    "id_token": self.id_token(&a.email)?,
                }),
            )
            .await?;
        let field = |k: &str| -> Result<Vec<u8>, BenchError> {
            created[k]
                .as_str()
                .and_then(b64_decode)
                .ok_or_else(|| BenchError::Server(format!("session response lacks {k}")))
        };
        let ct = KemCiphertext::from_bytes(&field("kem_ciphertext")?).map_err(srv("kem ct"))?;
        let server_nonce: [u8; 32] = field("server_nonce")?
            .try_into()
            .map_err(|_| BenchError::Server("server nonce length".into()))?;
        let t = SessionTranscript {
            api: &self.url,
            account_id: a.id,
            device_id: a.dev.id,
            kem_ciphertext: &ct,
            client_nonce: nonce,
            server_nonce,
        };
        let sig = sign_session(&a.dev.sig, &t).map_err(srv("sign session"))?;
        let ss = a.dev.kem.decapsulate(&ct).map_err(srv("decapsulate"))?;
        let key = session_key(&ss, &a.id, &a.dev.id, &nonce, &server_nonce);
        let sid = created["session_id"]
            .as_str()
            .ok_or_else(|| BenchError::Server("no session_id".into()))?
            .to_string();
        let v = self
            .post_json(
                &format!("/v1/sessions/{sid}/prove"),
                &json!({ "sig": b64_encode(sig.as_bytes()) }),
            )
            .await?;
        let token = v["session_token"]
            .as_str()
            .ok_or_else(|| BenchError::Server("no session_token".into()))?
            .to_string();
        Ok((token, key))
    }

    /// A Session-level CBOR POST (S-7.3 headers).
    async fn scbor(&self, w: usize, target: &str, body: Vec<u8>) -> Result<Vec<u8>, BenchError> {
        let (token, key) = self.accts[w]
            .sess
            .as_ref()
            .ok_or_else(|| BenchError::Server("no session".into()))?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(srv("clock"))?
            .as_secs();
        let mac = key.request_mac("POST", target, &body_hash(&body), ts);
        let r = self
            .http
            .post(format!("{}{}", self.url, target))
            .header("authorization", format!("FSync {token}"))
            .header("fsync-timestamp", ts.to_string())
            .header("fsync-mac", b64_encode(&mac))
            .header("content-type", "application/cbor")
            .body(body)
            .send()
            .await
            .map_err(srv(target))?;
        let status = r.status();
        let body = r.bytes().await.map_err(srv(target))?.to_vec();
        if !status.is_success() {
            return Err(BenchError::Server(format!(
                "{target}: {status}: {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Ok(body)
    }

    fn record(a: &Acct, role: Role) -> MemberRecord {
        MemberRecord {
            kind: MemberKind::Person,
            link: None,
            role,
            key_id: ids::key_id(a.primary.public_key().as_bytes()),
            member: MemberId(a.id),
            expires: None,
            key_gen: 0,
            chain_len: 1,
            inherited: false,
            byte_limit: None,
            first_epoch: 0,
            checkpointer: role.is_admin(),
        }
    }

    async fn create_space(&mut self) -> Result<(), BenchError> {
        let owner = &self.accts[0];
        let mut members: Vec<MemberRecord> = self
            .accts
            .iter()
            .enumerate()
            .map(|(w, a)| Self::record(a, if w == 0 { Role::Owner } else { Role::Writer }))
            .chain(self.readers.iter().map(|a| Self::record(a, Role::Reader)))
            .collect();
        members.sort_by_key(|m| m.member);
        let mount = KemKeyPair::generate().map_err(srv("keygen"))?;
        let g = KeyringEntry {
            n: 0,
            sig: CBytes::default(),
            body: KeyringBody::Genesis(GenesisBody {
                confidentiality: fsync_proto::Confidentiality::E2ee,
                parent: None,
                members: members.clone(),
                min_suite: 1,
                namespace: "org.example.bench".into(),
                mount_public: CBytes(mount.public_key().as_bytes().to_vec()),
            }),
            prev: Hash32::default(),
            suite: 1,
            log_seq: 0,
            log_head: HEAD_0,
            space_id: SpaceId::default(),
            device_id: DeviceId(owner.dev.id),
            account_id: AccountId(owner.id),
        };
        let gb = sign_entry(g, &owner.dev.sig)?;
        let space = ids::space_id_of_bytes(&gb);
        let e0 = KeyringEntry {
            n: 1,
            sig: CBytes::default(),
            body: KeyringBody::Epoch(EpochBody {
                epoch: 0,
                wraps: members
                    .iter()
                    .map(|m| MemberWrap {
                        key_id: m.key_id,
                        member: m.member,
                        key_gen: m.key_gen,
                        wrapped: fake_kem_wrap(),
                    })
                    .collect(),
                dk_wrap: sym(0xd0),
                history: None,
                stk_wrap: sym(0x50),
                mount_wrap: sym(0x30),
                parent_wrap: None,
                mount_public: None,
            }),
            prev: ids::keyring_entry_hash(&gb).into(),
            suite: 1,
            log_seq: 0,
            log_head: HEAD_0,
            space_id: space,
            device_id: DeviceId(owner.dev.id),
            account_id: AccountId(owner.id),
        };
        let eb = sign_entry(e0, &owner.dev.sig)?;
        let mut body = vec![0x82];
        body.extend_from_slice(&gb);
        body.extend_from_slice(&eb);
        self.scbor(0, "/v1/spaces", body).await?;
        self.space = space.0;
        self.keyring = vec![gb, eb];
        Ok(())
    }

    async fn set_quota(&self, account: [u8; 32], bytes: u64) -> Result<(), BenchError> {
        use fsync_server::store::{run_write, tables};
        run_write(self.server()?.state().meta.clone(), move |tx| {
            let k = tables::account::key(&account);
            let mut row = tables::account::T
                .get(tx, &k)?
                .ok_or_else(fsync_server::ApiError::not_found)?;
            row.quota_override = Some(bytes);
            tables::account::T.put(tx, &k, &row)?;
            Ok::<_, fsync_server::ApiError>(())
        })
        .await
        .map_err(srv("set quota"))
    }

    /// `n` signed batches of `ops` tree ops each for writer `w`, device sequence numbers
    /// continuing from the writer's, keyring length 2, having seen the log at `seen` (the
    /// head when the point starts: valid for every batch of the point, and a real lookup
    /// for the server's and the client's seen check once the log is not empty).
    fn sign_batches(
        &mut self,
        w: usize,
        ops: u64,
        n: u64,
        seen: (u64, Head),
    ) -> Result<Vec<Vec<u8>>, BenchError> {
        let a = &self.accts[w];
        let first = a.device_seq + 1;
        let space = self.space;
        let out: Result<Vec<Vec<u8>>, BenchError> = (0..n)
            .into_par_iter()
            .map(|k| {
                make_batch(
                    a,
                    space,
                    BatchSpec {
                        device_seq: first + k,
                        ops,
                        seen,
                        keyring_len: 2,
                    },
                )
            })
            .collect();
        self.accts[w].device_seq += n;
        out
    }
}

fn sign_entry(mut e: KeyringEntry, key: &SigKeyPair) -> Result<Vec<u8>, BenchError> {
    e.sign(key).map_err(srv("sign keyring entry"))?;
    Ok(e.to_cbor())
}

/// Header fields of a generated batch.
#[derive(Clone, Copy, Debug)]
struct BatchSpec {
    device_seq: u64,
    ops: u64,
    /// `(seen_seq, seen_head)`.
    seen: (u64, Head),
    keyring_len: u32,
}

/// One batch of `spec.ops` tree ops (256-byte `ct`) by `a`.
fn make_batch(a: &Acct, space: [u8; 16], spec: BatchSpec) -> Result<Vec<u8>, BenchError> {
    let BatchSpec {
        device_seq,
        ops,
        seen,
        keyring_len,
    } = spec;
    let envs: Vec<OpEnvelope> = (0..ops)
        .map(|j| {
            let mut tag = [0u8; 32];
            tag[..8].copy_from_slice(&device_seq.to_le_bytes());
            tag[8..16].copy_from_slice(&j.to_le_bytes());
            tag[16..].copy_from_slice(&a.dev.id);
            OpEnvelope {
                ct: CBytes(vec![0x42; OP_CT]),
                epoch: 0,
                nonce: [9; 24],
                plain: OpPlain::Tree,
                suite: 1,
                version: 1,
                node_tag: NodeTag(tag),
            }
        })
        .collect();
    let mut b = Batch {
        ops: envs,
        sig: CBytes::default(),
        root: Hash32::default(),
        suite: 1,
        seen_seq: seen.0,
        space_id: SpaceId(space),
        device_id: DeviceId(a.dev.id),
        seen_head: seen.1,
        account_id: AccountId(a.id),
        device_seq,
        keyring_len,
    };
    b.set_root();
    b.sign(&a.dev.sig).map_err(srv("sign batch"))?;
    Ok(b.to_cbor())
}

/// The largest op count whose batch stays within 1 MiB (`MAX_BATCH_BYTES`).
pub fn max_ops_per_batch() -> Result<u64, BenchError> {
    let dev = Dev::new()?;
    let primary = KemKeyPair::generate().map_err(srv("keygen"))?;
    let a = Acct {
        id: [1; 32],
        email: String::new(),
        dev,
        primary,
        entry0: Vec::new(),
        sess: None,
        device_seq: 0,
    };
    // Largest header integers, so the bound holds at any log length and device sequence.
    let spec = |ops| BatchSpec {
        device_seq: u64::MAX,
        ops,
        seen: (u64::MAX, Head([0xff; 32])),
        keyring_len: u32::MAX,
    };
    let one = make_batch(&a, [2; 16], spec(1))?.len() as u64;
    let two = make_batch(&a, [2; 16], spec(2))?.len() as u64;
    let per = two - one;
    let mut n = (MAX_BATCH_BYTES as u64 - one) / per + 1;
    while make_batch(&a, [2; 16], spec(n))?.len() > MAX_BATCH_BYTES {
        n -= 1;
    }
    Ok(n)
}

/// The batches of one point for W4: the log state before it and the committed prefix.
struct PointLog {
    start_seq: u64,
    start_head: Head,
    last: HashMap<[u8; 16], u64>,
    committed: Vec<Committed>,
}

/// A committed batch for W4.
struct Committed {
    seq: u64,
    head: Head,
    bytes: Vec<u8>,
}

/// Runs one W3 point: `writers` tasks commit pre-signed batches for `secs` seconds.
async fn point(
    b: &mut Bench,
    via_http: bool,
    ops: u64,
    writers: usize,
    secs: f64,
    capture: usize,
) -> Result<(CommitRec, PointLog), BenchError> {
    // Calibrate: commit briefly to estimate the rate, then pre-sign enough batches.
    let calib = (secs / 20.0).clamp(0.5, 3.0);
    let (cal, _) = run_point(b, via_http, ops, writers, calib, 0, 64).await?;
    let per_writer = ((cal.batches_per_sec / writers as f64) * secs * 1.4).ceil() as u64 + 32;
    let batch_len = cal.batch_bytes.max(1);
    let cap = (8u64 << 30) / batch_len / writers as u64;
    let per_writer = per_writer.min(cap.max(64));
    run_point(b, via_http, ops, writers, secs, capture, per_writer).await
}

async fn run_point(
    b: &mut Bench,
    via_http: bool,
    ops: u64,
    writers: usize,
    secs: f64,
    capture: usize,
    per_writer: u64,
) -> Result<(CommitRec, PointLog), BenchError> {
    let start_seq = b.seq;
    let start_head = head_at(b, start_seq).await?;
    let last: HashMap<[u8; 16], u64> = b.accts.iter().map(|a| (a.dev.id, a.device_seq)).collect();
    let mut pools = Vec::with_capacity(writers);
    for w in 0..writers {
        pools.push(b.sign_batches(w, ops, per_writer, (start_seq, start_head))?);
    }
    let batch_bytes = pools
        .first()
        .and_then(|p| p.first())
        .map_or(0, |x| x.len() as u64);
    let prefill = b.seq;
    let deadline = Instant::now() + Duration::from_secs_f64(secs);
    let bench = Arc::new(BenchRef {
        server: b.server()?.clone(),
        http: b.http.clone(),
        url: b.url.clone(),
        space: b.space,
        accts: b
            .accts
            .iter()
            .map(|a| (a.id, a.dev.id, a.sess.clone()))
            .collect(),
    });
    let t0 = Instant::now();
    let mut tasks = Vec::new();
    for (w, pool) in pools.into_iter().enumerate() {
        let bench = bench.clone();
        tasks.push(tokio::spawn(async move {
            let mut lat = Dist::new();
            let mut done = Vec::new();
            let mut used = 0u64;
            for bytes in pool {
                if Instant::now() >= deadline {
                    break;
                }
                let t = Instant::now();
                let (seq, head) = bench.commit(w, via_http, &bytes).await?;
                lat.record(t.elapsed().as_micros() as u64);
                used += 1;
                done.push((seq, head, bytes));
            }
            Ok::<_, BenchError>((w, lat, done, used))
        }));
    }
    let mut lat = Dist::new();
    let mut all = Vec::new();
    let mut unused: HashMap<usize, u64> = HashMap::new();
    for t in tasks {
        let (w, l, done, used) = t.await.map_err(srv("writer task"))??;
        lat.merge(&l);
        unused.insert(w, per_writer - used);
        all.extend(done);
    }
    let elapsed = t0.elapsed().as_secs_f64();
    // Batches signed but not committed leave holes in the device sequence: rewind.
    for (w, n) in unused {
        b.accts[w].device_seq -= n;
    }
    all.sort_by_key(|c| c.0);
    let batches = all.len() as u64;
    b.seq += batches;
    let committed: Vec<Committed> = all
        .into_iter()
        .take(capture)
        .map(|(seq, head, bytes)| Committed { seq, head, bytes })
        .collect();
    let sig_us = sig_verify_us(b, &committed)?;
    let ls = lat.summary();
    Ok((
        CommitRec {
            // `run` numbers its rounds and adds its plan.
            round: 0,
            plan: None,
            path: if via_http {
                "server HTTP".into()
            } else {
                "server in-process".into()
            },
            ops_per_batch: ops,
            writers: writers as u64,
            prefill,
            batches,
            secs: elapsed,
            batches_per_sec: batches as f64 / elapsed,
            ops_per_sec: (batches * ops) as f64 / elapsed,
            latency_us: ls,
            // Fraction of one core the sequencer spends verifying signatures at this rate
            // (per-batch latency includes queueing behind the space sequencer).
            sig_share: sig_us * batches as f64 / elapsed.max(1e-9) / 1e6,
            batch_bytes,
        },
        PointLog {
            start_seq,
            start_head,
            last,
            committed,
        },
    ))
}

/// A writer's account, device and session (token, key).
type WriterKeys = ([u8; 32], [u8; 16], Option<(String, SessionKey)>);

/// Shared, cloneable view for writer tasks.
struct BenchRef {
    server: Server,
    http: reqwest::Client,
    url: String,
    space: [u8; 16],
    accts: Vec<WriterKeys>,
}

impl BenchRef {
    async fn commit(
        &self,
        w: usize,
        via_http: bool,
        bytes: &[u8],
    ) -> Result<(u64, Head), BenchError> {
        let (acct, dev, sess) = &self.accts[w];
        if !via_http {
            let ack = fsync_server::testing::commit_batch(&self.server, *acct, *dev, bytes)
                .await
                .map_err(srv("commit_batch"))?;
            return Ok((ack.seq, Head(ack.head.0)));
        }
        let (token, key) = sess
            .as_ref()
            .ok_or_else(|| BenchError::Server("no session".into()))?;
        let target = format!("/v1/spaces/{}/log", hex::encode(self.space));
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(srv("clock"))?
            .as_secs();
        let mac = key.request_mac("POST", &target, &body_hash(bytes), ts);
        let r = self
            .http
            .post(format!("{}{}", self.url, target))
            .header("authorization", format!("FSync {token}"))
            .header("fsync-timestamp", ts.to_string())
            .header("fsync-mac", b64_encode(&mac))
            .header("content-type", "application/cbor")
            .body(bytes.to_vec())
            .send()
            .await
            .map_err(srv("POST log"))?;
        let status = r.status();
        let body = r.bytes().await.map_err(srv("POST log"))?;
        if !status.is_success() {
            return Err(BenchError::Server(format!(
                "POST log: {status}: {}",
                String::from_utf8_lossy(&body)
            )));
        }
        let ack: fsync_proto::api::LogAppendResponse = serde_json::from_slice(&body)?;
        let (seq, head) = (ack.seq, ack.head.0);
        Ok((seq, Head(head)))
    }
}

/// Mean composite signature verification time per batch (µs) over up to 64 batches.
fn sig_verify_us(b: &Bench, committed: &[Committed]) -> Result<f64, BenchError> {
    let keys: HashMap<[u8; 16], SigPublicKey> = b
        .accts
        .iter()
        .map(|a| (a.dev.id, a.dev.sig.public_key().clone()))
        .collect();
    let sample: Vec<&Committed> = committed.iter().take(64).collect();
    if sample.is_empty() {
        return Ok(0.0);
    }
    let decoded: Vec<(Batch, &SigPublicKey)> = sample
        .iter()
        .map(|c| {
            let bt: Batch = from_slice(&c.bytes).map_err(srv("decode batch"))?;
            let k = keys
                .get(&bt.device_id.0)
                .ok_or_else(|| BenchError::Server("unknown device".into()))?;
            Ok((bt, k))
        })
        .collect::<Result<_, BenchError>>()?;
    let t = Instant::now();
    for (bt, k) in &decoded {
        let sig = fsync_crypto::sig::Signature::from_bytes(&bt.sig).map_err(srv("sig"))?;
        k.verify(Batch::SIG_CTX, &[&bt.signed_body()], &sig)
            .map_err(srv("verify"))?;
    }
    Ok(t.elapsed().as_secs_f64() * 1e6 / decoded.len() as f64)
}

/// The client's view for W4: verified account chains and keyring.
struct ClientView {
    chains: HashMap<AccountId, Arc<AccountState>>,
    keyring: KeyringState,
    space: SpaceId,
    min_suite: u8,
}

impl ClientView {
    fn new(b: &Bench) -> Result<ClientView, BenchError> {
        let mut chains = HashMap::new();
        for a in b.accts.iter().chain(&b.readers) {
            let (st, _) = AccountState::genesis(&a.entry0).map_err(srv("account chain"))?;
            chains.insert(AccountId(a.id), Arc::new(st));
        }
        let lookup = AtMinChainLen(|id: &AccountId| chains.get(id).cloned());
        let (mut k, _) = KeyringState::genesis(&b.keyring[0], &lookup).map_err(srv("genesis"))?;
        k.apply(&b.keyring[1], &lookup).map_err(srv("epoch 0"))?;
        let min_suite = k.min_suite();
        Ok(ClientView {
            chains,
            keyring: k,
            space: SpaceId(b.space),
            min_suite,
        })
    }
}

/// W4: spec 6.5 checks over `log` (consecutive committed batches, ascending seq) starting
/// after `prev_head` at `prev_seq`, with the per-device last sequence numbers before it.
fn client_verify(
    view: &ClientView,
    log: &[Committed],
    (prev_seq, prev_head): (u64, Head),
    mut last_seq: HashMap<[u8; 16], u64>,
) -> Result<(u64, f64), BenchError> {
    let lookup = AtMinChainLen(|id: &AccountId| view.chains.get(id).cloned());
    let mut heads: BTreeMap<u64, Head> = BTreeMap::new();
    heads.insert(prev_seq, prev_head);
    let mut prev = prev_head;
    let t = Instant::now();
    for c in log {
        // Step 1: head chain.
        prev = check_head(&prev, &c.bytes, &c.head).map_err(srv("6.5 step 1"))?;
        heads.insert(c.seq, prev);
        // Step 2: decoding, L1 rules, space, suite, signature (device valid at L(A, k)).
        let k = &view.keyring;
        let b = verify_batch_static(&c.bytes, &view.space, view.min_suite, |acct, dev, kl| {
            let need = k.min_chain_len(acct, kl);
            lookup
                .signer_key(acct, dev, need)
                .map_err(BatchError::Signer)
        })
        .map_err(srv("6.5 step 2"))?;
        // Step 3: role at keyring_len.
        k.check_batch_author(&b).map_err(srv("6.5 step 3"))?;
        // Step 4: keyring anchors.
        check_anchors(k, &b, c.seq).map_err(srv("6.5 step 4"))?;
        // Step 5: device sequence.
        let last = last_seq.get(&b.device_id.0).copied();
        check_device_seq(&b, last, false).map_err(srv("6.5 step 5"))?;
        last_seq.insert(b.device_id.0, b.device_seq);
        // Step 6: seen head.
        check_seen(&b, c.seq, |s| heads.get(&s).copied()).map_err(srv("6.5 step 6"))?;
        // Spec 4.4: epoch.
        check_epoch(k, &b).map_err(srv("epoch"))?;
    }
    Ok((log.len() as u64, t.elapsed().as_secs_f64()))
}

/// W3 and W4 (M4). Hands one record per point to `sink` as soon as it is measured.
pub fn run(
    opts: &CommitOpts,
    sink: &mut dyn FnMut(&CommitRec) -> Result<(), BenchError>,
) -> Result<(), BenchError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_async(opts, sink))
}

async fn run_async(
    opts: &CommitOpts,
    sink: &mut dyn FnMut(&CommitRec) -> Result<(), BenchError>,
) -> Result<(), BenchError> {
    let max_writers = opts.writers.iter().copied().max().unwrap_or(1).max(1) as usize;
    let mut b = Bench::start(&opts.dir, max_writers, 0).await?;
    let view = ClientView::new(&b)?;
    let plan = Some(CommitPlan {
        seconds: opts.seconds,
        prefill: opts.prefill,
        verify_cap: opts.verify_cap as u64,
    });
    let mut rounds = vec![0u64];
    if opts.prefill > 0 {
        rounds.push(opts.prefill);
    }
    for (round, target) in (0..).zip(rounds) {
        if b.seq < target {
            match &opts.prefill_dir {
                Some(tmp) => {
                    b.relocate(tmp).await?;
                    prefill(&mut b, target).await?;
                    b.relocate(&opts.dir).await?;
                }
                None => prefill(&mut b, target).await?,
            }
        }
        for &ops in &opts.sizes {
            for &writers in &opts.writers {
                let writers = writers as usize;
                let (mut rec, log) =
                    point(&mut b, false, ops, writers, opts.seconds, opts.verify_cap).await?;
                rec.round = round;
                rec.plan = plan;
                eprintln!(
                    "W3 in-process ops={ops} writers={writers} prefill={}: {:.0} batches/s",
                    rec.prefill, rec.batches_per_sec
                );
                sink(&rec)?;
                // W4 over the point's committed prefix (contiguous from its start).
                let contiguous = log.committed;
                let (n, secs) = client_verify(
                    &view,
                    &contiguous,
                    (log.start_seq, log.start_head),
                    log.last,
                )?;
                if n > 0 {
                    sink(&CommitRec {
                        path: "client verify".into(),
                        round,
                        plan,
                        ops_per_batch: ops,
                        writers: writers as u64,
                        prefill: rec.prefill,
                        batches: n,
                        secs,
                        batches_per_sec: n as f64 / secs.max(1e-9),
                        ops_per_sec: (n * ops) as f64 / secs.max(1e-9),
                        latency_us: Default::default(),
                        sig_share: sig_share_client(&b, &contiguous, secs, n)?,
                        batch_bytes: rec.batch_bytes,
                    })?;
                }
            }
        }
        // Sessions last one hour (server.md SI-1): refresh before the HTTP points.
        if !opts.http_sizes.is_empty() {
            for w in 0..b.accts.len() {
                let s = b.session(w).await?;
                b.accts[w].sess = Some(s);
            }
        }
        for &ops in &opts.http_sizes {
            for &writers in &opts.writers {
                let (mut rec, _) =
                    point(&mut b, true, ops, writers as usize, opts.seconds, 0).await?;
                rec.round = round;
                rec.plan = plan;
                eprintln!(
                    "W3 HTTP ops={ops} writers={writers} prefill={}: {:.0} batches/s",
                    rec.prefill, rec.batches_per_sec
                );
                sink(&rec)?;
            }
        }
    }
    b.stop_wait().await?;
    Ok(())
}

fn sig_share_client(b: &Bench, log: &[Committed], secs: f64, n: u64) -> Result<f64, BenchError> {
    let us = sig_verify_us(b, log)?;
    let per = secs * 1e6 / n.max(1) as f64;
    Ok(if per > 0.0 { us / per } else { 0.0 })
}

/// The log head at `seq` (from the server's `log_head` table; `HEAD_0` at 0).
async fn head_at(b: &Bench, seq: u64) -> Result<Head, BenchError> {
    if seq == 0 {
        return Ok(HEAD_0);
    }
    use fsync_server::store::{run_read, tables};
    let space = b.space;
    let h = run_read(b.server()?.state().meta.clone(), move |tx| {
        let r = tables::log_head::T.get(tx, &tables::log_head::key(&space, seq))?;
        Ok::<_, fsync_server::ApiError>(r.map(|r| r.head))
    })
    .await
    .map_err(srv("log head"))?;
    h.map(Head)
        .ok_or_else(|| BenchError::Server(format!("no head at {seq}")))
}

/// Commits 1-op batches with all writers until the log holds `target` batches.
async fn prefill(b: &mut Bench, target: u64) -> Result<(), BenchError> {
    let t = Instant::now();
    let writers = b.accts.len();
    while b.seq < target {
        let left = target - b.seq;
        let per = (left / writers as u64).clamp(1, 50_000);
        let (rec, _) = run_point(b, false, 1, writers, 1e9, 0, per).await?;
        eprintln!(
            "prefill: {} / {target} ({:.0} batches/s, {:.0} s)",
            b.seq,
            rec.batches_per_sec,
            t.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    async fn setup(writers: usize, readers: usize) -> (tempfile::TempDir, Bench, ClientView) {
        let d = tempfile::tempdir().unwrap();
        let b = Bench::start(&d.path().join("server"), writers, readers)
            .await
            .unwrap();
        let v = ClientView::new(&b).unwrap();
        (d, b, v)
    }

    fn cloned(log: &[Committed]) -> Vec<Committed> {
        log.iter()
            .map(|c| Committed {
                seq: c.seq,
                head: c.head,
                bytes: c.bytes.clone(),
            })
            .collect()
    }

    /// Appends `bytes` to `log` with its true head (so spec 6.5 step 1 passes).
    fn push(log: &mut Vec<Committed>, start: (u64, Head), bytes: Vec<u8>) {
        let (seq, prev) = log.last().map_or(start, |c| (c.seq, c.head));
        log.push(Committed {
            seq: seq + 1,
            head: fsync_proto::log::log_head(&prev, &bytes),
            bytes,
        });
    }

    fn flip_inside(bytes: &mut [u8], needle: &[u8]) {
        let at = bytes
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        bytes[at + needle.len() / 2] ^= 1;
    }

    /// The spec 6.5 step a W4 run fails at.
    fn fails_at(view: &ClientView, log: &[Committed], start: (u64, Head), p: &PointLog) -> String {
        client_verify(view, log, start, p.last.clone())
            .unwrap_err()
            .to_string()
    }

    /// `view` plus keyring entry 2 (epoch 1, by the owner) anchored at `anchor`.
    fn with_epoch_1(b: &Bench, view: &ClientView, anchor: (u64, Head)) -> ClientView {
        let owner = &b.accts[0];
        let members: Vec<MemberRecord> = {
            let mut m: Vec<MemberRecord> = b
                .accts
                .iter()
                .enumerate()
                .map(|(w, a)| Bench::record(a, if w == 0 { Role::Owner } else { Role::Writer }))
                .chain(b.readers.iter().map(|a| Bench::record(a, Role::Reader)))
                .collect();
            m.sort_by_key(|m| m.member);
            m
        };
        let e = KeyringEntry {
            n: 2,
            sig: CBytes::default(),
            body: KeyringBody::Epoch(EpochBody {
                epoch: 1,
                wraps: members
                    .iter()
                    .map(|m| MemberWrap {
                        key_id: m.key_id,
                        member: m.member,
                        key_gen: m.key_gen,
                        wrapped: fake_kem_wrap(),
                    })
                    .collect(),
                dk_wrap: sym(0xd1),
                history: Some(fsync_proto::keyring::History::Wrap { r#box: sym(0x71) }),
                stk_wrap: sym(0x51),
                mount_wrap: sym(0x31),
                parent_wrap: None,
                mount_public: None,
            }),
            prev: ids::keyring_entry_hash(&b.keyring[1]).into(),
            suite: 1,
            log_seq: anchor.0,
            log_head: anchor.1,
            space_id: SpaceId(b.space),
            device_id: DeviceId(owner.dev.id),
            account_id: AccountId(owner.id),
        };
        let bytes = sign_entry(e, &owner.dev.sig).unwrap();
        let lookup = AtMinChainLen(|id: &AccountId| view.chains.get(id).cloned());
        let mut keyring = view.keyring.clone();
        keyring.apply(&bytes, &lookup).unwrap();
        assert_eq!(keyring.len(), 3);
        ClientView {
            chains: view.chains.clone(),
            keyring,
            space: view.space,
            min_suite: view.min_suite,
        }
    }

    /// PT-11.6 W3/W4: in-process and HTTP commits succeed; batches carry the point's start
    /// head as `seen` (a real lookup on both sides); the committed log passes every spec
    /// 6.5 client check, and each check rejects a batch that breaks only it.
    #[test]
    fn commit_paths_and_client_verify_pt_11_6() {
        rt().block_on(async {
            let (_d, mut b, view) = setup(2, 1).await;
            let (rec, log) = run_point(&mut b, false, 16, 2, 30.0, 100, 20)
                .await
                .unwrap();
            assert_eq!(rec.batches, 40);
            assert_eq!(b.seq, 40);
            assert!(
                rec.sig_share > 0.0 && rec.sig_share < 1.0,
                "{}",
                rec.sig_share
            );
            assert_eq!((log.start_seq, log.start_head), (0, HEAD_0));
            let start = (log.start_seq, log.start_head);
            let (n, _) = client_verify(&view, &log.committed, start, log.last.clone()).unwrap();
            assert_eq!(n, 40);
            let (rec, log2) = run_point(&mut b, true, 4, 1, 30.0, 100, 5).await.unwrap();
            assert_eq!(rec.batches, 5);
            assert_eq!(rec.path, "server HTTP");
            assert_eq!(log2.start_seq, 40);
            assert_eq!(log2.start_head, log.committed[39].head);
            let bt: Batch = from_slice(&log2.committed[0].bytes).unwrap();
            assert_eq!((bt.seen_seq, bt.seen_head), (40, log2.start_head));
            let (n, _) = client_verify(
                &view,
                &log2.committed,
                (log2.start_seq, log2.start_head),
                log2.last.clone(),
            )
            .unwrap();
            assert_eq!(n, 5);
            // A point that ends by deadline rewinds unused device sequence numbers, so the
            // next point still commits.
            let (r, _) = run_point(&mut b, false, 1, 1, 0.0, 0, 10).await.unwrap();
            assert_eq!(r.batches, 0);
            let (r, _) = run_point(&mut b, false, 1, 1, 30.0, 0, 3).await.unwrap();
            assert_eq!(r.batches, 3);

            // Step 1: a tampered batch without a recomputed head; out-of-order batches.
            let mut bad = cloned(&log.committed);
            let last = bad[3].bytes.len() - 1;
            bad[3].bytes[last] ^= 1;
            assert!(fails_at(&view, &bad, start, &log).contains("step 1"));
            let mut swapped = cloned(&log.committed);
            swapped.swap(0, 1);
            assert!(fails_at(&view, &swapped, start, &log).contains("step 1"));

            // A fresh batch by writer 0 after the first point's 40 batches.
            let w0 = &b.accts[0];
            let next_seq = log.last[&w0.dev.id]
                + log
                    .committed
                    .iter()
                    .filter(|c| from_slice::<Batch>(&c.bytes).unwrap().device_id.0 == w0.dev.id)
                    .count() as u64
                + 1;
            let heads: HashMap<u64, Head> = log.committed.iter().map(|c| (c.seq, c.head)).collect();
            let spec = BatchSpec {
                device_seq: next_seq,
                ops: 2,
                seen: (20, heads[&20]),
                keyring_len: 2,
            };
            let with = |extra: Vec<u8>| {
                let mut l = cloned(&log.committed);
                push(&mut l, start, extra);
                l
            };
            // Control: the honest batch passes.
            let good = make_batch(w0, b.space, spec).unwrap();
            client_verify(&view, &with(good.clone()), start, log.last.clone()).unwrap();
            // Step 2: a flipped signature byte; a flipped `ct` byte (root mismatch).
            let gb: Batch = from_slice(&good).unwrap();
            let mut sig = good.clone();
            flip_inside(&mut sig, &gb.sig.0[..32]);
            assert!(fails_at(&view, &with(sig), start, &log).contains("step 2"));
            let mut ct = good.clone();
            flip_inside(&mut ct, &[0x42; OP_CT]);
            assert!(fails_at(&view, &with(ct), start, &log).contains("step 2"));
            // Step 3: a member without the writer role.
            let reader = &b.readers[0];
            let rb = make_batch(
                reader,
                b.space,
                BatchSpec {
                    device_seq: 1,
                    ..spec
                },
            )
            .unwrap();
            assert!(fails_at(&view, &with(rb.clone()), start, &log).contains("step 3"));
            assert!(
                fsync_server::testing::commit_batch(
                    b.server().unwrap(),
                    reader.id,
                    reader.dev.id,
                    &rb
                )
                .await
                .is_err()
            );
            // Step 4: the client holds keyring entry 2 anchored at seq 20, so a batch at
            // seq 41 that names `keyring_len` 2 is stale.
            let view3 = with_epoch_1(&b, &view, (20, heads[&20]));
            let e = fails_at(&view3, &with(good.clone()), start, &log);
            assert!(e.contains("step 4"), "{e}");
            // Step 5: a replayed batch (head recomputed so step 1 passes).
            let mut replay = Vec::new();
            push(&mut replay, start, log.committed[0].bytes.clone());
            push(&mut replay, start, log.committed[0].bytes.clone());
            assert!(fails_at(&view, &replay, start, &log).contains("step 5"));
            // Step 6: `seen_head` is not the head at `seen_seq`.
            let unseen = make_batch(
                w0,
                b.space,
                BatchSpec {
                    seen: (20, heads[&21]),
                    ..spec
                },
            )
            .unwrap();
            assert!(fails_at(&view, &with(unseen), start, &log).contains("step 6"));
            // Step 2: a batch signed by an unknown device; the server refuses it too
            // (spec 6.4 step 1).
            let stranger = Acct {
                id: b.accts[0].id,
                email: String::new(),
                dev: Dev::new().unwrap(),
                primary: KemKeyPair::generate().unwrap(),
                entry0: Vec::new(),
                sess: None,
                device_seq: 0,
            };
            let forged = make_batch(
                &stranger,
                b.space,
                BatchSpec {
                    device_seq: 1,
                    ops: 1,
                    seen: (0, HEAD_0),
                    keyring_len: 2,
                },
            )
            .unwrap();
            let mut fl = Vec::new();
            push(&mut fl, start, forged.clone());
            assert!(fails_at(&view, &fl, start, &log).contains("step 2"));
            assert!(
                fsync_server::testing::commit_batch(
                    b.server().unwrap(),
                    b.accts[0].id,
                    stranger.dev.id,
                    &forged
                )
                .await
                .is_err()
            );
            b.stop_wait().await.unwrap();
        });
    }

    /// The prefill path: the data directory moves to another directory and back with the
    /// log intact (head checked), commits continue on both sides and the log verifies.
    #[test]
    fn relocation_keeps_the_log() {
        rt().block_on(async {
            let (d, mut b, view) = setup(1, 0).await;
            let home = b.dir.clone();
            run_point(&mut b, false, 1, 1, 30.0, 0, 5).await.unwrap();
            let away = d.path().join("away");
            b.relocate(&away).await.unwrap();
            assert!(!home.exists() && away.exists());
            assert!(b.relocate(&away).await.is_err(), "existing target");
            let (r, log) = run_point(&mut b, false, 2, 1, 30.0, 100, 4).await.unwrap();
            assert_eq!(r.batches, 4);
            assert_eq!(log.start_seq, 5);
            client_verify(
                &view,
                &log.committed,
                (log.start_seq, log.start_head),
                log.last.clone(),
            )
            .unwrap();
            b.relocate(&home).await.unwrap();
            assert!(home.exists() && !away.exists());
            let (r, _) = run_point(&mut b, true, 1, 1, 30.0, 0, 3).await.unwrap();
            assert_eq!(r.batches, 3);
            assert_eq!(b.seq, 12);
            b.stop_wait().await.unwrap();
        });
    }

    /// The largest batch of 256-byte-`ct` ops within 1 MiB (PT-11.6 "≈ 1 MiB" point), at
    /// any header values.
    #[test]
    fn max_batch_fits_1mib() {
        let n = max_ops_per_batch().unwrap();
        assert!(n > 2000 && n < 4000, "{n}");
    }
}
