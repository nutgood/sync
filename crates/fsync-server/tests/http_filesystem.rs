//! Ordinary files use the same signed device requests as opaque spaces.
#![cfg(target_os = "linux")]

mod common;

use common::{Acct, H, R, Sess};
use fsync_server::{Config, testing::TestOptions};
use reqwest::Method;
use serde_json::{Value, json};
use std::fs;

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
