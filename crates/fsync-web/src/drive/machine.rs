//! Register an independent machine or run a temporary inventory service in
//! the browser. The owner's replica only handles public registration data.
use std::collections::BTreeMap;

use fsync_client::machine::{MachineGrant, MachineMember, MachineRegistration, NamespaceAccess};
use fsync_client::{
    AccountId, AccountStatus, Clock, Error, MemoryStore, NodeId, NodeKind, PutOptions, PutSource,
    Role, Space, SpaceId, Sync,
};
use fsync_tree::ROOT;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;

use super::{Command, Drive, NAMESPACE, config};
use crate::host::Browser;

pub(super) type Services = BTreeMap<AccountId, Service>;

#[derive(Clone)]
pub(super) struct Service {
    sync: Sync,
    space: SpaceId,
    expires_ms: u64,
}

fn permission(
    now: u64,
    minutes: u32,
    role: Role,
    checkpoint: bool,
    limit: Option<u32>,
    history: bool,
) -> Result<MachineGrant, Error> {
    if !(15..=525_600).contains(&minutes)
        || !matches!(role, Role::Reader | Role::Writer)
        || ((checkpoint || limit.is_some()) && role != Role::Writer)
        || limit == Some(0)
    {
        return Err(Error::InvalidArgument(
            "Choose a reader or writer grant for 15 minutes to one year.".into(),
        ));
    }
    let mut grant = MachineGrant::reader(now + u64::from(minutes) * 60_000);
    grant.role = role;
    grant.checkpointer = checkpoint;
    grant.byte_limit = limit.map(u64::from);
    grant.with_history = history;
    Ok(grant)
}

/// What a service inherits from a parent folder once its own grant here expires.
fn above(space: &Space, account: AccountId) -> Result<Option<Value>, Error> {
    Ok(space
        .machine_access_above(account)?
        .map(|m| json!({"role":m.role,"expires":m.expires_at_ms})))
}

impl Drive {
    pub(super) async fn service(&self, cmd: Command) -> Result<Value, Error> {
        let owner = self.device()?;
        let AccountStatus::Ready {
            account_id: owner_id,
            ..
        } = owner.device_status()
        else {
            return Err(Error::NoAccount);
        };
        let registry = owner.machines();
        let now = Browser.now_unix_ms();
        self.services
            .borrow_mut()
            .retain(|_, svc| svc.expires_ms > now);
        match cmd {
            Command::ServiceAccounts => {
                let accounts = registry.list().await?;
                let policies = registry.namespace_grants().await?;
                let mut grants: BTreeMap<AccountId, Vec<Value>> = BTreeMap::new();
                let mut names: BTreeMap<SpaceId, Option<String>> = BTreeMap::new();
                let mut unavailable = 0;
                if accounts.iter().any(|m| !m.revoked) {
                    for info in owner
                        .followed_spaces()?
                        .into_iter()
                        .filter(|s| s.owner == owner_id && s.namespace == NAMESPACE)
                    {
                        let space = self.space(info.space_id).await?;
                        let Ok(members) = space.machine_members() else {
                            unavailable += 1;
                            continue;
                        };
                        if members.is_empty() {
                            continue;
                        }
                        let name = self.folder_name(info.space_id).await;
                        names.insert(info.space_id, name.clone());
                        for member in members {
                            grants.entry(member.account_id).or_default().push(json!({
                                "space":info.space_id,"name":name,"role":member.role,
                                "checkpoint":member.checkpointer,"limit":member.byte_limit,
                                "inherited":member.inherited,"expires":member.expires_at_ms,
                                "history":member.with_history,
                                "above":above(&space, member.account_id)?
                            }));
                        }
                    }
                }
                let mut rules = BTreeMap::new();
                for (id, p) in policies {
                    let mut roots = Vec::new();
                    for root in registry.namespace_coverage(id).await? {
                        let name = match names.get(&root.space_id) {
                            Some(name) => name.clone(),
                            None => {
                                let name = self.folder_name(root.space_id).await;
                                names.insert(root.space_id, name.clone());
                                name
                            }
                        };
                        let (state, expires) = match root.access {
                            NamespaceAccess::Current => ("current", None),
                            NamespaceAccess::Kept { expires_at_ms } => {
                                ("kept", Some(expires_at_ms))
                            }
                            NamespaceAccess::Ended => ("ended", None),
                            NamespaceAccess::Pending => ("pending", None),
                            NamespaceAccess::Unavailable => ("unavailable", None),
                        };
                        roots.push(json!({
                            "space":root.space_id,"name":name,"state":state,"expires":expires
                        }));
                    }
                    rules.insert(
                        id,
                        json!({
                            "expires":p.expires_at_ms,"role":p.role,"limit":p.byte_limit,
                            "checkpoint":p.checkpointer,"history":p.with_history,"roots":roots
                        }),
                    );
                }
                let live = self.services.borrow();
                let list = accounts.into_iter().filter(|m| !m.revoked).map(|m| {
                    json!({"id":m.account_id,"label":m.label,"local":live.contains_key(&m.account_id),
                        "grants":grants.remove(&m.account_id).unwrap_or_default(),
                        "policy":rules.remove(&m.account_id)})
                }).collect::<Vec<_>>();
                Ok(json!({"owner":owner_id,"accounts":list,"unavailable":unavailable}))
            }
            Command::InspectService { request } => {
                let machine = MachineRegistration::from_request_json(
                    &request,
                    &self.origin,
                    NAMESPACE,
                    owner_id,
                )?;
                Ok(
                    json!({"id":machine.account_id(),"device":machine.device_id(),"label":machine.device_label()}),
                )
            }
            Command::RegisterService {
                request,
                account,
                label,
            } => {
                let machine = MachineRegistration::from_request_json(
                    &request,
                    &self.origin,
                    NAMESPACE,
                    owner_id,
                )?;
                if account != machine.account_id() {
                    return Err(Error::InvalidArgument(
                        "The request changed. Check the account ID again.".into(),
                    ));
                }
                let registered = registry.register(&machine, label.trim()).await?;
                Ok(json!(registered))
            }
            Command::GrantDriveService {
                account,
                role,
                minutes,
                checkpoint,
                limit,
                history,
            } => {
                let grant = permission(now, minutes, role, checkpoint, limit, history)?;
                let error = match registry.delegate_namespace(account, grant).await {
                    Ok(_) => owner.flush().await.err(),
                    Err(e @ Error::Store(_)) => return Err(e),
                    // The rule is saved before it is applied. Sync resumes the rest, and
                    // `ServiceAccounts` lists what each drive got so far.
                    Err(e) => {
                        let saved = registry.namespace_grants().await?;
                        if !saved.contains(&(account, grant)) {
                            return Err(e);
                        }
                        // Another space can have failed without affecting this rule.
                        let left = registry.namespace_coverage(account).await?;
                        left.iter()
                            .any(|r| {
                                matches!(
                                    r.access,
                                    NamespaceAccess::Pending | NamespaceAccess::Unavailable
                                )
                            })
                            .then_some(e)
                    }
                };
                let error = error.map(|e| {
                    let e = super::public_error(e).unchecked_into::<js_sys::Error>();
                    String::from(e.message())
                });
                Ok(json!({"error":error}))
            }
            Command::StopDriveService { account } => {
                registry.stop_namespace(account).await?;
                Ok(Value::Null)
            }
            Command::Services { space } => {
                let target = self.space(space).await?;
                let registrations = registry.list().await?;
                let live = self.services.borrow();
                let list = target.machine_members()?.into_iter().map(|m| {
                    let above = above(&target, m.account_id)?;
                    let registration = registrations.iter().find(|r| r.account_id == m.account_id);
                    Ok(json!({"id":m.account_id,"role":m.role,"inherited":m.inherited,"above":above,
                        "history":m.with_history,
                        "label":registration.map(|r| &r.label),"checkpoint":m.checkpointer,"limit":m.byte_limit,
                        "expires":m.expires_at_ms,"local":live.get(&m.account_id).is_some_and(|svc| svc.space == space)}))
                }).collect::<Result<Vec<_>, Error>>()?;
                Ok(json!(list))
            }
            Command::GrantService {
                space,
                node,
                label,
                account,
                role,
                minutes,
                checkpoint,
                limit,
                history,
            } => {
                let grant = permission(now, minutes, role, checkpoint, limit, history)?;
                if let Some(account) = account {
                    let folder = self.node(space, node).await?;
                    if folder.kind().await? != (NodeKind::Folder, false) {
                        return Err(Error::InvalidArgument("Choose a live folder.".into()));
                    }
                    let target = folder.delegate_machine(account, grant).await?;
                    owner.flush().await?;
                    return Ok(json!({"space":target,"account":account}));
                }
                if minutes > 1440 || history {
                    return Err(Error::InvalidArgument(
                        "Temporary services can access current files for up to one day.".into(),
                    ));
                }
                self.grant_service(space, node, label.trim(), grant).await
            }
            Command::RunService {
                space,
                account,
                save,
            } => {
                let (folder, member) = self.authorized_service(space, account).await?;
                let result = inventory(&folder, &member, save).await?;
                if save {
                    owner.flush().await?;
                }
                Ok(result)
            }
            Command::ServiceCheckpoint { space, account } => {
                let (folder, member) = self.authorized_service(space, account).await?;
                if !member.checkpointer {
                    return Err(Error::InvalidArgument(
                        "This service cannot sign checkpoints.".into(),
                    ));
                }
                let checkpoint = folder.checkpoint_now().await?;
                owner.flush().await?;
                Ok(json!(checkpoint.seq))
            }
            Command::RemoveService { space, account } => {
                let target = self.space(space).await?;
                if !target
                    .machine_members()?
                    .iter()
                    .any(|m| m.account_id == account && !m.inherited)
                {
                    return Err(Error::InvalidArgument(
                        "Choose a service with direct access.".into(),
                    ));
                }
                target.remove_member(account).await?;
                let local = self.services.borrow_mut().remove(&account);
                if let Some(svc) = local {
                    let _ = svc.sync.sign_out().await;
                }
                Ok(Value::Null)
            }
            Command::RevokeService { account } => {
                registry.revoke(account).await?;
                let local = self.services.borrow_mut().remove(&account);
                if let Some(svc) = local {
                    let _ = svc.sync.sign_out().await;
                }
                Ok(Value::Null)
            }
            _ => Err(Error::InvalidArgument("Unknown service command.".into())),
        }
    }

    async fn folder_name(&self, space: SpaceId) -> Option<String> {
        let dir = self.directory(space).await.ok()?;
        let root = dir.entry(ROOT).await.ok()?;
        Some(root.name).filter(|name| !name.is_empty())
    }

    async fn grant_service(
        &self,
        space: SpaceId,
        node: NodeId,
        label: &str,
        grant: MachineGrant,
    ) -> Result<Value, Error> {
        let owner = self.device()?;
        let AccountStatus::Ready {
            account_id: owner_id,
            ..
        } = owner.device_status()
        else {
            return Err(Error::NoAccount);
        };
        if self.services.borrow().len() >= 8 {
            return Err(Error::InvalidArgument(
                "Close or revoke a service before starting another.".into(),
            ));
        }
        let folder = self.node(space, node).await?;
        if folder.kind().await? != (NodeKind::Folder, false) {
            return Err(Error::InvalidArgument("Choose a live folder.".into()));
        }
        let mut cfg = config(&self.origin, label);
        cfg.policy.cache_limit_bytes = 8 << 20;
        let service = Sync::open(cfg, crate::host::browser_host(MemoryStore::new())).await?;
        let request = service.prepare_machine(owner_id).await?;
        let registry = owner.machines();
        let account = match registry.register(&request, label).await {
            Ok(account) => account,
            Err(e) => {
                // The owner may have committed registration before losing
                // the service creation reply. No private key is persisted here.
                let _ = registry.revoke(request.account_id()).await;
                return Err(e);
            }
        };
        let target = match folder.delegate_machine(account, grant).await {
            Ok(s) => s,
            Err(e) => {
                // If promotion or the keyring reply is lost, end access even
                // when the caller cannot identify the newly mounted space.
                let _ = registry.revoke(account).await;
                return Err(e);
            }
        };
        self.services.borrow_mut().insert(
            account,
            Service {
                sync: service,
                space: target,
                expires_ms: grant.expires_at_ms / 1000 * 1000,
            },
        );
        Ok(json!({"space":target,"account":account}))
    }

    /// A locally cached directory is insufficient. A service action must first
    /// succeed at an authenticated, online check for this exact grant.
    async fn authorized_service(
        &self,
        space: SpaceId,
        account: AccountId,
    ) -> Result<(Space, MachineMember), Error> {
        let service = self
            .services
            .borrow()
            .get(&account)
            .filter(|s| s.space == space)
            .cloned()
            .ok_or_else(|| Error::InvalidArgument("This service session has ended.".into()))?;
        self.device()?.flush().await?; // finish rewraps and the history-break checkpoint
        service.sync.flush().await?;
        let folder = service.sync.space_by_id(space).await?;
        folder.checkpoints().await?;
        let member = folder
            .machine_members()?
            .into_iter()
            .find(|m| m.account_id == account)
            .ok_or(Error::NotFound)?;
        Ok((folder, member))
    }
}

/// Read only from the machine's replica and use only its signing keys to write.
async fn inventory(folder: &Space, member: &MachineMember, save: bool) -> Result<Value, Error> {
    if save && member.role != Role::Writer {
        return Err(Error::InvalidArgument(
            "This service has read-only access.".into(),
        ));
    }
    const LIMIT: usize = 1_000;
    let dir = folder.directory().await?;
    let mut entries = dir.children(ROOT, None, LIMIT + 1).await?;
    let truncated = entries.len() > LIMIT;
    entries.truncate(LIMIT);
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    let report = if save {
        let stamp = Browser.now_unix_ms();
        let mut filename = String::from("Folder inventory.txt");
        for n in 2..=LIMIT + 2 {
            if !names.contains(&filename.as_str()) {
                break;
            }
            filename = format!("Folder inventory {n}.txt");
        }
        if truncated && folder.node(&format!("/{filename}")).await?.is_some() {
            filename = format!("Folder inventory {stamp}.txt");
        }
        let mut text = format!(
            "Folder inventory\nService account {}\n\n",
            member.account_id
        );
        for name in &names {
            // Keep embedded newlines in a filename from forging another item.
            let escaped = serde_json::to_string(name)
                .map_err(|_| Error::Protocol("cannot encode report".into()))?;
            text.push_str(&escaped);
            text.push('\n');
        }
        if truncated {
            text.push_str("\nOnly the first 1,000 entries are included.\n");
        }
        let root = folder.node_by_id(ROOT).await?.ok_or(Error::NotFound)?;
        root.create_file(
            &filename,
            PutSource::Bytes(text.into_bytes()),
            PutOptions {
                media_type: Some("text/plain".into()),
                mtime_ms: Some(stamp),
                ..PutOptions::default()
            },
        )
        .await?;
        folder.flush().await?;
        Some(filename)
    } else {
        None
    };
    Ok(
        json!({"count":names.len(),"names":&names[..names.len().min(6)],"truncated":truncated,"report":report}),
    )
}
