//! Browser-only protocol laboratory. No HTTP server, credentials or file
//! handles are provided by the page. Closing the worker drops the lab.
#![cfg(target_arch = "wasm32")]
#![forbid(unsafe_code)]

mod access;
mod application;
mod controls;
mod documents;
mod envelopes;
mod events;
mod files;
mod identity;
mod inspect;
mod machine;
mod network;
mod objects;
mod references;
mod replica;
mod sharing;
mod sql;
mod trace;

use fsync_client::{
    AccountStatus, AutoComplete, EnrollmentOutcome, Host, KeyChoice, MemoryStore, SignUpOutcome,
    Space, SpaceId, Sync, SyncConfig,
};
use fsync_server::{
    Clock, Config, MemoryMailer, OffsetClock, Server, ServerDeps, StaticManifestFetcher,
    config::OidcIssuer,
};
use network::{CLIENT, ISSUER, Issuer, Link, NAMESPACE, ORIGIN, Time, Wire};
use objects::Objects;
use serde_json::{Value, json};
use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};
use trace::{Database, Trace};
use wasm_bindgen::prelude::*;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Device {
    sync: Sync,
    wire: Wire,
    store: MemoryStore,
    sql: tokio::sync::Mutex<Option<fsync_sqlite::Database>>,
    live: Cell<Option<futures_util::future::AbortHandle>>,
}

#[wasm_bindgen]
pub struct Playground {
    server: Server,
    clock: Arc<OffsetClock>,
    db: Arc<Database>,
    blobs: Arc<Objects>,
    trace: Trace,
    up: Rc<Cell<bool>>,
    issuer: Arc<Issuer>,
    mailbox: Arc<MemoryMailer>,
    manifests: Arc<StaticManifestFetcher>,
    devices: Vec<Device>,
    home: Cell<SpaceId>,
    recordings: Cell<Option<SpaceId>>,
    albums: tokio::sync::Mutex<Option<references::Albums>>,
    watch: Cell<Option<(SpaceId, fsync_client::NodeId)>>,
    service: tokio::sync::Mutex<Option<machine::Service>>,

    sharing: sharing::Sharing,
    identities: identity::Identities,
}

fn js_error(error: impl std::fmt::Display) -> JsValue {
    js_sys::Error::new(&error.to_string()).into()
}

#[wasm_bindgen]
impl Playground {
    pub async fn create(readable_login: bool) -> std::result::Result<Playground, JsValue> {
        std::panic::set_hook(Box::new(|info| {
            let msg = info.to_string();
            wasm_bindgen::throw_str(&msg);
        }));
        Self::open(readable_login).await.map_err(js_error)
    }

    pub fn query(&self, input: &str) -> std::result::Result<String, JsValue> {
        Ok(inspect::query(input).map_err(js_error)?.to_string())
    }

    pub fn drain(&self) -> String {
        self.trace.drain().to_string()
    }

    pub async fn state(&self) -> std::result::Result<String, JsValue> {
        Ok(self.snapshot().await.map_err(js_error)?.to_string())
    }

    pub async fn command(&self, input: &str) -> std::result::Result<String, JsValue> {
        let command: Value = serde_json::from_str(input).map_err(js_error)?;
        Ok(self.execute(&command).await.map_err(js_error)?.to_string())
    }
}

impl Playground {
    async fn open(readable_login: bool) -> Result<Self> {
        let trace = Trace::default();
        let db = Arc::new(Database::new(trace.clone())?);
        let blobs = Arc::new(Objects::new(trace.clone()));
        let clock = OffsetClock::new(0);
        let issuer = Arc::new(Issuer::default());
        let mut config = Config {
            public_url: ORIGIN.into(),
            shared_refs: true,
            shared_ref_grants: true,
            ..Config::default()
        };
        config.spaces.allow_plaintext = true;
        // Only the app-specific tour and the readable-home lesson opt in.
        // The default for any new space stays encrypted.
        config.spaces.plaintext_login = readable_login;
        config.oidc.dev_issuer = false;
        config.oidc.issuers = vec![OidcIssuer {
            issuer: ISSUER.into(),
            audiences: Some(vec![CLIENT.into()]),
        }];
        config.rate_limit.enabled = false;
        config.workers.enabled = false;
        let manifests = Arc::new(StaticManifestFetcher::new());
        let mailbox = Arc::new(MemoryMailer::new());
        let server = Server::new(
            config,
            ServerDeps {
                clock: clock.clone(),
                meta: db.clone(),
                blobs: blobs.clone(),
                id_tokens: issuer.clone(),
                mailer: mailbox.clone(),
                manifests: manifests.clone(),
            },
        )
        .await?;
        let mut lab = Self {
            server,
            mailbox,
            manifests,
            clock,
            db,
            blobs,
            issuer,
            up: Rc::new(Cell::new(true)),
            trace,
            devices: vec![],
            home: Cell::default(),
            recordings: Default::default(),
            albums: Default::default(),
            watch: Default::default(),
            service: Default::default(),

            sharing: Default::default(),
            identities: Default::default(),
        };
        for (label, user) in [("Laptop", "mira"), ("Phone", "mira"), ("Sam", "sam")] {
            let device = lab.device(label, user).await?;
            lab.devices.push(device);
        }
        Ok(lab)
    }

    fn wire(&self, label: &str) -> Wire {
        Wire {
            app: self.server.state().clone(),
            router: self.server.router(),
            trace: self.trace.clone(),
            up: self.up.clone(),
            link: Link::new(label),
        }
    }

    async fn device(&self, label: &str, user: &str) -> Result<Device> {
        let wire = self.wire(label);
        let store = MemoryStore::new();
        let replica = replica::Replica {
            label: label.to_owned(),
            db: store.clone(),
            trace: self.trace.clone(),
        };
        let host = Host::new(wire.clone(), replica, Time(self.clock.clone()))
            .with_id_tokens(self.issuer.user(user)?);
        let mut config = SyncConfig::new(ORIGIN, NAMESPACE, CLIENT, label);
        config.policy.auto_complete_invites = AutoComplete::Never;
        let sync = Sync::open(config, host).await?;
        events::observe(sync.events(), label.to_owned(), self.trace.clone());
        Ok(Device {
            sync,
            wire,
            store,
            live: Cell::default(),
            sql: Default::default(),
        })
    }

    async fn signup(sync: &Sync) -> Result<String> {
        let SignUpOutcome::Created { account_id } = sync.sign_up().await? else {
            return Err("Account already exists".into());
        };
        Self::confirm(sync).await?;
        Ok(account_id.to_hex())
    }

    async fn confirm(sync: &Sync) -> Result<()> {
        let c = sync
            .master_key_ceremony()
            .ok_or("No active recovery ceremony")?;
        let groups: Vec<_> = c.text.split('-').skip(1).collect();
        let answers: Vec<_> = c
            .ask_groups
            .iter()
            .map(|g| (*g, groups[usize::from(*g) - 1].to_string()))
            .collect();
        sync.confirm_master_key(&answers).await?;
        Ok(())
    }

    async fn seed(&self) -> Result<()> {
        let laptop = &self.devices[0].sync;
        let phone = &self.devices[1].sync;
        Self::signup(laptop).await?;
        let home = laptop.space("Studio").await?;
        self.home.set(home.id());
        home.put(
            "/welcome.txt",
            fsync_client::PutSource::Bytes(b"Meet at the studio at 10.".to_vec()),
            Default::default(),
        )
        .await?;
        home.flush().await?;
        let request = phone.request_enrollment(KeyChoice::Primary).await?;
        let devices = laptop.devices();
        if !devices.pending().await?.iter().any(|p| {
            p.enrollment_id == request.enrollment_id
                && p.fingerprint == request.fingerprint
                && p.code == request.code
        }) {
            return Err("Pairing request mismatch".into());
        }
        devices
            .approve(&request.enrollment_id, KeyChoice::Primary)
            .await?;
        if !matches!(
            phone.await_enrollment().await?,
            EnrollmentOutcome::Approved { .. }
        ) {
            return Err("Pairing failed".into());
        }
        phone.flush().await?;
        Ok(())
    }

    async fn snapshot(&self) -> Result<Value> {
        let mut devices = Vec::new();
        for d in &self.devices {
            let s = &d.sync;
            let status = s.status();
            let task = d.live.take();
            let listening = task.is_some();
            d.live.set(task);
            let mut spaces = Vec::new();
            let mut device = json!({"label":d.wire.link.device,"online":d.wire.link.online(),"latency":d.wire.link.latency.get(),
                "pending":status.pending_batches,"bytes":status.pending_bytes,"realtime":listening&&status.realtime,"listening":listening,
                "blocked":status.blocked.len(),"faults":status.faulted.len()});
            if let AccountStatus::Ready {
                account_id,
                device_id,
            } = s.account_status()
            {
                device["account"] = json!(account_id);
                device["id"] = json!(device_id);
                device["outbox"]=json!(s.pending_writes().await?.iter().map(|(id,w)|json!({
                    "space":id,"intent":w.intent,"label":w.label,"state":w.state,"blocked":w.blocked,
                    "bytes":w.pending_bytes,"files":w.staged_files,"recovery":w.recovery_only
                })).collect::<Vec<_>>());
                for info in s.followed_spaces()? {
                    let space = s.space_by_id(info.space_id).await?;
                    let mut nodes = vec![];
                    if let Ok(dir) = space.directory().await {
                        let trash = dir
                            .trash_roots()
                            .await?
                            .into_iter()
                            .map(|n| n.id)
                            .collect::<std::collections::HashSet<_>>();
                        let mut after = None;
                        loop {
                            let page = dir.records(after, 512).await?;
                            let more = page.len() == 512;
                            for node in page {
                                after = Some(node.id);
                                if node.moved_out || (node.deleted && !trash.contains(&node.id)) {
                                    continue;
                                }

                                nodes.push(json!({"id":node.id,"parent":node.parent,"name":node.name,"kind":format!("{:?}",node.kind),
                                "deleted":trash.contains(&node.id),"size":node.size,"frame":files::frame(info.confidentiality,node.size),"version":node.version,"conflict":node.conflict,"mount":node.mount,
                                "metadata":node.meta.iter().map(|(k,v)|(k.clone(),format!("{v:?}"))).collect::<std::collections::BTreeMap<_,_>>(),"pinned":s.pin_status(info.space_id,node.id).is_some()}));
                            }
                            if !more {
                                break;
                            }
                        }
                    }
                    spaces.push(json!({"id":info.space_id,"name":nodes.iter().find(|n|n["parent"].is_null()).map(|n|n["name"].clone()),"owner":info.owner,"role":format!("{:?}",info.role),
                        "seq":info.seq,"keyring":info.keyring_n,"nodes":nodes,
                        "mode":info.confidentiality.map(|v|format!("{v:?}"))}));
                }
            }
            if let Some((scope, node)) = self.watch.get()
                && spaces.iter().any(|space| {
                    space["id"] == scope.to_hex()
                        && space["nodes"].as_array().is_some_and(|nodes| {
                            nodes
                                .iter()
                                .any(|item| item["id"] == node.to_hex() && item["deleted"] == false)
                        })
                })
            {
                match documents::read(s, scope, node).await {
                    Ok(doc) => device["document"] = doc,
                    Err(e) => device["documentError"] = json!(e.to_string()),
                }
            }
            if let Some(id) = self.recordings.get()
                && spaces.iter().any(|space| space["id"] == id.to_hex())
            {
                match application::read(s, id).await {
                    Ok(data) => device["application"] = data,
                    Err(e) => device["applicationError"] = json!(e.to_string()),
                }
            }
            device["spaces"] = json!(spaces);
            device["store"] = replica::snapshot(&d.store).await?;
            devices.push(device);
        }
        // Nothing can await between the position and the reads that follow.
        Ok(
            json!({"through":self.trace.position(),"up":self.up.get(),"now":self.clock.now_ms(),"devices":devices,"tables":self.db.snapshot()?,
            "objects":self.blobs.snapshot(),"home":self.home.get(),
            "workers":fsync_server::Worker::ALL.map(|w|w.name())}),
        )
    }

    async fn selected(&self, d: &Device, c: &Value) -> Result<Space> {
        let id = if let Some(id) = c.get("space").filter(|v| !v.is_null()) {
            serde_json::from_value(id.clone())?
        } else {
            self.home.get()
        };
        Ok(d.sync.space_by_id(id).await?)
    }

    async fn execute(&self, c: &Value) -> Result<Value> {
        let d = self
            .devices
            .get(c["device"].as_u64().unwrap_or_default() as usize)
            .ok_or("Unknown device")?;
        let op = c["op"].as_str().ok_or("Missing command")?;

        let actor = if op.starts_with("admin-") || matches!(op, "advance" | "server") {
            "Server"
        } else {
            &d.wire.link.device
        };
        let id = self.trace.record("action", json!({"device":actor,"op":op}));
        self.trace.measured(id, self.perform(c, d, op)).await
    }

    async fn perform(&self, c: &Value, d: &Device, op: &str) -> Result<Value> {
        let text = c["text"].as_str().unwrap_or_default();
        match op {
            "seed" => {
                self.seed().await?;
            }
            "admin-verify" => return self.verify_saved_change(c),
            "server" => {
                self.up.set(c["on"] == true);
                if !self.up.get() {
                    for d in &self.devices {
                        d.wire.link.interrupt()
                    }
                }
            }
            "online" => {
                d.wire.link.switch(c["on"] == true);
            }
            "delay" => d
                .wire
                .link
                .latency
                .set(c["ms"].as_u64().unwrap_or(0).min(2000) as u32),
            "drop" => d.wire.link.drop_reply.set(true),
            "lose-ack" => d.wire.link.drop_log.set(c["on"] != false),
            "advance" => self.clock.advance(Duration::from_secs(
                c["seconds"].as_u64().unwrap_or(60).min(31_536_000),
            )),
            "signup" => return Ok(json!({"account":Self::signup(&d.sync).await?})),
            "sync" => d.sync.flush().await?,
            "retry-blocked" => d.sync.retry_blocked().await?,
            "live" => {
                if let Some(task) = d.live.take() {
                    task.abort();
                    // Let the task drop its requests. They end in this
                    // command and not in a later one.
                    network::sleep(0).await;
                }
                if c["on"] == true {
                    let (task, abort) = futures_util::future::abortable(d.sync.run());
                    d.live.set(Some(abort));
                    let trace = self.trace.clone();
                    let label = d.wire.link.device.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        if let Ok(Err(err)) = task.await {
                            trace.record("error", json!({"device":label,"error":err.to_string()}));
                        }
                    });
                }
            }
            "wait-live" => {
                for _ in 0..250 {
                    if d.sync.status().realtime {
                        return Ok(json!({"ready":true}));
                    }
                    network::sleep(20).await;
                }
                return Err(
                    "Realtime handshake did not finish. Check the network switches.".into(),
                );
            }
            "cursor" | "presence" => {
                let space = self.selected(d, c).await?;
                let node = files::node(&space, c).await?;
                if op == "cursor" {
                    let sent = space
                        .set_presence(
                            node.id(),
                            (!text.is_empty()).then(|| text.as_bytes().to_vec()),
                        )
                        .await?;
                    return Ok(json!({"sent":sent}));
                }
                let peers = space.presence(node.id())?;
                return Ok(
                    json!({"peers":peers.into_iter().map(|p|json!({"device":p.device,"data":String::from_utf8_lossy(&p.data)})).collect::<Vec<_>>()}),
                );
            }
            "me" => return Ok(serde_json::to_value(d.sync.me().await?)?),
            "usage" => return Ok(serde_json::to_value(d.sync.usage().await?)?),
            "namespace" => {
                return Ok(serde_json::to_value(
                    d.sync.namespace_info(NAMESPACE).await?,
                )?);
            }
            op if op.starts_with("sql-") => return self.sql(d, c, op).await,
            op if op.starts_with("id-") => return self.identity(c, op).await,
            op if op.starts_with("share-") => return self.share(c, op).await,
            op if op.starts_with("admin-") => return self.operator(c, op).await,
            op if op.starts_with("machine-") => return self.machine(c, op).await,
            op if op.starts_with("doc-") => return self.document(d, c, op).await,
            op if op.starts_with("ref-") => return self.references(c, op).await,
            op if op.starts_with("app-") => return self.application(d, c, op).await,
            _ => return self.files(d, c, op).await,
        }
        Ok(json!({}))
    }
}
