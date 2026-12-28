//! Opt-in integration test for the actual Swift model and a separate, real
//! Drive server. All account, device, folder and server data is disposable.
use super::*;
use crate::{client, random};
use fsync_client::PutSource;
use std::{env, fs, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

#[test]
#[ignore = "run with macOS/test.sh on a Mac with Xcode"]
fn native_mac_roundtrip() {
    fsync_e2e::run_local(async {
        timeout(Duration::from_secs(230), run(FixtureClient::Mac))
            .await
            .expect("native test timeout");
    });
}

#[test]
#[ignore = "macOS/test-finder.sh temporarily registers an isolated File Provider domain"]
fn native_mac_finder() {
    fsync_e2e::run_local(async {
        timeout(Duration::from_secs(240), run(FixtureClient::Finder))
            .await
            .expect("Finder test timeout");
    });
}

#[test]
#[ignore = "run iOS/test.sh on an Apple silicon Mac with Xcode"]
fn native_ios_roundtrip() {
    fsync_e2e::run_local(async {
        // The app checks each UI transition and screenshot separately.
        // Bound hung host tools, allowing for up to 29 captures on a busy VM.
        timeout(Duration::from_secs(900), run(FixtureClient::Phone))
            .await
            .expect("iOS test timeout");
    });
}

enum FixtureClient {
    Mac,
    Finder,
    Phone,
}

#[path = "native_storage.rs"]
mod storage;

fn isolated(binary: &str) -> Command {
    let mut command = Command::new(env::var_os(binary).expect("test executable"));
    // Never inherit a developer or deployment identity provider, public
    // endpoint, admin secret, storage path, or external database.
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(|s| {
            s.starts_with("DRIVE_") || s.starts_with("FSYNC_") || s.starts_with("AWS_")
        }) {
            command.env_remove(key);
        }
    }
    command
}

async fn signup(
    base: &Path,
    api: &str,
    invite: &str,
) -> (fsync_client::Sync, &'static str, String, String) {
    let site = Site::discover(api, None).await.unwrap();
    assert_eq!(site.api, api);
    let user = "studio";
    let password = hex::encode(random::<20>().unwrap());
    let salt = serde_json::to_vec(&["drive-v1", "login", &site.salt, user, ""]).unwrap();
    let grant: Grant = request(
        api,
        "login",
        Some(json!({
            "username": user, "credential": *derive(&password, &salt), "invite":invite
        })),
    )
    .await
    .unwrap();
    let identity = client::Credentials::default();
    identity.set(grant.token, grant.lifetime);
    let owner = client::open(
        &base.join("Owner"),
        api,
        "First device",
        &random().unwrap(),
        identity,
        client::Network::default(),
    )
    .await
    .unwrap();
    owner.sign_up().await.unwrap();
    let key = owner.master_key_ceremony().unwrap();
    fsync_e2e::env::confirm_ceremony(&owner).await;
    (owner, user, password, key.text.clone())
}

async fn run(client: FixtureClient) {
    let finder = matches!(client, FixtureClient::Finder);
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let web = base.join("web");
    fs::create_dir_all(web.join("assets")).unwrap();
    fs::write(
        web.join("index.html"),
        r#"<meta name="sync-api" content="">"#,
    )
    .unwrap();
    let mut command = isolated("DRIVE_BIN");
    if matches!(client, FixtureClient::Phone) {
        // The phone starts with an encrypted home, then creates an independent
        // readable space and copies one selected file across that boundary.
        command.env("FSYNC_ALLOW_PLAINTEXT", "true");
    }
    let mut server = command
        .arg("--data")
        .arg(base.join("server"))
        .arg("--web")
        .arg(web)
        .args(["--listen", "127.0.0.1:0"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut out = BufReader::new(server.stdout.take().unwrap()).lines();
    let (api, invite) = loop {
        let line = out.next_line().await.unwrap().expect("test server exited");
        if let Some((address, code)) = line.split_once("/#setup=") {
            assert!(address.starts_with("http://127.0.0.1:"));
            break (address.to_owned(), code.to_owned());
        }
    };
    let (owner, user, password, key) = signup(&base, &api, &invite).await;
    let home = owner.space(client::HOME).await.unwrap();
    for name in ["/Design", "/Archive", "/Trip photos"] {
        home.mkdir(name).await.unwrap();
    }
    let movie = matches!(client, FixtureClient::Phone)
        .then(|| env::var_os("DRIVE_IOS_MEDIA"))
        .flatten();
    if let Some(path) = &movie {
        let bytes = fs::read(path).expect("iOS generated test movie");
        assert!((20_000_000..128_000_000).contains(&bytes.len()));
        home.put("/Motion.mp4", PutSource::Bytes(bytes), Default::default())
            .await
            .unwrap();
    }
    let mut data = vec![0u8; 32 * 1024 * 1024 + 47];
    getrandom::fill(&mut data).unwrap();
    let original = blake3::hash(&data);
    fs::write(base.join("original.bin"), &data).unwrap();
    home.put("/Reference.bin", PutSource::Bytes(data), Default::default())
        .await
        .unwrap();
    for name in [
        "/Field notes.md",
        "/Itinerary.txt",
        "/Design/Instructions.txt",
        "/Costs.csv",
    ] {
        home.put(
            name,
            PutSource::Bytes(b"Updated on the first device".to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
    }
    owner.flush().await.unwrap();

    if !finder {
        // Sharing an ordinary folder promotes it to a separate space.
        // This is the same transition as Create view-only link in Drive.
        for name in [
            "/Shared project",
            "/Shared project/Research",
            "/Shared project/Research/Empty",
        ] {
            home.mkdir(name).await.unwrap();
        }
        for (name, text) in [
            ("Field notes.txt", "Verified in the child space"),
            ("Budget.csv", "Phase,Amount\nStudio,1245"),
            ("Schedule.md", "# Delivery schedule"),
        ] {
            home.put(
                &format!("/Shared project/Research/{name}"),
                PutSource::Bytes(text.as_bytes().to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
        }
        use fsync_client::document::{Edit, Style};
        home.doc("/Shared project/Research/Launch plan")
            .await
            .unwrap()
            .edit(&[
                Edit::Splice {
                    at: 0,
                    delete: 0,
                    insert: "Book studio".into(),
                },
                Edit::Format {
                    start: 0,
                    end: 4,
                    style: Style::Bold,
                    enabled: true,
                },
                Edit::Field {
                    key: "owner".into(),
                    value: Some("Robin".into()),
                },
                Edit::InsertItem {
                    at: 0,
                    value: "Draft".into(),
                },
            ])
            .await
            .unwrap();
        owner.flush().await.unwrap();
        home.node("/Shared project")
            .await
            .unwrap()
            .unwrap()
            .share_link(fsync_client::LinkRights::Read)
            .await
            .unwrap();
        owner.flush().await.unwrap();
    }

    // Only pass a path to the test process. The fixture is in a temporary
    // directory private to this test and never enters argv or the logs.
    let fixture = base.join("fixture.json");
    fs::write(
        &fixture,
        serde_json::to_vec(&json!({
            "drive": api, "user": user, "password": password, "recovery": key, "movie": movie.is_some(),
        }))
        .unwrap(),
    )
    .unwrap();
    if matches!(client, FixtureClient::Phone) {
        let probe = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iOS/Scripts/exercise.sh");
        let result = Command::new(probe)
            .arg(&fixture)
            .kill_on_drop(true)
            .status()
            .await
            .unwrap();
        assert!(result.success(), "iOS test failed");
        owner.flush().await.unwrap();
        check_document(&home).await;
        for (path, expected) in [
            ("/Archive/Survey.txt", "Recorded on the phone"),
            ("/Design/Colors.txt", "Cobalt and sky"),
        ] {
            let file = home.node(path).await.unwrap().expect("missing iOS file");
            assert_eq!(file.read_all().await.unwrap(), expected.as_bytes());
        }
        assert!(home.node("/Survey.txt").await.unwrap().is_none());
        let published = owner
            .space_with_confidentiality("Studio", fsync_client::Confidentiality::Plaintext)
            .await
            .unwrap();
        owner.flush().await.unwrap();
        assert_eq!(
            published
                .node("/Survey.txt")
                .await
                .unwrap()
                .expect("missing cross-space copy")
                .read_all()
                .await
                .unwrap(),
            b"Recorded on the phone"
        );
        owner.shutdown();
        server.kill().await.unwrap();
        return;
    }
    if finder {
        let probe = env::var_os("DRIVE_FINDER_PROBE").expect("use macOS/test-finder.sh");
        let result = Command::new(probe)
            .arg(&fixture)
            .kill_on_drop(true)
            .status()
            .await
            .unwrap();
        assert!(result.success(), "File Provider test failed");
        owner.flush().await.unwrap();
        let note = home.node("/Field notes.md").await.unwrap().unwrap();
        assert_eq!(
            note.read_all().await.unwrap(),
            b"Edited by the system provider"
        );
        owner.shutdown();
        server.kill().await.unwrap();
        return;
    }
    let package = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../macOS")
        .canonicalize()
        .unwrap();
    let result = Command::new(package.join("test.sh"))
        .arg("--loopback")
        .env("DRIVE_MAC_FIXTURE", &fixture)
        .kill_on_drop(true)
        .status()
        .await
        .unwrap();
    assert!(result.success(), "the SwiftUI integration test failed");
    owner.flush().await.unwrap();
    check_document(&home).await;
    let from_mac = home
        .node("/From Finder.bin")
        .await
        .unwrap()
        .expect("Finder change not received")
        .read_all()
        .await
        .unwrap();
    assert_eq!(from_mac.len(), 32 * 1024 * 1024 + 47);
    assert_eq!(blake3::hash(&from_mac), original);
    assert_eq!(
        home.node("/Outline.txt")
            .await
            .unwrap()
            .unwrap()
            .read_all()
            .await
            .unwrap(),
        b"Saved by File Provider!!"
    );
    assert!(home.node("/Private.txt").await.unwrap().is_none());
    let conflict = home
        .directory()
        .await
        .unwrap()
        .children(fsync_tree::ROOT, None, 100)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.name.starts_with("New title (Mac conflict "))
        .unwrap();
    assert_eq!(
        home.node_by_id(conflict.id)
            .await
            .unwrap()
            .unwrap()
            .read_all()
            .await
            .unwrap(),
        b"Both changes must survive"
    );
    assert_eq!(
        home.node("/Archive/Upload.txt")
            .await
            .unwrap()
            .unwrap()
            .read_all()
            .await
            .unwrap(),
        b"From the Mac picker"
    );
    assert_eq!(
        home.node("/Field notes.md")
            .await
            .unwrap()
            .unwrap()
            .read_all()
            .await
            .unwrap(),
        b"Saved while paused"
    );
    owner.shutdown();
    server.kill().await.unwrap();
}

async fn check_document(home: &fsync_client::Space) {
    let collaborative = home
        .node("/Shared project/Research/Launch plan")
        .await
        .unwrap()
        .expect("shared document must retain its original path")
        .document()
        .await
        .unwrap()
        .read()
        .await
        .unwrap();
    assert_eq!(collaborative.text(), "Book studio on Friday");
    assert_eq!(collaborative.fields["owner"], "Robin");
    assert_eq!(collaborative.items, ["Draft"]);
    assert!(
        collaborative
            .runs
            .iter()
            .any(|run| run.text.contains("Book")
                && run.styles.contains(&fsync_client::document::Style::Bold))
    );
}
