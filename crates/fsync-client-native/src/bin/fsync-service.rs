//! A single-purpose Sync client for unattended jobs. There are no human
//! login tokens or owner secrets in this process. Each invocation opens
//! one private replica, verifies online authorization and emits JSON.
#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use fsync_client::{
    AccountId, AccountStatus, ByteSource, Host, HostError, NodeKind, PutOptions, PutSource, Role,
    Space, SpaceId, Sync, SyncConfig, machine::MachineMember,
};
use fsync_client_native::{FileStore, NativeClock, ReqwestTransport};
use futures_util::future::LocalBoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};
use tokio::io::AsyncReadExt;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const CONFIG: &str = "service.json";
const DRIVE: &str = "org.fsync.drive";

#[derive(Parser)]
#[command(version, about = "Run a Sync service using its own private replica")]
struct Cli {
    /// Private directory. Never share or commit this directory.
    #[arg(long, global = true, env = "FSYNC_SERVICE_DATA")]
    data: Option<PathBuf>,
    /// Space ID from status. Required for folder operations.
    #[arg(long, global = true)]
    space: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Generate keys locally and export a public request for the owner.
    Init {
        #[arg(long)]
        url: String,
        #[arg(long)]
        owner: String,
        #[arg(long, default_value = "Automation")]
        name: String,
        #[arg(long,default_value=DRIVE)]
        namespace: String,
        #[arg(long, default_value = "service-request.json")]
        out: PathBuf,
    },
    /// Export another copy of the public registration without changing the keys.
    Request {
        #[arg(long, default_value = "service-request.json")]
        out: PathBuf,
    },
    /// List spaces currently accessible to this account.
    Status,
    /// Inspect the service's local outbox, including blocked writes.
    Pending,
    /// Retry blocked writes after resolving their cause.
    Retry,
    /// Discard one uncommitted local write, identified by --space and its intent ID.
    Cancel { intent: u64 },
    /// List a directory relative to the granted root.
    #[command(alias = "ls")]
    List {
        #[arg(default_value = "/")]
        path: String,
    },
    /// Download to a new private file. Existing files are never overwritten.
    Get { path: String, output: PathBuf },
    /// Upload a new file. Pass --replace to write a new version of an existing file.
    Put {
        input: PathBuf,
        path: String,
        #[arg(long)]
        replace: bool,
        #[arg(long)]
        media_type: Option<String>,
    },
    /// Create a folder in a writable space.
    Mkdir { path: String },
    /// Sign a checkpoint when explicitly authorized.
    Checkpoint,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    origin: String,
    namespace: String,
    label: String,
    owner: AccountId,
    account: AccountId,
}

fn origin(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url)?;
    let local = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    };
    if !(parsed.scheme() == "https" || parsed.scheme() == "http" && local)
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("use an HTTPS server origin, or HTTP on loopback".into());
    }
    Ok(parsed.origin().ascii_serialization())
}

fn ensure_private(path: &Path, create: bool) -> Result<()> {
    if create {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(path)?;
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err("use a private directory for --data".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err("service data is accessible to others. Set its mode to 0700".into());
        }
    }
    Ok(())
}

async fn open(path: &Path, profile: &Profile) -> Result<Sync> {
    let mut config = SyncConfig::new(
        &origin(&profile.origin)?,
        &profile.namespace,
        "fsync-service",
        &profile.label,
    );
    config.allow_http = profile.origin.starts_with("http://");
    config.policy.use_realtime = false;
    config.policy.compact_pages = profile.namespace == DRIVE;
    let host = Host::new(
        ReqwestTransport::new()?,
        FileStore::open(path.join("replica"))?,
        NativeClock,
    );
    Ok(Sync::open(config, host).await?)
}

fn temporary(dest: &Path) -> Result<tempfile::NamedTempFile> {
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(tempfile::NamedTempFile::new_in(dir)?)
}

fn save_new(dest: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = temporary(dest)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(dest)?;
    Ok(())
}

struct Source(tokio::fs::File);
impl ByteSource for Source {
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> LocalBoxFuture<'a, std::result::Result<usize, HostError>> {
        Box::pin(async move {
            self.0
                .read(buf)
                .await
                .map_err(|e| HostError::Other(e.to_string()))
        })
    }
}

fn check_pending(sync: &Sync) -> Result<()> {
    let status = sync.status();
    if !status.faulted.is_empty() {
        return Err("verification failed for a space".into());
    }
    if let Some((space, _, code)) = status.blocked.first() {
        return Err(format!(
            "write blocked in {space} ({code:?}). Inspect pending before retrying"
        )
        .into());
    }
    if status.pending_batches != 0 {
        return Err("there are still uncommitted changes".into());
    }
    Ok(())
}

/// Never authorize a command from a previous invocation's cached directory.
async fn authorized(sync: &Sync, space: SpaceId, me: AccountId) -> Result<(Space, MachineMember)> {
    let folder = sync.space_by_id(space).await?;
    folder.checkpoints().await?;
    let member = folder
        .machine_members()?
        .into_iter()
        .find(|m| m.account_id == me)
        .ok_or("no current grant for this service")?;
    Ok((folder, member))
}

fn path_in_space(path: &str) -> Result<()> {
    if !path.starts_with('/')
        || path != "/" && path[1..].split('/').any(|c| matches!(c, "" | "." | ".."))
    {
        return Err("use a path starting at / in the granted folder".into());
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<Value> {
    let data = cli.data.ok_or("specify a private --data directory")?;
    let init = matches!(cli.command, Command::Init { .. });
    ensure_private(&data, init)?;
    let config = data.join(CONFIG);
    let mut profile: Profile = if let Command::Init {
        url,
        owner,
        name,
        namespace,
        ..
    } = &cli.command
    {
        if config.try_exists()? {
            return Err("already initialized. Use request to export again".into());
        }
        if name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return Err("provide a name of 1 to 128 bytes without controls".into());
        }
        Profile {
            origin: origin(url)?,
            namespace: namespace.clone(),
            label: name.trim().into(),
            owner: AccountId::from_hex(owner)
                .filter(|id| !id.is_zero())
                .ok_or("invalid owner ID")?,
            account: AccountId::default(),
        }
    } else {
        serde_json::from_slice(
            &fs::read(&config).map_err(|_| "missing service profile. Run init first")?,
        )?
    };
    let sync = open(&data, &profile).await?;
    if !init
        && !matches!(sync.account_status(),AccountStatus::Ready{account_id,..} if account_id==profile.account)
    {
        return Err("the service replica is missing or belongs to a different account".into());
    }
    if let Command::Init { out, .. } | Command::Request { out } = cli.command {
        let request = sync.prepare_machine(profile.owner).await?;
        profile.account = request.account_id();
        if init {
            save_new(&config, &serde_json::to_vec_pretty(&profile)?)?;
        }
        let json = request.request_json(&profile.origin, &profile.namespace)?;
        save_new(&out, json.as_bytes()).map_err(|e| {
            format!("cannot create public request ({e}). Use request --out with a new path")
        })?;
        return Ok(
            json!({"account":profile.account,"owner":profile.owner,"name":profile.label,"request":out,"origin":profile.origin}),
        );
    }
    if matches!(cli.command, Command::Pending) {
        let writes = sync
            .pending_writes()
            .await?
            .into_iter()
            .map(|(space, p)| {
                json!({
                    "space":space,"intent":p.intent,"label":p.label,"state":p.state,
                    "blocked":p.blocked.map(|e|e.as_str().to_owned()),"bytes":p.pending_bytes,
                    "created":p.created_ms
                })
            })
            .collect::<Vec<_>>();
        return Ok(json!({"writes":writes}));
    }
    if let Command::Cancel { intent } = cli.command {
        let space = cli
            .space
            .as_deref()
            .and_then(SpaceId::from_hex)
            .ok_or("pass --space with the ID from pending")?;
        let folder = sync.space_by_id(space).await?;
        if !folder.pending().await?.iter().any(|p| p.intent == intent) {
            return Err("unknown pending intent".into());
        }
        folder.cancel_pending(intent).await?;
        return Ok(json!({"cancelled":intent,"space":space}));
    }
    if matches!(cli.command, Command::Retry) {
        sync.retry_blocked().await?;
    }
    sync.flush().await?;
    check_pending(&sync)?;
    if matches!(cli.command, Command::Retry) {
        return Ok(json!({"pending":0}));
    }
    let listed = sync.spaces().await?;
    if matches!(cli.command, Command::Status) {
        let mut folders = Vec::new();
        for info in listed
            .into_iter()
            .filter(|i| i.namespace == profile.namespace)
        {
            let (_, m) = authorized(&sync, info.space_id, profile.account).await?;
            folders.push(json!({"space":info.space_id,"name":info.name,"role":m.role,
                "expires":m.expires_at_ms,"limit":m.byte_limit,"checkpoint":m.checkpointer,
                "inherited":m.inherited,"seq":info.seq}));
        }
        return Ok(
            json!({"account":profile.account,"origin":profile.origin,"namespace":profile.namespace,"spaces":folders}),
        );
    }
    let space = cli
        .space
        .as_deref()
        .and_then(SpaceId::from_hex)
        .ok_or("pass --space with an ID from status")?;
    if !listed
        .iter()
        .any(|s| s.space_id == space && s.namespace == profile.namespace)
    {
        return Err("no current grant for this space".into());
    }
    let (folder, member) = authorized(&sync, space, profile.account).await?;
    if member.role != Role::Writer
        && !matches!(cli.command, Command::List { .. } | Command::Get { .. })
    {
        return Err("this grant is read-only".into());
    }
    // An embedded mount can have a different role or expiry. Require a
    // fresh check on that space before traversing across its boundary.
    if let Command::List { path }
    | Command::Get { path, .. }
    | Command::Put { path, .. }
    | Command::Mkdir { path } = &cli.command
    {
        path_in_space(path)?;
        let directory = if matches!(cli.command, Command::List { .. }) {
            path.as_str()
        } else {
            path.rsplit_once('/')
                .map(|(d, _)| d)
                .filter(|d| !d.is_empty())
                .unwrap_or("/")
        };
        let parent = folder.node(directory).await?.ok_or("directory not found")?;
        if parent.space().id() != space {
            return Err("select the nested space by ID".into());
        }
    }
    let value = match cli.command {
        Command::List { path } => {
            let entries = folder
                .list(&path)
                .await?
                .into_iter()
                .filter(|e| !e.deleted)
                .map(|e| {
                    let kind = match e.kind {
                        NodeKind::Folder => "folder",
                        NodeKind::File => "file",
                        NodeKind::Document => "document",
                        NodeKind::Mount => "mount",
                        _ => "other",
                    };
                    json!({"name":e.name, "kind":kind, "node":e.node_id})
                })
                .collect::<Vec<_>>();
            json!({"space":space,"entries":entries})
        }
        Command::Get { path, output } => {
            let node = folder.node(&path).await?.ok_or("file not found")?;
            if node.space().id() != space {
                return Err("select the nested space by ID".into());
            }
            let mut temp = temporary(&output)?;
            let mut stream = node.read(None);
            let mut size = 0u64;
            while let Some(part) = stream.next().await {
                let bytes = part?;
                temp.write_all(&bytes)?;
                size += bytes.len() as u64;
            }
            temp.as_file().sync_all()?;
            temp.persist_noclobber(&output)?;
            json!({"output":output,"bytes":size})
        }
        Command::Put {
            input,
            path,
            media_type,
            replace,
        } => {
            let source = PutSource::Reader(Box::new(Source(tokio::fs::File::open(input).await?)));
            let options = PutOptions {
                media_type,
                ..Default::default()
            };
            let node = if let Some(node) = folder.node(&path).await? {
                if !replace {
                    return Err("file already exists. Use --replace to add a version".into());
                }
                if node.space().id() != space {
                    return Err("select the nested space by ID".into());
                }
                node.write(source, options).await?;
                node
            } else {
                folder.put(&path, source, options).await?
            };
            json!({"path":path,"node":node.id()})
        }
        Command::Mkdir { path } => {
            let node = folder.mkdir(&path).await?;
            json!({"path":path,"node":node.id()})
        }
        Command::Checkpoint => {
            if !member.checkpointer {
                return Err("checkpoint permission required".into());
            }
            json!({"seq":folder.checkpoint_now().await?.seq})
        }
        _ => unreachable!(),
    };
    sync.flush().await?;
    check_pending(&sync)?;
    Ok(value)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match tokio::task::LocalSet::new()
        .run_until(run(Cli::parse()))
        .await
    {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("fsync-service: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_and_paths_are_scoped() {
        for good in [
            "https://drive.example",
            "http://localhost:8012",
            "http://127.0.0.1",
            "http://[::1]",
        ] {
            assert!(origin(good).is_ok());
        }
        for bad in [
            "http://host",
            "https://host/x",
            "https://secret@host",
            "file:///x",
            "https://host#x",
        ] {
            assert!(origin(bad).is_err());
        }
        for bad in ["dir", "//x", "/../x", "/./a", "/a//b"] {
            assert!(path_in_space(bad).is_err());
        }
        assert!(path_in_space("/").is_ok());
    }
}
