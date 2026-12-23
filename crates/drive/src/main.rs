//! Standalone web drive with a private local identity service and the regular Sync API.
#![forbid(unsafe_code)]

mod admin;
mod assets;
#[cfg(test)]
mod browser_proof;
mod health;
mod host;
mod identity;
mod oidc;
mod public;

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use assets::assets;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use clap::{Parser, Subcommand};
use fsync_server::clock::system_ms;
use fsync_server::{
    Clock, Config, DirMailer, Server, ServerDeps, StaticManifestFetcher, SystemClock, open_storage,
};
use identity::Identity;

type Failure = Box<dyn std::error::Error + Send + Sync>;

#[derive(Parser)]
#[command(version, about = "Self-hosted Drive")]
struct Cli {
    /// Directory for local accounts, encrypted objects and Sync metadata.
    #[arg(long, global = true, default_value = "./drive-data")]
    data: PathBuf,
    /// Browser origin, including the port. Use HTTPS behind a reverse proxy.
    #[arg(long, global = true, env = "DRIVE_PUBLIC_URL")]
    url: Option<String>,
    /// Bind address. Port 0 selects a free port for tests.
    #[arg(long, global = true, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// Override the embedded web app (unbundled builds use ./drive/dist).
    #[arg(long, global = true)]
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
    /// Retry initial PostgreSQL connections for this many seconds during a cold start.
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

const CSP: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; connect-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' blob: data:; media-src blob:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'";

async fn secure(State(origin): State<Arc<str>>, req: Request, next: Next) -> Response {
    // The UI, API and local login service have exactly one origin. Pin Host too,
    // including for GET requests without an Origin header (DNS rebinding).
    let expected = origin.split_once("://").map_or("", |(_, h)| h);
    let headers = req.headers();
    if headers.get(header::HOST).is_none_or(|h| h != expected)
        || headers
            .get(header::ORIGIN)
            .is_some_and(|h| h != origin.as_ref())
    {
        return (StatusCode::FORBIDDEN, "Use the configured Drive URL.").into_response();
    }
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    res
}

fn config(cli: &Cli, listen: SocketAddr) -> Result<Config, Failure> {
    let mut cfg = Config {
        listen,
        data_dir: cli.data.clone(),
        public_url: cli
            .url
            .clone()
            .unwrap_or_else(|| format!("http://{listen}")),
        ..Config::default()
    };
    cfg.oidc.dev_issuer = false;
    // Use Sync's 30-day device proof window for open browsers. Unlocking
    // local keys after a reload or sign-out always requires the password.
    cfg.rate_limit.trust_forwarded_for = cli.trust_proxy;
    cfg.plans.plan[0].quota.clone_from(&cli.quota);
    cfg.validate()?;
    if cfg
        .public_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .contains('/')
    {
        return Err("Use an origin without a path for --url".into());
    }
    // Browsers serialize an origin without a default port, lowercase domain
    // names and use canonical IP literals. Pin the same string for API, Host,
    // Origin, discovery and links, including when a proxy terminates TLS.
    cfg.public_url = url::Url::parse(&cfg.public_url)?
        .origin()
        .ascii_serialization();
    if !cfg.public_url_is_loopback() && !cfg.public_url.starts_with("https://") {
        return Err("Outside loopback, set --url to the HTTPS origin of your reverse proxy".into());
    }
    Ok(cfg)
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sig.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

// Drive issues short-lived, opaque sign-in grants after either local or
// OpenID Connect authentication. Keep protocol notices in the private data
// directory, out of logs.
async fn local_services(
    cfg: &Config,
    clock: Arc<dyn Clock>,
    login: oidc::Settings,
) -> Result<(Arc<Identity>, ServerDeps), Failure> {
    let (meta, blobs) = open_storage(cfg).await?;
    let mut identity = Identity::open(meta.clone(), &cfg.data_dir).await?;
    identity.login = login;
    let id = Arc::new(identity);
    let mailer = DirMailer::new(cfg.mail_dir(), "sync@drive.invalid".into(), clock.clone());
    Ok((
        id.clone(),
        ServerDeps {
            clock,
            meta,
            blobs: Arc::new(blobs),
            id_tokens: id,
            manifests: Arc::new(StaticManifestFetcher::new()),
            mailer: Arc::new(mailer),
        },
    ))
}

fn drive_router(server: &Server, id: Arc<Identity>, web: axum::Router) -> axum::Router {
    let origin = Arc::<str>::from(server.state().cfg.public_url.as_str());
    server
        .router()
        .merge(id.router(server.state()))
        .merge(web)
        .layer(middleware::from_fn_with_state(origin, secure))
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

async fn run(mut cli: Cli) -> Result<(), Failure> {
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
        return Ok(());
    }
    if let Some(Command::Healthcheck { connect }) = cli.command {
        return health::check(connect.unwrap_or_else(|| cli.listen.to_string())).await;
    }
    create_data(&cli.data)?;
    let mut database = fsync_server::store::DatabaseConfig::default();
    database.apply_env(|k| std::env::var(k).ok())?;
    if cli.wait_for_database > 0 {
        database
            .wait_for_primary(std::time::Duration::from_secs(cli.wait_for_database.into()))
            .await?;
    }
    if let Some(Command::MigratePostgres) = cli.command {
        let lock = fs::File::create(cli.data.join("drive.lock"))?;
        lock.try_lock().map_err(|_| "Stop Drive before migrating")?;
        fsync_server::store::migrate_postgres(&Config {
            data_dir: cli.data,
            database,
            ..Config::default()
        })
        .await?;
        println!(
            "Metadata migrated to PostgreSQL. Keep this data directory and database together."
        );
        return Ok(());
    }
    if cli.command.is_some() {
        let meta = fsync_server::open_metadata(&Config {
            data_dir: cli.data.clone(),
            database,
            ..Config::default()
        })
        .await?;
        let id = Identity::open(meta, &cli.data).await?;
        if cli.url.is_none() {
            cli.url = id.last_origin().await?;
        }
        let cfg = config(&cli, cli.listen)?;
        if let Some(code) = id.invite(false, system_ms()).await? {
            println!("{}/#setup={code}", cfg.public_url);
        }
        return Ok(());
    }
    let lock = fs::File::create(cli.data.join("drive.lock"))?;
    lock.try_lock()
        .map_err(|_| "Another Drive process holds this data directory")?;
    let mut web = assets(cli.web.as_deref())?;
    let key = cli
        .admin_token_file
        .as_deref()
        .filter(|_| !cli.disable_admin_key)
        .map(admin::read_key)
        .transpose()?;
    let listener = tokio::net::TcpListener::bind(cli.listen).await?;
    let mut cfg = config(&cli, listener.local_addr()?)?;
    cfg.database = database;
    let origin = cfg.public_url.clone();
    let login = oidc::Settings::from_env(&cfg)?;
    login.configure_sync(&mut cfg);
    let (id, deps) = local_services(&cfg, Arc::new(SystemClock), login).await?;
    let server = Server::new(cfg, deps).await?;
    web = web.merge(admin::router(server.state(), key, id.login.public())?);
    let app = drive_router(&server, id.clone(), web);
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
    println!("Drive is listening at {origin}/");
    if !cli.no_setup
        && let Some(code) = id.invite(true, system_ms()).await?
    {
        println!("Create your first account (private, single use, expires in 24 hours)");
        println!("{origin}/#setup={code}");
    }
    server.serve_router(app, listener, shutdown()).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .init();
    run(Cli::parse()).await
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
        let app = drive_router(&server, id, assets(Some(&web)).unwrap());
        let (stop, end) = tokio::sync::oneshot::channel();
        let t = tokio::spawn(server.serve_router(app, listener, async {
            let _ = end.await;
        }));
        let client = Client::new();
        for path in ["/", "/link/abc", "/join/123"] {
            let res = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(res.headers()["content-security-policy"], CSP);
            assert_eq!(res.headers()["cache-control"], "no-store");
            assert_eq!(res.text().await.unwrap(), "drive");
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
}
