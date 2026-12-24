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
    action(&h, &owner, mk.clone()).await.ok();
    action(&h, &editor, mk).await.expect(409, "head_conflict");
    let bytes = b"plain bytes on disk";
    let upload = action(
        &h,
        &editor,
        json!({"op":"begin","parent":0,"name":"story","size":bytes.len()}),
    )
    .await
    .ok()["upload"]
        .clone();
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
    let entry = action(&h, &editor, json!({"op":"finish","upload":upload}))
        .await
        .ok()["entry"]
        .clone();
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
