//! A third-party app receives a time-limited subtree grant. The service has
//! its own keys and no interactive ID token provider.
use crate::{
    CLIENT, NAMESPACE, ORIGIN, Playground, Result, Time, identity::account, replica::Replica,
};
use fsync_client::{
    AccountId, Host, MemoryStore, PutSource, SpaceId, Sync, SyncConfig, machine::MachineGrant,
};
use fsync_server::Clock;
use serde_json::{Value, json};

pub struct Service {
    client: Sync,
    id: AccountId,
    target: Option<SpaceId>,
}

impl Playground {
    pub(super) async fn machine(&self, c: &Value, op: &str) -> Result<Value> {
        let owner = &self.devices[0].sync;
        let registry = owner.machines();
        let mut slot = self.service.lock().await;
        if op == "machine-register" {
            let label = "Indexer";
            let store = Replica {
                db: MemoryStore::new(),
                label: label.into(),
                trace: self.trace.clone(),
            };
            let host = Host::new(self.wire(label), store, Time(self.clock.clone()));
            let client =
                Sync::open(SyncConfig::new(ORIGIN, NAMESPACE, CLIENT, label), host).await?;
            crate::events::observe(client.events(), label.to_owned(), self.trace.clone());
            let request = client.prepare_machine(account(owner)?).await?;
            let id = registry.register(&request, label).await?;
            let profile = client.me().await?;
            if profile.account_id != id || profile.owner != Some(account(owner)?) {
                return Err("Wrong machine account".into());
            }
            *slot = Some(Service {
                client,
                id,
                target: None,
            });
        }
        let service = slot.as_mut().ok_or("Register the service first")?;
        let id = service.id;
        let client = &service.client;
        let mut out = json!({"id":id});
        match op {
            "machine-register" | "machine-list" => {}
            "machine-grant" => {
                let space = owner.create_space("Reports").await?;
                let folder = space.mkdir("/Team").await?;
                for path in ["/Team/agenda.txt", "/private.txt"] {
                    space
                        .put(
                            path,
                            PutSource::Bytes(b"Meet at 10 tomorrow.".to_vec()),
                            Default::default(),
                        )
                        .await?;
                }
                owner.flush().await?;
                let expires = self.clock.now_ms() as u64
                    + c["minutes"].as_u64().unwrap_or(60).clamp(1, 10080) * 60000;
                let mut grant = if c["role"] == "reader" {
                    MachineGrant::reader(expires)
                } else {
                    MachineGrant::writer(expires)
                };
                grant.byte_limit = c["bytes"].as_u64();
                grant.checkpointer = c["checkpointer"] == true;
                grant.with_history = c["history"] == true;
                let child = folder.delegate_machine(id, grant).await?;
                service.target = Some(child);
                owner.flush().await?;
                client.flush().await?;
                out["space"] = json!(child);
                out["parentVisible"] = json!(client.space_by_id(space.id()).await.is_ok());
                out["expires"] = json!(expires);
                out["role"] = json!(grant.role.as_str());
            }
            "machine-revoke" => {
                let info = registry.revoke(id).await?;
                out["removed"] = json!(info.removed.len());
                out["signedIn"] = json!(client.me().await.is_ok());
            }
            "machine-read" | "machine-write" | "machine-checkpoint" => {
                let target = service.target.ok_or("Grant access first")?;
                client.flush().await?;
                let shared = client.space_by_id(target).await?;
                if op == "machine-read" {
                    let file = shared.node("/agenda.txt").await?.ok_or("No agenda")?;
                    let bytes = file.read_all().await?;
                    out["text"] = json!(String::from_utf8_lossy(&bytes));
                } else if op == "machine-write" {
                    let text = c["text"].as_str().unwrap_or("Agenda indexed.");
                    shared
                        .put(
                            "/report.txt",
                            PutSource::Bytes(text.as_bytes().to_vec()),
                            Default::default(),
                        )
                        .await?;
                    shared.flush().await?;
                    owner.flush().await?;
                    let saved = owner
                        .space_by_id(target)
                        .await?
                        .node("/report.txt")
                        .await?
                        .ok_or("No report yet")?;
                    let versions = saved.versions().await?;
                    out["author"] = json!(versions.first().map(|v| v.author));
                    out["text"] = json!(String::from_utf8_lossy(&saved.read_all().await?));
                } else {
                    out["checkpoint"] = json!(shared.checkpoint_now().await?.seq);
                }
            }
            _ => return Err("Unknown machine account operation".into()),
        }
        let entry = registry
            .list()
            .await?
            .into_iter()
            .find(|m| m.account_id == id)
            .ok_or("Missing registration")?;
        out["label"] = json!(entry.label);
        out["revoked"] = json!(entry.revoked);
        Ok(out)
    }
}
