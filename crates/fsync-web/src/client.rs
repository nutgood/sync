//! Standalone worker bindings. Application-specific UI code is excluded
//! from this build. File and chunk bodies never pass through JSON.

use std::{cell::RefCell, collections::HashMap};

use fsync_client::{
    AccountStatus, EnrollmentOutcome, EnrollmentRequest, Error, Event, HostError, KeyChoice,
    ManifestId, Node, NodeId, NodeKind, PutOptions, SpaceId, Sync, Transfer, VersionId,
};
use futures::future::{Either, select};
use serde::Deserialize;
use serde_json::{Value, json};
use wasm_bindgen::prelude::*;

use crate::{
    host,
    session::{offline, phase, pin_state, pin_summary, status},
};

/// Held by the scanner queue until the last adjacent small write finishes.
#[wasm_bindgen]
pub struct FileWrites {
    _group: fsync_client::FileWriteGroup,
}

#[wasm_bindgen]
pub struct BrowserClient {
    sync: Sync,
    requests: RefCell<HashMap<u32, Transfer>>,
    #[cfg(feature = "sqlite")]
    databases: crate::sql::Databases,
}

fn error(e: Error) -> JsValue {
    let name = match e {
        Error::Host(HostError::Cancelled) => "AbortError",
        Error::Offline => "OfflineError",
        Error::VersionGone | Error::NotFound => "NotFoundError",
        Error::Tamper(_) | Error::SpaceFaulted(_) => "VerificationError",
        Error::Store(fsync_client::StoreError::QuotaExceeded) | Error::QuotaExceeded => {
            "QuotaExceededError"
        }
        _ => "SyncError",
    };
    let message = match &e {
        Error::Server { code, .. } => format!("Sync server returned {}", code.as_str()),
        Error::Host(HostError::Cancelled) => "Transfer cancelled".into(),
        Error::InvalidArgument(reason) => reason.clone(),
        _ => e.to_string(),
    };
    let err = js_sys::Error::new(&message);
    err.set_name(name);
    err.into()
}

#[derive(Deserialize)]
struct Input {
    path: String,
    media: Option<String>,
    modified: Option<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum Command {
    Begin,
    StoragePolicy,
    StorageOptions,
    StorageStatus {
        space: SpaceId,
    },
    ReviewNative {
        space: SpaceId,
    },
    SetServerAccess {
        space: SpaceId,
        access: fsync_client::ServerAccess,
    },
    AdoptNative {
        space: SpaceId,
        plan: fsync_client::ImportPlan,
    },
    EnableNative {
        space: SpaceId,
    },
    SignInPlaintext,
    GrantPlaintext,
    OpenHome {
        name: String,
        confidentiality: fsync_client::Confidentiality,
    },
    SpaceProfile {
        space: SpaceId,
    },
    Confirm {
        answers: Vec<(u8, String)>,
    },
    RequestEnrollment,
    CancelEnrollment,
    AwaitEnrollment,
    Enrollments,
    Approve {
        request: EnrollmentRequest,
    },
    Recover {
        key: String,
    },
    Status,
    Flush {
        space: Option<SpaceId>,
    },
    Retry,
    Space {
        name: String,
        confidentiality: Option<fsync_client::Confidentiality>,
    },
    Pending {
        space: SpaceId,
    },
    Discard {
        space: SpaceId,
        intent: String,
    },
    List {
        space: SpaceId,
        path: String,
    },
    Stat {
        space: SpaceId,
        path: String,
    },
    Pins,
    RefreshPins,
    Pin {
        space: SpaceId,
        path: String,
        offline: bool,
    },
    Unpin {
        space: SpaceId,
        node: NodeId,
    },
    Write {
        space: SpaceId,
        files: Vec<Input>,
        expected: Option<VersionId>,
    },
    Read {
        space: SpaceId,
        path: String,
        version: Option<VersionId>,
        range: Option<(u64, u64)>,
    },
    PutBlob {
        space: SpaceId,
        name: String,
        media: String,
    },
    GetBlob {
        space: SpaceId,
        id: ManifestId,
        range: Option<(u64, u64)>,
    },
    Blobs {
        space: SpaceId,
    },
    Sql {
        space: SpaceId,
        action: Value,
    },
}

#[wasm_bindgen]
impl BrowserClient {
    pub async fn open(
        origin: String,
        namespace: String,
        client: String,
        label: String,
    ) -> Result<BrowserClient, JsValue> {
        let config = host::config(&origin, &namespace, &client, &label);
        let sync = Sync::open(config, host::device_host())
            .await
            .map_err(error)?;
        Ok(Self::new(sync))
    }

    /// Each connected document gets independent database handles and
    /// cancellation state. The replica, transport and outbox are shared.
    pub fn session(&self) -> BrowserClient {
        Self::new(self.sync.clone())
    }

    pub fn group_file_writes(&self) -> FileWrites {
        FileWrites {
            _group: self.sync.group_file_writes(),
        }
    }

    pub async fn execute(
        &self,
        id: u32,
        request: &str,
        payload: JsValue,
    ) -> Result<String, JsValue> {
        let action: Command = serde_json::from_str(request)
            .map_err(|_| js_sys::Error::new("Invalid Sync request"))?;
        let tracked = matches!(
            action,
            Command::Read { .. }
                | Command::Write { .. }
                | Command::PutBlob { .. }
                | Command::GetBlob { .. }
        );
        let work = self.dispatch(action, payload);
        let result = if tracked {
            let job = self.sync.transfer();
            self.requests.borrow_mut().insert(id, job.clone());
            let result = job.run(work).await;
            self.requests.borrow_mut().remove(&id);
            let progress = job.progress();
            result.map(|value| {
                if let Some((space, intent)) = progress.intent {
                    json!({"value":value, "write":{"space":space,"intent":intent.to_string(),
                        "bytes":progress.prepared_bytes, "pendingBytes":progress.pending_bytes}})
                } else {
                    json!({"value":value})
                }
            })
        } else {
            work.await.map(|value| json!({"value":value}))
        };
        result.map(|value| value.to_string()).map_err(error)
    }

    pub fn cancel(&self, id: u32) -> bool {
        let handle = self.requests.borrow().get(&id).cloned();
        handle.is_some_and(|h| h.cancel())
    }

    pub async fn run(&self, emit: js_sys::Function) -> Result<(), JsValue> {
        let mut events = self.sync.events();
        let mut run = self.sync.run();
        loop {
            let event = match select(run, Box::pin(events.next())).await {
                Either::Left((done, _)) => return done.map_err(error),
                Either::Right((None, _)) => return Ok(()),
                Either::Right((Some(event), pending)) => {
                    run = pending;
                    event
                }
            };
            let value = match event {
                Event::StatusChanged(s) => json!({"type":"status","status":status(&s)}),
                Event::SpaceAccessChanged { space }
                | Event::SpaceAdded { space }
                | Event::SpaceUpdated { space, .. } => {
                    json!({"type":"changed","space":space})
                }
                Event::WriteCommitted { space, intent, seq } => {
                    json!({"type":"committed","space":space,"intent":intent.to_string(),"seq":seq.to_string()})
                }
                Event::AccountUsageUpdated {
                    space,
                    seq,
                    account,
                } => json!({
                    "type":"usage",
                    "space":space,
                    "seq":seq.to_string(),
                    "account":{
                        "used":account.used.to_string(),
                        "reserved":account.reserved.to_string(),
                        "quota":account.quota.to_string(),
                        "plan":account.plan
                    }
                }),
                Event::WriteBlocked {
                    space,
                    intent,
                    code,
                } => {
                    json!({"type":"blocked","space":space,"intent":intent.to_string(),"code":code.as_str()})
                }
                Event::Conflict { space, node } => {
                    json!({"type":"conflict","space":space,"node":node})
                }
                Event::DeviceRemoved | Event::DeviceVerificationRequired => {
                    return Err(js_sys::Error::new("This device needs to sign in again.").into());
                }
                Event::Tamper { space, .. } => json!({"type":"verificationFailed","space":space}),
                Event::EnrollmentRequested { .. } => json!({"type":"enrollment"}),
                Event::PinsChanged { space } => json!({"type":"pins","space":space}),
                _ => continue,
            };
            emit.call1(&JsValue::UNDEFINED, &value.to_string().into())?;
        }
    }

    pub fn shutdown(&self) {
        self.sync.shutdown();
    }
}

impl BrowserClient {
    fn new(sync: Sync) -> Self {
        Self {
            sync,
            requests: RefCell::default(),
            #[cfg(feature = "sqlite")]
            databases: crate::sql::Databases::default(),
        }
    }

    async fn node(&self, space: SpaceId, path: &str) -> Result<Node, Error> {
        self.sync
            .space_by_id(space)
            .await?
            .node(path)
            .await?
            .ok_or(Error::NotFound)
    }

    async fn dispatch(&self, request: Command, payload: JsValue) -> Result<Value, Error> {
        use Command::*;
        let s = &self.sync;
        match request {
            Begin => {
                let established = matches!(s.account_status(), AccountStatus::Ready { .. });
                if established || s.account_status() == AccountStatus::NoAccount {
                    match s.devices().removed().await {
                        Ok(true) => return Ok(json!({"phase":"removed"})),
                        // A trusted device may keep editing its local replica
                        // through a network outage. Never ignore a rejection,
                        // an enrollment failure or a failed verification.
                        Err(Error::Offline) if established => {}
                        result => {
                            result?;
                        }
                    }
                }
                phase(s).await
            }
            Confirm { answers } => {
                s.confirm_master_key(&answers).await?;
                phase(s).await
            }
            RequestEnrollment => {
                let req = match s.pending_upgrade() {
                    Some(request) => request,
                    None => s.request_enrollment(KeyChoice::Primary).await?,
                };
                Ok(json!({"phase":"pairing","code":req.code,"fingerprint":req.fingerprint}))
            }
            CancelEnrollment => {
                s.cancel_enrollment().await?;
                if s.plaintext_only() {
                    phase(s).await
                } else {
                    Ok(json!({"phase":"newDevice"}))
                }
            }
            AwaitEnrollment => {
                if !matches!(
                    s.await_enrollment().await?,
                    EnrollmentOutcome::Approved {
                        key: KeyChoice::Primary
                    }
                ) {
                    return Err(Error::InvalidArgument(
                        "Device approval expired or was declined.".into(),
                    ));
                }
                phase(s).await
            }
            Enrollments => Ok(json!(s.devices().pending().await?)),
            Approve { request } => {
                s.devices()
                    .approve_request(&request, request.requested_key)
                    .await?;
                Ok(Value::Null)
            }
            Recover { key } => {
                if s.account_status() != AccountStatus::NoAccount {
                    return Err(Error::InvalidArgument(
                        "This browser is already registered.".into(),
                    ));
                }
                s.recover(key.trim()).await?;
                phase(s).await
            }
            Status => Ok(status(&s.status())),
            Flush { space: Some(id) } => {
                s.space_by_id(id).await?.flush().await?;
                Ok(Value::Null)
            }
            Flush { space: None } => {
                s.flush().await?;
                Ok(status(&s.status()))
            }
            Retry => {
                s.retry_blocked().await?;
                Ok(Value::Null)
            }
            StoragePolicy => Ok(json!(s.space_policy()?)),
            StorageOptions => Ok(json!(s.sign_in_options().await?)),
            StorageStatus { space } => {
                Ok(json!(s.space_by_id(space).await?.storage_status().await?))
            }
            SetServerAccess { space, access } => Ok(json!(
                s.space_by_id(space)
                    .await?
                    .set_server_access(access)
                    .await?
            )),
            ReviewNative { space } => Ok(json!(s.space_by_id(space).await?.review_native().await?)),
            AdoptNative { space, plan } => {
                Ok(json!(s.space_by_id(space).await?.adopt_native(plan).await?))
            }
            EnableNative { space } => Ok(json!(s.space_by_id(space).await?.enable_native().await?)),
            SignInPlaintext => {
                s.sign_in_plaintext().await?;
                phase(s).await
            }
            GrantPlaintext => {
                s.request_plaintext_access().await?;
                Ok(Value::Null)
            }
            OpenHome {
                name,
                confidentiality,
            } => Ok(json!(s.home(&name, confidentiality).await?.id())),
            SpaceProfile { space } => Ok(json!(s.space_by_id(space).await?.confidentiality()?)),
            Space {
                name,
                confidentiality,
            } => {
                let space = if let Some(mode) = confidentiality {
                    s.space_with_confidentiality(&name, mode).await?
                } else {
                    s.space(&name).await?
                };
                Ok(json!(space.id()))
            }
            Pending { space } => {
                let writes = s.space_by_id(space).await?.pending().await?;
                Ok(Value::Array(
                    writes
                        .iter()
                        .map(|p| {
                            json!({
                                "space":space, "intent":p.intent.to_string(), "label":p.label,
                                "state":p.state, "pendingBytes":p.pending_bytes,
                                "blocked":p.blocked.as_ref().map(|code|code.as_str())
                            })
                        })
                        .collect(),
                ))
            }
            Discard { space, intent } => {
                let id = intent
                    .parse()
                    .map_err(|_| Error::InvalidArgument("Invalid write ID".into()))?;
                s.space_by_id(space).await?.cancel_pending(id).await?;
                Ok(Value::Null)
            }
            List { space, path } => {
                let files = s.space_by_id(space).await?.list(&path).await?;
                Ok(Value::Array(
                    files
                        .iter()
                        .map(|f| {
                            json!({
                                "id":f.node_id,"name":f.name,"deleted":f.deleted,
                                "kind": match f.kind {
                                    NodeKind::File => "file", NodeKind::Folder => "folder",
                                    NodeKind::Mount => "mount", NodeKind::Document => "document",
                                    NodeKind::Other(_) => "other"
                                }
                            })
                        })
                        .collect(),
                ))
            }
            Stat { space, path } => {
                let Some(node) = s.space_by_id(space).await?.node(&path).await? else {
                    return Ok(Value::Null);
                };
                let info = node.space().directory().await?.entry(node.id()).await?;
                let pin = node
                    .pin_status()
                    .map(|p| json!({"direct":p.direct,"state":pin_state(p.state)}));
                Ok(
                    json!({"id":info.id,"name":info.name,"size":info.size,"media":info.media_type,
                    "version":info.version,"conflict":info.conflict,"pin":pin}),
                )
            }
            Pins | RefreshPins => {
                if matches!(request, RefreshPins) {
                    s.refresh_pins().await?;
                }
                offline(s, s.pins()?.into_iter().map(pin_summary).collect())
            }
            Pin {
                space,
                path,
                offline,
            } => Ok(s
                .space_by_id(space)
                .await?
                .pin(&path, offline)
                .await?
                .map(pin_summary)
                .unwrap_or(Value::Null)),
            Unpin { space, node } => {
                s.space_by_id(space).await?.pin_node(node, false).await?;
                Ok(Value::Null)
            }
            Write {
                space,
                files,
                expected,
            } => {
                let space = s.space_by_id(space).await?;
                let blobs = payload
                    .dyn_into::<js_sys::Array>()
                    .map_err(|_| Error::InvalidArgument("Expected files".into()))?;
                if files.is_empty() || files.len() != blobs.length() as usize {
                    return Err(Error::InvalidArgument("Missing input file".into()));
                }
                let mut values: Vec<_> = files
                    .into_iter()
                    .zip(blobs.iter())
                    .map(|(file, blob)| {
                        let options = PutOptions {
                            media_type: file.media,
                            mtime_ms: file.modified,
                            ..Default::default()
                        };
                        (file.path, host::source(blob), options)
                    })
                    .collect();
                let nodes = if values.len() == 1 {
                    let (path, data, options) = values.pop().expect("one file");
                    let node = if let Some(version) = expected {
                        let node = space.node(&path).await?.ok_or(Error::NotFound)?;
                        node.write_if_current(version, data, options).await?;
                        node
                    } else {
                        space.put(&path, data, options).await?
                    };
                    vec![node]
                } else if expected.is_some() {
                    return Err(Error::InvalidArgument(
                        "Expected version requires one file".into(),
                    ));
                } else {
                    space.put_many(values).await?
                };
                Ok(json!(nodes.iter().map(Node::id).collect::<Vec<_>>()))
            }
            Read {
                space,
                path,
                version,
                range,
            } => {
                let node = self.node(space, &path).await?;
                let stream = match version {
                    Some(id) => node.at(id).await?.read(range),
                    None => node.read(range),
                };
                Ok(json!(host::read_to(stream, &payload).await?))
            }
            PutBlob { space, name, media } => {
                let entry = s
                    .space_by_id(space)
                    .await?
                    .blobs()
                    .put(&name, host::source(payload), &media)
                    .await?;
                Ok(json!(entry.id()))
            }
            GetBlob { space, id, range } => {
                let stream = s
                    .space_by_id(space)
                    .await?
                    .blobs()
                    .get_by_id(id, range)
                    .await?;
                Ok(json!(host::read_to(stream, &payload).await?))
            }
            #[cfg(feature = "sqlite")]
            Sql { space, action } => {
                let action = serde_json::from_value(action)
                    .map_err(|_| Error::InvalidArgument("Invalid SQLite request".into()))?;
                self.databases
                    .dispatch(s.space_by_id(space).await?, action, payload)
                    .await
            }
            #[cfg(not(feature = "sqlite"))]
            Sql { space, action } => {
                let _ = (space, action);
                Err(Error::InvalidArgument(
                    "This Sync build has SQLite disabled. Rebuild with SYNC_WASM_SQLITE=1.".into(),
                ))
            }
            Blobs { space } => {
                let entries = s.space_by_id(space).await?.blobs().list().await?;
                Ok(Value::Array(
                    entries
                        .iter()
                        .map(|b| {
                            json!({
                                "id":b.id(),"name":b.name(),"size":b.size(),"media":b.media_type()
                            })
                        })
                        .collect(),
                ))
            }
        }
    }
}
