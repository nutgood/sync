//! Ordinary files use the same signed device requests as opaque spaces.
#![cfg(target_os = "linux")]

mod common;
mod storage_util;

use common::{Acct, H, R, Sess};
use fsync_server::{Config, testing::TestOptions};
use reqwest::Method;
use serde_json::{Value, json};
use std::fs;
use std::time::Duration;

const ROOT: &str = "/v1/filesystem";
const SPACE: &str = "/v1/filesystem/photos";

async fn action(h: &H, s: &Sess, body: Value) -> R {
    h.sjson(s, Method::POST, SPACE, &body).await
}

#[tokio::test]
async fn opt_in_native_files_require_session_and_enforce_membership_on_every_route() {
    let owner = Acct::person("owner@example.org");
    let reader = Acct::person("reader@example.org");
    let editor = Acct::person("editor@example.org");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("media")).unwrap();
    let config = dir.join("spaces.toml");
    fs::write(
        &config,
        format!(
            r#"
index_directory="{p}/index"
[[space]]
id="photos"
name="Shared photos"
history="full"
# Exactly one copy of the test file fits, even with overlapping retries.
max_history_bytes=1048649
root="{p}/media"
state="{p}/state"
owner="{owner}"
readers=["{reader}"]
editors=["{editor}"]
"#,
            p = dir.display(),
            owner = owner.hex(),
            reader = reader.hex(),
            editor = editor.hex()
        ),
    )
    .unwrap();
    let h = H::start_with(TestOptions {
        config: Some(Config {
            filesystem_spaces_file: Some(config),
            ..Config::default()
        }),
        ..Default::default()
    })
    .await;
    for a in [&owner, &reader, &editor] {
        h.register(a).await;
    }
    let other = h.create_person("unlisted@example.org").await;
    let (owner, reader, editor, other) = (
        h.session(&owner).await,
        h.session(&reader).await,
        h.session(&editor).await,
        h.session(&other).await,
    );
    h.get(ROOT).await.expect(401, "unauthorized");
    assert_eq!(h.sget(&other, ROOT).await.ok(), json!([]));
    action(&h, &other, json!({"op":"list"}))
        .await
        .expect(404, "not_found");
    for (s, access) in [(&owner, "owner"), (&reader, "reader"), (&editor, "editor")] {
        let r = h.sget(s, ROOT).await;
        assert_eq!(
            r.ok(),
            json!([{"id":"photos","name":"Shared photos","history":"full","access":access,"keep":5}])
        );
        assert!(r.header("cache-control").unwrap().contains("no-store"));
    }
    let mk = json!({"op":"mkdir","parent":0,"name":"Public"});
    action(&h, &reader, mk.clone())
        .await
        .expect(403, "not_writer");
    let with_key = |s, v: &Value| {
        h.signed_at(
            s,
            Method::POST,
            SPACE,
            serde_json::to_vec(v).unwrap(),
            Some("application/json"),
            h.ts(),
        )
        .header("idempotency-key", "request-1")
    };
    let original = h.send(with_key(&owner, &mk)).await.ok();
    assert_eq!(original, h.send(with_key(&owner, &mk)).await.ok());
    h.send(with_key(
        &owner,
        &json!({"op":"mkdir","parent":0,"name":"Unrelated"}),
    ))
    .await
    .expect(400, "invalid_request");
    h.send(with_key(&editor, &mk))
        .await
        .expect(409, "head_conflict");
    h.send(with_key(&reader, &mk))
        .await
        .expect(403, "not_writer");
    action(&h, &editor, mk).await.expect(409, "head_conflict");
    // Use the detached history-copy path, including the session
    // recheck between the copy and its conditional publication.
    let mut bytes = b"plain bytes on disk".to_vec();
    bytes.resize(1024 * 1024 + 73, b' ');
    let upload = action(
        &h,
        &editor,
        json!({"op":"begin","parent":0,"name":"story","size":bytes.len()}),
    )
    .await
    .ok()["upload"]
        .clone();
    for user in [&reader, &editor] {
        action(&h, user, json!({"op":"usage"}))
            .await
            .expect(403, "not_admin");
    }
    action(&h, &reader, json!({"op":"uploads"}))
        .await
        .expect(403, "not_writer");
    let u = action(&h, &owner, json!({"op":"usage"})).await.ok()["usage"].clone();
    assert_eq!(u["stagedBytes"], bytes.len());
    assert!(u.get("root").is_none());
    assert_eq!(
        action(&h, &owner, json!({"op":"uploads"})).await.ok()["uploads"],
        json!([])
    );
    let active = action(&h, &editor, json!({"op":"uploads"})).await.ok()["uploads"].clone();
    assert_eq!(active[0]["name"], "story");
    assert_eq!(active[0]["upload"], upload);
    let url = format!("{SPACE}/uploads/{}/0", upload.as_str().unwrap());
    let part = |s| {
        h.sreq(
            s,
            Method::PUT,
            &url,
            bytes.to_vec(),
            Some("application/octet-stream"),
        )
    };
    part(&reader).await.expect(403, "not_writer");
    part(&owner).await.expect(404, "not_found");
    part(&other).await.expect(404, "not_found");
    assert_eq!(part(&editor).await.ok()["offset"], bytes.len());
    let finish = json!({"op":"finish","upload":upload});
    let (first, second) = tokio::join!(
        action(&h, &editor, finish.clone()),
        action(&h, &editor, finish)
    );
    let entry = first.ok()["entry"].clone();
    assert_eq!(entry, second.ok()["entry"]);
    let u = action(&h, &owner, json!({"op":"usage"})).await.ok()["usage"].clone();
    assert_eq!(u["stagedBytes"], 0);
    assert_eq!(u["historyBytes"], bytes.len());
    assert_eq!(u["bytes"], bytes.len());
    assert_eq!(
        action(&h, &editor, json!({"op":"uploads"})).await.ok()["uploads"],
        json!([])
    );
    let target = json!({"node":entry["node"],"revision":entry["revision"]});
    assert_eq!(fs::read(dir.join("media/story")).unwrap(), bytes);
    let url = format!("{SPACE}/read");
    let range = json!({"target":target,"offset":6,"length":5});
    h.sjson(&other, Method::POST, &url, &range)
        .await
        .expect(404, "not_found");
    let r = h.sjson(&reader, Method::POST, &url, &range).await;
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(
        r.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    assert_eq!(r.body, b"bytes");
    action(&h, &reader, json!({"op":"delete","target":target}))
        .await
        .expect(403, "not_writer");
    action(&h, &editor, json!({"op":"delete","target":target}))
        .await
        .ok();
    let trash = action(&h, &owner, json!({"op":"list","trash":true}))
        .await
        .ok();
    assert_eq!(trash["entries"][0]["name"], "story");
    let empty = json!({"op":"emptyTrash","revision":trash["revision"]});
    action(&h, &editor, empty.clone())
        .await
        .expect(403, "not_admin");
    action(&h, &owner, empty).await.ok();
    let trash = action(&h, &owner, json!({"op":"list","trash":true}))
        .await
        .ok();
    assert_eq!(trash["entries"], json!([]));
    assert!(!dir.join("media/story").exists());
}

#[tokio::test]
async fn pipelined_parts_wait_for_durable_prefix_and_cannot_splice_two_resumes() {
    const N: usize = fsync_proto::filesystem::PART as usize;
    let owner = Acct::person("photo@example.org");
    let reader = Acct::person("view@example.org");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("media")).unwrap();
    let config = dir.join("spaces.toml");
    fs::write(
        &config,
        format!(
            r#"
index_directory="{p}/index"
[[space]]
id="photos"
name="Photos"
root="{p}/media"
state="{p}/state"
owner="{owner}"
readers=["{reader}"]
"#,
            p = dir.display(),
            owner = owner.hex(),
            reader = reader.hex()
        ),
    )
    .unwrap();
    let h = H::start_with(TestOptions {
        config: Some(Config {
            filesystem_spaces_file: Some(config),
            ..Config::default()
        }),
        ..Default::default()
    })
    .await;
    h.register(&owner).await;
    h.register(&reader).await;
    let owner = h.session(&owner).await;
    let reader = h.session(&reader).await;
    let other = h.create_person("absent@example.org").await;
    let other = h.session(&other).await;
    let handle = action(
        &h,
        &owner,
        json!({"op":"begin","parent":0,"name":"album","size":2*N+1}),
    )
    .await
    .ok()["upload"]
        .as_str()
        .unwrap()
        .to_owned();
    let url = |base: usize, attempt: u8, offset: usize| {
        format!("{SPACE}/uploads/{handle}/{base}/{attempt:032x}/{offset}")
    };
    let send = async |who: &Sess, path: String, body: Vec<u8>| {
        h.sreq(
            who,
            Method::PUT,
            &path,
            body,
            Some("application/octet-stream"),
        )
        .await
    };
    send(&reader, url(0, 1, N * 2), vec![4])
        .await
        .expect(403, "not_writer");
    send(&other, url(0, 1, N * 2), vec![4])
        .await
        .expect(404, "not_found");
    let late = send(&owner, url(0, 1, N * 2), vec![9]);
    let racing = send(&owner, url(0, 2, N * 2), vec![7]);
    let middle = send(&owner, url(0, 1, N), vec![5; N]);
    let head = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let before = action(&h, &owner, json!({"op":"uploadStatus","upload":handle}))
            .await
            .ok();
        assert_eq!(before["offset"], 0);
        assert!(!dir.join("media/album").exists());
        send(&owner, url(0, 1, 0), vec![4; N]).await
    };
    let (late, racing, middle, head) = tokio::join!(late, racing, middle, head);
    assert_eq!(head.ok()["offset"], N);
    assert_eq!(middle.ok()["offset"], 2 * N);
    racing.expect(409, "head_conflict");
    assert_eq!(late.ok()["offset"], 2 * N + 1);
    // Replaying a lost first reply verifies the original bytes.
    assert_eq!(
        send(&owner, url(0, 1, 0), vec![4; N]).await.ok()["offset"],
        2 * N + 1
    );
    send(&owner, url(0, 1, 0), vec![8; N])
        .await
        .expect(409, "head_conflict");
    action(&h, &owner, json!({"op":"finish","upload":handle}))
        .await
        .ok();
    let file = fs::read(dir.join("media/album")).unwrap();
    assert_eq!(file.len(), 2 * N + 1);
    assert!(file[..N].iter().all(|v| *v == 4));
    assert!(file[N..2 * N].iter().all(|v| *v == 5));
    assert_eq!(file[2 * N], 9);
}

#[tokio::test]
async fn concurrent_native_uploads_leave_metadata_available_and_return_idle_slots() {
    let a = Acct::person("one@example.org");
    let b = Acct::person("two@example.org");
    let viewer = Acct::person("viewing@example.org");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("media")).unwrap();
    let config = dir.join("spaces.toml");
    fs::write(
        &config,
        format!(
            r#"
index_directory="{p}/index"
[[space]]
id="photos"
name="Photos"
root="{p}/media"
state="{p}/state"
owner="{a}"
editors=["{b}"]
readers=["{viewer}"]
"#,
            p = dir.display(),
            a = a.hex(),
            b = b.hex(),
            viewer = viewer.hex()
        ),
    )
    .unwrap();
    let h = H::start_with(TestOptions {
        config: Some(Config {
            uploads: fsync_server::config::UploadConfig {
                idle_timeout_secs: 2,
                ..Default::default()
            },
            filesystem_spaces_file: Some(config),
            ..Config::default()
        }),
        ..Default::default()
    })
    .await;
    for account in [&a, &b, &viewer] {
        h.register(account).await;
    }
    let (a, b, viewer) = (
        h.session(&a).await,
        h.session(&b).await,
        h.session(&viewer).await,
    );
    let begin = async |user: &Sess, name: &str| {
        let r = action(
            &h,
            user,
            json!({"op":"begin","parent":0,"name":name,"size":3*NATIVE_PART+1}),
        )
        .await
        .ok();
        r["upload"].as_str().unwrap().to_owned()
    };
    let first = begin(&a, "first").await;
    let second = begin(&b, "second").await;
    let stall = async |user: &Sess, id: &str| {
        storage_util::SlowPut::with_content_type(
            &h,
            user,
            &format!("{SPACE}/uploads/{id}/0"),
            vec![5; 1024],
            1,
            "application/octet-stream",
        )
        .await
    };
    // Access decisions should not depend on receiving the remaining bytes.
    let read_only = stall(&viewer, &first).await;
    let result = tokio::time::timeout(Duration::from_secs(1), read_only.response())
        .await
        .unwrap();
    assert_eq!(result.0, 403);
    let mut requests = vec![];
    for _ in 0..4 {
        requests.push(stall(&a, &first).await);
        requests.push(stall(&b, &second).await);
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    action(&h, &viewer, json!({"op":"list","parent":0}))
        .await
        .ok();
    action(&h, &a, json!({"op":"uploadStatus","upload":first}))
        .await
        .ok();
    for request in requests {
        let (code, response) = tokio::time::timeout(Duration::from_secs(4), request.response())
            .await
            .unwrap();
        assert_eq!(code, 503);
        assert!(response.contains("stalled"));
    }
    // Six bodies may arrive before either stream's first part. Keep them
    // all beyond the old five second deadline, then fill both gaps.
    let write = async |user: &Sess, id: &str, index: usize| {
        let offset = index * NATIVE_PART;
        let url = format!("{SPACE}/uploads/{id}/0/{:032x}/{offset}", 12);
        let bytes = if index == 3 { 1 } else { NATIVE_PART };
        let reply = h
            .sreq(
                user,
                Method::PUT,
                &url,
                vec![index as u8; bytes],
                Some("application/octet-stream"),
            )
            .await
            .ok();
        assert_eq!(reply["offset"], offset + bytes);
    };
    let suffix = async |user: &Sess, id: &str| {
        tokio::join!(write(user, id, 3), write(user, id, 2), write(user, id, 1));
    };
    let heads = async {
        tokio::time::sleep(Duration::from_millis(5400)).await;
        action(&h, &viewer, json!({"op":"list","parent":0}))
            .await
            .ok();
        tokio::join!(write(&a, &first, 0), write(&b, &second, 0));
    };
    tokio::join!(suffix(&a, &first), suffix(&b, &second), heads);
}

const NATIVE_PART: usize = fsync_proto::filesystem::PART as usize;

#[tokio::test]
async fn an_absent_or_swapped_export_is_isolated_and_can_rejoin_without_restart() {
    let owner = Acct::person("librarian@example.org");
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let good = d.join("available");
    fs::create_dir(&good).unwrap();
    fs::write(good.join("index.txt"), "online").unwrap();
    let config = d.join("spaces.toml");
    fs::write(
        &config,
        format!(
            r#"
index_directory="{p}/index"
[[space]]
id="photos"
name="On this host"
root="{p}/available"
state="{p}/local-state"
owner="{owner}"
[[space]]
id="remote"
name="Remote media"
root="{p}/media"
state="{p}/remote-state"
owner="{owner}"
"#,
            p = d.display(),
            owner = owner.hex()
        ),
    )
    .unwrap();
    let h = H::start_with(TestOptions {
        config: Some(Config {
            filesystem_spaces_file: Some(config),
            ..Config::default()
        }),
        ..Default::default()
    })
    .await;
    h.register(&owner).await;
    let user = h.session(&owner).await;
    let remote = "/v1/filesystem/remote";
    let list = json!({"op":"list"});
    h.sjson(&user, Method::POST, remote, &list)
        .await
        .expect(503, "unavailable");
    assert!(!d.join("media").exists());
    assert!(!d.join("remote-state").exists());
    assert_eq!(
        action(&h, &user, list.clone()).await.ok()["entries"][0]["name"],
        "index.txt"
    );
    assert_eq!(h.sget(&user, "/v1/spaces").await.status, 200);
    fs::create_dir(d.join("media")).unwrap();
    fs::write(d.join("media/original"), "from NAS").unwrap();
    let first = h.sjson(&user, Method::POST, remote, &list).await.ok();
    assert_eq!(first["entries"][0]["name"], "original");
    fs::rename(d.join("media"), d.join("disconnected")).unwrap();
    fs::create_dir(d.join("media")).unwrap();
    fs::write(d.join("media/wrong"), "from wrong disk").unwrap();
    h.sjson(&user, Method::POST, remote, &list)
        .await
        .expect(503, "unavailable");
    assert_eq!(
        action(&h, &user, list.clone()).await.ok()["entries"][0]["name"],
        "index.txt"
    );
    fs::rename(d.join("media"), d.join("other")).unwrap();
    fs::rename(d.join("disconnected"), d.join("media")).unwrap();
    let restored = h.sjson(&user, Method::POST, remote, &list).await.ok();
    assert_eq!(restored["entries"][0]["node"], first["entries"][0]["node"]);
    assert_eq!(restored["revision"], first["revision"]);
    let bin = h
        .sjson(
            &user,
            Method::POST,
            remote,
            &json!({"op":"list","trash":true}),
        )
        .await
        .ok();
    assert_eq!(bin["entries"], json!([]));
}

const FILM: usize = 24 << 20;

async fn library(
    settings: &str,
    prepare: impl FnOnce(&std::path::Path),
) -> (tempfile::TempDir, H, Sess) {
    let owner = Acct::person("owner@example.org");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("media")).unwrap();
    prepare(&dir.join("media"));
    let config = dir.join("spaces.toml");
    fs::write(
        &config,
        format!(
            r#"
index_directory="{p}/index"
[[space]]
id="photos"
name="Photos"
history="full"
{settings}
root="{p}/media"
state="{p}/state"
owner="{owner}"
"#,
            p = dir.display(),
            owner = owner.hex(),
        ),
    )
    .unwrap();
    let h = H::start_with(TestOptions {
        config: Some(Config {
            filesystem_spaces_file: Some(config),
            ..Config::default()
        }),
        ..Default::default()
    })
    .await;
    h.register(&owner).await;
    let owner = h.session(&owner).await;
    (temp, h, owner)
}

async fn first_entry(h: &H, s: &Sess) -> Value {
    action(h, s, json!({"op":"list"})).await.ok()["entries"][0].clone()
}
async fn history_bytes(h: &H, s: &Sess) -> u64 {
    let usage = action(h, s, json!({"op":"usage"})).await.ok()["usage"].clone();
    usage["historyBytes"].as_u64().unwrap()
}
async fn captured(h: &H, s: &Sess, bytes: usize) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while history_bytes(h, s).await != bytes as u64 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
}
async fn keyed(h: &H, s: &Sess, key: &str, body: &Value) -> R {
    let request = h
        .signed_at(
            s,
            Method::POST,
            SPACE,
            serde_json::to_vec(body).unwrap(),
            Some("application/json"),
            h.ts(),
        )
        .header("idempotency-key", key);
    h.send(request).await
}

/// A large file with an earlier version, and a request to restore it.
async fn replaced_film(settings: &str) -> (tempfile::TempDir, H, Sess, Value) {
    let (temp, h, owner) = library(settings, |media| {
        // The scanner takes the first snapshot.
        fs::write(media.join("film"), vec![b'x'; FILM]).unwrap();
    })
    .await;
    captured(&h, &owner, FILM).await;
    let first = first_entry(&h, &owner).await;
    fs::write(temp.path().join("media/film"), "replaced").unwrap();
    let second = first_entry(&h, &owner).await;
    assert_ne!(first["version"], second["version"]);
    let request = json!({
        "op":"restore",
        "target":{"node":second["node"],"revision":second["revision"]},
        "version":first["version"],
    });
    (temp, h, owner, request)
}

#[tokio::test]
async fn a_repeated_restore_waits_for_the_first_copy_and_returns_its_receipt() {
    // Room for the first snapshot, one restored copy and little else.
    let (temp, h, owner, request) = replaced_film(&format!(
        "scan_seconds=5\nmax_history_bytes={}",
        2 * FILM + 4096
    ))
    .await;
    let send = |key: &'static str| keyed(&h, &owner, key, &request);
    // A client which times out sends the same request while the first runs.
    let (one, two, three) = tokio::join!(send("restore"), send("restore"), send("restore"));
    let one = one.ok();
    assert_eq!(one, two.ok());
    assert_eq!(one, three.ok());
    assert_eq!(one["entry"]["size"], FILM);
    assert_eq!(one, send("restore").await.ok());
    assert_eq!(
        history_bytes(&h, &owner).await,
        (2 * FILM + "replaced".len()) as u64
    );
    // Another request keeps its own outcome.
    send("another").await.expect(409, "head_conflict");
    assert_eq!(
        fs::metadata(temp.path().join("media/film")).unwrap().len(),
        FILM as u64
    );
}

/// Permits are for the work on a mount, not for waiting on a client's body.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unfinished_bodies_do_not_block_a_mount() {
    let owner = Acct::person("owner@example.org");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("media")).unwrap();
    let config = dir.join("spaces.toml");
    fs::write(
        &config,
        format!(
            r#"
index_directory="{p}/index"
[[space]]
id="photos"
name="Shared photos"
root="{p}/media"
state="{p}/state"
owner="{owner}"
readers=[]
editors=[]
"#,
            p = dir.display(),
            owner = owner.hex(),
        ),
    )
    .unwrap();
    let h = H::start_with(TestOptions {
        config: Some(Config {
            filesystem_spaces_file: Some(config),
            ..Config::default()
        }),
        ..Default::default()
    })
    .await;
    h.register(&owner).await;
    let owner = h.session(&owner).await;
    let mut held = Vec::new();
    for _ in 0..8 {
        use tokio::io::AsyncWriteExt;
        let mut anonymous = tokio::net::TcpStream::connect(h.host()).await.unwrap();
        let head = format!(
            "POST {SPACE} HTTP/1.1\r\nhost: {}\r\ncontent-type: application/json\r\n\
             content-length: 100\r\n\r\n{{",
            h.host()
        );
        anonymous.write_all(head.as_bytes()).await.unwrap();
        held.push(anonymous);
        let json = "content-type: application/json";
        held.push(
            h.raw_part(&owner, "POST", SPACE, &[b' '; 100], json, 1)
                .await,
        );
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    action(&h, &owner, json!({"op":"list"})).await.ok();
    drop(held);
}

#[tokio::test]
async fn restores_of_one_item_with_different_keys_copy_it_once() {
    // The next cleanup is a day away, so an abandoned copy stays on disk.
    let (temp, h, owner, request) = replaced_film("scan_seconds=86400").await;
    let send = |key: &'static str| keyed(&h, &owner, key, &request);
    let (one, two, three) = tokio::join!(send("first"), send("second"), send("third"));
    let mut results = [one, two, three];
    results.sort_by_key(|r| r.status);
    let [saved, others @ ..] = results;
    assert_eq!(saved.ok()["entry"]["size"], FILM);
    for other in others {
        other.expect(409, "head_conflict");
    }
    let sizes = |dir: &str| -> Vec<u64> {
        let mut sizes: Vec<_> = fs::read_dir(temp.path().join("state").join(dir))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .collect();
        sizes.sort();
        sizes
    };
    // The file which was replaced, kept for a while in case it changes.
    assert_eq!(sizes("work"), [8]);
    assert_eq!(sizes("objects"), [8, FILM as u64, FILM as u64]);
}

#[tokio::test]
async fn a_folder_with_changed_permissions_moves_to_trash_in_one_request() {
    use std::os::unix::fs::PermissionsExt;
    const FILES: usize = 20;
    let bytes = vec![b'x'; 2 << 20];
    let (temp, h, owner) = library("scan_seconds=86400", |media| {
        fs::create_dir_all(media.join("album/nested")).unwrap();
        for i in 0..FILES {
            fs::write(media.join(format!("album/nested/{i}")), &bytes).unwrap();
        }
    })
    .await;
    captured(&h, &owner, FILES * bytes.len()).await;
    let nested = temp.path().join("media/album/nested");
    for i in 0..FILES {
        fs::set_permissions(
            nested.join(i.to_string()),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let album = first_entry(&h, &owner).await;
    let target = |e: &Value| json!({"node":e["node"],"revision":e["revision"]});
    let request = json!({"op":"delete","target":target(&album)});
    let (one, two) = tokio::join!(
        keyed(&h, &owner, "delete", &request),
        keyed(&h, &owner, "delete", &request),
    );
    let gone = one.ok()["entry"].clone();
    assert_eq!(gone, two.ok()["entry"]);
    assert_eq!(gone["recoverable"], true);
    assert!(!temp.path().join("media/album").exists());
    // Every file matched its snapshot, so there is nothing new to save.
    assert_eq!(
        history_bytes(&h, &owner).await,
        (FILES * bytes.len()) as u64
    );
    action(&h, &owner, json!({"op":"restore","target":target(&gone)}))
        .await
        .ok();
    assert_eq!(fs::read(nested.join("7")).unwrap(), bytes);
}
