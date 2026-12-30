//! `fsync`: a small command-line client (client.md C-19.6).
//!
//! Runs the client core on a current-thread tokio runtime inside a `LocalSet` (C-2.9) over
//! the native host (`ReqwestTransport`, `FileStore`, `NativeClock`). Sign in with a
//! public OIDC client (`--features oidc`) or the local test issuer (`--dev-email`).
#![forbid(unsafe_code)]

use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use fsync_client::{
    AccountStatus, Delivery, EnrollmentOutcome, EnrollmentRequest, InviteId, KeyChoice,
    MasterKeyCeremony, NodeKind, PutOptions, Role, ShareOptions, SignUpOutcome, SpaceId, Sync,
    SyncConfig, TransferPhase,
};
use fsync_client_native::{DevIssuerTokens, FileMode, file_source, native_host, save_file};

/// Default app namespace of the CLI (spec 14.3 reverse-DNS).
const DEFAULT_NAMESPACE: &str = "org.fsync.cli";
/// Default OAuth client ID.
const DEFAULT_CLIENT_ID: &str = "fsync-cli";
/// How long `shutdown` waits for the background loop.
const RUN_STOP_WAIT: Duration = Duration::from_secs(10);

#[derive(Parser, Debug)]
#[command(name = "fsync", version, about = "Sync command-line client")]
struct Cli {
    /// Instance origin, for example <https://sync.example.org>.
    #[arg(long, env = "FSYNC_INSTANCE")]
    instance: String,
    /// Local replica directory (default: $XDG_DATA_HOME/fsync or ~/.local/share/fsync).
    #[arg(long, env = "FSYNC_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// App namespace (reverse DNS).
    #[arg(long, default_value = DEFAULT_NAMESPACE)]
    namespace: String,
    /// Root space name used by put/get/ls/share.
    #[arg(long, default_value = "default")]
    space: String,
    /// Sign in at the instance's bundled dev issuer as this email.
    #[arg(long, env = "FSYNC_DEV_EMAIL")]
    dev_email: Option<String>,
    /// Issuer URL for --dev-email. Defaults to /oidc on the instance origin.
    #[arg(long)]
    issuer: Option<String>,
    /// Sign in through this trusted OpenID issuer using the system browser.
    #[cfg(feature = "oidc")]
    #[arg(long, conflicts_with_all = ["dev_email", "issuer"])]
    oidc_issuer: Option<String>,
    /// Loopback port registered with the provider (omit for a free port).
    #[cfg(feature = "oidc")]
    #[arg(long, requires = "oidc_issuer")]
    oidc_port: Option<u16>,
    /// OAuth client ID.
    #[arg(long, default_value = DEFAULT_CLIENT_ID)]
    client_id: String,
    /// Device label shown to other devices.
    #[arg(long, default_value = "fsync CLI")]
    label: String,
    /// Allow an http:// instance (local testing only).
    #[arg(long)]
    allow_http: bool,
    /// Use long polling instead of the realtime channel.
    #[arg(long)]
    no_realtime: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Create an account with this device as its first device.
    Signup {
        /// Confirm the master key without asking (scripts and local testing only).
        #[arg(long)]
        auto_confirm: bool,
    },
    /// Ask an existing device to enroll this one, and wait for the answer.
    Enroll {
        /// Ask for a key of this device's own instead of the primary key.
        #[arg(long)]
        own_key: bool,
    },
    /// Approve a pending enrollment after comparing its code and fingerprint (spec 4.2).
    ///
    /// Shows the request and the preselected key, asks for the code shown on the new
    /// device, the fingerprint and the key choice, then approves.
    Approve {
        /// Enrollment ID (default: the only pending one; required with --yes).
        enrollment_id: Option<String>,
        /// Give the new device only a key of its own ("own data").
        #[arg(long, conflicts_with = "primary")]
        own_key: bool,
        /// Give the new device the primary key (access to every space).
        #[arg(long)]
        primary: bool,
        /// Approve without asking (scripts): the request and the choice are still printed.
        #[arg(long, requires = "enrollment_id")]
        yes: bool,
    },
    /// Decline a pending enrollment.
    Decline {
        /// Enrollment ID.
        enrollment_id: String,
    },
    /// Upload a local file to a path in the space.
    Put { local: PathBuf, path: String },
    /// Download a file from the space.
    Get { path: String, local: PathBuf },
    /// List a folder of the space.
    Ls {
        #[arg(default_value = "/")]
        path: String,
    },
    /// Invite someone (by email) to a path of the space.
    Share {
        path: String,
        email: String,
        /// Role: reader, writer or admin.
        #[arg(long, default_value = "writer")]
        role: String,
        /// Do not give access to earlier content.
        #[arg(long)]
        no_history: bool,
        /// Let the instance email the invitation instead of printing the link.
        #[arg(long)]
        email_delivery: bool,
    },
    /// Have the instance email an invitation again (after `share --email-delivery` failed).
    Resend {
        /// Space of the invitation (hex).
        space: String,
        /// Invitation (hex).
        invitation: String,
    },
    /// Accept an invitation link.
    Accept { link: String },
    /// Show account, sync and space status.
    Status,
}

fn default_data_dir() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(x).join("fsync"));
    }
    if let Some(a) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(a).join("fsync"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local/share/fsync"))
}

fn parse_role(s: &str) -> Result<Role, String> {
    match s {
        "reader" => Ok(Role::Reader),
        "writer" => Ok(Role::Writer),
        "admin" => Ok(Role::Admin),
        other => Err(format!("unknown role {other:?} (reader, writer, admin)")),
    }
}

/// The groups of a master key text that `confirm_master_key` asks for (1-based, after the
/// `FSMK1` prefix).
fn ceremony_answers(c: &MasterKeyCeremony) -> Vec<(u8, String)> {
    c.ask_groups
        .iter()
        .filter_map(|g| {
            c.text
                .split('-')
                .nth(usize::from(*g))
                .map(|s| (*g, s.to_string()))
        })
        .collect()
}

/// Keep the protocol's secret-group indexes out of the UI. The recovery
/// string and Drive download both include the prefix as display group one.
fn display_group(index: u8) -> u16 {
    u16::from(index) + 1
}

fn kind_label(k: &NodeKind) -> &'static str {
    match k {
        NodeKind::Folder => "dir ",
        NodeKind::File => "file",
        NodeKind::Document => "doc ",
        NodeKind::Mount => "mnt ",
        #[allow(unreachable_patterns)]
        _ => "?   ",
    }
}

fn key_label(k: KeyChoice) -> &'static str {
    match k {
        KeyChoice::Own => "own data (a key of its own)",
        KeyChoice::Primary => "primary key (access to every space)",
    }
}

/// The key the approval uses before the person answers: an explicit flag, else the
/// request's preselection (spec 4.2: "own data" unless the manifest asks for the primary
/// key and the namespace is trusted; computed by the core).
fn initial_key_choice(req: &EnrollmentRequest, primary: bool, own_key: bool) -> KeyChoice {
    if primary {
        KeyChoice::Primary
    } else if own_key {
        KeyChoice::Own
    } else {
        req.preselect
    }
}

/// Parses the answer to the key question; empty keeps `default`.
fn parse_key_answer(answer: &str, default: KeyChoice) -> Result<KeyChoice, String> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "own" | "o" => Ok(KeyChoice::Own),
        "primary" | "p" => Ok(KeyChoice::Primary),
        other => Err(format!("unknown choice {other:?} (own, primary)")),
    }
}

/// Codes compare without case, spaces and dashes.
fn codes_match(typed: &str, code: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .flat_map(char::to_uppercase)
            .collect()
    };
    let t = norm(typed);
    !t.is_empty() && t == norm(code)
}

fn describe_request(req: &EnrollmentRequest) -> String {
    format!(
        "enrollment:  {}\nlabel:       {}\napp:         {} (client {})\nrequested:   {}\n",
        req.enrollment_id,
        req.device_label.as_deref().unwrap_or("-"),
        req.namespace,
        req.client_id,
        key_label(req.requested_key),
    )
}

async fn approve(
    sync: &Sync,
    enrollment_id: Option<String>,
    own_key: bool,
    primary: bool,
    yes: bool,
) -> Result<(), String> {
    let e = |e: fsync_client::Error| e.to_string();
    let pending = sync.devices().pending().await.map_err(e)?;
    let req = match enrollment_id {
        Some(id) => pending.into_iter().find(|r| r.enrollment_id == id),
        None if pending.len() == 1 => pending.into_iter().next(),
        None if pending.is_empty() => None,
        None => {
            for r in &pending {
                println!(
                    "{}  {}  {}",
                    r.enrollment_id,
                    r.namespace,
                    r.device_label.as_deref().unwrap_or("")
                );
            }
            return Err("several enrollments are pending; name one".into());
        }
    }
    .ok_or("no such pending enrollment")?;
    print!("{}", describe_request(&req));
    let mut key = initial_key_choice(&req, primary, own_key);
    if yes {
        println!("code:        {}", req.code);
        println!("fingerprint: {}", req.fingerprint);
        println!("key:         {}", key_label(key));
    } else {
        // The person proves they see the new device: the code is not printed here.
        let typed = read_line("Code shown on the new device: ".into()).await?;
        if !codes_match(&typed, &req.code) {
            return Err("the code does not match; nothing was approved".into());
        }
        println!("fingerprint: {}", req.fingerprint);
        let ok = read_line("Does the new device show this fingerprint? [y/N] ".into()).await?;
        if !matches!(ok.to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(
                "fingerprint not confirmed; nothing was approved (use `decline` to refuse it)"
                    .into(),
            );
        }
        if !primary && !own_key {
            let answer = read_line(format!(
                "Key for the new device: own / primary [default: {}]: ",
                key_label(key)
            ))
            .await?;
            key = parse_key_answer(&answer, key)?;
        }
        println!("key:         {}", key_label(key));
    }
    sync.devices().approve_request(&req, key).await.map_err(e)?;
    println!("approved {}", req.enrollment_id);
    Ok(())
}

async fn read_line(prompt: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        std::io::stdin()
            .read_line(&mut s)
            .map_err(|e| e.to_string())?;
        Ok(s.trim().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn signup(sync: &Sync, auto_confirm: bool) -> Result<(), String> {
    match sync.sign_up().await.map_err(|e| e.to_string())? {
        SignUpOutcome::Created { account_id } => {
            println!("account {}", hex::encode(account_id.0));
        }
        SignUpOutcome::AccountExists { account_id } => {
            return Err(format!(
                "this identity already has an account{}; use `enroll` on this device",
                account_id
                    .map(|a| format!(" ({})", hex::encode(a.0)))
                    .unwrap_or_default()
            ));
        }
    }
    confirm_ceremony(sync, auto_confirm).await
}

async fn confirm_ceremony(sync: &Sync, auto_confirm: bool) -> Result<(), String> {
    let Some(c) = sync.master_key_ceremony() else {
        return Ok(());
    };
    println!("Save the master key in a private place. It is shown once.");
    println!("  {}", c.text);
    let answers = if auto_confirm {
        ceremony_answers(&c)
    } else {
        let mut a = Vec::new();
        for (i, value) in c.text.split('-').enumerate() {
            println!("Group {:<2}  {value}", i + 1);
        }
        for g in c.ask_groups {
            let number = display_group(g);
            a.push((g, read_line(format!("Re-enter group {number}: ")).await?));
        }
        a
    };
    sync.confirm_master_key(&answers)
        .await
        .map_err(|e| format!("master key confirmation: {e}"))?;
    println!("master key confirmed");
    Ok(())
}

/// Flush can succeed with blocked writes. Only confirmation of this command's
/// own intent is a successful upload, regardless of activity in other spaces.
fn require_stored(phase: TransferPhase) -> Result<(), String> {
    match phase {
        TransferPhase::Synced(_) => Ok(()),
        TransferPhase::Blocked(code) => Err(format!(
            "upload blocked ({}). Keep the source file and check fsync status",
            code.as_str()
        )),
        _ => {
            Err("upload has not been confirmed. Keep the source file and check fsync status".into())
        }
    }
}

async fn run_cmd(sync: &Sync, cmd: Cmd, space_name: &str) -> Result<(), String> {
    let e = |e: fsync_client::Error| e.to_string();
    match cmd {
        Cmd::Signup { auto_confirm } => signup(sync, auto_confirm).await?,
        Cmd::Enroll { own_key } => {
            if let AccountStatus::MasterKeyUnconfirmed { .. } = sync.account_status() {
                return confirm_ceremony(sync, false).await;
            }
            let p = if own_key {
                sync.request_enrollment(KeyChoice::Own).await.map_err(e)?
            } else if let Some(p) = sync.request_primary_access().await.map_err(e)? {
                p
            } else {
                println!("approved ({})", key_label(KeyChoice::Primary));
                return Ok(());
            };
            println!("enrollment {}", p.enrollment_id);
            println!("code:        {}", p.code);
            println!("fingerprint: {}", p.fingerprint);
            println!(
                "Compare both values in Drive → Devices or on a paired client. Waiting for approval..."
            );
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            match sync.await_enrollment().await.map_err(e)? {
                EnrollmentOutcome::Approved { key } => println!("approved ({})", key_label(key)),
                EnrollmentOutcome::Declined => return Err("the enrollment was declined".into()),
                EnrollmentOutcome::Expired => return Err("the enrollment expired".into()),
            }
        }
        Cmd::Approve {
            enrollment_id,
            own_key,
            primary,
            yes,
        } => approve(sync, enrollment_id, own_key, primary, yes).await?,
        Cmd::Decline { enrollment_id } => {
            sync.devices().decline(&enrollment_id).await.map_err(e)?;
            println!("declined {enrollment_id}");
        }
        Cmd::Put { local, path } => {
            let source = file_source(&local)
                .await
                .map_err(|x| format!("{}: {x}", local.display()))?;
            let space = sync.space(space_name).await.map_err(e)?;
            let upload = sync.transfer();
            upload
                .run(space.put(&path, source, PutOptions::default()))
                .await
                .map_err(e)?;
            sync.flush().await.map_err(e)?;
            require_stored(upload.progress().phase)?;
            println!("stored {path}");
        }
        Cmd::Get { path, local } => {
            let space = sync.space(space_name).await.map_err(e)?;
            sync.flush().await.map_err(e)?;
            let node = space
                .node(&path)
                .await
                .map_err(e)?
                .ok_or_else(|| format!("{path}: not found"))?;
            let count = save_file(node.read(None), &local, FileMode::Replace)
                .await
                .map_err(|x| format!("{}: {x}", local.display()))?;
            println!("wrote {count} bytes to {}", local.display());
        }
        Cmd::Ls { path } => {
            let space = sync.space(space_name).await.map_err(e)?;
            sync.flush().await.map_err(e)?;
            for ent in space.list(&path).await.map_err(e)? {
                println!(
                    "{} {}{}",
                    kind_label(&ent.kind),
                    ent.name,
                    if ent.deleted { "  (deleted)" } else { "" }
                );
            }
        }
        Cmd::Share {
            path,
            email,
            role,
            no_history,
            email_delivery,
        } => {
            let space = sync.space(space_name).await.map_err(e)?;
            let inv = space
                .share(
                    &path,
                    ShareOptions {
                        to_email: email,
                        role: parse_role(&role)?,
                        with_history: !no_history,
                        delivery: if email_delivery {
                            Delivery::Instance
                        } else {
                            Delivery::SelfDelivered
                        },
                        expires_in_ms: None,
                    },
                )
                .await
                .map_err(|x| match &x {
                    // Sharing again would create a second invitation.
                    fsync_client::Error::InviteNotSent {
                        space_id,
                        invite_id,
                        ..
                    } => format!(
                        "{x}\nsend it again with: resend {} {}",
                        space_id.to_hex(),
                        invite_id.to_hex()
                    ),
                    _ => e(x),
                })?;
            // The server already created the invitation. Preserve the link
            // even if a subsequent, unrelated sync fails.
            println!("invitation {}", hex::encode(inv.invite_id.0));
            println!("{}", inv.link);
            sync.flush().await.map_err(e)?;
        }
        Cmd::Resend { space, invitation } => {
            let id = SpaceId::from_hex(&space).ok_or("not a space ID")?;
            let invite = InviteId::from_hex(&invitation).ok_or("not an invitation ID")?;
            let space = sync.space_by_id(id).await.map_err(e)?;
            space.resend_invite(invite).await.map_err(e)?;
            println!("invitation sent");
        }
        Cmd::Accept { link } => {
            let space = sync.accept_invite(&link, None).await.map_err(e)?;
            // Acceptance precedes the owner's membership grant.
            println!("accepted invitation for space {}", hex::encode(space.0));
            sync.flush().await.map_err(e)?;
        }
        Cmd::Status => {
            match sync.account_status() {
                AccountStatus::NoAccount => println!("account: none (run `signup` or `enroll`)"),
                AccountStatus::MasterKeyUnconfirmed { account_id } => println!(
                    "account: {} (master key not confirmed)",
                    hex::encode(account_id.0)
                ),
                AccountStatus::PendingEnrollment {
                    enrollment_id,
                    code,
                    fingerprint,
                } => println!(
                    "account: enrollment {enrollment_id} pending (code {code}, fingerprint {fingerprint})"
                ),
                AccountStatus::Ready {
                    account_id,
                    device_id,
                } => println!(
                    "account: {}  device: {}",
                    hex::encode(account_id.0),
                    hex::encode(device_id.0)
                ),
                AccountStatus::Reset { effective_at_ms } => {
                    println!("account: reset pending (effective at {effective_at_ms} ms)")
                }
            }
            if matches!(sync.account_status(), AccountStatus::Ready { .. }) {
                let _ = sync.flush().await;
                let spaces = sync.spaces().await;
                let st = sync.status();
                println!(
                    "online: {}  realtime: {}  pending batches: {}  pending bytes: {}",
                    st.online, st.realtime, st.pending_batches, st.pending_bytes
                );
                for (space, intent, code) in &st.blocked {
                    println!(
                        "space {}  write {intent} blocked ({})",
                        hex::encode(space.0),
                        code.as_str()
                    );
                }
                for s in spaces.map_err(e)? {
                    println!(
                        "space {}  {:?}  {}  seq {}{}",
                        hex::encode(s.space_id.0),
                        s.role,
                        s.name.as_deref().unwrap_or("-"),
                        s.seq,
                        if s.fault.is_some() {
                            "  FAULTED"
                        } else if st.update_required.contains(&s.space_id) {
                            "  UPDATE REQUIRED"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
    }
    Ok(())
}

async fn main_async(cli: Cli) -> Result<(), String> {
    let data_dir = cli
        .data_dir
        .clone()
        .or_else(default_data_dir)
        .ok_or("no --data-dir and no home directory")?;
    let mut config = SyncConfig::new(&cli.instance, &cli.namespace, &cli.client_id, &cli.label);
    config.allow_http = cli.allow_http;
    config.policy.use_realtime = !cli.no_realtime;
    let mut host = native_host(&data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
    if let Some(email) = &cli.dev_email {
        let issuer = cli
            .issuer
            .clone()
            .unwrap_or_else(|| format!("{}/oidc", cli.instance.trim_end_matches('/')));
        host = host.with_id_tokens(
            DevIssuerTokens::new(&issuer, email, &cli.client_id).map_err(|e| e.to_string())?,
        );
    }
    #[cfg(feature = "oidc")]
    if let Some(issuer) = cli.oidc_issuer {
        let local = url::Url::parse(&cli.instance)
            .ok()
            .is_some_and(|url| match url.host() {
                Some(url::Host::Domain(name)) => name == "localhost",
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            });
        if cli.allow_http && !local {
            return Err(
                "OpenID sign-in requires an HTTPS instance or loopback development.".into(),
            );
        }
        host = host.with_id_tokens(fsync_client_native::LoopbackLogin::new(
            issuer,
            cli.client_id,
            cli.oidc_port.unwrap_or(0),
            cli.allow_http && local,
            |url| {
                println!("Open this link in a browser on this device to sign in:\n{url}");
                std::io::stdout()
                    .flush()
                    .map_err(|_| fsync_client::HostError::Cancelled)
            },
        ));
    }
    let sync = Sync::open(config, host).await.map_err(|e| e.to_string())?;
    let run = tokio::task::spawn_local(sync.run());
    let r = run_cmd(&sync, cli.cmd, &cli.space).await;
    sync.shutdown();
    let _ = tokio::time::timeout(RUN_STOP_WAIT, run).await;
    r
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("fsync: {e}");
            return ExitCode::FAILURE;
        }
    };
    let local = tokio::task::LocalSet::new();
    match local.block_on(&rt, main_async(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fsync: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn stored_requires_confirmation_of_the_upload() {
        assert!(require_stored(TransferPhase::Synced(23)).is_ok());
        assert!(require_stored(TransferPhase::Pending).is_err());
        assert!(require_stored(TransferPhase::Complete).is_err());
        let blocked = TransferPhase::Blocked(fsync_client::ProtoErrorCode::QuotaExceeded);
        assert!(
            require_stored(blocked)
                .unwrap_err()
                .contains("quota_exceeded")
        );
    }

    /// client.md C-19.6: the CLI definition is consistent (clap self-check).
    #[test]
    fn cli_definition() {
        Cli::command().debug_assert();
    }

    /// client.md C-19.6: the commands of the design parse.
    #[test]
    fn commands_parse() {
        let base = ["fsync", "--instance", "http://127.0.0.1:1", "--allow-http"];
        for extra in [
            vec!["signup"],
            vec!["enroll"],
            vec!["approve"],
            vec!["approve", "e1", "--own-key"],
            vec!["approve", "e1", "--primary", "--yes"],
            vec!["decline", "e1"],
            vec!["put", "a.txt", "/docs/a.txt"],
            vec!["get", "/docs/a.txt", "b.txt"],
            vec!["ls"],
            vec!["ls", "/docs"],
            vec!["share", "/docs", "bob@example.org", "--role", "reader"],
            vec!["resend", "00", "01"],
            vec!["accept", "https://x/invite#secret"],
            vec!["status"],
        ] {
            let args: Vec<&str> = base.iter().copied().chain(extra.clone()).collect();
            assert!(Cli::try_parse_from(&args).is_ok(), "{extra:?}");
        }
        assert!(Cli::try_parse_from(["fsync", "--instance", "x", "bogus"]).is_err());
        // --yes needs an explicit enrollment; --primary and --own-key exclude each other.
        for bad in [
            vec!["approve", "--yes"],
            vec!["approve", "e1", "--primary", "--own-key"],
        ] {
            let args: Vec<&str> = base.iter().copied().chain(bad.clone()).collect();
            assert!(Cli::try_parse_from(&args).is_err(), "{bad:?}");
        }
    }

    fn request(requested: KeyChoice, preselect: KeyChoice) -> EnrollmentRequest {
        EnrollmentRequest {
            enrollment_id: "e1".into(),
            code: "AB12-CD34".into(),
            fingerprint: "1234 5678".into(),
            requested_key: requested,
            preselect,
            device_label: Some("phone".into()),
            client_id: "app".into(),
            namespace: "org.example.untrusted".into(),
        }
    }

    /// Spec 4.2: the approval starts from the core's preselection, not from what the new
    /// device asked for: a non-trusted namespace asking for the primary key gets "own data"
    /// unless the person picks otherwise.
    #[test]
    fn approve_defaults_to_preselection() {
        let untrusted = request(KeyChoice::Primary, KeyChoice::Own);
        assert_eq!(initial_key_choice(&untrusted, false, false), KeyChoice::Own);
        assert_eq!(
            initial_key_choice(&untrusted, true, false),
            KeyChoice::Primary
        );
        let trusted = request(KeyChoice::Primary, KeyChoice::Primary);
        assert_eq!(
            initial_key_choice(&trusted, false, false),
            KeyChoice::Primary
        );
        assert_eq!(initial_key_choice(&trusted, false, true), KeyChoice::Own);
        assert!(describe_request(&untrusted).contains("org.example.untrusted"));
        assert!(!describe_request(&untrusted).contains("AB12"));
    }

    #[test]
    fn key_answers_and_codes() {
        assert_eq!(parse_key_answer("", KeyChoice::Own), Ok(KeyChoice::Own));
        assert_eq!(
            parse_key_answer(" Primary ", KeyChoice::Own),
            Ok(KeyChoice::Primary)
        );
        assert_eq!(
            parse_key_answer("o", KeyChoice::Primary),
            Ok(KeyChoice::Own)
        );
        assert!(parse_key_answer("all", KeyChoice::Own).is_err());
        assert!(codes_match("ab12 cd34", "AB12-CD34"));
        assert!(!codes_match("AB12-CD35", "AB12-CD34"));
        assert!(!codes_match("", ""));
    }

    /// C-6.8: auto-confirm answers the asked groups (1-based after the `FSMK1` prefix).
    #[test]
    fn ceremony_answers_pick_groups() {
        let c = MasterKeyCeremony {
            text: "FSMK1-AAAA-BBBB-CCCC".into(),
            qr_payload: vec![],
            ask_groups: [3, 1],
        };
        assert_eq!(c.ask_groups.map(display_group), [4, 2]);
        assert_eq!(display_group(15), 16);
        assert_eq!(
            ceremony_answers(&c),
            vec![(3, "CCCC".to_string()), (1, "AAAA".to_string())]
        );
    }

    #[test]
    fn roles() {
        assert_eq!(parse_role("reader"), Ok(Role::Reader));
        assert_eq!(parse_role("admin"), Ok(Role::Admin));
        assert!(parse_role("owner").is_err());
    }
}
