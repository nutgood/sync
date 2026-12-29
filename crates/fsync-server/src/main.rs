//! The `fsync-server` binary (server.md S-15.4).
//!
//! ```text
//! fsync-server serve [--config PATH]
//! fsync-server metering-key generate --key-id ID --out FILE
//! fsync-server grant sign --key FILE --namespace NS --metering none|account
//!                             [--quota 50GiB] --expires YYYY-MM-DD [--trusted]
//! ```

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use fsync_crypto::secret::KeySeed;
use fsync_crypto::sig::SigKeyPair;
use fsync_proto::api::{GrantSigned, Metering, parse_quota};
use fsync_proto::codec::Encode;
use fsync_proto::json::{Date, b64_encode};
use fsync_server::config::is_valid_namespace;
use fsync_server::{Config, Server, ServerDeps};

#[derive(Parser)]
#[command(name = "fsync-server", version, about = "Sync single-node server")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve the API (config from --config or FSYNC_CONFIG; defaults otherwise).
    Serve {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Metering keys (spec 14.5).
    MeteringKey {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// Manifest grants (spec 14.5, encoding.md E-14.6).
    Grant {
        #[command(subcommand)]
        cmd: GrantCmd,
    },
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Generates a composite keypair; writes the 32-byte seed to FILE (mode 0600) and
    /// prints the `[[metering.keys]]` config entry with the public key.
    Generate {
        #[arg(long)]
        key_id: String,
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum MeteringArg {
    None,
    Account,
}

#[derive(Subcommand)]
enum GrantCmd {
    /// Signs a grant and prints its JSON (the manifest's `grant` member).
    Sign {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        key_id: Option<String>,
        #[arg(long)]
        namespace: String,
        #[arg(long, value_enum)]
        metering: MeteringArg,
        #[arg(long)]
        quota: Option<String>,
        #[arg(long)]
        expires: String,
        #[arg(long)]
        trusted: bool,
    },
}

/// Key file: `<key_id>\n<hex seed>\n`.
fn write_key_file(path: &Path, key_id: &str, seed: &[u8; 32]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    writeln!(f, "{key_id}")?;
    writeln!(f, "{}", hex::encode(seed))?;
    f.sync_all()
}

fn read_key_file(path: &Path) -> Result<(String, SigKeyPair), String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut lines = s.lines();
    let key_id = lines.next().unwrap_or("").trim().to_string();
    let seed: [u8; 32] = lines
        .next()
        .and_then(|l| hex::decode(l.trim()).ok())
        .and_then(|b| b.try_into().ok())
        .ok_or("key file: second line must be the 64-hex-digit seed")?;
    Ok((key_id, SigKeyPair::from_seed(&KeySeed::from_bytes(seed))))
}

fn generate(key_id: &str, out: &Path) -> Result<(), String> {
    if key_id.is_empty() {
        return Err("--key-id must not be empty".into());
    }
    let seed = KeySeed::generate().map_err(|e| e.to_string())?;
    let kp = SigKeyPair::from_seed(&seed);
    write_key_file(out, key_id, seed.expose_secret())
        .map_err(|e| format!("{}: {e}", out.display()))?;
    println!("[[metering.keys]]");
    println!("key_id = {key_id:?}");
    println!("suite = 1");
    println!(
        "public_key = \"{}\"",
        b64_encode(kp.public_key().as_bytes())
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sign_grant(
    key: &Path,
    key_id: Option<String>,
    namespace: &str,
    metering: MeteringArg,
    quota: Option<String>,
    expires: &str,
    trusted: bool,
) -> Result<(), String> {
    if !is_valid_namespace(namespace) {
        return Err(format!("{namespace:?} is not a valid namespace"));
    }
    if Date::parse(expires).is_none() {
        return Err("--expires must be YYYY-MM-DD".into());
    }
    let quota_n = match &quota {
        Some(q) => Some(parse_quota(q).ok_or("--quota must look like 50GiB")?),
        None => None,
    };
    let metering = match metering {
        MeteringArg::None => Metering::None,
        MeteringArg::Account => Metering::Account,
    };
    if metering == Metering::None && quota_n.is_none() {
        return Err("metering none requires --quota (spec 14.5)".into());
    }
    let (file_key_id, kp) = read_key_file(key)?;
    let key_id = key_id.unwrap_or(file_key_id);
    let signed = GrantSigned {
        quota: quota_n,
        key_id: key_id.clone(),
        expires: expires.to_string(),
        trusted,
        metering,
        namespace: namespace.to_string(),
    };
    let sig = kp
        .sign(GrantSigned::SIG_CTX, &[&signed.to_cbor()])
        .map_err(|e| e.to_string())?;
    let mut grant = serde_json::json!({
        "key_id": key_id,
        "expires": expires,
        "sig": b64_encode(sig.as_bytes()),
    });
    if trusted {
        grant["trusted"] = serde_json::Value::Bool(true);
    }
    let out = serde_json::json!({
        "namespace": namespace,
        "metering": metering,
        "quota": quota,
        "grant": grant,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}

async fn serve(config: Option<PathBuf>) -> Result<(), String> {
    let mut stop = Box::pin(fsync_server::shutdown_signal());
    // In its own task, so that a mount that does not answer cannot delay the signal.
    let (server, listener) = tokio::select! {
        ready = tokio::spawn(prepare(config)) => ready.map_err(|e| e.to_string())??,
        () = &mut stop => return Ok(()),
    };
    server
        .serve(listener, stop)
        .await
        .map_err(|e| e.to_string())
}

/// Everything before the server asks for admission. Safe to abandon at any point, like
/// after a crash.
async fn prepare(config: Option<PathBuf>) -> Result<(Server, tokio::net::TcpListener), String> {
    let cfg = Config::load(config).map_err(|e| e.to_string())?;
    let filter = tracing_subscriber::EnvFilter::try_new(&cfg.log_filter)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    let deps = ServerDeps::from_config(&cfg)
        .await
        .map_err(|e| e.to_string())?;
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .map_err(|e| format!("binding {}: {e}", cfg.listen))?;
    tracing::info!(listen = %cfg.listen, public_url = %cfg.public_url, "fsync-server starting");
    let server = Server::new(cfg, deps).await.map_err(|e| e.to_string())?;
    Ok((server, listener))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Serve { config } => match tokio::runtime::Runtime::new() {
            Ok(rt) => {
                let result = rt.block_on(serve(config));
                rt.shutdown_timeout(fsync_server::EXIT_GRACE);
                result
            }
            Err(e) => Err(e.to_string()),
        },
        Cmd::MeteringKey {
            cmd: KeyCmd::Generate { key_id, out },
        } => generate(&key_id, &out),
        Cmd::Grant {
            cmd:
                GrantCmd::Sign {
                    key,
                    key_id,
                    namespace,
                    metering,
                    quota,
                    expires,
                    trusted,
                },
        } => sign_grant(&key, key_id, &namespace, metering, quota, &expires, trusted),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fsync-server: {e}");
            ExitCode::FAILURE
        }
    }
}
