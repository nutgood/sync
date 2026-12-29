//! The `fsync-server` binary (server.md S-15.4): metering keys, grant signing, and
//! `serve` with a config file.

use std::process::Command;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_fsync-server");

/// A developer may also be running a local deployment. The server must use only the
/// configuration and storage of its test.
fn server(cfg: &std::path::Path) -> tokio::process::Child {
    let mut command = tokio::process::Command::new(BIN);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("FSYNC_") {
            command.env_remove(key);
        }
    }
    command
        .args(["serve", "--config"])
        .arg(cfg)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// S-15.4: `metering-key generate` writes a key file and prints the config entry;
/// `grant sign` prints a grant that the instance verifies (spec 14.5, E-14.6).
#[tokio::test]
async fn metering_key_and_grant_sign() {
    let d = tempfile::tempdir().unwrap();
    let key = d.path().join("op.key");
    let out = Command::new(BIN)
        .args(["metering-key", "generate", "--key-id", "op-2026", "--out"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed = String::from_utf8(out.stdout).unwrap();
    let cfg_text = format!("[metering]\n{printed}");
    let mut cfg = fsync_server::Config::from_toml_str(&cfg_text).unwrap();
    cfg.validate().unwrap();
    // Refuses to overwrite.
    let again = Command::new(BIN)
        .args(["metering-key", "generate", "--key-id", "x", "--out"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(!again.status.success());

    let out = Command::new(BIN)
        .args(["grant", "sign", "--key"])
        .arg(&key)
        .args([
            "--namespace",
            "org.example.music",
            "--metering",
            "none",
            "--quota",
            "50GiB",
            "--expires",
            "2999-12-31",
            "--trusted",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut m: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    m["name"] = serde_json::json!("Music");
    let keys = fsync_server::nsmanifest::MeteringKeys::from_config(&cfg.metering);
    let row = fsync_server::store::tables::NsRow {
        fetched_ms: Some(0),
        attempt_ms: 0,
        manifest_json: Some(m.to_string()),
        verified: true,
        grant_sig_ok: true,
    };
    let p = fsync_server::nsmanifest::policy_from_row(&keys, "org.example.music", Some(&row), 0);
    assert!(p.verified && p.trusted);
    assert_eq!(p.metering, fsync_proto::api::Metering::None);
    // `none` without a quota is refused (spec 14.5).
    let out = Command::new(BIN)
        .args(["grant", "sign", "--key"])
        .arg(&key)
        .args([
            "--namespace",
            "org.example.music",
            "--metering",
            "none",
            "--expires",
            "2999-12-31",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

/// The first process of a container does not get the default action of SIGTERM. So the
/// signal must be handled, and not end the process, even before the server is up.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_signal_ends_the_startup() {
    let d = tempfile::tempdir().unwrap();
    // Accepts connections and never answers.
    let database = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = d.path().join("server.toml");
    std::fs::write(
        &cfg,
        format!(
            "listen = \"127.0.0.1:0\"\ndata_dir = {:?}\n[database]\nurl = \"postgres://app@{}/sync?sslmode=disable\"\n",
            d.path().join("data").display().to_string(),
            database.local_addr().unwrap()
        ),
    )
    .unwrap();
    for signal in ["-TERM", "-INT"] {
        let mut child = server(&cfg);
        let (_socket, _) = tokio::time::timeout(Duration::from_secs(30), database.accept())
            .await
            .expect("the server did not start")
            .unwrap();
        let pid = child.id().unwrap().to_string();
        assert!(
            Command::new("kill")
                .args([signal, &pid])
                .status()
                .unwrap()
                .success()
        );
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the signal was ignored")
            .unwrap();
        assert!(status.success(), "{signal}: {status}");
    }
}

/// S-15.3 / S-15.4: `serve --config` starts, serves discovery with the configured
/// `public_url`, and creates the data directory, database and dev issuer key.
#[tokio::test]
async fn serve_with_config() {
    let d = tempfile::tempdir().unwrap();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let data = d.path().join("data");
    let cfg = d.path().join("server.toml");
    std::fs::write(
        &cfg,
        format!(
            "listen = \"127.0.0.1:{port}\"\npublic_url = \"http://127.0.0.1:{port}/\"\ndata_dir = {:?}\nshutdown_timeout_secs = 1\n[workers]\nenabled = true\n",
            data.display().to_string()
        ),
    )
    .unwrap();
    let mut child = server(&cfg);
    let url = format!("http://127.0.0.1:{port}/.well-known/fsync.json");
    let mut doc = None;
    for _ in 0..100 {
        if let Ok(r) = reqwest::get(&url).await {
            doc = Some(r.json::<serde_json::Value>().await.unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let doc = doc.expect("server did not come up");
    assert_eq!(
        doc["api"],
        format!("http://127.0.0.1:{port}"),
        "trailing slash removed"
    );
    assert!(data.join("meta.sqlite3").is_file());
    assert!(data.join("oidc-es256.der").is_file());
    #[cfg(unix)]
    {
        use tokio::io::AsyncWriteExt;
        // A service manager sends SIGTERM. A client that never completes its request
        // must not hold up the exit.
        let mut stuck = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stuck.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let pid = child.id().unwrap().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("shutdown is bounded")
            .unwrap();
        assert!(status.success(), "{status}");
    }
    #[cfg(not(unix))]
    child.kill().await.unwrap();
}
