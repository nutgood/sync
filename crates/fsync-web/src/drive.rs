//! Thin UI bridge. Only the worker gets a Drive handle. The browser transports
//! binary data separately from these JSON commands, in bounded pieces.
use std::cell::RefCell;

use fsync_client::{
    AccountId, AccountStatus, AutoComplete, DeviceId, Directory, EnrollmentRequest, Error, Event,
    Host, InviteId, KeyChoice, LinkSpace, MemberId, MemoryStore, Node, NodeId, Role, Space,
    SpaceId, Sync, SyncConfig, VersionId,
};
use fsync_tree::ROOT;
use futures::future::{Either, select};
use serde::Deserialize;
use serde_json::{Value, json};
use wasm_bindgen::prelude::*;

use crate::{
    host,
    session::{self, status},
    sql,
};

mod developer;
mod document;
mod files;
mod machine;
mod pins;
mod previews;
mod sharing;
mod views;

const HOME: &str = "My drive";
const STAR_PREFIX: &str = "drive.star.";
const NAMESPACE: &str = "org.fsync.drive";
const CLIENT: &str = "drive-web";

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = driveNotify)]
    fn notify(message: &str);
}

enum Session {
    Device(Sync),
    Link(LinkSpace),
}

#[wasm_bindgen]
pub struct Drive {
    session: Session,
    host: Host,
    // Session proofs and protocol links always use the API origin.
    origin: String,
    web_origin: String,
    // The worker serializes list and scan commands. Hold on to a snapshot only for a
    // sequence of list/scan requests, so live pushes cannot skip or repeat rows.
    page: RefCell<Option<(SpaceId, Directory)>>,
    services: RefCell<machine::Services>,
    databases: sql::Databases,
}

fn public_error(err: Error) -> JsValue {
    let text = match err {
        Error::Server { code, problem } => {
            let mut text = format!("Sync server returned {}", code.as_str());
            // Some refusals name a more specific, equally stable reason.
            if let Some(kind) = problem.kind() {
                text = format!("{text}/{kind}");
            }
            let error = js_sys::Error::new(&text);
            if let Some(seconds) = problem.retry_after {
                let _ = js_sys::Reflect::set(&error, &"retryAfter".into(), &(seconds as f64).into());
            }
            return error.into();
        }
        Error::Tamper(_) | Error::SpaceFaulted(_) =>
            "Verification failed. Sync stopped for this drive. Keep this browser's data and contact your host.".into(),
        Error::UnsupportedEngine =>
            "Update Drive to resume sync. Keep this browser’s data and reload your Drive tabs.".into(),
        // Sending the same request again can never succeed.
        Error::InvalidArgument(reason) => {
            let rejected = js_sys::Error::new(&reason);
            rejected.set_name("DriveRejected");
            return rejected.into();
        }
        Error::VersionGone => "This version is no longer available. Older files in Trash may be missing after a checkpoint recovery.".into(),
        Error::Offline => {
            let offline = js_sys::Error::new("Could not reach the drive. Check your connection.");
            offline.set_name("DriveOffline");
            return offline.into();
        }
        Error::PinCancelled => {
            let cancelled = js_sys::Error::new("Saving this offline copy was cancelled.");
            cancelled.set_name("DriveCancelled");
            return cancelled.into();
        }
        Error::Store(fsync_client::StoreError::QuotaExceeded) =>
            "Browser storage is full. Free some space without clearing this drive’s site data, then try again.".into(),
        Error::Host(fsync_client::HostError::Cancelled) => "Sign in again to continue.".into(),
        other => other.to_string(),
    };
    js_sys::Error::new(&text).into()
}

// Share links are anonymous. A rejected link cannot be repaired by signing
// into an account, and an outage is distinct from a refusal of access.
fn link_error(err: Error) -> JsValue {
    use fsync_client::ProtoErrorCode as Code;
    let message = match err {
        Error::Server {
            code: Code::Unauthorized | Code::NotMember | Code::NotFound | Code::KeyNotHeld,
            ..
        }
        | Error::KeyUnavailable => "The owner may have revoked this link. Ask them for a new one.",
        Error::InvalidArgument(_) => "Open the complete link, including the part after the #.",
        Error::Server {
            code: Code::RateLimited,
            ..
        } => "This drive is busy. Wait a moment and try again.",
        Error::Server {
            code: Code::Internal | Code::Unavailable,
            ..
        } => "This drive is temporarily unavailable. Try again in a moment.",
        other => return public_error(other),
    };
    js_sys::Error::new(message).into()
}

fn config(origin: &str, label: &str) -> SyncConfig {
    let mut cfg = host::config(origin, NAMESPACE, CLIENT, label);
    // This namespace is served with the matching Drive client. Generic Sync
    // clients continue to write v1 until their deployment opts in.
    cfg.policy.compact_pages = true;
    cfg.policy.mount_meta_prefix = Some(STAR_PREFIX.to_owned());
    // An admin always sees and explicitly approves the verified recipient.
    cfg.policy.auto_complete_invites = AutoComplete::Never;
    cfg
}

#[wasm_bindgen]
impl Drive {
    pub async fn open(
        origin: String,
        label: String,
        web_origin: Option<String>,
    ) -> Result<Drive, JsValue> {
        let host = host::device_host();
        let sync = Sync::open(config(&origin, &label), host.clone())
            .await
            .map_err(public_error)?;
        Ok(Self {
            session: Session::Device(sync),
            web_origin: web_origin.unwrap_or_else(|| origin.clone()),
            host,
            origin,
            page: RefCell::default(),
            databases: sql::Databases::default(),
            services: RefCell::default(),
        })
    }

    /// Link sessions never open a device's IndexedDB, credentials or outbox.
    pub async fn link(
        origin: String,
        url: String,
        web_origin: Option<String>,
    ) -> Result<Drive, JsValue> {
        let web_origin = web_origin.unwrap_or_else(|| origin.clone());
        let Some(rest) = url.strip_prefix(&format!("{web_origin}/link/")) else {
            return Err(js_sys::Error::new("Open this link on the host that created it.").into());
        };
        let url = format!("{origin}/link/{rest}");
        let host = host::browser_host(MemoryStore::new());
        let client = Sync::open_link(config(&origin, "Link viewer"), host.clone(), &url)
            .await
            .map_err(link_error)?;
        Ok(Self {
            session: Session::Link(client),
            web_origin,
            host,
            origin,
            page: RefCell::default(),
            databases: sql::Databases::default(),
            services: RefCell::default(),
        })
    }

    /// The worker passes a request-local upload Blob or download sink separately
    /// from the serializable command. Several output streams may interleave.
    pub async fn command(
        &self,
        request: &str,
        transfer: JsValue,
        cancelled: Option<js_sys::Promise>,
    ) -> Result<String, JsValue> {
        let command = serde_json::from_str(request)
            .map_err(|_| js_sys::Error::new("Invalid drive command."))?;
        let link_poll =
            matches!(command, Command::Sync) && matches!(self.session, Session::Link(_));
        let preview = matches!(
            command,
            Command::Read { .. }
                | Command::ReadPreview { .. }
                | Command::FilesystemRead { .. }
                | Command::TrashPlan { .. }
        );
        let staging = matches!(command, Command::FilesystemPart { .. });
        let work = self.dispatch(command, transfer);
        let result = if staging && let Some(cancelled) = cancelled {
            // Only uncommitted staging requests are interrupted. A Finish
            // operation must always settle before Drive acts on its result.
            let cancel = wasm_bindgen_futures::JsFuture::from(cancelled);
            futures::pin_mut!(work, cancel);
            match select(work, cancel).await {
                Either::Left((result, _)) => result,
                Either::Right(_) => return Err(js_sys::Error::new("Upload cancelled.").into()),
            }
        } else if preview && let Some(cancelled) = cancelled {
            self.host
                .with_cancellable_reads(
                    async move {
                        let _ = wasm_bindgen_futures::JsFuture::from(cancelled).await;
                    },
                    work,
                )
                .await
        } else {
            work.await
        };
        result
            .map(|v| v.to_string())
            .map_err(if link_poll { link_error } else { public_error })
    }

    /// Run the Sync engine concurrently with user commands until shutdown.
    pub async fn run(&self) -> Result<(), JsValue> {
        let sync = self.device().map_err(public_error)?;
        let mut events = sync.events();
        let mut running = sync.run();
        loop {
            match select(running, Box::pin(events.next())).await {
                Either::Left((done, _)) => return done.map_err(public_error),
                Either::Right((Some(event), next)) => {
                    running = next;
                    let value = match event {
                        Event::DeviceRemoved => {
                            json!({"type":"fatal","message":"This browser was removed. Sign in to pair a new device."})
                        }
                        Event::DeviceVerificationRequired => {
                            json!({"type":"fatal","message":"Drive locked because the server rejected this device. Sign in to check access. Local changes are still on this browser."})
                        }
                        // Cursor motion is independent of durable refreshes.
                        Event::LiveChanged { space } => json!({"type":"live", "space":space}),
                        Event::StatusChanged(s) => json!({"type":"status","status":status(&s)}),
                        Event::AccountUsageUpdated {
                            space,
                            seq,
                            account,
                        } => {
                            json!({"type":"usage", "space":space, "seq":seq.to_string(), "account":account})
                        }
                        Event::SpaceUpdated { space, seq } => {
                            json!({"type":"changed", "space":space, "seq":seq.to_string()})
                        }
                        Event::SpaceAccessChanged { .. }
                        | Event::SpaceAdded { .. }
                        | Event::PinsChanged { .. }
                        | Event::WriteCommitted { .. }
                        | Event::Conflict { .. } => json!({"type":"changed"}),
                        Event::EnrollmentRequested { .. } => json!({"type":"enrollment"}),
                        Event::InviteAwaitingConfirmation { .. } | Event::InviteReceived { .. } => {
                            json!({"type":"invitations"})
                        }
                        Event::MasterBlobFetched => {
                            json!({"type":"alert","message":"A device started account recovery."})
                        }
                        Event::WriteBlocked { .. } => json!({"type":"writeBlocked"}),
                        Event::ResetStarted { .. } => {
                            json!({"type":"alert","message":"Account reset requested."})
                        }
                        Event::Tamper { .. }
                        | Event::FaultyOp { .. }
                        | Event::FaultyWriter { .. }
                        | Event::CheckpointObjection { .. } => {
                            json!({"type":"alert","message":"Sync detected a verification problem. Keep your device data and check with your host."})
                        }
                    };
                    notify(&value.to_string());
                }
                Either::Right((None, _)) => return Ok(()),
            }
        }
    }

    pub fn shutdown(&self) {
        if let Session::Device(sync) = &self.session {
            sync.shutdown();
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedFile {
    name: String,
    media: Option<String>,
    modified: u64,
}

/// A browser download can span an entire file. The SDK splits it into
/// bounded HTTP reads and writes verified parts to the destination in order.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryRange {
    target: fsync_proto::filesystem::Target,
    version: Option<u64>,
    offset: u64,
    length: u64,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum Command {
    FilesystemSpaces,
    Filesystem {
        library: String,
        action: fsync_proto::filesystem::Action,
        /// Repeats an earlier mutation whose reply never arrived.
        key: Option<String>,
    },
    FilesystemRead {
        library: String,
        read: LibraryRange,
    },
    FilesystemPart {
        library: String,
        upload: String,
        attempt: fsync_proto::filesystem::UploadAttempt,
        offset: u64,
        length: u32,
    },
    Sql {
        space: SpaceId,
        action: sql::Action,
    },
    Begin,
    BeginPlaintext,
    BeginPrimary,
    VaultSetup,
    StorageStatus {
        space: SpaceId,
    },
    ReviewNative {
        space: SpaceId,
    },
    ImportReview {
        space: SpaceId,
        command: Option<fsync_client::ReviewCommand>,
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
    CreateSpace {
        name: String,
        confidentiality: fsync_client::Confidentiality,
    },
    Resume,
    Confirm {
        answers: [(u8, String); 2],
    },
    Pair,
    CancelPair,
    Wait,
    Recover {
        key: String,
    },
    Devices,
    CancelReset,
    Approve {
        request: Box<EnrollmentRequest>,
        key: KeyChoice,
    },
    Decline {
        request: String,
    },
    Revoke {
        device: DeviceId,
    },
    Home,
    Spaces,
    Sync,
    Usage,
    Pending,
    Retry,
    ExportPending {
        space: SpaceId,
        intent: u64,
    },
    Cancel {
        space: SpaceId,
        intent: u64,
    },
    Checkpoint {
        space: SpaceId,
    },
    Checkpoints {
        space: SpaceId,
    },
    SignOut,
    ServiceAccounts,
    InspectService {
        request: String,
    },
    RegisterService {
        request: String,
        account: AccountId,
        label: String,
    },
    GrantDriveService {
        account: AccountId,
        role: Role,
        minutes: u32,
        checkpoint: bool,
        limit: Option<u32>,
        history: bool,
    },
    StopDriveService {
        account: AccountId,
    },
    Services {
        space: SpaceId,
    },
    GrantService {
        account: Option<AccountId>,
        #[serde(default)]
        history: bool,
        space: SpaceId,
        node: NodeId,
        label: String,
        role: Role,
        minutes: u32,
        checkpoint: bool,
        limit: Option<u32>,
    },
    RunService {
        space: SpaceId,
        account: AccountId,
        save: bool,
    },
    ServiceCheckpoint {
        space: SpaceId,
        account: AccountId,
    },
    RemoveService {
        space: SpaceId,
        account: AccountId,
    },
    RevokeService {
        account: AccountId,
    },
    Entry {
        space: SpaceId,
        node: NodeId,
    },
    List {
        space: SpaceId,
        parent: NodeId,
        after: Option<(String, NodeId)>,
    },
    Scan {
        space: SpaceId,
        after: Option<NodeId>,
    },
    LogPage {
        space: SpaceId,
        after: u64,
    },
    Mosaic {
        space: SpaceId,
        edits: Option<Vec<developer::Pixel>>,
    },
    PutBlob {
        space: SpaceId,
        name: String,
        media: String,
    },
    GetBlob {
        space: SpaceId,
        id: fsync_client::ManifestId,
    },
    BlobList {
        space: SpaceId,
    },
    ViewIndex {
        space: SpaceId,
        mode: views::Preset,
        group: Option<String>,
        verify: bool,
        after: Option<String>,
    },
    PublishIndex {
        space: SpaceId,
        mode: views::Preset,
    },
    CreateDocument {
        space: SpaceId,
        parent: NodeId,
        name: String,
    },
    Document {
        space: SpaceId,
        node: NodeId,
        tag: Option<String>,
    },
    EditDocument {
        space: SpaceId,
        node: NodeId,
        frontier: std::collections::BTreeMap<String, i32>,
        edits: Vec<fsync_client::document::Edit>,
    },
    TagDocument {
        space: SpaceId,
        node: NodeId,
        name: String,
    },
    RestoreDocument {
        space: SpaceId,
        node: NodeId,
        name: String,
    },
    DocPresence {
        space: SpaceId,
        node: NodeId,
        update: fsync_client::live::cursor::Update,
    },
    Mkdir {
        space: SpaceId,
        parent: NodeId,
        name: String,
    },
    UploadFiles {
        space: SpaceId,
        parent: NodeId,
        items: Vec<SelectedFile>,
    },
    Upload {
        space: SpaceId,
        parent: NodeId,
        name: String,
        media: Option<String>,
        modified: Option<u64>,
        replace: Option<(NodeId, VersionId)>,
    },
    SaveOffice {
        space: SpaceId,
        node: NodeId,
        version: VersionId,
        media: String,
    },
    ReadPreview {
        space: SpaceId,
        node: NodeId,
        version: VersionId,
        part: previews::Part,
    },
    PublishPreview {
        space: SpaceId,
        node: NodeId,
        version: VersionId,
        part: previews::Part,
    },
    Read {
        space: SpaceId,
        node: NodeId,
        version: Option<VersionId>,
        range: Option<(u64, u64)>,
        #[serde(default)]
        interactive: bool,
    },
    CopyEntry {
        space: SpaceId,
        node: NodeId,
        revision: VersionId,
        destination: SpaceId,
        parent: NodeId,
        name: String,
        confidentiality: fsync_client::Confidentiality,
    },
    // Send only what the user changed. A dialog can outlive a move or a
    // rename made on another device.
    Relocate {
        space: SpaceId,
        node: NodeId,
        parent: Option<NodeId>,
        name: Option<String>,
    },
    Star {
        space: SpaceId,
        node: NodeId,
        on: bool,
    },
    Pin {
        space: SpaceId,
        node: NodeId,
        on: bool,
    },
    Offline,
    Trash {
        space: SpaceId,
        node: NodeId,
        deleted: bool,
        name: Option<String>,
    },
    TrashPlan {
        space: SpaceId,
        nodes: Vec<NodeId>,
    },
    DiscardTrash {
        space: SpaceId,
        nodes: Vec<NodeId>,
        confirmation: String,
    },
    Versions {
        space: SpaceId,
        node: NodeId,
    },
    Restore {
        space: SpaceId,
        node: NodeId,
        version: VersionId,
    },
    ShareLink {
        space: SpaceId,
        node: NodeId,
    },
    Access {
        space: SpaceId,
    },
    RemoveLink {
        space: SpaceId,
        member: MemberId,
    },
    RemoveMember {
        space: SpaceId,
        account: AccountId,
    },
    SetRole {
        space: SpaceId,
        account: AccountId,
        role: Role,
    },
    Invite {
        space: SpaceId,
        node: NodeId,
        username: String,
        role: Role,
        #[serde(rename = "withHistory")]
        with_history: bool,
    },
    Invitations,
    Inspect {
        url: String,
    },
    Accept {
        url: String,
    },
    Recipient {
        space: SpaceId,
        invite: InviteId,
    },
    Complete {
        space: SpaceId,
        invite: InviteId,
        account: AccountId,
    },
    CancelInvite {
        space: SpaceId,
        invite: InviteId,
    },
    InviteLink {
        space: SpaceId,
        invite: InviteId,
    },
}

impl Drive {
    fn device(&self) -> Result<&Sync, Error> {
        match &self.session {
            Session::Device(sync) => Ok(sync),
            Session::Link(_) => Err(Error::NoAccount),
        }
    }

    async fn space(&self, space: SpaceId) -> Result<Space, Error> {
        self.device()?.space_by_id(space).await
    }

    async fn node(&self, space: SpaceId, node: NodeId) -> Result<Node, Error> {
        self.space(space)
            .await?
            .node_by_id(node)
            .await?
            .ok_or(Error::NotFound)
    }

    async fn phase(&self) -> Result<Value, Error> {
        session::phase(self.device()?).await
    }

    async fn dispatch(&self, cmd: Command, transfer: JsValue) -> Result<Value, Error> {
        use Command::*;
        use fsync_proto::filesystem::{IN_FLIGHT, PART};
        const WINDOW: u32 = PART * IN_FLIGHT as u32;
        match cmd {
            FilesystemSpaces => return Ok(json!(self.device()?.filesystem_spaces().await?)),
            Filesystem {
                library,
                action,
                key,
            } => {
                let files = self.device()?.filesystem(&library)?;
                return Ok(json!(match key {
                    Some(key) => files.action_with_key(action, key).await?,
                    None => files.action(action).await?,
                }));
            }
            FilesystemRead { library, read } => {
                let end = read
                    .offset
                    .checked_add(read.length)
                    .ok_or_else(|| Error::InvalidArgument("Invalid download offset.".into()))?;
                let n = self
                    .device()?
                    .filesystem(&library)?
                    .read_to(
                        read.target,
                        read.version,
                        read.offset..end,
                        &mut crate::host::Destination(&transfer),
                    )
                    .await?;
                return Ok(json!(n));
            }
            FilesystemPart {
                library,
                upload,
                attempt,
                offset,
                length,
            } => {
                use fsync_client::ScannedSource;
                let mut part = crate::host::Upload(transfer.clone(), 0);
                if length == 0
                    || length > 4 * WINDOW
                    || ScannedSource::size_hint(&part) != Some(length as u64)
                {
                    return Err(Error::InvalidArgument("Invalid upload length.".into()));
                }
                let end = offset
                    .checked_add(u64::from(length))
                    .ok_or_else(|| Error::InvalidArgument("Invalid upload offset.".into()))?;
                return Ok(json!(
                    self.device()?
                        .filesystem(&library)?
                        .write_attempt(&upload, offset..end, &mut part, &attempt, |pos| {
                            crate::host::acknowledged(&transfer, pos - attempt.start)
                        })
                        .await?
                ));
            }
            Sql { space, action } => {
                return self
                    .databases
                    .dispatch(self.space(space).await?, action, transfer)
                    .await;
            }
            Resume => {
                // A page refresh may reopen an existing device, never enroll
                // or create one. Check server-side removal before exposing data.
                let s = self.device()?;
                if !matches!(s.device_status(), AccountStatus::Ready { .. })
                    || s.devices().removed().await?
                {
                    return Err(Error::InvalidArgument(
                        "Sign in to check this browser.".into(),
                    ));
                }
                return self.phase().await;
            }
            Begin => {
                let s = self.device()?;
                if matches!(
                    s.device_status(),
                    AccountStatus::Ready { .. } | AccountStatus::NoAccount
                ) && s.devices().removed().await?
                {
                    return Ok(json!({"phase":"removed"}));
                }
                if s.device_status() == AccountStatus::NoAccount
                    && s.space_policy()?.allow_plaintext
                    && let Some(options) = s.sign_in_options().await?
                    && options.existing_home.unwrap_or(options.policy.home)
                        == fsync_client::Confidentiality::Plaintext
                {
                    return Ok(json!({"phase":"storage","registered":options.registered,
                        "plaintextLogin":options.policy.plaintext_login,"encrypted":options.policy.allow_e2ee}));
                }
                return self.phase().await;
            }
            BeginPrimary => return self.phase().await,
            BeginPlaintext => {
                self.device()?.sign_in_plaintext().await?;
                return self.phase().await;
            }
            VaultSetup => {
                let sync = self.device()?;
                if !sync.plaintext_only() {
                    return self.phase().await;
                }
                if let Some(key) = sync.master_key_ceremony() {
                    return Ok(json!({"phase":"backup","text":key.text,"groups":key.ask_groups}));
                }
                let request = match sync.pending_upgrade() {
                    Some(request) => request,
                    None => sync.request_enrollment(KeyChoice::Primary).await?,
                };
                return Ok(
                    json!({"phase":"pairing","code":request.code,"fingerprint":request.fingerprint}),
                );
            }
            StorageStatus { space } => {
                return Ok(json!(self.space(space).await?.storage_status().await?));
            }
            SetServerAccess { space, access } => {
                return Ok(json!(
                    self.space(space).await?.set_server_access(access).await?
                ));
            }
            ReviewNative { space } => {
                return Ok(json!(self.space(space).await?.review_native().await?));
            }
            ImportReview { space, command } => {
                return Ok(json!(
                    self.space(space).await?.import_review(command).await?
                ));
            }
            AdoptNative { space, plan } => {
                return Ok(json!(self.space(space).await?.adopt_native(plan).await?));
            }
            EnableNative { space } => {
                return Ok(json!(self.space(space).await?.enable_native().await?));
            }
            CreateSpace {
                name,
                confidentiality,
            } => {
                let name = name.trim();
                if name.is_empty()
                    || name.len() > 255
                    || name
                        .chars()
                        .any(|c| c.is_control() || matches!(c, '/' | '\\'))
                    || name.eq_ignore_ascii_case(HOME)
                {
                    return Err(Error::InvalidArgument(
                        "Choose a distinct space name without slashes, up to 255 bytes.".into(),
                    ));
                }
                let sync = self.device()?;
                let space = sync
                    .create_space_with_confidentiality(name, confidentiality)
                    .await?;
                return Ok(json!(space.id()));
            }
            Confirm { answers } => {
                self.device()?.confirm_master_key(&answers).await?;
                return self.phase().await;
            }
            Pair => {
                self.device()?
                    .request_enrollment(KeyChoice::Primary)
                    .await?;
                return self.phase().await;
            }
            CancelPair => {
                self.device()?.cancel_enrollment().await?;
                return Ok(json!({"phase":"newDevice"}));
            }
            Wait => {
                if session::approval(self.device()?).await? != KeyChoice::Primary {
                    return Err(Error::InvalidArgument(
                        "This browser was approved for its own data only. Drive needs full account access. Remove this browser under Devices on your other device, then pair it again.".into(),
                    ));
                }
                return self.phase().await;
            }
            Recover { key } => {
                let sync = self.device()?;
                if sync.device_status() != AccountStatus::NoAccount {
                    return Err(Error::InvalidArgument(
                        "This browser is already registered.".into(),
                    ));
                }
                // Add a device with the recovery key. Revocation is a separate
                // explicit action. Do not implicitly remove every existing device.
                sync.recover(key.trim()).await?;
                return self.phase().await;
            }
            CancelReset => self.device()?.recovery().cancel_reset().await?,
            Devices => {
                let devices = self.device()?.devices();
                let all = devices.list_with_services().await?;
                let enrollment_service = all.iter().any(|d| d.is_enrollment_service());
                let known: Vec<_> = all.iter()
                    .filter(|d| !d.is_enrollment_service())
                    .map(|d| json!({"id":d.device_id,"label":d.label,"clientId":d.client_id,"current":d.this_device,
                    "recoveryUnavailable":d.recovery_unavailable}))
                    .collect();
                let can_approve = devices.can_approve();
                let pending = if can_approve {
                    devices.pending().await?
                } else {
                    Vec::new()
                };
                return Ok(
                    json!({"known":known,"pending":pending, "canApprove":can_approve,
                    "canRemove":devices.can_remove(),"enrollmentService":enrollment_service,
                    "revoking":devices.revocation_pending().await?}),
                );
            }
            Approve { request, key } => session::approve(self.device()?, &request, key).await?,
            Decline { request } => self.device()?.devices().decline(&request).await?,
            Revoke { device } => {
                let result = self.device()?.devices().revoke(device).await?;
                return Ok(
                    json!({"unrotated":result.unrotated.len(),"withoutHolder":result.without_holder.len(),
                    "unrecoverable":result.unrecoverable.len(),
                    "incomplete":result.incomplete_spaces.len()}),
                );
            }
            Home => {
                let id = match &self.session {
                    Session::Device(sync) => {
                        let policy = sync.space_policy()?;
                        let profile = if sync.plaintext_only() {
                            fsync_client::Confidentiality::Plaintext
                        } else if policy.plaintext_login && policy.allow_e2ee {
                            fsync_client::Confidentiality::E2ee
                        } else {
                            policy.home
                        };
                        sync.home(HOME, profile).await?.id()
                    }
                    Session::Link(link) => link.space_id(),
                };
                return Ok(json!(id));
            }
            Spaces => return self.spaces().await,
            Sync => match &self.session {
                Session::Device(sync) => sync.flush().await?,
                Session::Link(link) => match link.sync().await {
                    Ok(()) => (),
                    Err(
                        Error::Offline
                        | Error::Server {
                            code:
                                fsync_client::ProtoErrorCode::Unavailable
                                | fsync_client::ProtoErrorCode::Internal
                                | fsync_client::ProtoErrorCode::RateLimited,
                            ..
                        },
                    ) => return Ok(json!({"offline":true})),
                    Err(e) => return Err(e),
                },
            },
            Usage => return Ok(json!(self.device()?.usage().await?.account)),
            Pending => {
                let writes = self.device()?.pending_writes().await?;
                return Ok(Value::Array(writes.into_iter().map(|(space,intent)|
                    json!({"space":space,"intent":intent.intent,
                        "label":intent.label,"state":intent.state,"blocked":intent.blocked.as_ref().map(|c|c.as_str()),
                        "bytes":intent.pending_bytes,"staged":intent.staged_files,
                        "recoveryOnly":intent.recovery_only})).collect()));
            }
            Retry => self.device()?.retry_blocked().await?,
            Cancel { space, intent } => self.device()?.discard_pending_write(space, intent).await?,
            ExportPending { space, intent } => {
                let files = self
                    .device()?
                    .stream_pending_files(space, intent, async |_, chunk| {
                        crate::host::receive(&transfer, chunk).await
                    })
                    .await?;
                if files.is_empty() {
                    return Err(Error::InvalidArgument(
                        "This change has no staged files to export.".into(),
                    ));
                }
                return Ok(json!(files));
            }
            Checkpoint { space } => {
                let space = self.space(space).await?;
                space.flush().await?;
                return Ok(json!(space.checkpoint_now().await?.seq));
            }
            Checkpoints { space } => {
                let list = self.space(space).await?.checkpoints().await?;
                return Ok(Value::Array(
                    list.iter()
                        .map(|c| {
                            json!({"seq":c.seq,
                    "signed":c.signed_at_ms, "objections":c.objections})
                        })
                        .collect(),
                ));
            }
            SignOut => {
                self.services.borrow_mut().clear();
                let sync = self.device()?;
                if matches!(
                    sync.device_status(),
                    AccountStatus::Ready { .. } | AccountStatus::MasterKeyUnconfirmed { .. }
                ) {
                    sync.sign_out().await?;
                }
            }
            Entry { space, node } => {
                return Ok(self.entry_in(space, &self.directory(space).await?.entry(node).await?));
            }
            List {
                space,
                parent,
                after,
            } => return self.list(space, parent, after).await,
            Scan { space, after } => return self.scan(space, after).await,
            LogPage { space, after } => return self.log_page(space, after).await,
            Mosaic { space, edits } => return self.mosaic(space, edits).await,
            PutBlob { space, name, media } => {
                return self.put_blob(space, name, media, transfer).await;
            }
            GetBlob { space, id } => self.get_blob(space, id, &transfer).await?,
            BlobList { space } => return self.blob_list(space).await,
            ViewIndex {
                space,
                mode,
                group,
                verify,
                after,
            } => return self.view_index(space, mode, group, verify, after).await,
            PublishIndex { space, mode } => return self.publish_index(space, mode).await,
            CreateDocument {
                space,
                parent,
                name,
            } => {
                let doc = self
                    .node(space, parent)
                    .await?
                    .create_document(&name)
                    .await?;
                return Ok(json!(doc.node().id()));
            }
            Document { space, node, tag } => {
                return self.doc_state(space, node, tag.as_deref()).await;
            }
            EditDocument {
                space,
                node,
                frontier,
                edits,
            } => return self.edit_doc(space, node, frontier, edits).await,
            TagDocument { space, node, name } => {
                self.node(space, node)
                    .await?
                    .document()
                    .await?
                    .tag(&name)
                    .await?;
                return self.doc_state(space, node, None).await;
            }
            RestoreDocument { space, node, name } => {
                self.node(space, node)
                    .await?
                    .document()
                    .await?
                    .restore(&name)
                    .await?;
                return self.doc_state(space, node, None).await;
            }
            DocPresence {
                space,
                node,
                update,
            } => return self.doc_presence(space, node, update).await,
            Mkdir {
                space,
                parent,
                name,
            } => {
                return Ok(json!(
                    self.node(space, parent)
                        .await?
                        .create_folder(&name)
                        .await?
                        .id()
                ));
            }
            UploadFiles {
                space,
                parent,
                items,
            } => {
                let blobs = transfer
                    .dyn_into::<js_sys::Array>()
                    .map_err(|_| Error::InvalidArgument("Missing file selection".into()))?;
                if items.len() != blobs.length() as usize || !(2..=24).contains(&items.len()) {
                    return Err(Error::InvalidArgument("Invalid file selection".into()));
                }
                let files = items
                    .into_iter()
                    .zip(blobs.iter())
                    .map(|(item, file)| {
                        let data = host::source(file);
                        let opts = fsync_client::PutOptions {
                            media_type: item.media,
                            mtime_ms: Some(item.modified),
                            ..Default::default()
                        };
                        (item.name, data, opts)
                    })
                    .collect();
                let created = self.node(space, parent).await?.create_files(files).await?;
                return Ok(json!(created.iter().map(Node::id).collect::<Vec<_>>()));
            }
            Upload {
                space,
                parent,
                name,
                media,
                modified,
                replace,
            } => {
                let data = host::source(transfer);
                let opts = fsync_client::PutOptions {
                    media_type: media,
                    mtime_ms: modified,
                    ..Default::default()
                };
                if let Some((node, expected)) = replace {
                    let target = self.node(space, node).await?;
                    target.write_if_current(expected, data, opts).await?;
                    return Ok(json!(node));
                }
                let parent = self.node(space, parent).await?;
                let target = parent.create_file(&name, data, opts).await?;
                return Ok(json!(target.id()));
            }
            SaveOffice {
                space,
                node,
                version,
                media,
            } => {
                let data = host::source(transfer);
                let opts = fsync_client::PutOptions {
                    media_type: Some(media),
                    ..Default::default()
                };
                let id = self
                    .node(space, node)
                    .await?
                    .write_if_current(version, data, opts)
                    .await?;
                return Ok(json!(id));
            }
            ReadPreview {
                space,
                node,
                version,
                part,
            } => {
                return self
                    .preview(space, node, version, part, false, transfer)
                    .await;
            }
            PublishPreview {
                space,
                node,
                version,
                part,
            } => {
                return self
                    .preview(space, node, version, part, true, transfer)
                    .await;
            }
            Read {
                space,
                node,
                version,
                range,
                interactive,
            } => {
                self.download(space, node, version, range, interactive, &transfer)
                    .await?
            }
            CopyEntry {
                space,
                node,
                revision,
                destination,
                parent,
                name,
                confidentiality,
            } => {
                let source = self.node(space, node).await?;
                let folder = self.node(destination, parent).await?;
                let result = match source.kind().await?.0 {
                    fsync_client::NodeKind::File => source
                        .copy_file_to(revision, &folder, &name, confidentiality)
                        .await?
                        .id(),
                    fsync_client::NodeKind::Document => source
                        .document()
                        .await?
                        .copy_to(revision.0, &folder, &name, confidentiality)
                        .await?
                        .node()
                        .id(),
                    _ => {
                        return Err(Error::InvalidArgument(
                            "Select a file or document to copy.".into(),
                        ));
                    }
                };
                return Ok(json!(result));
            }
            Relocate {
                space,
                node,
                parent,
                name,
            } => {
                self.node(space, node)
                    .await?
                    .relocate_with(parent, name.as_deref())
                    .await?
            }
            Star { space, node, on } => self.star(space, node, on).await?,
            Pin { space, node, on } => {
                let result = self.space(space).await?.pin_node(node, on).await?;
                return Ok(result.map_or(Value::Null, pins::summary));
            }
            Offline => return self.offline().await,
            Trash {
                space,
                node,
                deleted,
                name,
            } => {
                if node == ROOT {
                    return Err(Error::InvalidArgument("Cannot delete a drive root.".into()));
                }
                let n = self.node(space, node).await?;
                if deleted {
                    n.delete().await?;
                } else {
                    let relocated = match name {
                        Some(name) => n.restore_from_trash_as(&name).await?,
                        None => n.restore_from_trash().await?,
                    };
                    return Ok(json!(relocated));
                }
            }
            TrashPlan { space, nodes } => {
                let Some(plan) = self.space(space).await?.try_preview_trash(&nodes).await? else {
                    return Ok(json!({"waiting":true}));
                };
                return Ok(
                    json!({"confirmation":hex::encode(plan.id()),"items":plan.items(),"shortcuts":plan.shortcuts()}),
                );
            }
            DiscardTrash {
                space,
                nodes,
                confirmation,
            } => {
                let s = self.space(space).await?;
                let plan = s.preview_trash(&nodes).await?;
                if confirmation != hex::encode(plan.id()) {
                    return Err(Error::InvalidArgument("Trash changed. Refresh and review the remaining items before deleting them.".into()));
                }
                s.discard_trash(plan).await?;
            }
            Versions { space, node } => return self.versions(space, node).await,
            Restore {
                space,
                node,
                version,
            } => {
                self.node(space, node).await?.restore(version).await?;
            }
            ServiceAccounts
            | InspectService { .. }
            | RegisterService { .. }
            | GrantDriveService { .. }
            | StopDriveService { .. }
            | Services { .. }
            | GrantService { .. }
            | RunService { .. }
            | ServiceCheckpoint { .. }
            | RemoveService { .. }
            | RevokeService { .. } => return self.service(cmd).await,
            other => return self.sharing(other).await,
        }
        Ok(Value::Null)
    }
}
