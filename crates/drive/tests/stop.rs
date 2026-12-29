//! Stop signals while Drive still waits for its database.
#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::time::Duration;
use tokio::{net::TcpListener, process::Command, time::timeout};

/// Runs Drive against a database that accepts connections and never answers, and stops
/// it once it has connected.
async fn stopped(data: &Path, signal: &str, command: &[&str]) -> std::process::ExitStatus {
    let database = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut drive = Command::new(env!("CARGO_BIN_EXE_drive"));
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("FSYNC_") || name.starts_with("DRIVE_") {
            drive.env_remove(key);
        }
    }
    let url = format!(
        "postgres://app@{}/sync?sslmode=disable",
        database.local_addr().unwrap()
    );
    let mut child = drive
        .env("FSYNC_DATABASE_URL", url)
        .args(["--listen", "127.0.0.1:0", "--wait-for-database", "240"])
        .arg("--data")
        .arg(data)
        .args(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (_socket, _) = timeout(Duration::from_secs(30), database.accept())
        .await
        .expect("Drive did not start")
        .unwrap();
    let pid = child.id().unwrap().to_string();
    let sent = Command::new("kill").args([signal, &pid]).status().await;
    assert!(sent.unwrap().success());
    timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("the signal was ignored")
        .unwrap()
}

/// The first process of a container does not get the default action of SIGTERM. So the
/// server must handle the signal itself, which its exit status shows.
#[tokio::test]
async fn a_stop_signal_ends_the_wait_for_the_database() {
    let dir = tempfile::tempdir().unwrap();
    for signal in ["-TERM", "-INT"] {
        let status = stopped(&dir.path().join("server"), signal, &["--no-setup"]).await;
        assert!(status.success(), "{signal}: {status}");
    }
    let status = stopped(&dir.path().join("command"), "-TERM", &["migrate-postgres"]).await;
    assert!(
        status.signal().is_some(),
        "an interrupted command must not report success: {status}"
    );
}
