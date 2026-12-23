//! Measure a real native transfer using only public APIs. Pass input files
//! as arguments. Multiple inputs form one atomic batch. Fresh temporary
//! replicas keep the receiving side cold. Comparison is outside the timers.
//!
//! `cargo run --release -p fsync-e2e --example transfers -- ./video.mp4`

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use fsync_client::{
    EnrollmentOutcome, HostError, IdTokenSource, KeyChoice, PutOptions, Space, Sync,
};
use fsync_client_native::{FileMode, file_source, native_host, save_file, save_files};
use fsync_e2e::{DeviceOpts, TestEnv, env::confirm_ceremony};
use serde_json::json;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// Only this loopback fixture supplies tokens. An application would install
// its own identity provider on the same host.
struct FixtureIssuer(String);
impl IdTokenSource for FixtureIssuer {
    async fn id_token(&self, _: bool) -> std::result::Result<String, HostError> {
        Ok(self.0.clone())
    }
}

async fn device(env: &TestEnv, root: &Path, name: &str) -> Result<Sync> {
    let token = env.server.issue_id_token("bench@example.org");
    let host = native_host(root.join(name))?.with_id_tokens(FixtureIssuer(token));
    Ok(Sync::open(env.config(name, &DeviceOpts::http_only()), host).await?)
}

async fn upload(sync: &Sync, space: &Space, inputs: &[PathBuf]) -> Result<()> {
    sync.with_transfers(async {
        if let [path] = inputs {
            space
                .put("/0", file_source(path).await?, PutOptions::default())
                .await?;
        } else {
            let mut files = Vec::new();
            for (index, path) in inputs.iter().enumerate() {
                files.push((
                    format!("/{index}"),
                    file_source(path).await?,
                    PutOptions::default(),
                ));
            }
            space.put_many(files).await?;
        }
        sync.flush().await?;
        Ok(())
    })
    .await
}

async fn download(node: &fsync_client::Node, output: &Path) -> Result<u64> {
    Ok(save_file(node.read(None), output, FileMode::CreateNew).await?)
}

fn digest(path: &Path) -> std::io::Result<blake3::Hash> {
    Ok(blake3::Hasher::new()
        .update_reader(std::fs::File::open(path)?)?
        .finalize())
}

#[tokio::main(worker_threads = 4)]
async fn main() -> Result<()> {
    let inputs: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if inputs.is_empty() {
        return Err("supply one or more input file paths".into());
    }
    let root = tempfile::tempdir()?;
    let env = TestEnv::default_env().await;
    let sender = device(&env, root.path(), "sender").await?;
    sender.sign_up().await?;
    confirm_ceremony(&sender).await;
    let space = sender.create_space("transfers").await?;
    sender.flush().await?;
    let receiver = device(&env, root.path(), "receiver").await?;
    let request = receiver.request_enrollment(KeyChoice::Primary).await?;
    sender
        .devices()
        .approve(&request.enrollment_id, KeyChoice::Primary)
        .await?;
    assert!(matches!(
        receiver.await_enrollment().await?,
        EnrollmentOutcome::Approved { .. }
    ));
    receiver.flush().await?;
    let peer = receiver.space("transfers").await?;
    let outputs: Vec<_> = (0..inputs.len())
        .map(|i| root.path().join(format!("out-{i}")))
        .collect();
    let started = Instant::now();
    upload(&sender, &space, &inputs).await?;
    let committed = started.elapsed();
    assert!(space.pending().await?.is_empty());
    receiver.flush().await?;
    let mut nodes = Vec::new();
    for i in 0..inputs.len() {
        nodes.push(
            peer.node(&format!("/{i}"))
                .await?
                .ok_or("missing on peer")?,
        );
    }
    let visible = started.elapsed();
    let started = Instant::now();
    let bytes = if let [node] = nodes.as_slice() {
        download(node, &outputs[0]).await?
    } else {
        save_files(
            nodes.into_iter().zip(outputs.iter().cloned()),
            FileMode::CreateNew,
        )
        .await?
    };
    let downloaded = started.elapsed();
    let mut expected = 0;
    for (input, output) in inputs.iter().zip(outputs) {
        expected += input.metadata()?.len();
        assert_eq!(digest(input)?, digest(&output)?);
    }
    assert_eq!(bytes, expected);
    println!(
        "{}",
        json!({
            "files": inputs.len(), "bytes": bytes, "verified": true,
            "committed_s": committed.as_secs_f64(),
            "visible_s": visible.as_secs_f64(),
            "download_s": downloaded.as_secs_f64(),
        })
    );
    Ok(())
}
