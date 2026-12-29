//! Sandbox operator actions. These run directly on the embedded instance.
//! They are intentionally separate from the public HTTP request counter.
use crate::{CLIENT, NAMESPACE, Playground, Result, identity::account};
use fsync_server::{
    Clock, Worker,
    store::{
        MetaStore, StoreError,
        tables::{self, NsRow},
    },
};
use serde_json::{Value, json};

impl Playground {
    pub(super) async fn operator(&self, c: &Value, op: &str) -> Result<Value> {
        let owner = &self.devices[0].sync;
        let now = self.clock.now_ms();
        match op {
            "admin-workers" => {
                let mut jobs = vec![];
                let workers = self.server.workers();
                for w in Worker::ALL {
                    if c["job"]
                        .as_str()
                        .is_some_and(|j| j != "all" && j != w.name())
                    {
                        continue;
                    }
                    self.trace
                        .record("action", json!({"device":"Server","op":w.name()}));
                    let report = workers.run(w).await?;
                    let count = report.count(w);
                    jobs.push(json!({"name":w.name(),"count":count}));
                }
                if jobs.is_empty() {
                    return Err("Unknown maintenance task".into());
                }
                Ok(json!({"jobs":jobs,"now":now}))
            }
            "admin-quota" | "admin-rollback" => {
                let id = account(owner)?;
                let key = tables::account::key(&id.0);
                let quota = c["bytes"].as_u64();
                let rollback = op == "admin-rollback";
                let result = self.db.write(&mut |tx| {
                    let mut row = tables::account::T
                        .get(tx, &key)?
                        .ok_or(StoreError::Aborted)?;
                    row.quota_override = quota;
                    tables::account::T.put(tx, &key, &row)?;
                    if rollback {
                        return Err(StoreError::Aborted);
                    }
                    Ok(())
                });
                match result {
                    Err(StoreError::Aborted) if rollback => {}
                    other => other?,
                };
                // The operator needs no network. Clients can ask for the
                // usage in a separate command, which can fail on its own.
                Ok(json!({"rolledBack":rollback,"id":id}))
            }
            "admin-retention" => {
                let versions = match c["keep"].as_str() {
                    Some("none") => json!("none"),
                    Some("all") => json!([{"for_days":null,"keep":"all"}]),
                    _ => {
                        json!([{"for_days":30,"keep":"all"},{"for_days":365,"keep":"daily"},{"for_days":null,"keep":"monthly"}])
                    }
                };
                let manifest=json!({"namespace":NAMESPACE,"name":"Playground","client_ids":[CLIENT],
                    "retention":{"versions":versions,"trash_days":c["days"].as_u64().unwrap_or(30).min(3650)}}).to_string();
                let parsed = fsync_server::nsmanifest::parse_manifest(manifest.as_bytes())
                    .ok_or("Invalid namespace manifest")?;
                if parsed.manifest.namespace != NAMESPACE {
                    return Err("Namespace mismatch".into());
                }
                self.manifests.set_namespace(NAMESPACE, manifest.clone());
                self.db.write(&mut |tx| {
                    tables::ns_manifest::T.put(
                        tx,
                        &tables::ns_manifest::key(NAMESPACE),
                        &NsRow {
                            fetched_ms: Some(now),
                            attempt_ms: now,
                            manifest_json: Some(manifest.clone()),
                            verified: true,
                            grant_sig_ok: false,
                        },
                    )
                })?;
                Ok(serde_json::to_value(
                    owner.namespace_info(NAMESPACE).await?,
                )?)
            }
            "admin-scratch" => {
                let space = owner.create_space("Temporary").await?;
                owner.flush().await?;
                let id = space.id();
                space.delete().await?;
                let listed = owner.spaces().await?.iter().any(|s| s.space_id == id);
                Ok(json!({"space":id,"listed":listed}))
            }
            _ => Err("Unknown server control".into()),
        }
    }
}
