//! One private command channel per account. No TCP listener, login secrets
//! in process arguments or network-facing control interface.
use crate::{
    Error, Result,
    auth::{Attempt, Login, Site},
    client::{self, Credentials, Network},
    cloud::{self, Cloud, Item},
    disk::{Root, now_ms},
    index::{Index, Profile, Selection},
    message,
    mirror::{Control, Issue, Mirror, Outcome, Review},
    mounts::{Mounts, Target},
};
use fsync_client::{AccountStatus, EnrollmentOutcome, Event, KeyChoice, NodeId, Space, Sync};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufRead, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle, time::MissedTickBehavior};
use zeroize::Zeroizing;

#[cfg(test)]
mod account_choice;
mod actions;
mod activity;
mod devices;
mod editor;
#[cfg(test)]
mod finder_tests;
pub(crate) mod locations;
mod queue;
mod quota;
mod ranges;
mod spaces;
mod status;
mod transfers;
mod trash;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
enum Command {
    Unlock {
        key: String,
        label: String,
    },
    Inspect {
        drive: String,
        api: Option<String>,
    },
    Back,
    Password {
        username: String,
        password: String,
    },
    BeginOidc,
    FinishOidc {
        callback: String,
    },
    OpenReadable,
    UnlockSpaces,
    CancelUnlock,
    ConfirmBackup {
        answers: Vec<(u8, String)>,
    },
    CreateSpace {
        name: String,
        confidentiality: fsync_client::Confidentiality,
    },
    StorageStatus {
        node: NodeId,
    },
    ReviewNative {
        node: NodeId,
        space: fsync_client::SpaceId,
    },
    ImportReview {
        node: NodeId,
        space: fsync_client::SpaceId,
        command: Option<fsync_client::ReviewCommand>,
    },
    EnableNative {
        node: NodeId,
        space: fsync_client::SpaceId,
        plan: Option<fsync_client::ImportPlan>,
    },
    Pair,
    CancelPair,
    Devices,
    CancelReset,
    ApproveDevice {
        request: fsync_client::EnrollmentRequest,
    },
    DeclineDevice {
        enrollment: String,
    },
    RemoveDevice {
        device: fsync_client::DeviceId,
        #[serde(default)]
        warned: bool,
    },
    Recover {
        key: String,
    },
    Configure {
        path: PathBuf,
        selection: Selection,
    },
    Locate {
        path: PathBuf,
    },
    Select {
        selection: Selection,
    },
    PreviewLocation {
        path: PathBuf,
    },
    AddLocation {
        token: String,
        name: String,
    },
    PauseLocation {
        node: NodeId,
        on: bool,
    },
    StopLocation {
        node: NodeId,
    },
    Pause {
        on: bool,
    },
    AskBeforeDelete {
        on: bool,
    },
    Decide {
        token: String,
        trash: bool,
    },
    Retry,
    Changed,
    Refresh,
    Activity,
    ClearActivity,
    Library,
    Finder {
        ticket: String,
        query: crate::finder::Query,
        file: Option<PathBuf>,
    },
    CancelFinder {
        ticket: String,
    },
    Star {
        node: NodeId,
        on: bool,
    },
    ReadRange {
        ticket: String,
        node: NodeId,
        version: fsync_client::VersionId,
        offset: u64,
        length: u32,
    },
    CancelRange {
        ticket: String,
    },
    OpenText {
        node: NodeId,
        version: fsync_client::VersionId,
    },
    SaveText {
        node: NodeId,
        token: String,
        text: String,
    },
    CreateDocument {
        parent: NodeId,
        name: String,
    },
    CreateFolder {
        parent: NodeId,
        name: String,
    },
    Relocate {
        node: NodeId,
        revision: u64,
        parent: NodeId,
        name: String,
    },
    MoveToTrash {
        node: NodeId,
        revision: u64,
    },
    CopyEntry {
        node: NodeId,
        version: fsync_client::VersionId,
        parent: NodeId,
        name: String,
        confidentiality: fsync_client::Confidentiality,
    },
    Upload {
        parent: NodeId,
        source: PathBuf,
    },
    Download {
        node: NodeId,
        destination: PathBuf,
        version: Option<fsync_client::VersionId>,
    },
    CancelTransfer,
    CancelUpload {
        intent: u64,
    },
    History {
        node: NodeId,
    },
    RestoreVersion {
        node: NodeId,
        version: fsync_client::VersionId,
        heads: Vec<fsync_client::VersionId>,
    },
    Trash,
    PreviewTrash {
        node: Option<NodeId>,
        snapshot: String,
    },
    DiscardTrash {
        confirmation: String,
    },
    Restore {
        node: NodeId,
        name: Option<String>,
    },
    Disconnect {
        /// The person agreed to lose what couldn't be saved.
        #[serde(default)]
        discard: bool,
    },
}

#[derive(Deserialize)]
struct Envelope {
    id: u64,
    #[serde(flatten)]
    command: Command,
}
const MAX_COMMAND: u64 = 1024 * 1024;
const TICK: Duration = Duration::from_millis(400);
const SAFETY_SCAN: Duration = Duration::from_secs(90);

enum Notice {
    Event(Event),
    Stopped,
    Paired(u64, Result<EnrollmentOutcome>),
    Scanned(Result<Outcome>),
    Usage(u64, u64, u64),
    RangeReady(String, u64, Result<Vec<u8>>),
    StorageRead(u64, NodeId, fsync_client::SpaceId, Result<Value>),
    Refreshed(Result<()>),
    Transferred(u64, Result<Value>),
    CachedLibrary(u64, Result<(Vec<Item>, Mounts)>),
    Previewed(u64, Result<crate::disk::Candidate>),
    Linked(u64, Result<Value>),
    Finder(u64, String, bool, Result<crate::finder::Reply>),
    Cancelled(Result<queue::Dropped>),
    Rescued(Result<queue::Rescued>),
}
type Sender = mpsc::UnboundedSender<Notice>;

struct TransferJob {
    upload: bool,
    path: String,
    total: Rc<std::cell::Cell<u64>>,
    transfer: fsync_client::Transfer,
}
impl TransferJob {
    fn progress(&self) -> crate::mirror::Progress {
        let counters = self.transfer.progress();
        crate::mirror::Progress {
            direction: if self.upload { "upload" } else { "download" },
            path: self.path.clone(),
            total: self.total.get(),
            bytes: if self.upload {
                counters.prepared_bytes
            } else {
                counters.delivered_bytes
            },
        }
    }
}

struct Worker {
    output: RefCell<Box<dyn Write>>,
    data: PathBuf,
    db: Rc<Index>,
    tx: Sender,
    key: Option<Zeroizing<[u8; 32]>>,
    label: String,
    site: Option<Site>,
    attempt: Option<Attempt>,
    /// Drive refused the provider's account. Ask for another one until a
    /// sign-in succeeds, even if an attempt is cancelled in between.
    refused: bool,
    conn: Option<Sync>,
    home: Option<Space>,
    creds: Credentials,
    network: Network,
    runner: Option<JoinHandle<()>>,
    pairing: Option<JoinHandle<()>>,
    pair_ticket: u64,
    transfer: Option<TransferJob>,
    editor: Option<editor::Draft>,
    ranges: BTreeMap<String, ranges::Job>,
    finder: Option<crate::finder::Finder>,
    finder_jobs: BTreeMap<String, activity::FinderJob>,
    recorded: BTreeMap<NodeId, (&'static str, Instant)>,
    phase: &'static str,
    detail: Option<String>,
    removed: bool,
    enrollment_revision: u64,
    finder_revision: u64,
    items: Vec<Item>,
    revision: u64,
    listing: Option<fsync_client::Directory>,
    mounts: Mounts,
    trash_plan: Option<(fsync_client::TrashPlan, Instant)>,
    review: Option<Review>,
    link_plan: Option<locations::Plan>,
    linking: bool,
    location_issues: BTreeMap<NodeId, String>,
    issues: Vec<Issue>,
    waiting: bool,
    exports: std::collections::VecDeque<queue::Export>,
    /// Queued content is being copied to Recovered Files.
    exporting: Option<queue::Export>,
    /// Queued writes that only this device has while it can't send them.
    unsaved: Option<usize>,
    /// Disconnecting leaves the offline folder in place. On iOS it is private
    /// to the app and goes with the account.
    keeps_folder: bool,
    vanished: Option<(Vec<u64>, Instant)>,
    control: Rc<Control>,
    scanning: bool,
    scan: Option<JoinHandle<()>>,
    refreshing: bool,
    /// A retry requested while an earlier refresh was still running.
    retry_next: bool,
    scheduled: Option<Instant>,
    last_good: Option<u64>,
    verified: usize,
    usage: Option<(u64, u64)>,
    quota: quota::Watch,
    pending: Value,
    rates: status::Rates,
    prev: Value,
    done: bool,
}
impl Worker {
    fn new(data: PathBuf, tx: Sender, output: Box<dyn Write>) -> Result<Self> {
        let db = Rc::new(Index::open(&data)?);
        #[cfg(target_os = "ios")]
        Self::locate_offline(&db, &data)?;
        Ok(Self {
            output: RefCell::new(output),
            data,
            db,
            tx,
            key: None,
            label: String::new(),
            site: None,
            attempt: None,
            refused: false,
            conn: None,
            home: None,
            creds: Credentials::default(),
            network: Network::default(),
            runner: None,
            pairing: None,
            pair_ticket: 0,
            transfer: None,
            editor: None,
            ranges: BTreeMap::new(),
            finder: None,
            finder_jobs: BTreeMap::new(),
            recorded: BTreeMap::new(),
            phase: "starting",
            detail: None,
            removed: false,
            enrollment_revision: 0,
            finder_revision: 0,
            items: vec![],
            revision: 0,
            listing: None,
            mounts: Mounts::default(),
            trash_plan: None,
            review: None,
            link_plan: None,
            linking: false,
            location_issues: BTreeMap::new(),
            issues: vec![],
            waiting: false,
            exports: Default::default(),
            exporting: None,
            unsaved: None,
            keeps_folder: !cfg!(target_os = "ios"),
            vanished: None,
            control: Rc::default(),
            scanning: false,
            scan: None,
            refreshing: false,
            retry_next: false,
            scheduled: None,
            last_good: None,
            verified: 0,
            usage: None,
            quota: Default::default(),
            pending: json!([]),
            rates: Default::default(),
            prev: Value::Null,
            done: false,
        })
    }
    // iOS can move the app sandbox to a new container on update. Rebind
    // only when the moved directory has the original inode and marker.
    #[cfg(any(target_os = "ios", test))]
    fn locate_offline(db: &Index, data: &std::path::Path) -> Result<()> {
        if let Some(mut profile) = db.profile()?
            && let Some(binding) = &profile.binding
        {
            let path = data
                .canonicalize()?
                .parent()
                .ok_or(Error::Detached)?
                .join("Offline");
            if binding.path != path {
                profile.binding = Some(Root::locate(binding, &path, data)?);
                db.configure(&profile)?;
            }
        }
        Ok(())
    }

    fn site(&self) -> Result<&Site> {
        self.site
            .as_ref()
            .ok_or_else(|| message("Choose your Drive server."))
    }
    fn session(&self) -> Result<&Sync> {
        self.conn
            .as_ref()
            .ok_or_else(|| message("Sign in to Drive first."))
    }
    fn profile(&self) -> Result<Profile> {
        self.db
            .profile()?
            .ok_or_else(|| message("Connect an account first."))
    }
    fn space(&self) -> Result<&Space> {
        if !matches!(self.phase, "ready" | "folder") || self.removed || self.creds.requested.get() {
            return Err(message("Unlock this device first."));
        }
        self.home
            .as_ref()
            .ok_or_else(|| message("Drive is starting."))
    }
    fn suspended(&self) -> bool {
        !self.removed && matches!(self.db.profile(), Ok(Some(p)) if p.paused)
    }
    fn target(&self, id: NodeId, write: bool) -> Result<Target> {
        self.mounts.target(self.space()?, id, write)
    }

    fn schedule(&mut self, after: Duration) {
        let when = Instant::now() + after;
        self.scheduled = Some(self.scheduled.map_or(when, |t| t.min(when)));
    }
    async fn open(&mut self) -> Result<()> {
        if self.conn.is_some() {
            return Ok(());
        }
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| message("Unlock the device keychain."))?;
        self.conn = Some(
            client::open(
                &self.data,
                &self.site()?.api,
                &self.label,
                key,
                self.creds.clone(),
                self.network.clone(),
            )
            .await?,
        );
        Ok(())
    }
    async fn unlock(&mut self, key: Zeroizing<String>, label: String) -> Result<()> {
        if self.key.is_some() {
            return Err(message("Drive is already open."));
        }
        let mut secret = Zeroizing::new([0; 32]);
        hex::decode_to_slice(key.as_bytes(), &mut *secret)
            .map_err(|_| message("Invalid Keychain item."))?;
        if label.is_empty() || label.len() > 128 || label.chars().any(char::is_control) {
            return Err(message("Choose a shorter device name."));
        }
        self.label = label;
        self.key = Some(secret);
        let Some(p) = self.db.profile()? else {
            self.phase = "server";
            return Ok(());
        };
        self.site = Some(p.site);
        self.label = p.label;
        self.phase = "login";
        if p.has_primary || (p.readable_home && p.space.is_some()) {
            self.phase = "opening";
            self.open().await?;
            self.activate().await?;
        }
        Ok(())
    }
    async fn authenticated(&mut self, login: Login) -> Result<()> {
        let site = self.site()?.clone();
        if let Some(p) = self.db.profile()?
            && (p.identity != login.identity || p.site != site)
        {
            // The provider may otherwise silently pick this account again.
            self.refused = true;
            site.logout(Zeroizing::new(login.token)).await;
            return Err(message("Choose the same account to reopen this Drive."));
        }
        self.refused = false;
        self.creds.set(login.token, login.lifetime);
        self.open().await?;
        let mut p = self.db.profile()?.unwrap_or_else(|| Profile {
            site,
            identity: login.identity,
            name: String::new(),
            unverified: false,
            label: self.label.clone(),
            space: None,
            binding: None,
            locations: Vec::new(),
            selection: Selection::default(),
            paused: false,
            has_primary: false,
            readable_home: false,
            ask_before_delete: false,
        });
        p.name = login.name;
        p.unverified = login.unverified;
        self.db.configure(&p)?;
        if self.was_removed().await? {
            self.detail = None;
            return Ok(());
        }
        self.repair_access().await?;
        p = self.profile()?;
        self.detail = None;
        let s = self.session()?;
        match s.device_status() {
            AccountStatus::Ready { .. }
                if p.has_primary || (p.readable_home && s.plaintext_only()) =>
            {
                self.network.pause(false);
                s.me().await?;
                self.activate().await
            }
            AccountStatus::PendingEnrollment { .. } => {
                self.wait_for_approval()?;
                Ok(())
            }
            AccountStatus::NoAccount if !p.has_primary => {
                self.phase = if self.needs_readable_consent().await? {
                    "storage"
                } else {
                    "device"
                };
                Ok(())
            }
            AccountStatus::MasterKeyUnconfirmed { .. } if p.readable_home => {
                // Recover an interrupted first login without discarding its pending key.
                self.phase = "storage";
                Ok(())
            }
            AccountStatus::Ready { .. } => {
                self.phase = "restricted";
                Ok(())
            }
            _ => Err(message(
                "This device is no longer enrolled. Disconnect in Drive and connect again.",
            )),
        }
    }
    fn wait_for_approval(&mut self) -> Result<()> {
        let s = self.session()?.clone();
        if self.pairing.is_some() {
            return Err(message("Already waiting for approval."));
        }
        if !s.plaintext_only() {
            self.phase = "pairing";
        }
        self.pair_ticket += 1;
        let ticket = self.pair_ticket;
        let tx = self.tx.clone();
        let net = self.network.clone();
        self.pairing = Some(tokio::task::spawn_local(async move {
            let waiting = || {
                s.pending_upgrade().is_some()
                    || matches!(s.device_status(), AccountStatus::PendingEnrollment { .. })
            };
            let result = loop {
                match net.resumable(async || s.await_enrollment().await).await {
                    // The request outlives a short loss of connection.
                    Err(fsync_client::Error::Offline) if waiting() => {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    result => break result,
                }
            };
            let _ = tx.send(Notice::Paired(ticket, result.map_err(Error::from)));
        }));
        Ok(())
    }
    async fn approved(&mut self) -> Result<()> {
        let mut p = self.profile()?;
        p.has_primary = true;
        self.db.configure(&p)?;
        if self.home.is_some() {
            // Adding the primary key must not replace the running home,
            // reset its mirror, or discard offline work.
            self.schedule(Duration::ZERO);
            self.detail = None;
            return self.refresh(false);
        }
        self.phase = "opening";
        self.activate().await
    }
    /// The SDK saves an approval before the profile records it. Trust the
    /// key this device holds if the app stopped in between.
    async fn repair_access(&self) -> Result<()> {
        let mut p = self.profile()?;
        if !p.has_primary && self.session()?.holds_primary_key().await? {
            p.has_primary = true;
            self.db.configure(&p)?;
        }
        Ok(())
    }
    fn device_removed(&mut self) -> Result<()> {
        self.removed = true;
        self.phase = "removed";
        self.cancel_ranges()?;
        self.cancel_transfer();
        self.cancel_finder();
        self.control.interrupt();
        self.network.pause(true);
        self.items.clear();
        self.listing = None;
        self.mounts = Mounts::default();
        self.revision += 1;
        self.library()?;
        Ok(())
    }
    /// The removal outlives this process, but its event doesn't.
    async fn was_removed(&mut self) -> Result<bool> {
        let profile = self.profile()?;
        // An enrollment that never finished can start over.
        if !self.removed
            && (profile.has_primary || profile.space.is_some())
            && matches!(self.session()?.device_status(), AccountStatus::NoAccount)
            && self.session()?.devices().removed().await?
        {
            self.device_removed()?;
        }
        Ok(self.removed)
    }
    async fn activate(&mut self) -> Result<()> {
        if self.was_removed().await? {
            return Ok(());
        }
        self.repair_access().await?;
        let mut profile = self.profile()?;
        let sync = self.session()?.clone();
        if !(profile.has_primary || (profile.readable_home && sync.plaintext_only()))
            || !matches!(sync.device_status(), AccountStatus::Ready { .. })
        {
            self.phase = "restricted";
            return Ok(());
        }
        let space = match profile.space {
            Some(id) => sync.space_by_id(id).await?,
            None => {
                let mode = if profile.readable_home {
                    fsync_client::Confidentiality::Plaintext
                } else {
                    fsync_client::Confidentiality::E2ee
                };
                let home = sync.home(client::HOME, mode).await?;
                if home.confidentiality()? != mode {
                    if !profile.readable_home {
                        self.phase = "storage";
                        return Ok(());
                    }
                    return Err(message(
                        "My Drive changed. Verify this account on the web before continuing.",
                    ));
                }
                profile.space = Some(home.id());
                self.db.configure(&profile)?;
                home
            }
        };
        if !profile.readable_home
            && space.confidentiality()? == fsync_client::Confidentiality::Plaintext
        {
            self.phase = "storage";
            return Ok(());
        }
        self.home = Some(space);
        self.phase = if profile.binding.is_some() {
            "ready"
        } else {
            "folder"
        };
        // A successful login can be visible before the next maintenance
        // tick. The queue can be sent again, even if it is still blocked.
        self.unsaved = None;
        self.detail = None;
        self.network.pause(profile.paused);
        if self.runner.is_none() {
            let sync = sync.clone();
            let mut events = sync.events();
            let tx = self.tx.clone();
            self.runner = Some(tokio::task::spawn_local(async move {
                let run = sync.run();
                tokio::pin!(run);
                loop {
                    tokio::select! {
                        _=&mut run=>{let _=tx.send(Notice::Stopped);break},
                        e=events.next()=>match e{
                            Some(e)=>if tx.send(Notice::Event(e)).is_err(){break},
                            None=>break,
                        }
                    }
                }
            }));
        }
        self.activity()?;
        if profile.binding.is_some() && self.listing.is_none() {
            // Show the last verified directory without waiting for the
            // server or a large Finder reconciliation. The live listing
            // always supersedes this read-only view.
            let tx = self.tx.clone();
            let home = self.space()?.clone();
            let bases = self.db.bases()?;
            let revision = self.revision;
            tokio::task::spawn_local(async move {
                let cached = async {
                    let cloud = Cloud::read(&sync, &home, &profile.selection, &bases).await?;
                    let mut items: Vec<_> = cloud.items.into_values().collect();
                    items.sort_by(|a, b| a.path.cmp(&b.path));
                    let mounts = Mounts::expand(&sync, &home, &mut items).await?;
                    Ok((items, mounts))
                };
                let items = match tokio::time::timeout(Duration::from_secs(4), cached).await {
                    Err(_) | Ok(Err(Error::Sync(fsync_client::Error::Offline))) => {
                        Err(message("Resume sync to refresh the file list."))
                    }
                    Ok(result) => result,
                };
                let _ = tx.send(Notice::CachedLibrary(revision, items));
            });
        }
        if !profile.paused {
            self.refresh(false)?;
            self.schedule(Duration::ZERO);
        }
        Ok(())
    }
    fn refresh(&mut self, retry: bool) -> Result<()> {
        if self.refreshing {
            self.retry_next |= retry;
            return Ok(());
        }
        let sync = self.session()?.clone();
        if self.profile()?.paused {
            return Ok(());
        }
        self.refreshing = true;
        let tx = self.tx.clone();
        let net = self.network.clone();
        tokio::task::spawn_local(async move {
            let result = net
                .resumable(async || {
                    if retry {
                        sync.retry_blocked().await?;
                    }
                    sync.flush().await
                })
                .await;
            let _ = tx.send(Notice::Refreshed(result.map_err(Error::from)));
        });
        Ok(())
    }
    fn start_scan(&mut self) -> Result<()> {
        if self.scanning
            || self.exporting.is_some()
            || self.linking
            || self.refreshing
            || self.removed
            || !matches!(self.phase, "ready" | "folder")
        {
            return Ok(());
        }
        if self.scheduled.is_none_or(|due| Instant::now() < due) {
            return Ok(());
        }
        let profile = self.profile()?;
        if profile.paused {
            return Ok(());
        }
        self.scheduled = Some(Instant::now() + SAFETY_SCAN);
        let sync = self.session()?.clone();
        let space = self.space()?.clone();
        let db = self.db.clone();
        let tx = self.tx.clone();
        self.control.begin();
        let control = self.control.clone();
        self.scanning = true;
        let net = self.network.clone();
        let pauses = net.pauses();
        self.scan = Some(tokio::task::spawn_local(async move {
            let mut scan = async {
                let mut out = if profile.binding.is_some() {
                    locations::scan(db, sync.clone(), space.clone(), control).await?
                } else {
                    let cloud =
                        Cloud::read(&sync, &space, &profile.selection, &BTreeMap::new()).await?;
                    Outcome {
                        items: cloud.items.into_values().collect(),
                        listing: Some(cloud.listing),
                        ..Outcome::default()
                    }
                };
                out.mounts = Mounts::expand(&sync, &space, &mut out.items).await?;
                Ok(out)
            }
            .await;
            // A pause fails requests midway. Check again after it instead of
            // reporting those files as broken.
            let cut = match &scan {
                Ok(out) => !out.issues.is_empty(),
                Err(e) => matches!(e, Error::Sync(fsync_client::Error::Offline)),
            };
            if cut && net.pauses() != pauses {
                scan = Err(Error::Changed);
            }
            let _ = tx.send(Notice::Scanned(scan));
        }));
        Ok(())
    }
    async fn notice(&mut self, n: Notice) -> Result<()> {
        match n {
            Notice::Event(e) => match e {
                Event::DeviceRemoved => self.device_removed()?,
                Event::DeviceVerificationRequired => {
                    self.cancel_ranges()?;
                    self.creds.requested.set(true);
                }
                Event::EnrollmentRequested { .. } => {
                    self.enrollment_revision = self.enrollment_revision.saturating_add(1);
                }
                Event::SpaceAccessChanged { .. }
                | Event::SpaceUpdated { .. }
                | Event::SpaceAdded { .. } => {
                    // Finder can enumerate the updated tree now. A location
                    // upload or a long mirror scan can delay the next library
                    // snapshot for hours. Status coalesces these notifications.
                    self.finder_revision = self.finder_revision.wrapping_add(1);
                    self.schedule(Duration::from_millis(300));
                }
                Event::WriteCommitted { .. } | Event::Conflict { .. } => {
                    self.schedule(Duration::from_millis(400));
                }
                Event::WriteBlocked { code, .. } => {
                    self.schedule(Duration::from_millis(400));
                    // Know how full the account was, to notice freed space.
                    if code == fsync_client::ProtoErrorCode::QuotaExceeded {
                        self.read_usage()?;
                    }
                }
                Event::Tamper { .. } => {
                    self.detail = Some("Verification failed. Sync has stopped.".into())
                }
                _ => {}
            },
            Notice::Stopped => {
                self.detail = Some("The sync engine stopped. Quit and reopen Drive.".into());
                self.control.stop.set(true);
            }
            Notice::Paired(ticket, result) => {
                if self.pair_ticket != ticket || self.pairing.take().is_none() {
                    return Ok(());
                }
                if self.phase == "pairing" {
                    self.phase = "device";
                } else if self.phase != "ready" {
                    return Ok(());
                }
                // An approval is final once this device holds the key, even
                // if the requests that follow it failed.
                if self.session()?.holds_primary_key().await? {
                    return self.approved().await;
                }
                match result? {
                    EnrollmentOutcome::Approved { .. } => self.phase = "restricted",
                    _ => return Err(message("This request expired or was declined. Try again.")),
                }
            }
            Notice::Refreshed(reply) => {
                self.refreshing = false;
                self.schedule(Duration::ZERO);
                self.read_usage()?;
                if std::mem::take(&mut self.retry_next) {
                    self.refresh(true)?;
                }
                reply?;
            }
            Notice::Usage(ticket, used, quota) => self.usage_read(ticket, used, quota)?,
            Notice::RangeReady(ticket, id, result) => self.range_ready(ticket, id, result)?,
            Notice::StorageRead(id, node, space, result) => {
                // A slow network request can finish after logout, a pool
                // change or a shortcut being repointed.
                let checked = self.storage_target(node, Some(space)).and(result);
                self.respond(id, checked)?;
            }
            Notice::Finder(id, ticket, write, result) => {
                let job = self
                    .finder_jobs
                    .remove(&ticket)
                    .filter(|_| !matches!(&result, Ok(reply) if reply.replayed));
                if write {
                    self.schedule(Duration::ZERO);
                }
                let live = self.phase == "ready" && !self.removed && !self.creds.requested.get();
                let data = match result {
                    // A finished change is reported even if the session ended
                    // since. Finder would otherwise save it a second time.
                    Ok(reply)
                        if live || (write && !self.removed && reply.data["fault"].is_null()) =>
                    {
                        reply.data
                    }
                    Err(e) if live => crate::finder::failure(&e),
                    _ => crate::finder::fault("account"),
                };
                if let Some(job) = job {
                    self.finder_completed(job, &data);
                }
                if data["fault"] == "quota" {
                    self.finder_needs_space()?;
                }
                self.respond(id, Ok(json!({"finder":data})))?;
            }
            Notice::Cancelled(result) => self.cancelled(result)?,
            Notice::Rescued(result) => self.rescued(result).await?,
            Notice::Previewed(id, result) => {
                self.linking = false;
                let reply = result.and_then(|candidate| self.location_preview(candidate));
                self.respond(id, reply)?;
            }
            Notice::Linked(id, result) => {
                self.linking = false;
                self.transfer.take();
                self.schedule(Duration::ZERO);
                self.emit_status(true)?;
                self.respond(id, result)?;
            }
            Notice::CachedLibrary(revision, items) => {
                if self.phase == "ready" && self.listing.is_none() && revision == self.revision {
                    match items {
                        Ok((items, mounts)) => {
                            self.mounts = mounts;
                            self.items = items;
                            self.revision += 1;
                            self.library()?;
                        }
                        Err(error) if self.profile()?.paused => return Err(error),
                        Err(_) => {} // The live scan will report any persistent error.
                    }
                }
            }
            Notice::Transferred(id, result) => {
                let job = self.transfer.take();
                if let Some(job) = job
                    && let Ok(reply) = &result
                    && let Some(bytes) = reply["bytes"].as_u64()
                {
                    if job.upload {
                        self.schedule(Duration::ZERO);
                        let node = serde_json::from_value(reply["node"].clone()).ok();
                        self.completed("upload", &job.path, bytes, "Drive", node);
                    } else {
                        self.completed("exported", &job.path, bytes, "Drive", None);
                    }
                }
                self.emit_status(true)?;
                self.respond(id, result)?;
            }
            Notice::Scanned(result) => {
                self.scanning = false;
                self.scan = None;
                self.control.begin();
                self.next_export()?;
                if !matches!(self.phase, "ready" | "folder") {
                    return Ok(());
                }
                if matches!(&result, Err(Error::Changed)) {
                    self.schedule(Duration::from_millis(500));
                    return Ok(());
                }
                if result.is_err() {
                    self.schedule(Duration::from_secs(15));
                }
                let out = result?;
                self.issues = out.issues;
                self.location_issues = out.locations;
                self.verified = out.verified;
                self.waiting = out.waiting;
                self.review = out.review;
                self.detail = None;
                if out.waiting && !out.more && self.review.is_none() && self.exporting.is_none() {
                    // Try again on the next pass. The listing is still valid.
                    if let Err(e) = self.drop_removed_uploads().await {
                        self.detail = Some(e.public());
                    }
                }
                if out.more {
                    self.schedule(Duration::from_millis(120));
                } else if out.waiting {
                    self.schedule(Duration::from_secs(2));
                } else if self.review.is_none() {
                    let status = self.session()?.status();
                    if status.online
                        && status.pending_batches == 0
                        && status.blocked.is_empty()
                        && status.faulted.is_empty()
                        && self.phase == "ready"
                        && self.exporting.is_none()
                    {
                        if self.space()?.pending().await?.is_empty() {
                            self.db.uploads_confirmed()?;
                        }
                        // An open issue doesn't make finished uploads any
                        // less stored, but the folder isn't fully synced.
                        if self.issues.is_empty() {
                            self.last_good = Some(now_ms());
                        }
                    }
                }
                if self.items != out.items && out.listing.is_some() {
                    self.online_changes(&out.items);
                }
                self.listing = out.listing;
                self.mounts = out.mounts;
                if self.items != out.items {
                    self.items = out.items;
                    self.revision += 1;
                    self.library()?;
                }
                if self.db.activity_changed() {
                    self.activity()?;
                }
            }
        }
        Ok(())
    }
    async fn shut_down(&mut self) {
        self.control.interrupt();
        self.ranges.clear();
        self.cancel_transfer();
        self.cancel_finder();
        if let Some(h) = self.pairing.take() {
            h.abort()
        }
        if let Some(s) = &self.conn {
            s.shutdown()
        }
        if let Some(mut h) = self.runner.take()
            && tokio::time::timeout(Duration::from_secs(2), &mut h)
                .await
                .is_err()
        {
            h.abort()
        }
    }

    fn output(&self, record: Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let mut handle = self.output.borrow_mut();
        handle.write_all(&line)?;
        handle.flush()
    }

    fn respond(&self, id: u64, reply: Result<Value>) -> io::Result<()> {
        self.output(match reply {
            Ok(value) => json!({"id":id,"result":value}),
            Err(e) => json!({"id":id,"error":self.explain(&e)}),
        })
    }

    fn explain(&self, e: &Error) -> String {
        match e {
            Error::Sync(fsync_client::Error::Offline) if self.suspended() => {
                "Resume sync to load this from your server.".into()
            }
            e => e.public(),
        }
    }
}

/// Run an isolated desktop session over the inherited process pipes.
pub async fn serve(data: PathBuf) -> io::Result<()> {
    serve_connection(data, io::BufReader::new(io::stdin()), io::stdout()).await
}

/// Run on a local Tokio task set. The input must reach EOF (or be shut
/// down by the owner) when the session ends to release the reader thread.
pub async fn serve_connection(
    data: PathBuf,
    mut src: impl BufRead + Send + 'static,
    output: impl Write + 'static,
) -> io::Result<()> {
    if !data.is_absolute() {
        return Err(io::Error::other("Use an absolute application directory"));
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)?;
    if !data.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("Invalid application directory"));
    }
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700))?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.join("worker.lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("Drive is already running"))?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut worker = Worker::new(data, tx, Box::new(output))
        .map_err(|_| io::Error::other("Could not open Drive data"))?;
    let (sender, mut commands) = mpsc::channel(32);
    // Read complete, bounded commands off the worker. Never echo request data.
    std::thread::spawn(move || {
        use io::Read;
        loop {
            let mut line = Zeroizing::new(String::new());
            if src
                .by_ref()
                .take(MAX_COMMAND + 1)
                .read_line(&mut line)
                .is_err()
                || !line.ends_with('\n')
                || line.len() as u64 > MAX_COMMAND
            {
                break;
            }
            if sender.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    while !worker.done {
        tokio::select! {
            line=commands.recv()=>{
                let Some(line)=line else{break};
                match serde_json::from_str::<Envelope>(&line){
                    Ok(Envelope{id,command})=>{
                        drop(line);
                        let reply=worker.handle(id,command).await;
                        worker.emit_status(true)?;
                        if let Some(result)=reply.transpose() {worker.respond(id,result)?;}
                    },
                    Err(_)=>{
                        let id=serde_json::from_str::<Value>(&line).ok().and_then(|v|v["id"].as_u64()).unwrap_or(0);
                        worker.output(json!({"id":id,"error":"Unknown Drive command. Update the app."}))?;
                    }
                }
            },
            Some(n)=rx.recv()=>if let Err(e)=worker.notice(n).await{worker.detail=Some(e.public());},
            _=tick.tick()=>{
                if worker.key.is_some(){
                    if let Err(e)=worker.maintenance().await{worker.detail=Some(e.public());}
                    worker.emit_status(false)?;
                }
            },
        }
    }
    worker.shut_down().await;
    Ok(())
}

#[cfg(test)]
#[path = "worker/tests.rs"]
mod sessions;

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the real command and notice loop until a scan leaves nothing due.
    async fn idle(worker: &mut Worker, rx: &mut mpsc::UnboundedReceiver<Notice>) {
        worker.scheduled = Some(Instant::now());
        for _ in 0..40 {
            worker.maintenance().await.unwrap();
            while worker.scanning {
                let notice = rx.recv().await.unwrap();
                worker.notice(notice).await.unwrap();
            }
            let due = worker.scheduled.unwrap();
            if due > Instant::now() + Duration::from_secs(5) {
                return;
            }
            tokio::time::sleep_until(due.into()).await;
        }
        panic!("the worker keeps scanning");
    }

    #[test]
    fn an_open_conflict_lets_the_worker_rest_and_can_be_resolved() {
        fsync_e2e::run_local(async {
            let s = crate::mirror::tests::Setup::new().await;
            s.put("/notes.txt", b"base").await;
            s.settle().await;
            let web = s.other.node("/notes.txt").await.unwrap().unwrap();
            s.mac.net.set_offline(true);
            s.web.net.set_offline(true);
            fs::write(s.path.join("notes.txt"), b"Mac").unwrap();
            s.mirror.run().await.unwrap();
            web.write(
                fsync_client::PutSource::Bytes(b"Web".to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
            s.mac.net.set_offline(false);
            s.mac.flush().await;
            s.web.net.set_offline(false);
            s.web.flush().await;
            s.mac.flush().await;

            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut worker = Worker::new(s.data(), tx, Box::new(io::sink())).unwrap();
            worker.conn = Some(s.mac.sync.clone());
            worker.home = Some(s.mirror.space.clone());
            worker.key = Some(Zeroizing::new([0; 32]));
            worker.phase = "ready";
            // The conflict copy is uploaded first, then everything is quiet.
            idle(&mut worker, &mut rx).await;
            s.mac.flush().await;
            idle(&mut worker, &mut rx).await;
            assert!(worker.issues.iter().any(|i| i.path == "notes.txt"));
            let uploads = worker.db.activity().unwrap();
            assert!(uploads.iter().all(|a| a.kind != "upload"));

            let node = web.id();
            let heads = web.conflicts().await.unwrap();
            assert_eq!(heads.len(), 2);
            let command = Command::RestoreVersion {
                node,
                version: heads[1].id,
                heads: heads.iter().map(|h| h.id).collect(),
            };
            worker.handle(1, command).await.unwrap().unwrap();
            s.mac.flush().await;
            idle(&mut worker, &mut rx).await;
            assert!(worker.issues.is_empty(), "{:?}", worker.issues);
            assert!(worker.last_good.is_some());
            assert_eq!(fs::read(s.path.join("notes.txt")).unwrap(), b"Mac");
            s.web.flush().await;
            assert_eq!(web.conflicts().await.unwrap().len(), 1);
        });
    }

    #[test]
    fn mobile_container_move_requires_the_original_offline_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let data = first.join("Replica");
        fs::create_dir_all(&data).unwrap();
        let offline = first.join("Offline");
        let root = Root::create(&offline, &data).unwrap();
        let mut profile = Profile {
            site: Site {
                drive: String::new(),
                api: String::new(),
                local: true,
                provider: None,
                issuer: None,
                salt: String::new(),
            },
            identity: "a".into(),
            name: "Test".into(),
            label: "Phone".into(),
            unverified: false,
            space: None,
            binding: Some(root.binding.clone()),
            locations: vec![],
            selection: Selection {
                all: false,
                exceptions: Default::default(),
            },
            paused: false,
            has_primary: true,
            readable_home: false,
            ask_before_delete: true,
        };
        Index::open(&data).unwrap().configure(&profile).unwrap();
        drop(root);
        fs::rename(&first, &second).unwrap();
        let moved = second.join("Replica");
        let db = Index::open(&moved).unwrap();
        let folder = second.join("Offline");
        let saved = second.join("Saved");
        fs::rename(&folder, &saved).unwrap();
        Root::create(&folder, &moved).unwrap();
        assert!(Worker::locate_offline(&db, &moved).is_err());
        assert_eq!(db.profile().unwrap().unwrap().binding, profile.binding);
        fs::rename(&folder, second.join("Other")).unwrap();
        fs::rename(&saved, &folder).unwrap();
        Worker::locate_offline(&db, &moved).unwrap();
        profile.binding.as_mut().unwrap().path = folder.canonicalize().unwrap();
        assert_eq!(db.profile().unwrap().unwrap().binding, profile.binding);
    }
}
