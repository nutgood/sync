//! Decisions are kept in the browser worker. Only public enrollment details
//! and outcomes leave it. Recovery uses a separate, disposable identity.
use crate::{Device, Playground, Result};
use fsync_client::{
    AccountId, AccountStatus, Confidentiality, EnrollmentOutcome, EnrollmentRequest, KeyChoice,
    PutSource, SignUpOutcome, SpaceId, Sync,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

struct Tablet {
    device: Device,
    request: EnrollmentRequest,
    approved: bool,
}
struct Backup {
    name: String,
    client: Device,
    key: fsync_client::MasterKeyCeremony,
    space: SpaceId,
}

struct Homes {
    name: String,
    account: AccountId,
    home: SpaceId,
    vault: SpaceId,
    _owner: Device,
}

const NOTE: &str = "/lunch.txt";
const SAVED: &str = "Lunch at 12.";
const LOCAL: &str = "Lunch at 1.";

#[derive(Default)]
pub struct Identities {
    tablet: Mutex<Option<Tablet>>,
    backup: Mutex<Option<Backup>>,
    homes: Mutex<Option<Homes>>,
}
pub(crate) fn account(s: &Sync) -> Result<AccountId> {
    if let AccountStatus::Ready { account_id, .. } = s.account_status() {
        Ok(account_id)
    } else {
        Err("Sign in to the demo account first".into())
    }
}

impl Playground {
    pub(super) async fn identity(&self, c: &Value, op: &str) -> Result<Value> {
        let owner = &self.devices[0].sync;
        let devices = owner.devices();
        match op {
            "id-homes" => {
                let name = format!(
                    "homes-{}",
                    hex::encode(fsync_server::ids::random_bytes::<4>()?)
                );
                let device = self.device("Owner", &name).await?;
                let sync = &device.sync;
                let account = sync.sign_in_plaintext().await?;
                let home = sync.home("Library", Confidentiality::Plaintext).await?;
                home.put(
                    "/hours.txt",
                    PutSource::Bytes(b"Open at 9.".to_vec()),
                    Default::default(),
                )
                .await?;
                home.flush().await?;
                // An explicitly confirmed primary device can also create
                // encrypted spaces. A later sign-in grants no such key.
                Self::confirm(sync).await?;
                let vault = sync.create_space("Vault").await?;
                vault
                    .put(
                        "/diary.txt",
                        PutSource::Bytes(b"Private note.".to_vec()),
                        Default::default(),
                    )
                    .await?;
                vault.flush().await?;
                let (home, vault) = (home.id(), vault.id());
                *self.identities.homes.lock().await = Some(Homes {
                    name,
                    account,
                    home,
                    vault,
                    _owner: device,
                });
                Ok(json!({"account":account,"home":home,"vault":vault}))
            }
            "id-home-open" => {
                let slot = self.identities.homes.lock().await;
                let homes = slot.as_ref().ok_or("Create the Library first")?;
                let device = self.device("New device", &homes.name).await?;
                let sync = &device.sync;
                if !sync.offer_plaintext_sign_in().await?
                    || sync.sign_in_plaintext().await? != homes.account
                {
                    return Err("This account does not offer a readable home".into());
                }
                let library = sync.home("Library", Confidentiality::Plaintext).await?;
                sync.flush().await?;
                let hours = library
                    .node("/hours.txt")
                    .await?
                    .ok_or("The new device could not find the hours")?
                    .read_all()
                    .await?;
                let private = sync.space_by_id(homes.vault).await.is_ok();
                if !sync.plaintext_only() || library.id() != homes.home || private {
                    return Err("Unexpected access on the new device".into());
                }
                Ok(
                    json!({"account":homes.account,"home":library.id(),"text":String::from_utf8(hours)?,"private":private}),
                )
            }
            "id-devices" => Ok(
                json!({"devices":devices.list().await?.iter().map(|d|json!({"id":d.device_id,"label":d.label,
                    "enrolled":d.enrolled_at_n,"keys":d.keys.len(),"current":d.this_device})).collect::<Vec<_>>()}),
            ),
            "id-session" => {
                let user = owner.me().await?;
                owner.sign_out().await?;
                let next = owner.me().await?;
                if user.account_id != next.account_id {
                    return Err("Session reopened for a different account".into());
                }
                Ok(json!({"id":user.account_id,"email":user.email,"plan":user.plan}))
            }
            "id-request" => {
                let mut slot = self.identities.tablet.lock().await;
                if slot.is_some() {
                    return Err("Finish the current pairing before starting another".into());
                }
                let tablet = self.device("Tablet", "mira").await?;
                let choice = if c["own"] == true {
                    KeyChoice::Own
                } else {
                    KeyChoice::Primary
                };
                let req = tablet.sync.request_enrollment(choice).await?;
                let request = devices
                    .pending()
                    .await?
                    .into_iter()
                    .find(|e| e.enrollment_id == req.enrollment_id)
                    .ok_or("No matching enrollment request")?;
                if req.code != request.code || req.fingerprint != request.fingerprint {
                    return Err("Pairing details did not match".into());
                }
                let out = json!({"code":request.code,"fingerprint":request.fingerprint,"key":choice,"label":request.device_label,"id":request.enrollment_id});
                *slot = Some(Tablet {
                    device: tablet,
                    request,
                    approved: false,
                });
                Ok(out)
            }
            "id-approve" | "id-decline" | "id-revoke" => {
                let mut slot = self.identities.tablet.lock().await;
                let tablet = slot.as_mut().ok_or("Request pairing on a tablet first")?;
                if op == "id-revoke" {
                    let AccountStatus::Ready { device_id, .. } =
                        tablet.device.sync.account_status()
                    else {
                        return Err("Tablet is not enrolled".into());
                    };
                    let result = devices.revoke(device_id).await?;
                    *slot = None;
                    return Ok(
                        json!({"revoked":device_id,"incomplete":result.incomplete_spaces.len(),"unrotated":result.unrotated.len(),"withoutHolder":result.without_holder.len(),"unrecoverable":result.unrecoverable.len()}),
                    );
                }
                if tablet.approved {
                    return Err("Tablet is already enrolled".into());
                }
                if op == "id-decline" {
                    devices.decline(&tablet.request.enrollment_id).await?;
                    if tablet.device.sync.await_enrollment().await? != EnrollmentOutcome::Declined {
                        return Err("Decline is pending".into());
                    }
                    *slot = None;
                    return Ok(json!({"declined":true}));
                }
                devices
                    .approve_request(&tablet.request, tablet.request.requested_key)
                    .await?;
                if !matches!(
                    tablet.device.sync.await_enrollment().await?,
                    EnrollmentOutcome::Approved { .. }
                ) {
                    return Err("Enrollment is pending".into());
                }
                tablet.approved = true;
                tablet.device.sync.flush().await?;
                Ok(
                    json!({"approved":true,"spaces":tablet.device.sync.followed_spaces()?.len(),"account":account(&tablet.device.sync)?}),
                )
            }
            "id-tablet-read" | "id-tablet-write" => {
                let slot = self.identities.tablet.lock().await;
                let tablet = slot
                    .as_ref()
                    .filter(|t| t.approved)
                    .ok_or("Approve the tablet first")?;
                let sync = &tablet.device.sync;
                sync.flush().await?;
                let home = sync.space_by_id(self.home.get()).await?;
                let path = "/welcome.txt";
                if op == "id-tablet-write" {
                    let text = c["text"].as_str().ok_or("Give the tablet a note to save")?;
                    if text.len() > 1024 {
                        return Err("Use a note of at most 1,024 bytes".into());
                    }
                    home.put(
                        path,
                        PutSource::Bytes(text.as_bytes().to_vec()),
                        Default::default(),
                    )
                    .await?;
                    home.flush().await?;
                }
                let text = home
                    .node(path)
                    .await?
                    .ok_or("The meeting note is missing from Studio")?
                    .read_all()
                    .await?;
                Ok(json!({"text":String::from_utf8(text)?}))
            }
            "id-backup" => {
                let mut slot = self.identities.backup.lock().await;
                let name = format!(
                    "recovery-{}",
                    hex::encode(fsync_server::ids::random_bytes::<4>()?)
                );
                let client = self.device("Original", &name).await?;
                let SignUpOutcome::Created { account_id } = client.sync.sign_up().await? else {
                    return Err("Could not create the recovery account".into());
                };
                let key = client.sync.master_key_ceremony().ok_or("Missing backup")?;
                Self::confirm(&client.sync).await?;
                // Only the first draft reaches the server. Keep the other
                // one in the original device's outbox until we replace it.
                let notes = client.sync.space("Lunch").await?;
                for draft in [SAVED, LOCAL] {
                    notes
                        .put(
                            NOTE,
                            fsync_client::PutSource::Bytes(draft.as_bytes().to_vec()),
                            Default::default(),
                        )
                        .await?;
                    if draft == SAVED {
                        notes.flush().await?;
                    }
                }
                let space = notes.id();
                *slot = Some(Backup {
                    name,
                    client,
                    key,
                    space,
                });
                Ok(json!({"account":account_id,"space":space,"saved":SAVED,"local":LOCAL}))
            }
            "id-start-reset" | "id-cancel-reset" | "id-recover" | "id-replace" => {
                let mut slot = self.identities.backup.lock().await;
                let backup = slot.as_mut().ok_or("Create the recovery account first")?;
                let sync = &backup.client.sync;
                if op == "id-recover" {
                    let replacement = self.device("Replacement", &backup.name).await?;
                    let recovery = replacement.sync.recover(&backup.key.text).await?;
                    let count = recovery.other_devices.len();
                    let next = recovery.complete(&replacement.sync, Vec::new()).await?;
                    Self::confirm(&replacement.sync).await?;
                    let recovered = account(&replacement.sync)?;
                    if recovered != account(sync)? || next.text == backup.key.text {
                        return Err("Could not verify restored account and new key".into());
                    }
                    backup.key = next;
                    backup.client = replacement;
                    let restored = &backup.client.sync;
                    restored.flush().await?;
                    let text = restored
                        .space_by_id(backup.space)
                        .await?
                        .node(NOTE)
                        .await?
                        .ok_or("The saved note is missing")?
                        .read_all()
                        .await?;
                    if text != SAVED.as_bytes() {
                        return Err(
                            "The restored copy differs from the one sent to the server".into()
                        );
                    }
                    return Ok(json!({"account":recovered,"removed":count,"rotated":true,
                        "text":String::from_utf8(text)?}));
                }
                if op == "id-replace" {
                    let current = sync.recovery().replace_master_key().await?;
                    Self::confirm(sync).await?;
                    backup.key = current;
                    return Ok(json!({"rotated":true}));
                }
                if op == "id-start-reset" {
                    sync.recovery().start_reset().await?;
                } else {
                    sync.recovery().cancel_reset().await?
                }
                Ok(json!({"reset":sync.me().await?.reset.is_some()}))
            }
            _ => Err("Unknown account operation".into()),
        }
    }
}
