//! Standalone web drive with a private local identity service and the regular Sync API.
#![forbid(unsafe_code)]

mod admin;
#[cfg(test)]
mod browser_proof;
mod health;
mod host;
mod identity;
mod oidc;
mod sites;

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::middleware;
use clap::{Parser, Subcommand};
use drive_web::{Site, assets};
use fsync_server::clock::system_ms;
use fsync_server::{
    Clock, Config, DirMailer, Server, ServerDeps, StaticManifestFetcher, SystemClock, open_backends,
};
use identity::Identity;
use sites::Sites;

type Failure = Box<dyn std::error::Error + Send + Sync>;

#[derive(Parser)]
#[command(version, about = "Self-hosted Drive")]
struct Cli {
    /// Directory for local accounts, encrypted objects and Sync metadata.
    #[arg(long, global = true, default_value = "./drive-data")]
    data: PathBuf,
    /// Require a Linux NFS mount with PostgreSQL metadata. Never fall back to local disk.
    #[arg(long, global = true, env = "FSYNC_REQUIRE_NFS")]
    require_nfs: bool,
    /// Serve the Sync API and optionally the admin console, without Drive pages.
    #[arg(long, env = "FSYNC_API_ONLY")]
    api_only: bool,
    /// Origin advertised to Sync protocol clients. Defaults to the Drive origin.
    #[arg(long, global = true, env = "FSYNC_PUBLIC_URL")]
    api_url: Option<String>,
    /// Host serving operator pages and APIs. Defaults to the Sync API origin.
    #[arg(long, env = "FSYNC_ADMIN_PUBLIC_URL")]
    admin_url: Option<String>,
    /// Additional trusted browser apps as a JSON array of {origin, clientId}.
    #[arg(long, env = "FSYNC_BROWSER_APPS", default_value = "[]")]
    browser_apps: String,
    /// Drive UI origin, including the port. Use HTTPS behind a reverse proxy.
    #[arg(long, global = true, env = "DRIVE_PUBLIC_URL")]
    url: Option<String>,
    /// Coordinate multiple API processes with shared metadata and S3.
    #[arg(long, env = "FSYNC_CLUSTER")]
    cluster: bool,
    /// Short process label on the private admin instance page.
    #[arg(long, env = "FSYNC_REPLICA_NAME")]
    replica_name: Option<String>,
    /// Bind address. Port 0 selects a free port for tests.
    #[arg(long, global = true, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// Override the embedded web app (unbundled builds use ./drive/dist).
    #[arg(long, global = true, env = "FSYNC_WEB_DIR")]
    web: Option<PathBuf>,
    /// Stored ciphertext quota per account.
    #[arg(long, global = true, default_value = "100GiB")]
    quota: String,
    /// Trust X-Forwarded-For, only behind a proxy that overwrites that header.
    #[arg(long, global = true, env = "DRIVE_TRUST_PROXY")]
    trust_proxy: bool,
    /// Enable Sync admin using a separate private key file.
    #[arg(long, env = "FSYNC_ADMIN_TOKEN_FILE")]
    admin_token_file: Option<PathBuf>,
    /// Disable key sign-in even if the deployment supplies an operator key.
    #[arg(long, env = "FSYNC_ADMIN_DISABLE_KEY")]
    disable_admin_key: bool,
    /// Retry initial database connections for this many seconds during a cold start.
    #[arg(long, default_value_t = 0)]
    wait_for_database: u32,
    /// Never print an initial setup link. Issue links using the invite command.
    #[arg(long)]
    no_setup: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print a new one-use registration URL, valid for 24 hours.
    Invite,
    /// Copy local metadata into an empty PostgreSQL database while Drive is stopped.
    MigratePostgres,
    /// Compare a restored external tree with the paired metadata. Stop all writers first.
    VerifyNativeRestore {
        /// Space identifier from the operator console.
        #[arg(long)]
        space: String,
        /// Reattach a restored directory after repeating the exact review.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Prepare a private staging directory on an existing mounted import.
    #[cfg(target_os = "linux")]
    PrepareNativeSource {
        /// Verify the filesystem before writing anything.
        #[arg(long, value_parser = ["nfs", "smb", "local"])]
        mount: String,
        /// Absolute path of the public directory to import.
        root: PathBuf,
    },
    /// Generate an administrator key into a new private file.
    AdminKey {
        #[arg(long)]
        out: PathBuf,
    },
    /// Check readiness without a public URL or credentials.
    Healthcheck {
        /// Host and port to probe (defaults to the listen address).
        #[arg(long)]
        connect: Option<String>,
    },
}

const EMBEDDED: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/web.rs"));

fn config(cli: &Cli, listen: SocketAddr) -> Result<Config, Failure> {
    let mut cfg = Config {
        listen,
        data_dir: cli.data.clone(),
        require_nfs: cli.require_nfs,
        public_url: cli
            .api_url
            .clone()
            .or_else(|| cli.url.clone())
            .unwrap_or_else(|| format!("http://{listen}")),
        ..Config::default()
    };
    cfg.oidc.dev_issuer = false;
    // Refreshing a tab reuses the existing device proof window. A new
    // login after sign-out must unlock the local replica again.
    cfg.rate_limit.trust_forwarded_for = cli.trust_proxy;
    cfg.plans.plan[0].quota.clone_from(&cli.quota);
    cfg.validate()?;
    cfg.public_url = drive_web::origin(&cfg.public_url)?;
    Ok(cfg)
}

// Drive issues short-lived, opaque sign-in grants after either local or
// OpenID Connect authentication. Keep protocol notices in the private data
// directory, out of logs.
async fn local_services(
    cfg: &Config,
    clock: Arc<dyn Clock>,
    login: oidc::Settings,
) -> Result<(Arc<Identity>, ServerDeps), Failure> {
    let (meta, blobs) = open_backends(cfg).await?;
    let mut identity = Identity::open(meta.clone(), &cfg.data_dir).await?;
    identity.login = login;
    let id = Arc::new(identity);
    let mailer = DirMailer::new(cfg.mail_dir(), "sync@drive.invalid".into(), clock.clone());
    Ok((
        id.clone(),
        ServerDeps {
            clock,
            meta,
            blobs,
            id_tokens: id,
            manifests: Arc::new(StaticManifestFetcher::new()),
            mailer: Arc::new(mailer),
        },
    ))
}

fn drive_router(
    server: &Server,
    id: Arc<Identity>,
    web: axum::Router,
    sites: Sites,
) -> axum::Router {
    let sites = Arc::new(sites);
    let ui = web.layer(middleware::from_fn_with_state(
        sites.clone(),
        sites::private_site,
    ));
    server
        .router()
        .merge(id.router(server.state()).layer(fsync_server::http::cors()))
        .layer(middleware::from_fn_with_state(sites, sites::protocol))
        .merge(ui)
        .merge(health::router(server.state()))
}

fn create_data(dir: &std::path::Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)
}

fn configure_storage(cli: &Cli, cfg: &mut Config) -> Result<(), Failure> {
    cfg.filesystem_spaces_file =
        std::env::var_os(fsync_server::config::ENV_FILESYSTEM_SPACES).map(Into::into);
    cfg.replica_name = cli.replica_name.clone();
    if cli.admin_token_file.is_some() {
        cfg.private_paths
            .extend(cli.admin_token_file.iter().cloned());
    }
    for name in [
        "FSYNC_OIDC_CLIENT_SECRET_FILE",
        "FSYNC_OIDC_CA_FILE",
        "FSYNC_ADMIN_OIDC_CLIENT_SECRET_FILE",
        "FSYNC_ADMIN_OIDC_CA_FILE",
    ] {
        if let Some(path) = std::env::var_os(name).filter(|p| !p.is_empty()) {
            cfg.private_paths.push(path.into());
        }
    }
    cfg.uploads.apply_env(|k| std::env::var(k).ok())?;
    cfg.apply_space_policy(|k| std::env::var(k).ok())?;
    cfg.realtime.apply_env(|k| std::env::var(k).ok())?;
    cfg.metrics.apply_env(|k| std::env::var(k).ok())?;
    cfg.apply_shutdown(|k| std::env::var(k).ok())?;
    cfg.validate()?;
    Ok(())
}

async fn run(cli: Cli) -> Result<(), Failure> {
    if cli.command.is_some() {
        // A signal keeps its default action. A script must not take an interrupted
        // command for a finished one.
        return prepare(cli).await.map(drop);
    }
    let mut stop = Box::pin(fsync_server::shutdown_signal());
    // In its own task, so that a mount that does not answer cannot delay the signal.
    let ready = tokio::select! {
        ready = tokio::spawn(prepare(cli)) => ready??,
        () = &mut stop => return Ok(()),
    };
    let Some((server, app, listener)) = ready else {
        return Ok(());
    };
    let state = server.state().clone();
    tokio::select! {
        result = server.serve_router(app, listener, stop) => result?,
        _ = host::housekeeping(state) => unreachable!(),
    }
    Ok(())
}

type Ready = (Server, axum::Router, tokio::net::TcpListener);

/// Completes a one-shot command, or everything before the server asks for admission.
/// The latter is safe to abandon at any point, like after a crash.
async fn prepare(mut cli: Cli) -> Result<Option<Ready>, Failure> {
    #[cfg(target_os = "linux")]
    if let Some(Command::PrepareNativeSource { mount, root }) = cli.command {
        fsync_server::pools::prepare_native_source(&root, &mount)?;
        println!("Source ready. Keep .sync-staging private and include it in volume backups.");
        return Ok(None);
    }
    if let Some(Command::AdminKey { out }) = cli.command {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut target = options.open(out)?;
        writeln!(target, "{}", identity::token()?)?;
        target.sync_all()?;
        return Ok(None);
    }
    if let Some(Command::Healthcheck { connect }) = cli.command {
        health::check(connect.unwrap_or_else(|| cli.listen.to_string())).await?;
        return Ok(None);
    }
    let mut database = fsync_server::store::DatabaseConfig::default();
    database.apply_env(|k| std::env::var(k).ok())?;
    let mut foundationdb = fsync_server::store::FoundationConfig::default();
    foundationdb.apply_env(|k| std::env::var(k).ok())?;
    if foundationdb.enabled()
        && (database.enabled() || matches!(cli.command, Some(Command::MigratePostgres)))
    {
        return Err("choose one metadata backend before starting Drive".into());
    }
    let mut s3 = None;
    fsync_server::blob::S3Config::apply_env(&mut s3, |k| std::env::var(k).ok())?;
    fsync_server::store::check_mount(
        &cli.data,
        database.enabled() || foundationdb.enabled(),
        cli.require_nfs,
    )?;
    if !matches!(cli.command, Some(Command::VerifyNativeRestore { .. })) {
        create_data(&cli.data)?;
    }
    if cli.wait_for_database > 0 {
        let wait = std::time::Duration::from_secs(cli.wait_for_database.into());
        if foundationdb.enabled() {
            foundationdb.wait_for_cluster(wait).await?;
        } else {
            database.wait_for_primary(wait).await?;
        }
    }
    if let Some(Command::MigratePostgres) = cli.command {
        let lock = fs::File::create(cli.data.join("drive.lock"))?;
        lock.try_lock().map_err(|_| "Stop Drive before migrating")?;
        fsync_server::store::migrate_postgres(&Config {
            data_dir: cli.data,
            require_nfs: cli.require_nfs,
            database,
            s3,
            ..Config::default()
        })
        .await?;
        println!(
            "Metadata migrated to PostgreSQL. Keep this data directory and database together."
        );
        return Ok(None);
    }
    if let Some(Command::VerifyNativeRestore { space, confirm }) = &cli.command {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(cli.data.join("drive.lock"))?;
        lock.try_lock()
            .map_err(|_| "Stop all Drive processes before restoring")?;
        let mut cfg = config(&cli, cli.listen)?;
        cfg.database = database;
        cfg.foundationdb = foundationdb;
        cfg.s3 = s3;
        cfg.cluster = cli.cluster;
        configure_storage(&cli, &mut cfg)?;
        if cfg.storage_file.is_none() {
            return Err("Set FSYNC_STORAGE_FILE to the paired storage configuration".into());
        }
        let meta = fsync_server::open_metadata(&cfg).await?;
        let report =
            fsync_server::pools::verify_native_restore(&cfg, meta, space, confirm.as_deref())
                .await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(None);
    }
    if cli.command.is_some() {
        let meta = fsync_server::open_metadata(&Config {
            data_dir: cli.data.clone(),
            require_nfs: cli.require_nfs,
            database,
            foundationdb,
            s3,
            ..Config::default()
        })
        .await?;
        let id = Identity::open(meta, &cli.data).await?;
        if cli.url.is_none() {
            cli.url = id.last_origin().await?;
        }
        let cfg = config(&cli, cli.listen)?;
        let site = Sites::load(&cli, &cfg.public_url)?;
        if let Some(code) = id.invite(false, system_ms()).await? {
            println!("{}/#setup={code}", site.drive);
        }
        return Ok(None);
    }
    // Held until the process exits. After a shutdown, blocking file work can briefly
    // outlive this function and must not overlap with the next process.
    let lock = std::mem::ManuallyDrop::new(fs::File::create(cli.data.join("drive.lock"))?);
    lock.try_lock()
        .map_err(|_| "Another Drive process holds this data directory")?;
    let key = cli
        .admin_token_file
        .as_deref()
        .filter(|_| !cli.disable_admin_key)
        .map(admin::read_key)
        .transpose()?;
    let listener = tokio::net::TcpListener::bind(cli.listen).await?;
    let mut cfg = config(&cli, listener.local_addr()?)?;
    cfg.database = database;
    cfg.foundationdb = foundationdb;
    cfg.s3 = s3;
    cfg.cluster = cli.cluster;
    configure_storage(&cli, &mut cfg)?;
    let sites = Sites::load(&cli, &cfg.public_url)?;
    let origin = sites.drive.clone();
    let mut web = if cli.api_only {
        // No implicit reads of a local checkout in API-only mode.
        match cli.web.as_deref() {
            Some(path) => assets(
                Some(path),
                &[],
                Site::Admin {
                    drive: cli.url.as_deref(),
                },
            )?,
            None => axum::Router::new(),
        }
    } else {
        let drive = (sites.admin != origin).then_some(origin.as_str());
        assets(cli.web.as_deref(), EMBEDDED, Site::Combined { drive })?
    };
    let login = oidc::Settings::from_env(&cfg, &sites)?;
    login.configure_sync(&mut cfg);
    let (id, deps) = local_services(&cfg, Arc::new(SystemClock), login).await?;
    let server = Server::new(cfg, deps).await?;
    web = web.merge(admin::router(
        server.state(),
        key,
        id.login.public(),
        &sites,
    )?);
    let app = drive_router(&server, id.clone(), web, sites);
    let previous = id.last_origin().await?;
    if let Some(old) = &previous
        && old != &origin
    {
        eprintln!("WARNING: Drive's public URL changed from {old:?} to {origin:?}.");
        eprintln!(
            "Browser keys and pending changes stay at the old address. Restore that address to sync or export changes before switching. Keep your recovery key and reissue share links."
        );
    }
    if previous.as_deref() != Some(origin.as_str()) {
        id.remember_origin(&origin).await?;
    }
    if cli.api_only {
        println!(
            "Sync API is listening at {}/",
            server.state().cfg.public_url
        );
    } else {
        println!("Drive is listening at {origin}/");
    }
    if !cli.no_setup
        && let Some(code) = id.invite(true, system_ms()).await?
    {
        println!("Create your first account (private, single use, expires in 24 hours)");
        println!("{origin}/#setup={code}");
    }
    Ok(Some((server, app, listener)))
}

fn main() -> Result<(), Failure> {
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .init();
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run(Cli::parse()));
    runtime.shutdown_timeout(fsync_server::EXIT_GRACE);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn new_data_directory_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("private/drive-data");
        create_data(&data).unwrap();
        for dir in [data.as_path(), data.parent().unwrap()] {
            assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn public_origin_matches_browser_serialization() {
        for (input, expected) in [
            (
                "https://Drive.Example.org:443/",
                "https://drive.example.org",
            ),
            ("http://127.0.0.1:80", "http://127.0.0.1"),
            ("http://LOCALHOST:08080", "http://localhost:8080"),
            ("http://[0:0:0:0:0:0:0:1]:80", "http://[::1]"),
            (
                "https://Drive.Example.org:9443",
                "https://drive.example.org:9443",
            ),
        ] {
            let cli = Cli::parse_from(["drive", "--url", input]);
            assert_eq!(config(&cli, cli.listen).unwrap().public_url, expected);
        }
    }

    #[test]
    fn no_dev_issuer_or_public_insecure_origin() {
        let mut cli = Cli::parse_from(["drive"]);
        cli.url = None; // Ignore operator environment in a local test.
        cli.trust_proxy = false;
        let cfg = config(&cli, cli.listen).unwrap();
        assert!(!cfg.oidc.dev_issuer && !cfg.oidc.dev_test_endpoints);
        assert!(!cfg.rate_limit.trust_forwarded_for);
        assert_eq!(cfg.session.id_token_max_age_days, 30);
        cli.trust_proxy = true;
        assert!(
            config(&cli, cli.listen)
                .unwrap()
                .rate_limit
                .trust_forwarded_for
        );
        cli.url = Some("http://drive.example.org".into());
        assert!(config(&cli, cli.listen).is_err());
        cli.url = Some("https://drive.example.org/path".into());
        assert!(config(&cli, cli.listen).is_err());
        cli.url = Some("https://drive.example.org".into());
        assert!(config(&cli, cli.listen).is_ok());
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use reqwest::Client;

    #[tokio::test]
    async fn server_protects_browser_and_identity_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let web = tmp.path().join("web");
        fs::create_dir_all(web.join("assets")).unwrap();
        fs::write(web.join("index.html"), "drive").unwrap();
        fs::write(web.join("assets/check.wasm"), [0, 1]).unwrap();
        fs::write(web.join("assets/check-1234abcd.js"), "check()").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cli = Cli::parse_from(["drive"]);
        cli.url = None; // Ignore operator environment in a local test.
        cli.trust_proxy = false;
        cli.data = tmp.path().join("data");
        fs::create_dir_all(&cli.data).unwrap();
        let cfg = config(&cli, listener.local_addr().unwrap()).unwrap();
        let base = cfg.public_url.clone();
        let (id, deps) = local_services(&cfg, Arc::new(SystemClock), Default::default())
            .await
            .unwrap();
        let code = id.invite(true, system_ms()).await.unwrap().unwrap();
        let server = Server::new(cfg, deps).await.unwrap();
        let sites = Sites::load(&cli, &base).unwrap();
        let app = drive_router(
            &server,
            id,
            assets(Some(&web), &[], Site::Combined { drive: None }).unwrap(),
            sites,
        );
        let (stop, end) = tokio::sync::oneshot::channel();
        let t = tokio::spawn(server.serve_router(app, listener, async {
            let _ = end.await;
        }));
        let client = Client::new();
        for path in ["/", "/link/abc", "/join/123"] {
            let res = client.get(format!("{base}{path}")).send().await.unwrap();
            let csp = res.headers()["content-security-policy"].to_str().unwrap();
            assert!(csp.contains("connect-src 'self';") && csp.contains("frame-ancestors 'none'"));
            assert_eq!(res.headers()["cache-control"], "no-store");
            assert_eq!(res.text().await.unwrap(), "drive");
        }
        // Repeated stale asset requests shouldn't exhaust the per-IP
        // burst on the protocol router of a combined installation.
        for i in 0..70 {
            let missing = client
                .get(format!("{base}/assets/previous-{i}.js"))
                .send()
                .await
                .unwrap();
            assert_eq!(missing.status(), 404);
        }
        let js = client
            .get(format!("{base}/assets/check-1234abcd.js"))
            .send()
            .await
            .unwrap();
        assert!(
            js.headers()["cache-control"]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
        let wasm = client
            .get(format!("{base}/assets/check.wasm"))
            .send()
            .await
            .unwrap();
        assert_eq!(wasm.headers()["content-type"], "application/wasm");
        for path in [
            "/drive.sqlite3",
            "/oidc/authorize",
            "/oidc/token",
            "/assets/drive.sqlite3",
        ] {
            let res = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(res.status(), 404);
        }
        let req = || {
            client
                .post(format!("{base}/drive/login"))
                .json(&serde_json::json!({
                     "username": "alex", "credential":"a".repeat(64), "invite":code
                }))
        };
        assert_eq!(
            req()
                .header("origin", "https://other.invalid")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            req()
                .header("host", "other.invalid")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let res = req().header("origin", &base).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["cache-control"], "no-store");
        assert!(res.json::<serde_json::Value>().await.unwrap()["token"].is_string());
        assert_eq!(req().send().await.unwrap().status(), 403);
        stop.send(()).unwrap();
        t.await.unwrap().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn readiness_covers_the_default_store_but_not_a_named_pool() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let pool = root.join("pool");
        fs::create_dir(&pool).unwrap();
        let settings = root.join("storage.toml");
        fs::write(
            &settings,
            format!("[pools.nas]\ndriver='filesystem'\nmount='local'\nroot={pool:?}\n"),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cli = Cli::parse_from(["drive"]);
        cli.url = None; // Ignore operator environment in a local test.
        cli.data = root.join("data");
        fs::create_dir_all(&cli.data).unwrap();
        let mut cfg = config(&cli, listener.local_addr().unwrap()).unwrap();
        cfg.storage_file = Some(settings);
        let url = format!("{}/readyz", cfg.public_url);
        let blobs = cfg.blobs_dir();
        let (_, deps) = local_services(&cfg, Arc::new(SystemClock), Default::default())
            .await
            .unwrap();
        let server = Server::new(cfg, deps).await.unwrap();
        let state = server.state().clone();
        let app = health::router(&state);
        let (stop, end) = tokio::sync::oneshot::channel();
        let t = tokio::spawn(server.serve_router(app, listener, async {
            let _ = end.await;
        }));
        let status = async || reqwest::get(&url).await.unwrap().status().as_u16();
        assert_eq!(status().await, 200);
        fs::rename(&pool, root.join("offline")).unwrap();
        for _ in 0..2 {
            assert!(state.pools.check().await.is_err());
        }
        assert_eq!(state.pools.health(), (0, 1));
        assert_eq!(status().await, 200);
        fs::rename(&blobs, root.join("blobs")).unwrap();
        assert_eq!(status().await, 503);
        stop.send(()).unwrap();
        t.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_private_admin_hostname_opens_the_console_and_links_to_drive() {
        let tmp = tempfile::tempdir().unwrap();
        let web = tmp.path().join("web");
        fs::create_dir_all(web.join("assets")).unwrap();
        fs::write(
            web.join("index.html"),
            r#"<meta name="drive-origin" content="">"#,
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut cli = Cli::parse_from(["drive"]);
        cli.url = None; // Ignore operator environment in a local test.
        let admin = format!("http://localhost:{port}");
        cli.admin_url = Some(admin.clone());
        cli.data = tmp.path().join("data");
        fs::create_dir_all(&cli.data).unwrap();
        let cfg = config(&cli, listener.local_addr().unwrap()).unwrap();
        let base = cfg.public_url.clone();
        let (id, deps) = local_services(&cfg, Arc::new(SystemClock), Default::default())
            .await
            .unwrap();
        let server = Server::new(cfg, deps).await.unwrap();
        let sites = Sites::load(&cli, &base).unwrap();
        let ui = assets(Some(&web), &[], Site::Combined { drive: Some(&base) }).unwrap();
        let app = drive_router(&server, id, ui, sites);
        let (stop, end) = tokio::sync::oneshot::channel();
        let t = tokio::spawn(server.serve_router(app, listener, async {
            let _ = end.await;
        }));
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        // Address both names through one socket, like a reverse proxy.
        let get = |host: &str, path: &str| {
            client
                .get(format!("{base}{path}"))
                .header("host", host.split_once("://").unwrap().1)
        };
        let root = get(&admin, "/").send().await.unwrap();
        assert_eq!(root.status(), 307);
        assert_eq!(root.headers()["location"], "/admin/");
        assert_eq!(root.headers()["cache-control"], "no-store");
        let console = get(&admin, "/admin/").send().await.unwrap();
        assert_eq!(console.status(), 200);
        assert_eq!(
            console.text().await.unwrap(),
            format!(r#"<meta name="drive-origin" content="{base}">"#)
        );
        assert_eq!(get(&base, "/").send().await.unwrap().status(), 200);
        for (host, path) in [
            (admin.as_str(), "/link/abc"),
            (&admin, "/drive/oidc/callback"),
            (&admin, "/drive/config"),
            (&base, "/admin/"),
            ("http://other.invalid", "/"),
        ] {
            let res = get(host, path).send().await.unwrap();
            assert_eq!(res.status(), 403, "{host}{path}");
        }
        let foreign = get(&admin, "/").header("origin", "https://other.invalid");
        assert_eq!(foreign.send().await.unwrap().status(), 403);
        stop.send(()).unwrap();
        t.await.unwrap().unwrap();
    }
}
