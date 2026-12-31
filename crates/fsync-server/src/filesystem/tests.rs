use super::{
    config::Settings,
    error::Fault,
    paths::{self, Dirs},
};
use std::{fs, io::Read, os::unix::fs::symlink};

fn setup() -> (tempfile::TempDir, String) {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    fs::create_dir(d.join("data")).unwrap();
    fs::create_dir(d.join("photos")).unwrap();
    let cfg = format!(
        r#"
index_directory="{p}/index"
[[space]]
id="photos"
name="Photos"
root="{p}/photos"
state="{p}/state"
owner="{id}"
history="full"
"#,
        p = d.display(),
        id = "10".repeat(32)
    );
    (temp, cfg)
}
#[test]
fn require_real_nonoverlapping_mounts_and_explicit_accounts() {
    let (t, good) = setup();
    let d = t.path();
    let load = |s: &str| {
        fs::write(d.join("spaces.toml"), s).unwrap();
        let settings = Settings::load(&d.join("spaces.toml"), &d.join("data"))?;
        settings.space[0].verify_paths()
    };
    assert!(load(&good).is_ok());
    symlink(d.join("photos"), d.join("alias")).unwrap();
    for bad in [
        good.replace("/photos", "/alias"),
        good.replace("/photos", "/absent"),
        good.replace("/state", "/photos/sub"),
        good.replace("/index", "/photos"),
        good.replace("/photos", "/data"),
        good.replace("/state", "/data"),
        good.replace("/photos", "/data/../photos"),
        good.replace("id=\"photos\"", "id=\"..\""),
        format!("{good}readers=[\"{}\"]", "10".repeat(32)),
        format!("{good}require_nfs=true"),
        format!("{good}unknown=true"),
        format!("{good}max_staged_bytes=0"),
    ] {
        assert!(load(&bad).is_err(), "accepted {bad}");
    }
    assert!(!d.join("absent").exists());
}
#[test]
fn no_links_or_special_files_and_no_shared_history_inodes() {
    let (t, _) = setup();
    let d = t.path();
    let export = d.join("photos");
    let state = d.join("state");
    super::config::private(&state).unwrap();
    let dirs = Dirs::open(&export, &state).unwrap();
    assert!(Dirs::open(&export, &state).is_err());
    fs::write(d.join("unrelated"), "outside").unwrap();
    fs::hard_link(d.join("unrelated"), export.join("hard")).unwrap();
    symlink(d, export.join("other")).unwrap();
    let _local = std::os::unix::net::UnixListener::bind(export.join("socket")).unwrap();
    for name in ["hard", "other", "socket"] {
        assert!(paths::inspect(&dirs.root, name).unwrap().is_none());
        assert!(paths::dir(&dirs.root, name).is_err());
    }
    assert!(paths::dir(&dirs.root, "..").is_err());
    fs::write(export.join("normal"), "before").unwrap();
    let expected = paths::inspect(&dirs.root, "normal").unwrap().unwrap();
    let file = paths::regular(&dirs.root, "normal", &expected).unwrap();
    let key = dirs.snapshot(&file, &expected).unwrap();
    fs::write(export.join("normal"), "modified").unwrap();
    let mut contents = String::new();
    dirs.object(&key)
        .unwrap()
        .read_to_string(&mut contents)
        .unwrap();
    assert_eq!(contents, "before");
    assert!(matches!(
        dirs.snapshot(&file, &expected),
        Err(Fault::Conflict)
    ));
    fs::rename(&export, d.join("old")).unwrap();
    fs::create_dir(&export).unwrap();
    assert!(matches!(dirs.check(&export, &state), Err(Fault::Offline)));
}

use super::catalog::Catalog;
use crate::clock::ManualClock;
use fsync_proto::filesystem::Reply;
use std::sync::Arc;

#[test]
fn a_library_lock_follows_its_owner_even_with_an_inherited_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writer.lock");
    let owner = paths::lock(&path).unwrap();
    let inherited = owner.inherited_descriptor();
    assert!(paths::lock(&path).is_err());
    drop(owner);
    let next = paths::lock(&path).unwrap();
    drop(inherited);
    assert!(paths::lock(&path).is_err());
    drop(next);
    assert!(paths::lock(&path).is_ok());
}

fn open(d: &std::path::Path, cfg: &str, clock: Arc<ManualClock>) -> Result<Catalog, Fault> {
    fs::write(d.join("spaces.toml"), cfg)?;
    let mut settings = Settings::load(&d.join("spaces.toml"), &d.join("data")).unwrap();
    Catalog::open(
        &settings.index_directory,
        Arc::new(settings.space.pop().unwrap()),
        clock,
    )
}

#[test]
fn capture_external_rename_edits_deletions_and_restart_without_spurious_changes() {
    let (t, cfg) = setup();
    let d = t.path();
    let export = d.join("photos");
    fs::write(export.join("a"), "original").unwrap();
    fs::create_dir(export.join("folder")).unwrap();
    let clock = ManualClock::new(100);
    let db = open(d, &cfg, clock.clone()).unwrap();
    let sub = db.scan_children(0).unwrap()[0];
    let first = db.named(0, "a").unwrap().unwrap().entry;
    let last = db.cursor().unwrap();
    assert_ne!(first.version, 0);
    assert!(first.recoverable);
    assert_eq!(db.scan(0).unwrap(), 0);
    assert_eq!(db.cursor().unwrap(), last);
    fs::rename(export.join("a"), export.join("folder/b")).unwrap();
    db.scan(sub).unwrap();
    let moved = db.named(sub, "b").unwrap().unwrap().entry;
    assert_eq!((moved.node, moved.version), (first.node, first.version));
    assert!(matches!(db.live(first.target()), Err(Fault::Conflict)));
    db.scan(0).unwrap();
    let Reply::Changes {
        changes,
        reset: false,
        ..
    } = db.changes(last).unwrap()
    else {
        panic!()
    };
    assert_eq!((changes[0].from, changes[0].to), (Some(0), Some(sub)));
    fs::write(export.join("folder/b"), "external change").unwrap();
    assert!(matches!(db.live(moved.target()), Err(Fault::Conflict)));
    db.scan(sub).unwrap();
    let updated = db.item(moved.node).unwrap().entry;
    assert_ne!(updated.version, moved.version);
    let mut contents = String::new();
    db.retained(first.node, first.version)
        .unwrap()
        .0
        .read_to_string(&mut contents)
        .unwrap();
    assert_eq!(contents, "original");
    fs::remove_file(export.join("folder/b")).unwrap();
    db.scan(sub).unwrap();
    let deleted = db.item(first.node).unwrap().entry;
    assert_eq!(deleted.deleted, Some(100));
    assert!(deleted.recoverable);
    let final_revision = db.cursor().unwrap();
    drop(db);
    let db = open(d, &cfg, clock.clone()).unwrap();
    db.scan(0).unwrap();
    db.scan(sub).unwrap();
    assert_eq!(db.item(first.node).unwrap().entry, deleted);
    assert!(db.cursor().unwrap() >= final_revision);
    drop(db);
    assert!(
        open(
            d,
            &cfg.replace(&"10".repeat(32), &"20".repeat(32)),
            clock.clone()
        )
        .is_err()
    );
    fs::rename(&export, d.join("original")).unwrap();
    fs::create_dir(&export).unwrap();
    assert!(open(d, &cfg, clock).is_err());
}

#[test]
fn managed_import_stores_no_private_copies_and_pages_by_id() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(
        d,
        &cfg.replace("history=\"full\"", "history=\"managed\""),
        ManualClock::new(0),
    )
    .unwrap();
    for i in 0..276 {
        fs::write(d.join(format!("photos/image {i}")), b"picture").unwrap();
    }
    db.scan(0).unwrap();
    let Reply::Page {
        entries,
        next: Some(next),
        ..
    } = db.page(0, false, 0, (0, vec![])).unwrap()
    else {
        panic!()
    };
    assert_eq!(entries.len(), 256);
    let Reply::Page {
        entries,
        next: None,
        ..
    } = db.page(0, false, next, (0, vec![])).unwrap()
    else {
        panic!()
    };
    assert_eq!(entries.len(), 20);
    assert_eq!(fs::read_dir(d.join("state/objects")).unwrap().count(), 0);
    fs::remove_file(d.join("photos/image 0")).unwrap();
    db.scan(0).unwrap();
    let Reply::Page { entries, .. } = db.page(0, true, 0, (0, vec![])).unwrap() else {
        panic!()
    };
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].recoverable);
}

use fsync_proto::filesystem::{Entry, Read as RequestRead};
fn content(db: &Catalog, e: &Entry) -> String {
    String::from_utf8(
        db.open_range(RequestRead {
            target: e.target(),
            version: None,
            offset: 0,
            length: e.size as u32,
        })
        .unwrap()
        .read()
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn folder_moves_history_restore_and_owner_purge() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(10)).unwrap();
    let folder = db.mkdir(0, "book".into()).unwrap();
    let nested = db.mkdir(folder.node, "assets".into()).unwrap();
    assert!(
        db.relocate(nested.target(), nested.node, "bad".into())
            .is_err()
    );
    fs::write(d.join("photos/book/assets/image"), "stored").unwrap();
    db.scan(nested.node).unwrap();
    let inside = db.named(nested.node, "image").unwrap().unwrap().entry;
    db.scan(0).unwrap();
    let folder = db.item(folder.node).unwrap().entry;
    let renamed = db.relocate(folder.target(), 0, "novel".into()).unwrap();
    assert_eq!(content(&db, &inside), "stored");
    let deleted = db.delete(renamed.target()).unwrap();
    assert!(!d.join("photos/novel").exists());
    assert!(db.directory(nested.node).is_err());
    assert!(deleted.recoverable);
    let live = db
        .restore(deleted.target(), None, None, Some("recovered".into()))
        .unwrap();
    assert!(d.join("photos/recovered/assets/image").is_file());
    assert_eq!(content(&db, &inside), "stored");
    fs::remove_dir_all(d.join("photos/recovered")).unwrap();
    db.scan(0).unwrap();
    let external = db.item(live.node).unwrap().entry;
    assert!(external.recoverable);
    let restored = db.restore(external.target(), None, None, None).unwrap();
    assert_eq!(restored.node, folder.node);
    assert_eq!(
        fs::read_to_string(d.join("photos/recovered/assets/image")).unwrap(),
        "stored"
    );
    let removed = db.delete(restored.target()).unwrap();
    let cursor = db.cursor().unwrap();
    let another = db.mkdir(0, "new".into()).unwrap();
    assert!(matches!(
        db.purge(None, Some(db.cursor().unwrap() + 1)),
        Err(Fault::Conflict)
    ));
    let extra = db.mkdir(0, "late".into()).unwrap();
    db.delete(extra.target()).unwrap();
    // A deletion the owner has not seen blocks the confirmed snapshot.
    assert!(matches!(db.purge(None, Some(cursor)), Err(Fault::Conflict)));
    assert!(matches!(
        db.purge(Some(another.target()), None),
        Err(Fault::Conflict)
    ));
    db.purge(Some(removed.target()), None).unwrap();
    assert!(db.item(inside.node).is_err());
    assert!(db.item(another.node).is_ok());
}

#[test]
fn cannot_discard_unindexed_or_unsupported_contents() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(0)).unwrap();
    let folder = db.mkdir(0, "docs".into()).unwrap();
    symlink(d.join("index"), d.join("photos/docs/external")).unwrap();
    db.scan(0).unwrap();
    let current = db.item(folder.node).unwrap().entry;
    assert!(matches!(db.delete(current.target()), Err(Fault::Bad(_))));
    assert!(d.join("photos/docs/external").is_symlink());
}

#[test]
fn interrupted_moves_are_resolved_after_restart() {
    use super::journal::{Intent, Place};
    for step in [
        "prepared",
        "exchanged",
        "portable",
        "link",
        "displaced",
        "raced",
    ] {
        let (t, cfg) = setup();
        let d = t.path();
        let clock = ManualClock::new(10);
        let db = open(d, &cfg, clock.clone()).unwrap();
        let path = d.join("photos/a");
        fs::write(&path, "old").unwrap();
        db.scan(0).unwrap();
        let old = db.named(0, "a").unwrap().unwrap();
        let key = super::error::token().unwrap();
        let work = d.join("state/work").join(&key);
        fs::write(&work, "new").unwrap();
        let stamp = paths::inspect(&db.dirs.work, &key).unwrap().unwrap();
        let mut op = Intent::new(
            Place::Work(key.clone()),
            Place::Live(0, "a".into()),
            stamp,
            Some(old.entry.target()),
        );
        op.replacing(old.stamp.clone()).unwrap();
        let retired = d.join("state/work").join(&op.replace.as_ref().unwrap().1);
        op.prepare(&db).unwrap();
        match step {
            "exchanged" | "portable" => op.perform(&db, step == "portable").unwrap(),
            "link" => {
                fs::rename(&path, &retired).unwrap();
                fs::hard_link(&work, &path).unwrap();
            }
            "displaced" => fs::rename(&path, &retired).unwrap(),
            "raced" => {
                fs::rename(&path, &retired).unwrap();
                fs::write(&path, "outside").unwrap();
            }
            _ => {}
        }
        drop(db);
        let db = open(d, &cfg, clock).unwrap();
        db.recover().unwrap();
        db.recover().unwrap();
        let expected = match step {
            "prepared" | "displaced" => "old",
            "raced" => "outside",
            _ => "new",
        };
        assert_eq!(fs::read_to_string(&path).unwrap(), expected, "{step}");
        db.scan(0).unwrap();
        let current = db.named(0, "a").unwrap().unwrap();
        assert_eq!(content(&db, &current.entry), expected);
        if step == "raced" {
            let Reply::Page { entries, .. } = db.page(0, true, 0, (0, vec![])).unwrap() else {
                panic!()
            };
            assert_eq!(content(&db, &entries[0]), "old");
        }
    }
}

fn start(db: &Catalog, name: &str, size: u64, replace: Option<&Entry>) -> String {
    let Reply::Upload { upload, offset: 0 } = db
        .begin(
            &[1; 48],
            0,
            name.into(),
            size,
            replace.map(Entry::target),
            None,
        )
        .unwrap()
    else {
        panic!()
    };
    upload
}

#[test]
fn upload_attempt_survives_restart_and_rejects_a_late_suffix_after_takeover() {
    use super::uploads::Part;
    use fsync_proto::filesystem::{PART, UploadAttempt};
    let (t, cfg) = setup();
    let clock = ManualClock::new(10);
    let user = &[1; 48];
    let n = u64::from(PART);
    let db = open(t.path(), &cfg, clock.clone()).unwrap();
    let handle = start(&db, "series", 2 * n + 1, None);
    let initial = UploadAttempt {
        start: 0,
        id: "01".repeat(16),
    };
    let resumed = UploadAttempt {
        start: n,
        id: "02".repeat(16),
    };
    let bytes = vec![7; PART as usize];
    let part = |db: &Catalog, offset, data: &[u8], attempt: &UploadAttempt| {
        db.part_if_ready(user, handle.clone(), offset, data, Some(attempt), &[])
    };
    part(&db, 0, &bytes, &initial).unwrap();
    drop(db);
    let db = open(t.path(), &cfg, clock).unwrap();
    assert!(
        matches!(part(&db,0,&bytes,&initial),Ok(Part::Stored(Reply::Upload{offset,..},0)) if offset==n)
    );
    assert!(matches!(part(&db,2*n,&[9],&initial),Ok(Part::Waiting(pos)) if pos==n));
    part(&db, n, &bytes, &resumed).unwrap();
    assert!(matches!(
        part(&db, 2 * n, &[9], &initial),
        Err(Fault::Conflict)
    ));
    part(&db, 2 * n, &[8], &resumed).unwrap();
    db.finish(user, handle, None).unwrap();
    assert_eq!(
        fs::read(t.path().join("photos/series")).unwrap()[2 * n as usize],
        8
    );
}

#[test]
fn resized_parts_only_append_matching_bytes_from_the_active_attempt() {
    use super::uploads::Part;
    use fsync_proto::filesystem::UploadAttempt;
    let (t, cfg) = setup();
    let db = open(t.path(), &cfg, ManualClock::new(10)).unwrap();
    let user = &[1; 48];
    let handle = start(&db, "resized", 14, None);
    let a = UploadAttempt {
        start: 0,
        id: "01".repeat(16),
    };
    let b = UploadAttempt {
        start: 7,
        id: "02".repeat(16),
    };
    let part = |offset, data: &[u8], attempt: &UploadAttempt| {
        db.part_if_ready(user, handle.clone(), offset, data, Some(attempt), &[])
    };
    assert!(matches!(part(4, b"efg", &a), Ok(Part::Waiting(0))));
    part(0, b"abcd", &a).unwrap();
    assert!(matches!(part(2, b"cXefg", &a), Err(Fault::Conflict)));
    assert!(matches!(
        db.part(user, handle.clone(), 2, b"cdefg"),
        Err(Fault::Conflict)
    ));
    assert!(matches!(
        part(2, b"cdefg", &a),
        Ok(Part::Stored(Reply::Upload { offset: 7, .. }, 0))
    ));
    part(4, b"efg", &a).unwrap();
    part(7, b"hi", &b).unwrap();
    assert!(matches!(part(4, b"efghij", &a), Err(Fault::Conflict)));
    assert!(matches!(part(9, b"jk", &a), Err(Fault::Conflict)));
    part(7, b"hijkl", &b).unwrap();
    part(11, b"lmn", &b).unwrap();
    db.finish(user, handle, None).unwrap();
    assert_eq!(
        fs::read(t.path().join("photos/resized")).unwrap(),
        b"abcdefghijklmn"
    );
}

#[test]
fn resumable_parts_are_durable_conditional_and_device_bound() {
    let (t, cfg) = setup();
    let cfg = format!("{cfg}max_staged_bytes=6");
    let d = t.path();
    let clock = ManualClock::new(10);
    let db = open(d, &cfg, clock.clone()).unwrap();
    let key = start(&db, "notes", 6, None);
    let user = &[1; 48];
    assert!(matches!(
        db.begin(user, 0, "b".into(), 1, None, None),
        Err(Fault::Full)
    ));
    assert!(matches!(
        db.part(&[2; 48], key.clone(), 0, b"foo"),
        Err(Fault::Missing)
    ));
    assert!(matches!(
        db.part(user, key.clone(), 1, b"foo"),
        Err(Fault::Conflict)
    ));
    db.part(user, key.clone(), 0, b"foo").unwrap();
    db.part(user, key.clone(), 0, b"foo").unwrap();
    assert!(matches!(
        db.part(user, key.clone(), 0, b"bar"),
        Err(Fault::Conflict)
    ));
    assert!(matches!(
        db.finish(user, key.clone(), None),
        Err(Fault::Conflict)
    ));
    drop(db);
    let db = open(d, &cfg, clock.clone()).unwrap();
    assert!(matches!(
        db.status(user, key.clone()).unwrap(),
        Reply::Upload { offset: 3, .. }
    ));
    db.part(user, key.clone(), 3, b"bar").unwrap();
    let first = db.finish(user, key.clone(), None).unwrap();
    assert_eq!(first, db.finish(user, key, None).unwrap());
    let path = d.join("photos/notes");
    assert_eq!(fs::read(&path).unwrap(), b"foobar");
    let read = db
        .open_range(RequestRead {
            target: first.target(),
            version: None,
            offset: 1,
            length: 3,
        })
        .unwrap();
    let key = start(&db, "notes", 3, Some(&first));
    db.part(user, key.clone(), 0, b"new").unwrap();
    fs::write(&path, "external").unwrap();
    assert!(matches!(read.read(), Err(Fault::Conflict)));
    assert!(matches!(
        db.finish(user, key.clone(), None),
        Err(Fault::Conflict)
    ));
    let saved = db.finish(user, key, Some("saved".into())).unwrap();
    assert_ne!(saved.node, first.node);
    assert_eq!(fs::read(&path).unwrap(), b"external");
    assert_eq!(fs::read(d.join("photos/saved")).unwrap(), b"new");
    let key = start(&db, "cancel", 0, None);
    db.cancel(user, &key).unwrap();
    let idle = start(&db, "idle", 6, None);
    clock.advance(std::time::Duration::from_secs(24 * 60 * 60));
    assert!(matches!(db.status(user, idle), Err(Fault::Missing)));
    db.expire().unwrap();
    db.clean(256).unwrap();
    assert_eq!(fs::read_dir(d.join("state/work")).unwrap().count(), 0);
}

#[test]
fn versions_restore_and_reclaim_in_both_history_modes() {
    for history in ["managed", "full"] {
        let (t, cfg) = setup();
        let d = t.path();
        let db = open(
            d,
            &format!("{}keep=1", cfg.replace("full", history)),
            ManualClock::new(100),
        )
        .unwrap();
        let path = d.join("photos/notes");
        fs::write(&path, b"v1").unwrap();
        db.scan(0).unwrap();
        let v1 = db.named(0, "notes").unwrap().unwrap().entry;
        let user = &[1; 48];
        let key = start(&db, "notes", 2, Some(&v1));
        db.part(user, key.clone(), 0, b"v2").unwrap();
        let v2 = db.finish(user, key, None).unwrap();
        assert_eq!(v1.node, v2.node);
        assert_eq!(content(&db, &v2), "v2");
        let Reply::Versions { versions } = db.versions(v2.target()).unwrap() else {
            panic!()
        };
        assert_eq!(versions.len(), if history == "full" { 2 } else { 1 });
        let v3 = db
            .restore(v2.target(), Some(v1.version), None, None)
            .unwrap();
        assert_eq!(content(&db, &v3), "v1");
        assert_eq!(v3.node, v2.node);
        assert!(v3.version > v2.version);
        assert!(matches!(
            db.retained(v1.node, v1.version),
            Err(Fault::Missing)
        ));
        let deleted = db.delete(v3.target()).unwrap();
        let restored = db.restore(deleted.target(), None, None, None).unwrap();
        assert_eq!(content(&db, &restored), "v1");
        db.delete(restored.target()).unwrap();
        db.purge(None, Some(db.cursor().unwrap())).unwrap();
        db.clean(256).unwrap();
        for sub in ["objects", "work", "trash"] {
            assert_eq!(
                fs::read_dir(d.join("state").join(sub)).unwrap().count(),
                0,
                "{history} {sub}"
            );
        }
    }
}

#[test]
fn changes_to_permissions_do_not_evict_content_and_hard_links_do_not_trash_files() {
    use std::os::unix::fs::PermissionsExt;
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &format!("{cfg}keep=1"), ManualClock::new(100)).unwrap();
    let path = d.join("photos/image");
    fs::write(&path, "before").unwrap();
    db.scan(0).unwrap();
    let first = db.named(0, "image").unwrap().unwrap().entry;
    fs::write(&path, "second").unwrap();
    db.scan(0).unwrap();
    let second = db.item(first.node).unwrap().entry;
    for i in 0..4 {
        fs::set_permissions(
            &path,
            fs::Permissions::from_mode(if i % 2 == 0 { 0o600 } else { 0o640 }),
        )
        .unwrap();
        db.scan(0).unwrap();
        assert_eq!(db.item(first.node).unwrap().entry.version, second.version);
        assert!(db.retained(first.node, first.version).is_ok());
    }
    let link = d.join("other-name");
    fs::hard_link(&path, &link).unwrap();
    assert_eq!(db.scan(0).unwrap(), 1);
    assert!(db.item(first.node).unwrap().entry.deleted.is_none());
    let Reply::Page { entries, .. } = db.page(0, false, 0, (0, vec![])).unwrap() else {
        panic!()
    };
    assert!(entries.is_empty());
    fs::remove_file(link).unwrap();
    db.scan(0).unwrap();
    assert_eq!(db.item(first.node).unwrap().entry.version, second.version);
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, "latest").unwrap();
    fs::File::open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    db.scan(0).unwrap();
    assert_ne!(db.item(first.node).unwrap().entry.version, second.version);
    assert!(db.retained(first.node, second.version).is_ok());
}

#[test]
fn editor_rename_over_original_and_moves_out_of_missing_parents_preserve_ids() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(100)).unwrap();
    let root = d.join("photos");
    let folder = db.mkdir(0, "folder".into()).unwrap();
    fs::write(root.join("folder/photo"), b"photo").unwrap();
    let renamed = db
        .relocate(folder.target(), 0, "new folder".into())
        .unwrap();
    assert_eq!(renamed.node, folder.node);
    db.scan(renamed.node).unwrap();
    let file = db.named(folder.node, "photo").unwrap().unwrap().entry;
    fs::rename(root.join("new folder/photo"), root.join("photo")).unwrap();
    fs::remove_dir(root.join("new folder")).unwrap();
    db.scan(0).unwrap();
    let moved = db.named(0, "photo").unwrap().unwrap().entry;
    assert_eq!((moved.node, moved.version), (file.node, file.version));
    fs::write(root.join("temporary"), b"external save").unwrap();
    db.scan(0).unwrap();
    fs::rename(root.join("temporary"), root.join("photo")).unwrap();
    db.scan(0).unwrap();
    let edited = db.named(0, "photo").unwrap().unwrap().entry;
    assert_eq!(edited.node, file.node);
    assert_ne!(edited.version, file.version);
    assert_eq!(content(&db, &edited), "external save");
    assert!(db.retained(edited.node, file.version).is_ok());
}

#[test]
fn a_rename_after_an_atomic_save_keeps_the_original_history() {
    for (history, stale) in [
        ("managed", false),
        ("full", false),
        ("managed", true),
        ("full", true),
    ] {
        let (t, cfg) = setup();
        let d = t.path();
        let db = open(d, &cfg.replace("full", history), ManualClock::new(100)).unwrap();
        let root = d.join("photos");
        let sub = db.mkdir(0, "sub".into()).unwrap().node;
        let user = &[1; 48];
        let key = start(&db, "report.txt", 5, None);
        db.part(user, key.clone(), 0, b"first").unwrap();
        let first = db.finish(user, key, None).unwrap();
        let key = start(&db, "report.txt", 6, Some(&first));
        db.part(user, key.clone(), 0, b"second").unwrap();
        let second = db.finish(user, key, None).unwrap();
        for (temporary, target) in [
            (".report.tmp", "final.txt"),
            // The scanner reaches the new folder before the original's
            // row is known to be gone, and the other way around.
            ("sub/.report.tmp", "sub/moved.txt"),
        ] {
            let name = db.item(first.node).unwrap().entry.name;
            fs::write(root.join(temporary), format!("saved as {target}")).unwrap();
            db.scan(0).unwrap();
            db.scan(sub).unwrap();
            fs::rename(root.join(temporary), root.join(&name)).unwrap();
            db.scan(0).unwrap();
            let saved = db.named(0, &name).unwrap().unwrap();
            assert_eq!(saved.entry.node, first.node);
            if stale {
                // Rows written by an earlier server still share the inode.
                db.scan(sub).unwrap();
                db.db
                    .execute(
                        "UPDATE items SET identity=? WHERE identity LIKE 'retired:%'",
                        [&saved.stamp.identity],
                    )
                    .unwrap();
            }
            fs::rename(root.join(&name), root.join(target)).unwrap();
            db.scan(0).unwrap();
            db.scan(sub).unwrap();
            let moved = db.item(first.node).unwrap().entry;
            assert_eq!(moved.deleted, None, "{history} {stale} {target}");
            assert_eq!(root.join(target).file_name().unwrap(), &*moved.name);
            assert_eq!(moved.version, saved.entry.version);
            assert_eq!(content(&db, &moved), format!("saved as {target}"));
            assert!(db.retained(first.node, first.version).is_ok());
            assert_eq!(
                db.retained(first.node, second.version).is_ok(),
                history == "full"
            );
        }
    }
}

#[test]
fn a_backup_made_by_an_atomic_save_leaves_the_history_with_the_original() {
    for history in ["managed", "full"] {
        let (t, cfg) = setup();
        let d = t.path();
        let db = open(d, &cfg.replace("full", history), ManualClock::new(100)).unwrap();
        let root = d.join("photos");
        let sub = db.mkdir(0, "sub".into()).unwrap().node;
        // One sorts before the original and the other one after it.
        for (case, (backup, indexed)) in [
            (".bak", false),
            (".bak", true),
            (".dwg~", false),
            (".dwg~", true),
            ("sub", false),
            ("sub", true),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("drawing {case}.dwg");
            let (parent, saved) = match backup {
                "sub" => (sub, name.clone()),
                suffix => (0, format!("drawing {case}{suffix}")),
            };
            let old_path = if parent == sub {
                root.join("sub").join(&saved)
            } else {
                root.join(&saved)
            };
            let context = format!("{history} {backup} {indexed}");
            let user = &[1; 48];
            let key = start(&db, &name, 5, None);
            db.part(user, key.clone(), 0, b"first").unwrap();
            let first = db.finish(user, key, None).unwrap();
            let key = start(&db, &name, 6, Some(&first));
            db.part(user, key.clone(), 0, b"second").unwrap();
            let second = db.finish(user, key, None).unwrap();
            for contents in ["third save", "a fourth save"] {
                fs::write(root.join("drawing.tmp"), contents).unwrap();
                if indexed {
                    db.scan(0).unwrap();
                }
                fs::rename(root.join(&name), &old_path).unwrap();
                fs::rename(root.join("drawing.tmp"), root.join(&name)).unwrap();
                db.scan(sub).unwrap();
                db.scan(0).unwrap();
                let live = db.named(0, &name).unwrap().unwrap().entry;
                assert_eq!(live.node, first.node, "{context}");
                assert_eq!(content(&db, &live), contents);
            }
            assert!(db.retained(first.node, first.version).is_ok());
            assert_eq!(
                db.retained(first.node, second.version).is_ok(),
                history == "full",
                "{context}"
            );
            let old = db.named(parent, &saved).unwrap().unwrap().entry;
            assert_ne!(old.node, first.node);
            assert_eq!(content(&db, &old), "third save");
            // Purging the backup leaves the history alone, and it still
            // follows a later rename.
            let gone = db.delete(old.target()).unwrap();
            db.purge(Some(gone.target()), None).unwrap();
            let renamed = format!("final {case}.dwg");
            fs::rename(root.join(&name), root.join(&renamed)).unwrap();
            db.scan(0).unwrap();
            let moved = db.named(0, &renamed).unwrap().unwrap().entry;
            assert_eq!(moved.node, first.node, "{context}");
            assert!(db.retained(first.node, first.version).is_ok());
        }
    }
}

#[test]
fn a_file_or_folder_moved_behind_a_symlink_keeps_its_history() {
    for (case, (history, old_first)) in [
        ("managed", false),
        ("managed", true),
        ("full", false),
        ("full", true),
    ]
    .into_iter()
    .enumerate()
    {
        let (t, cfg) = setup();
        let d = t.path();
        let db = open(d, &cfg.replace("full", history), ManualClock::new(100)).unwrap();
        let root = d.join("photos");
        let sub = db.mkdir(0, "Archive".into()).unwrap().node;
        let user = &[1; 48];
        let save = |name: &str| {
            let key = start(&db, name, 5, None);
            db.part(user, key.clone(), 0, b"first").unwrap();
            let first = db.finish(user, key, None).unwrap();
            let key = start(&db, name, 6, Some(&first));
            db.part(user, key.clone(), 0, b"second").unwrap();
            (first, db.finish(user, key, None).unwrap())
        };
        let scan = || {
            for id in if old_first { [0, sub] } else { [sub, 0] } {
                db.scan(id).unwrap();
            }
        };
        // The second one stays in the same folder, on either side of the
        // symlink in the listing.
        let beside = if old_first { "z.txt" } else { "a.txt" };
        for (name, target) in [("report.txt", "Archive/report.txt"), ("notes.txt", beside)] {
            let context = format!("{history} {old_first} {target}");
            let (first, second) = save(name);
            fs::rename(root.join(name), root.join(target)).unwrap();
            symlink(target, root.join(name)).unwrap();
            scan();
            let moved = db.item(first.node).unwrap().entry;
            assert_eq!(root.join(target).file_name().unwrap(), &*moved.name);
            assert_eq!(moved.version, second.version, "{context}");
            assert_eq!(content(&db, &moved), "second");
            assert!(db.retained(first.node, first.version).is_ok());
            assert_eq!(
                db.retained(first.node, second.version).is_ok(),
                history == "full"
            );
            // The symlink is neither listed nor followed.
            assert!(db.named(0, name).unwrap().is_none(), "{context}");
            fs::remove_file(root.join(name)).unwrap();
            scan();
            let kept = db.item(first.node).unwrap().entry;
            assert_eq!((kept.deleted, kept.revision), (None, moved.revision));
        }

        let album = db.mkdir(0, "Album".into()).unwrap();
        fs::rename(root.join("Album"), root.join("Archive/Album")).unwrap();
        symlink("Archive/Album", root.join("Album")).unwrap();
        scan();
        let moved = db.item(album.node).unwrap().entry;
        assert_eq!((moved.parent, moved.deleted), (sub, None));

        // A second link can belong to a save which has yet to finish. The
        // history stays with the name, as it does for any other backup.
        let name = format!("draft {case}");
        let (first, _) = save(&name);
        fs::write(d.join("new"), "third save").unwrap();
        fs::rename(root.join(&name), root.join("Archive/draft.bak")).unwrap();
        fs::hard_link(d.join("new"), root.join(&name)).unwrap();
        scan();
        let backup = db.named(sub, "draft.bak").unwrap().unwrap().entry;
        assert_ne!(backup.node, first.node);
        fs::remove_file(d.join("new")).unwrap();
        scan();
        let live = db.named(0, &name).unwrap().unwrap().entry;
        assert_eq!(live.node, first.node);
        assert_eq!(content(&db, &live), "third save");
        assert!(db.retained(first.node, first.version).is_ok());
    }
}

fn mounted_library(
    base: &std::path::Path,
    history: &str,
) -> (tempfile::TempDir, tempfile::TempDir, String) {
    // Keep the SQLite index local. Only the exported directory and its
    // private sibling belong on the mount.
    let (local, cfg) = setup();
    let mounted = tempfile::tempdir_in(base).unwrap();
    let remote = mounted.path();
    fs::create_dir(remote.join("photos")).unwrap();
    let cfg = cfg
        .replace(
            &format!("{}/photos", local.path().display()),
            &format!("{}/photos", remote.display()),
        )
        .replace(
            &format!("{}/state", local.path().display()),
            &format!("{}/state", remote.display()),
        )
        .replace("history=\"full\"", &format!("history=\"{history}\""));
    (local, mounted, cfg)
}

#[test]
#[ignore = "set FSYNC_TEST_NATIVE_SMB to a disposable SMB directory, then run with --ignored"]
fn native_smb_round_trip() {
    let base = std::env::var_os("FSYNC_TEST_NATIVE_SMB").expect("missing test mount");
    let user = &[1; 48];
    for history in ["full", "managed"] {
        let (local, mounted, cfg) = mounted_library(base.as_ref(), history);
        let root = mounted.path().join("photos");
        let db = open(local.path(), &cfg, ManualClock::new(100)).unwrap();
        // The first save changes the staged file's mode before copying
        // its history. A cached ctime can make this look like a conflict.
        let key = start(&db, "draft.txt", 5, None);
        db.part(user, key.clone(), 0, b"start").unwrap();
        let first = db.finish(user, key.clone(), None).unwrap();
        assert_eq!(db.finish(user, key, None).unwrap(), first);
        assert_eq!(content(&db, &first), "start");

        // An outside save at the same name and size really is a conflict.
        // Retry the same upload as a copy without a scan in between.
        let key = start(&db, "draft.txt", 5, Some(&first));
        db.part(user, key.clone(), 0, b"drive").unwrap();
        fs::write(root.join("other.tmp"), b"other").unwrap();
        fs::rename(root.join("other.tmp"), root.join("draft.txt")).unwrap();
        assert!(matches!(
            db.finish(user, key.clone(), None),
            Err(Fault::Conflict)
        ));
        let copy = db.finish(user, key, Some("copy.txt".into())).unwrap();
        assert_ne!(first.node, copy.node);
        assert_eq!(fs::read(root.join("draft.txt")).unwrap(), b"other");
        assert_eq!(fs::read(root.join("copy.txt")).unwrap(), b"drive");
        // A move through Trash changes ctime without changing the bytes.
        let deleted = db.delete(copy.target()).unwrap();
        let restored = db.restore(deleted.target(), None, None, None).unwrap();
        assert_eq!((restored.node, restored.version), (copy.node, copy.version));
        assert_eq!(content(&db, &restored), "drive");
        if history == "full" {
            let (mut original, _) = db.retained(first.node, first.version).unwrap();
            let mut text = String::new();
            original.read_to_string(&mut text).unwrap();
            assert_eq!(text, "start");
        }
    }
}

#[test]
#[ignore = "set FSYNC_CASEFOLD_DIR to an empty directory that ignores case"]
fn a_new_spelling_keeps_the_item_on_storage_that_ignores_case() {
    let base = std::env::var_os("FSYNC_CASEFOLD_DIR").unwrap();
    for history in ["managed", "full"] {
        let (t, folded, cfg) = mounted_library(base.as_ref(), history);
        let d = folded.path();
        let db = open(t.path(), &cfg, ManualClock::new(100)).unwrap();
        let root = d.join("photos");
        fs::write(root.join("IMG.JPG"), "a photo").unwrap();
        assert!(
            root.join("img.jpg").exists(),
            "expected a casefolded directory"
        );
        fs::create_dir(root.join("Album")).unwrap();
        fs::write(root.join("Album/page"), "a page").unwrap();
        for id in db.scan_children(0).unwrap() {
            db.scan(id).unwrap();
        }
        let names = || {
            let Reply::Page { entries, .. } = db.page(0, false, 0, (0, vec![])).unwrap() else {
                panic!()
            };
            let mut names: Vec<_> = entries.into_iter().map(|e| e.name).collect();
            names.sort();
            names
        };
        let listed = || {
            let mut names: Vec<_> = fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let photo = db.named(0, "IMG.JPG").unwrap().unwrap().entry;
        let album = db.named(0, "Album").unwrap().unwrap().entry;
        // On Linux SMB a failed lookup through a second spelling of a
        // directory can change identities across the whole mount. A
        // rejected write must not disturb unrelated items or their history.
        let spare = db.mkdir(0, "spare".into()).unwrap();
        let trashed = db.delete(spare.target()).unwrap();
        assert!(matches!(db.mkdir(0, "album".into()), Err(Fault::Conflict)));
        assert!(matches!(
            db.begin(&[1; 48], 0, "album".into(), 4, None, None),
            Err(Fault::Conflict)
        ));
        assert!(matches!(
            db.relocate(photo.target(), 0, "album".into()),
            Err(Fault::Conflict)
        ));
        assert!(matches!(
            db.restore(trashed.target(), None, None, Some("album".into())),
            Err(Fault::Conflict)
        ));
        let page = db.named(album.node, "page").unwrap().unwrap().entry;
        let moved = db.relocate(photo.target(), 0, "test.jpg".into()).unwrap();
        let photo = db.relocate(moved.target(), 0, "IMG.JPG".into()).unwrap();
        assert_eq!(db.scan(0).unwrap(), 0);
        assert_eq!(db.scan(album.node).unwrap(), 0);
        assert_eq!(
            db.named(0, "Album").unwrap().unwrap().entry.node,
            album.node
        );
        assert_eq!(
            db.named(album.node, "page").unwrap().unwrap().entry.node,
            page.node
        );
        assert_eq!(
            db.named(0, "IMG.JPG").unwrap().unwrap().entry.node,
            photo.node
        );

        // Another application takes the same two steps.
        for (from, to) in [("IMG.JPG", "img.jpg"), ("Album", "ALBUM")] {
            fs::rename(root.join(from), root.join("between")).unwrap();
            fs::rename(root.join("between"), root.join(to)).unwrap();
        }
        assert_eq!(db.scan(0).unwrap(), 0);
        assert_eq!(names(), ["ALBUM", "img.jpg"]);
        let moved = db.named(0, "img.jpg").unwrap().unwrap().entry;
        assert_eq!((moved.node, moved.version), (photo.node, photo.version));
        let folder = db.named(0, "ALBUM").unwrap().unwrap().entry;
        assert_eq!(folder.node, album.node);

        // The same change from Drive.
        let photo = db.relocate(moved.target(), 0, "Img.jpg".into()).unwrap();
        assert_eq!((photo.node, &*photo.name), (moved.node, "Img.jpg"));
        assert_eq!(photo.version, moved.version);
        let folder = db.relocate(folder.target(), 0, "album".into()).unwrap();
        assert_eq!(folder.node, album.node);
        assert_eq!(listed(), ["Img.jpg", "album"]);
        assert_eq!(content(&db, &photo), "a photo");
        assert!(matches!(
            db.mkdir(0, "IMG.jpg".into()),
            Err(Fault::Conflict)
        ));
        assert_eq!(db.scan(0).unwrap(), 0);
        assert_eq!(names(), ["Img.jpg", "album"]);

        // Another application changes the spelling and saves over the file
        // before the next scan, which may already know the temporary file.
        let mut photo = photo;
        for (spelling, backup, indexed) in [
            ("IMG.jpg", None, false),
            ("img.JPG", None, true),
            ("Img.JPG", Some("a backup"), false),
            ("imG.jpg", Some("z backup"), true),
        ] {
            let contents = format!("saved as {spelling}");
            fs::write(root.join("temporary"), &contents).unwrap();
            if indexed {
                assert_eq!(db.scan(0).unwrap(), 0);
            }
            fs::rename(root.join(&photo.name), root.join("between")).unwrap();
            fs::rename(root.join("between"), root.join(spelling)).unwrap();
            if let Some(backup) = backup {
                fs::rename(root.join(spelling), root.join(backup)).unwrap();
            }
            fs::rename(root.join("temporary"), root.join(spelling)).unwrap();
            assert!(listed().iter().any(|n| n == spelling));
            assert_eq!(db.scan(0).unwrap(), 0);
            let saved = db.named(0, spelling).unwrap().unwrap().entry;
            assert_eq!(saved.node, photo.node, "{history} {spelling}");
            assert!(saved.version > photo.version);
            assert_eq!(content(&db, &saved), contents);
            assert_eq!(
                db.retained(photo.node, photo.version).is_ok(),
                history == "full"
            );
            let mut expected = vec![spelling, "album"];
            if let Some(backup) = backup {
                expected.push(backup);
            }
            expected.sort();
            assert_eq!(names(), expected);
            if let Some(backup) = backup {
                fs::remove_file(root.join(backup)).unwrap();
                assert_eq!(db.scan(0).unwrap(), 0);
            }
            photo = saved;
        }
        // A different folder with the same letters is a new item.
        fs::remove_dir_all(root.join("album")).unwrap();
        fs::create_dir(root.join("ALBUM")).unwrap();
        assert_eq!(db.scan(0).unwrap(), 0);
        assert_eq!(names(), ["ALBUM", "imG.jpg"]);
        assert!(db.item(folder.node).unwrap().entry.deleted.is_some());
        let folder = db.named(0, "ALBUM").unwrap().unwrap().entry;
        assert_ne!(folder.node, album.node);
        // A symlink under the new spelling hides the file.
        fs::rename(root.join("imG.jpg"), d.join("aside")).unwrap();
        match symlink(d.join("aside"), root.join("IMG.JPG")) {
            Ok(()) => {
                db.scan(0).unwrap();
                assert_eq!(names(), ["ALBUM"]);
                assert!(db.item(photo.node).unwrap().entry.deleted.is_none());
                fs::remove_file(root.join("IMG.JPG")).unwrap();
            }
            // A share can support renames but have no symlink support.
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {}
            Err(e) => panic!("creating test symlink: {e}"),
        }
        fs::rename(d.join("aside"), root.join("IMG.JPG")).unwrap();
        assert_eq!(db.scan(0).unwrap(), 0);
        let photo = db.named(0, "IMG.JPG").unwrap().unwrap().entry;
        assert_eq!(content(&db, &photo), "saved as imG.jpg");

        // An index from an earlier server holds both spellings. The one
        // which last held the file is the one to keep.
        db.db
            .execute(
                "INSERT INTO items(parent,name,folder,identity,stamp,mode,size,modified,revision,version)
                SELECT parent,'img.jpg',folder,identity,stamp,mode,size,modified,revision,version
                FROM items WHERE id=?",
                [photo.node],
            )
            .unwrap();
        let current = db.db.last_insert_rowid() as u64;
        db.db
            .execute("UPDATE items SET identity='1:2:3' WHERE id=?", [photo.node])
            .unwrap();
        fs::rename(root.join("IMG.JPG"), root.join("between")).unwrap();
        fs::rename(root.join("between"), root.join("Img.jpg")).unwrap();
        assert_eq!(db.scan(0).unwrap(), 0);
        assert_eq!(names(), ["ALBUM", "Img.jpg"]);
        let kept = db.named(0, "Img.jpg").unwrap().unwrap().entry;
        assert_eq!(kept.node, current);
        let old = db.item(photo.node).unwrap().entry;
        assert!(old.deleted.is_some());
        assert_eq!(old.recoverable, history == "full");
        // Nothing is left to stop the folder from moving to Trash.
        assert_eq!(db.scan(folder.node).unwrap(), 0);
        db.delete(folder.target()).unwrap();
        assert_eq!(listed(), ["Img.jpg"]);
    }
}

#[test]
fn only_full_reads_of_small_uncaptured_live_files_request_history() {
    for full in [true, false] {
        let (t, cfg) = setup();
        let d = t.path();
        let cfg = if full {
            cfg
        } else {
            cfg.replace(r#"history="full""#, r#"history="managed""#)
        };
        let db = open(d, &cfg, ManualClock::new(100)).unwrap();
        let limit = super::capture::INTERACTIVE_LIMIT;
        for size in [limit, limit + 1] {
            let name = size.to_string();
            let path = d.join("photos").join(&name);
            fs::File::create(path).unwrap().set_len(size).unwrap();
            db.reconcile(0).unwrap();
            let item = db.named(0, &name).unwrap().unwrap().entry;
            assert!(!item.recoverable);
            let target = item.target();
            let request = |offset, length, version| {
                db.open_range(RequestRead {
                    target,
                    version,
                    offset,
                    length,
                })
                .unwrap()
            };
            let len = size as u32;
            assert_eq!(request(0, len - 1, None).capture, None);
            assert_eq!(request(1, len - 1, None).capture, None);
            let whole = request(0, len, None);
            assert_eq!(whole.capture, (full && size <= limit).then_some(target));
            assert_eq!(whole.read().unwrap().len(), size as usize);
            if let Some(job) = db.prepare_capture(item.node).unwrap() {
                let copied = job.copy();
                job.finish(&db, copied).unwrap();
                assert_eq!(request(0, len, None).capture, None);
                assert_eq!(request(0, len, Some(item.version)).capture, None);
            }
        }
    }
}

#[tokio::test]
async fn read_capture_respects_replacements_and_full_history_storage() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(
        d,
        &format!("{cfg}max_history_bytes=6\n"),
        ManualClock::new(100),
    )
    .unwrap();
    let path = d.join("photos/guide");
    fs::write(&path, "first").unwrap();
    db.reconcile(0).unwrap();
    let read = |db: &Catalog| {
        let e = db.named(0, "guide").unwrap().unwrap().entry;
        let range = db
            .open_range(RequestRead {
                target: e.target(),
                version: None,
                offset: 0,
                length: e.size as u32,
            })
            .unwrap();
        (range.capture.unwrap(), range.read().unwrap())
    };
    let (prior, first) = read(&db);
    assert_eq!(first, b"first");
    fs::write(&path, "second").unwrap();
    db.reconcile(0).unwrap();
    let (current, second) = read(&db);
    assert_eq!(second, b"second");
    let slot = Arc::new(tokio::sync::Mutex::new(super::Slot {
        index: d.join("index"),
        info: db.info.clone(),
        clock: db.clock.clone(),
        current: Some(db),
    }));
    let save = |target: fsync_proto::filesystem::Target| {
        super::capture_version(slot.clone(), target.node, Some(target.revision))
    };
    assert!(matches!(save(prior).await, Err(Fault::Conflict)));
    save(current).await.unwrap();
    let next = {
        let mut lock = slot.lock().await;
        let db = lock.get().unwrap();
        let e = db.item(current.node).unwrap().entry;
        assert!(e.recoverable);
        fs::write(&path, "third").unwrap();
        db.reconcile(0).unwrap();
        let mut saved = String::new();
        db.retained(e.node, e.version)
            .unwrap()
            .0
            .read_to_string(&mut saved)
            .unwrap();
        assert_eq!(saved, "second");
        read(db).0
    };
    assert!(matches!(save(next).await, Err(Fault::Full)));
    assert_eq!(read(slot.lock().await.get().unwrap()).1, b"third");
}

#[test]
fn copy_races_and_interrupted_allocations_leave_no_untracked_versions() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(100)).unwrap();
    let root = d.join("photos");
    fs::write(root.join("quiet"), "unchanged").unwrap();
    fs::write(root.join("busy"), "moving").unwrap();
    fs::create_dir(root.join("next")).unwrap();
    db.reconcile(0).unwrap();
    let busy = db.named(0, "busy").unwrap().unwrap().entry;
    let file = db.prepare_capture(busy.node).unwrap().unwrap();
    // Other operations may proceed between prepare and finish. The claim
    // remains protected from cleanup for the duration of this copy.
    let children = db.scan_children(0).unwrap();
    assert_eq!(children.len(), 1);
    assert!(db.named(0, "quiet").unwrap().unwrap().entry.recoverable);
    db.clean(128).unwrap();
    fs::write(root.join("busy"), "longer content").unwrap();
    let copied = file.copy();
    assert!(matches!(file.finish(&db, copied), Err(Fault::Conflict)));
    db.reconcile(0).unwrap();
    let file = db.prepare_capture(busy.node).unwrap().unwrap();
    file.copy().unwrap();
    db.clean(128).unwrap();
    assert_eq!(fs::read_dir(d.join("state/objects")).unwrap().count(), 2);
    let work = db.allocate("work").unwrap();
    fs::write(d.join("state/work").join(&work), "not committed").unwrap();
    drop(file);
    drop(db);
    let db = open(d, &cfg, ManualClock::new(150)).unwrap();
    db.clean(128).unwrap();
    assert_eq!(fs::read_dir(d.join("state/objects")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(d.join("state/work")).unwrap().count(), 0);
    db.scan(0).unwrap();
    assert!(db.item(busy.node).unwrap().entry.recoverable);
}

#[test]
fn one_unexpected_private_entry_does_not_block_the_cleanup_queue() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(100)).unwrap();
    let keep = db.allocate("work").unwrap();
    let directory = d.join("state/work");
    symlink(d.join("data"), directory.join(&keep)).unwrap();
    for _ in 0..6 {
        let key = db.allocate("work").unwrap();
        fs::write(directory.join(key), "old").unwrap();
    }
    while db.clean(2).unwrap() > 0 {}
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    assert!(directory.join(keep).is_symlink());
}

#[test]
fn staged_publications_inherit_the_shared_group_and_preserve_file_metadata() {
    use rustix::fs::{XattrFlags, fgetxattr, fsetxattr};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (t, cfg) = setup();
    let d = t.path();
    let root = d.join("photos");
    let gid = fs::metadata(&root).unwrap().gid();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o2770)).unwrap();
    let config = format!("{cfg}gid={gid}\nfile_mode=0o640\ndir_mode=0o770");
    let db = open(d, &config, ManualClock::new(100)).unwrap();
    db.mkdir(0, "album".into()).unwrap();
    let album = fs::metadata(root.join("album")).unwrap();
    assert_eq!((album.mode() & 0o7777, album.gid()), (0o2770, gid));
    let user = &[1; 48];
    let timestamp = 1_709_345_781_099;
    let Reply::Upload { upload, .. } = db
        .begin(user, 0, "view".into(), 3, None, Some(timestamp))
        .unwrap()
    else {
        panic!()
    };
    db.part(user, upload.clone(), 0, b"raw").unwrap();
    let added = db.finish(user, upload, None).unwrap();
    assert_eq!(added.modified, timestamp);
    let path = root.join("view");
    let f = fs::File::open(&path).unwrap();
    assert_eq!(f.metadata().unwrap().mode() & 0o777, 0o640);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
    fsetxattr(&f, "user.test_tag", b"shared", XattrFlags::empty()).unwrap();
    db.scan(0).unwrap();
    let current = db.item(added.node).unwrap().entry;
    assert_eq!(current.version, added.version);
    let key = start(&db, "view", 3, Some(&current));
    db.part(user, key.clone(), 0, b"new").unwrap();
    let replaced = db.finish(user, key, None).unwrap();
    let file = fs::File::open(&path).unwrap();
    let md = file.metadata().unwrap();
    assert_eq!((md.mode() & 0o777, md.gid()), (0o660, gid));
    let mut value = [0; 8];
    let len = fgetxattr(&file, "user.test_tag", &mut value[..]).unwrap();
    assert_eq!(&value[..len], b"shared");
    let restored = db
        .restore(replaced.target(), Some(added.version), None, None)
        .unwrap();
    assert_eq!(restored.modified, timestamp);
    fs::remove_file(&path).unwrap();
    db.scan(0).unwrap();
    let gone = db.item(restored.node).unwrap().entry;
    let restored = db.restore(gone.target(), None, None, None).unwrap();
    assert_eq!(restored.modified, timestamp);
    assert_eq!(content(&db, &restored), "raw");
}

#[test]
fn shared_posix_default_acl_survives_staging_and_replacement_when_supported() {
    use rustix::fs::fgetxattr;
    let (t, cfg) = setup();
    let d = t.path();
    let root = d.join("photos");
    // On builders without the optional acl utilities the mode and xattr
    // checks above still run. Exercise Linux ACL inheritance when available.
    let Ok(status) = std::process::Command::new("setfacl")
        .args(["-m", "d:u:65519:r-x,d:m::rwx"])
        .arg(&root)
        .status()
    else {
        return;
    };
    if !status.success() {
        return;
    }
    let acl = |path: &std::path::Path, kind: &str| {
        let mut bytes = [0; 256];
        let n = fgetxattr(fs::File::open(path).unwrap(), kind, &mut bytes[..]).unwrap();
        bytes[..n].to_vec()
    };
    let db = open(
        d,
        &format!("{cfg}file_mode=0o660\ndir_mode=0o770"),
        ManualClock::new(100),
    )
    .unwrap();
    db.mkdir(0, "album".into()).unwrap();
    assert_eq!(
        acl(&root, "system.posix_acl_default"),
        acl(&root.join("album"), "system.posix_acl_default")
    );
    let key = start(&db, "image", 0, None);
    let e = db.finish(&[1; 48], key, None).unwrap();
    let added = acl(&root.join("image"), "system.posix_acl_access");
    let key = start(&db, "image", 0, Some(&e));
    db.finish(&[1; 48], key, None).unwrap();
    assert_eq!(added, acl(&root.join("image"), "system.posix_acl_access"));
}

fn trash_files(db: &Catalog) -> Vec<String> {
    let Reply::Page { entries, .. } = db.page(0, true, 0, (0, vec![])).unwrap() else {
        panic!()
    };
    let mut contents: Vec<_> = entries
        .iter()
        .filter(|e| e.recoverable && e.kind == fsync_proto::filesystem::Kind::File)
        .map(|e| content(db, e))
        .collect();
    contents.sort();
    contents
}

#[test]
fn interrupted_publication_preserves_both_copies_after_a_second_rename() {
    use super::journal::{Intent, Place};
    for step in [
        "renamed",
        "removed",
        "changed",
        "parked",
        "new",
        "not_yet_published",
    ] {
        let (t, cfg) = setup();
        let d = t.path();
        let clock = ManualClock::new(10);
        let db = open(d, &cfg, clock.clone()).unwrap();
        let folder = db.mkdir(0, "existing".into()).unwrap().node;
        let parent = d.join("photos/existing");
        let path = parent.join("a");
        let old = if step != "new" {
            fs::write(&path, "first").unwrap();
            db.scan(folder).unwrap();
            db.capture_small(folder).unwrap();
            Some(db.named(folder, "a").unwrap().unwrap())
        } else {
            None
        };
        let user = &[1; 48];
        let key = match db
            .begin(
                user,
                folder,
                "a".into(),
                6,
                old.as_ref().map(|o| o.entry.target()),
                None,
            )
            .unwrap()
        {
            Reply::Upload { upload, .. } => upload,
            _ => panic!(),
        };
        db.part(user, key.clone(), 0, b"second").unwrap();
        let stamp = paths::inspect(&db.dirs.work, &key).unwrap().unwrap();
        let mut op = Intent::new(
            Place::Work(key.clone()),
            Place::Live(folder, "a".into()),
            stamp,
            old.as_ref().map(|o| o.entry.target()),
        );
        if let Some(item) = old {
            op.replacing(item.stamp).unwrap();
        }
        let file = paths::staged(&db.dirs.work, &key, false).unwrap();
        op.object = Some(db.backup(&file, &op.stamp).unwrap());
        op.upload = Some(key.clone());
        op.prepare(&db).unwrap();
        if step != "not_yet_published" {
            op.perform(&db, step == "parked").unwrap();
        }
        match step {
            "renamed" | "not_yet_published" => fs::rename(&parent, d.join("photos/moved")).unwrap(),
            "removed" => fs::remove_dir_all(&parent).unwrap(),
            "parked" => {
                fs::write(d.join("state/work").join(&op.replace.unwrap().1), "after").unwrap()
            }
            _ => {
                let tmp = parent.join("tmp");
                fs::write(&tmp, "third").unwrap();
                fs::rename(tmp, &path).unwrap();
            }
        }
        drop(db);
        let db = open(d, &cfg, clock).unwrap();
        db.recover().unwrap();
        let cursor = db.cursor().unwrap();
        db.recover().unwrap();
        assert_eq!(cursor, db.cursor().unwrap(), "{step}");
        assert_eq!(
            db.db
                .query_row("SELECT count(*) FROM pending", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            0
        );
        let saved = trash_files(&db);
        if step == "not_yet_published" {
            assert!(saved.is_empty());
            assert!(db.status(user, key).is_ok());
        } else {
            let first = if step == "parked" { "after" } else { "first" };
            let expected = if step == "new" {
                vec!["second"]
            } else {
                vec![first, "second"]
            };
            assert_eq!(saved, expected, "{step}");
            assert!(matches!(db.status(user, key), Err(Fault::Missing)));
        }
        db.clean(256).unwrap();
        db.scan(0).unwrap();
        if step != "removed" {
            db.scan(folder).unwrap();
            let live = db.named(folder, "a").unwrap().unwrap().entry;
            let expected = match step {
                "changed" | "new" => "third",
                "not_yet_published" => "first",
                _ => "second",
            };
            assert_eq!(content(&db, &live), expected, "{step}");
        }
        db.mkdir(0, "recovered".into()).unwrap();
    }
}

#[test]
fn delete_and_restore_survive_parent_loss_and_late_writes() {
    use super::journal::{Intent, Place};
    use std::io::Write;
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(100);
    let db = open(d, &cfg, clock.clone()).unwrap();
    let folder = db.mkdir(0, "box".into()).unwrap().node;
    let dir = d.join("photos/box");
    let path = dir.join("file");
    fs::write(&path, "before").unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    db.scan(folder).unwrap();
    db.capture_small(folder).unwrap();
    let item = db.named(folder, "file").unwrap().unwrap();
    let op = Intent::new(
        Place::Live(folder, "file".into()),
        Place::Trash(super::error::token().unwrap()),
        item.stamp,
        Some(item.entry.target()),
    );
    op.prepare(&db).unwrap();
    op.perform(&db, false).unwrap();
    fs::remove_dir(dir).unwrap();
    drop(db);
    let db = open(d, &cfg, clock).unwrap();
    db.recover().unwrap();
    let deleted = db.item(item.entry.node).unwrap();
    assert!(deleted.trash.is_some());
    writer.write_all(b" during").unwrap();
    writer.sync_all().unwrap();
    let restored = db
        .restore(deleted.entry.target(), None, Some(0), None)
        .unwrap();
    assert_eq!(content(&db, &restored), "before during");
    assert_ne!(restored.version, item.entry.version);
    let key = start(&db, "file", 5, Some(&restored));
    db.part(&[1; 48], key.clone(), 0, b"after").unwrap();
    let result = db.finish(&[1; 48], key, None).unwrap();
    assert_eq!(content(&db, &result), "after");
    for (version, expected) in [
        (item.entry.version, "before"),
        (restored.version, "before during"),
    ] {
        let (mut f, _) = db.retained(result.node, version).unwrap();
        let mut text = String::new();
        f.read_to_string(&mut text).unwrap();
        assert_eq!(text, expected);
    }
}

#[test]
fn displaced_edits_are_saved_to_trash_after_a_grace_period() {
    use std::io::Write;
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(100);
    let db = open(d, &cfg, clock.clone()).unwrap();
    let mut retained = None;
    for name in ["changed", "unchanged"] {
        let path = d.join("photos").join(name);
        fs::write(&path, "original").unwrap();
        let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
        db.scan(0).unwrap();
        let entry = db.named(0, name).unwrap().unwrap().entry;
        let key = start(&db, name, 5, Some(&entry));
        db.part(&[1; 48], key.clone(), 0, b"after").unwrap();
        db.finish(&[1; 48], key, None).unwrap();
        if name == "changed" {
            writer.write_all(b" + changes").unwrap();
            writer.sync_all().unwrap();
            retained = Some(writer);
        }
    }
    db.clean(256).unwrap();
    assert!(trash_files(&db).is_empty());
    drop(db);
    clock.set(60_100);
    let db = open(d, &cfg, clock.clone()).unwrap();
    db.clean(256).unwrap();
    db.clean(256).unwrap();
    assert_eq!(trash_files(&db), ["original + changes"]);
    assert_eq!(fs::read_dir(d.join("state/work")).unwrap().count(), 1);
    let mut writer = retained.unwrap();
    writer.write_all(b" + later").unwrap();
    writer.sync_all().unwrap();
    drop(writer);
    clock.set(120_100);
    db.clean(256).unwrap();
    db.clean(256).unwrap();
    assert_eq!(
        trash_files(&db),
        ["original + changes", "original + changes + later"]
    );
    assert_eq!(fs::read_dir(d.join("state/work")).unwrap().count(), 1);
    clock.set(180_100);
    db.clean(256).unwrap();
    assert_eq!(fs::read_dir(d.join("state/work")).unwrap().count(), 0);
    assert_eq!(
        fs::read_to_string(d.join("photos/changed")).unwrap(),
        "after"
    );
}

#[test]
fn lost_parent_during_link_fallback_leaves_one_public_copy() {
    use super::journal::{Intent, Place};
    use std::os::unix::fs::MetadataExt;
    for deleting in [false, true] {
        let (t, cfg) = setup();
        let d = t.path();
        let clock = ManualClock::new(10);
        let db = open(d, &cfg, clock.clone()).unwrap();
        let folder = db.mkdir(0, "old".into()).unwrap().node;
        let live = d.join("photos/old/file");
        let key = super::error::token().unwrap();
        let work = d
            .join(if deleting {
                "state/trash"
            } else {
                "state/work"
            })
            .join(&key);
        let op = if deleting {
            fs::write(&live, "good").unwrap();
            db.scan(folder).unwrap();
            db.capture_small(folder).unwrap();
            let old = db.named(folder, "file").unwrap().unwrap();
            Intent::new(
                Place::Live(folder, "file".into()),
                Place::Trash(key),
                old.stamp,
                Some(old.entry.target()),
            )
        } else {
            fs::write(&work, "good").unwrap();
            let stamp = paths::inspect(&db.dirs.work, &key).unwrap().unwrap();
            Intent::new(
                Place::Work(key),
                Place::Live(folder, "file".into()),
                stamp,
                None,
            )
        };
        op.prepare(&db).unwrap();
        if deleting {
            fs::hard_link(&live, &work).unwrap();
        } else {
            fs::hard_link(&work, &live).unwrap();
        }
        fs::rename(d.join("photos/old"), d.join("photos/new")).unwrap();
        drop(db);
        let db = open(d, &cfg, clock).unwrap();
        db.recover().unwrap();
        db.clean(256).unwrap();
        db.scan(0).unwrap();
        db.scan(folder).unwrap();
        let file = db.named(folder, "file").unwrap().unwrap().entry;
        assert_eq!(content(&db, &file), "good");
        assert_eq!(fs::metadata(d.join("photos/new/file")).unwrap().nlink(), 1);
        assert!(!work.exists());
        db.capture_small(folder).unwrap();
        db.relocate(file.target(), 0, "renamed".into()).unwrap();
        let read = RequestRead {
            target: file.target(),
            version: Some(file.version),
            offset: 1,
            length: 2,
        };
        assert_eq!(db.open_range(read).unwrap().read().unwrap(), b"oo");
    }
}

#[test]
fn managed_trash_never_copies_the_data_to_move_or_restore_it() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(
        d,
        &cfg.replace("history=\"full\"", "history=\"managed\""),
        ManualClock::new(10),
    )
    .unwrap();
    let path = d.join("photos/large");
    fs::write(&path, "original").unwrap();
    let mut outside = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let ino = outside.metadata().unwrap().ino();
    db.scan(0).unwrap();
    let item = db.named(0, "large").unwrap().unwrap().entry;
    let trashed = db.delete(item.target()).unwrap();
    assert!(trashed.recoverable);
    assert_eq!(content(&db, &trashed), "original");
    outside.write_all(b" edited").unwrap();
    outside.sync_all().unwrap();
    assert!(matches!(
        db.open_range(RequestRead {
            target: trashed.target(),
            version: None,
            offset: 0,
            length: 3
        }),
        Err(Fault::Conflict)
    ));
    let live = db.restore(trashed.target(), None, None, None).unwrap();
    assert_ne!(live.version, item.version);
    assert_eq!(content(&db, &live), "original edited");
    let folder = db.mkdir(0, "album".into()).unwrap();
    db.relocate(live.target(), folder.node, "large".into())
        .unwrap();
    let gone = db.delete(folder.target()).unwrap();
    assert!(gone.recoverable);
    db.restore(gone.target(), None, None, None).unwrap();
    assert_eq!(
        fs::metadata(d.join("photos/album/large")).unwrap().ino(),
        ino
    );
    assert_eq!(fs::read_dir(d.join("state/objects")).unwrap().count(), 0);
}

#[test]
fn account_budgets_device_resumption_and_free_space_reserve() {
    use fsync_proto::filesystem::MAX_SIZE;
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(1);
    let cfg = format!("{cfg}max_staged_bytes=30\nmax_user_staged_bytes=20\n");
    let db = open(d, &cfg, clock.clone()).unwrap();
    let mut other_device = [1; 48];
    other_device[35] = 2;
    let key = start(&db, "user-one", 16, None);
    db.part(&[1; 48], key.clone(), 0, b"partial").unwrap();
    let Reply::Uploads { uploads } = db.uploads(&[1; 48]).unwrap() else {
        panic!()
    };
    assert_eq!(uploads[0].offset, 7);
    assert_eq!(uploads[0].upload, key);
    assert!(
        matches!(db.uploads(&other_device).unwrap(),Reply::Uploads{uploads} if uploads.is_empty())
    );
    let begin = |user: &[u8; 48], size| db.begin(user, 0, "another".into(), size, None, None);
    assert!(matches!(begin(&other_device, 5), Err(Fault::Full)));
    begin(&[2; 48], 14).unwrap();
    assert!(matches!(begin(&[3; 48], 1), Err(Fault::Full)));
    assert_eq!(db.usage().unwrap().staged_bytes, 30);
    db.cancel(&[1; 48], &key).unwrap();
    assert_eq!(db.usage().unwrap().staged_bytes, 14);
    drop(db);
    let cfg = format!("{cfg}min_free_bytes={MAX_SIZE}");
    let db = open(d, &cfg, clock).unwrap();
    assert!(matches!(
        db.begin(&[1; 48], 0, "test".into(), 1, None, None),
        Err(Fault::Full)
    ));
    fs::write(d.join("photos/sample"), "in place").unwrap();
    db.scan(0).unwrap();
    let u = db.usage().unwrap();
    assert_eq!(
        (u.files, u.bytes, u.history_bytes, u.pending_files),
        (1, 8, 0, 1)
    );
}

#[test]
fn history_quota_accounts_for_pending_copies_and_releases_after_purge() {
    let (t, cfg) = setup();
    let d = t.path();
    let cfg = format!("{cfg}max_history_bytes=10\n");
    let db = open(d, &cfg, ManualClock::new(11)).unwrap();
    for name in ["one", "two"] {
        fs::write(d.join("photos").join(name), "sample").unwrap();
    }
    db.reconcile(0).unwrap();
    let one = db.named(0, "one").unwrap().unwrap().entry;
    let two = db.named(0, "two").unwrap().unwrap().entry;
    let first = db.prepare_capture(one.node).unwrap().unwrap();
    assert!(matches!(db.prepare_capture(two.node), Err(Fault::Full)));
    let result = first.copy();
    first.finish(&db, result).unwrap();
    db.scan(0).unwrap();
    assert_eq!(db.usage().unwrap().pending_files, 1);
    let gone = db.delete(one.target()).unwrap();
    let u = db.usage().unwrap();
    assert_eq!(
        (
            u.files,
            u.bytes,
            u.trash_items,
            u.trash_bytes,
            u.history_bytes
        ),
        (1, 6, 1, 6, 6)
    );
    assert!(matches!(
        db.begin(&[1; 48], 0, "new".into(), 5, None, None),
        Err(Fault::Full)
    ));
    db.purge(Some(gone.target()), None).unwrap();
    assert_eq!(db.usage().unwrap().history_bytes, 0);
    db.scan(0).unwrap();
    assert_eq!(db.usage().unwrap().pending_files, 0);
    assert_eq!(db.usage().unwrap().history_bytes, 6);
}

#[test]
fn expiry_is_opt_in_and_independent_for_nested_deletions() {
    use crate::clock::DAY;
    for enabled in [false, true] {
        let (t, cfg) = setup();
        let d = t.path();
        let clock = ManualClock::new(0);
        let cfg = if enabled {
            format!("{cfg}trash_days=2")
        } else {
            cfg
        };
        let db = open(d, &cfg, clock.clone()).unwrap();
        let dir = db.mkdir(0, "d".into()).unwrap();
        for name in ["a", "b"] {
            fs::write(d.join("photos/d").join(name), "1234").unwrap();
        }
        // Only the deletion of a single file takes a snapshot here.
        db.reconcile(dir.node).unwrap();
        let file = db.named(dir.node, "a").unwrap().unwrap().entry;
        db.delete(file.target()).unwrap();
        clock.set(DAY);
        db.delete(dir.target()).unwrap();
        let usage = db.usage().unwrap();
        assert_eq!(
            (
                usage.trash_items,
                usage.trash_bytes,
                usage.files,
                usage.history_bytes
            ),
            // Trash holds the only copy of the file inside the folder.
            (2, 8, 0, 4)
        );
        clock.set(2 * DAY - 1);
        assert_eq!(db.expire_trash(10).unwrap(), 0);
        clock.set(2 * DAY);
        assert_eq!(db.expire_trash(10).unwrap(), usize::from(enabled));
        if enabled {
            let u = db.usage().unwrap();
            assert_eq!((u.trash_bytes, u.history_bytes, u.trash_items), (4, 0, 1));
        }
        clock.set(1000 * DAY);
        assert_eq!(db.expire_trash(10).unwrap(), usize::from(enabled));
        db.clean(128).unwrap();
        assert_eq!(db.usage().unwrap().trash_items, if enabled { 0 } else { 2 });
    }
}

#[test]
fn exclusions_are_visible_but_never_moved_or_overwritten() {
    use fsync_proto::filesystem::{Action, SkipReason};
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(1)).unwrap();
    let folder = db.mkdir(0, "test".into()).unwrap();
    let dir = d.join("photos/test");
    for name in [
        ".DS_Store",
        ".nfs0123",
        "~$book.xlsx",
        ".~lock.budget.ods#",
        "book.xlsx",
    ] {
        fs::write(dir.join(name), "item").unwrap();
    }
    symlink("book.xlsx", dir.join("alias")).unwrap();
    let Reply::Page {
        skipped,
        notices,
        entries,
        ..
    } = db
        .action(
            &[1; 48],
            Action::List {
                parent: folder.node,
                trash: false,
                after: 0,
            },
        )
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(skipped, 5);
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.reason == SkipReason::Ignored)
            .count(),
        4
    );
    assert!(
        notices
            .iter()
            .any(|n| n.name == "alias" && n.reason == SkipReason::Unsupported)
    );
    assert_eq!(entries.len(), 1);
    assert!(matches!(db.delete(folder.target()), Err(Fault::Bad(_))));
    assert!(matches!(db.mkdir(0, "@eaDir".into()), Err(Fault::Bad(_))));
    assert_eq!(fs::read(dir.join(".DS_Store")).unwrap(), b"item");
    for rule in [
        "ignore=['*']",
        "ignore=['**temp']",
        "max_history_bytes=0",
        "max_user_staged_bytes=0",
        "trash_days=0",
    ] {
        fs::write(d.join("spaces.toml"), format!("{cfg}{rule}")).unwrap();
        assert!(
            Settings::load(&d.join("spaces.toml"), &d.join("data")).is_err(),
            "{rule}"
        );
    }
}

#[test]
fn lost_responses_survive_restarts_without_reapplying_mutations() {
    use super::journal::{Intent, Place};
    use super::receipts::Ticket;
    use fsync_proto::filesystem::Action;
    use std::time::Duration;
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(1);
    let db = open(d, &cfg, clock.clone()).unwrap();
    let user = &[1; 48];
    let replay = |db: &Catalog, action: Action, key: &str| {
        let digest = crate::idempotency::req_hash(
            "POST",
            "/v1/filesystem/photos",
            &serde_json::to_vec(&action).unwrap(),
        );
        db.keyed(user, action, Some(Ticket::new(user, key.into(), digest)))
    };
    let begin = Action::Begin {
        parent: 0,
        name: "hello".into(),
        size: 3,
        modified: None,
        replace: None,
    };
    let Reply::Upload { upload, .. } = replay(&db, begin.clone(), "reserve").unwrap() else {
        panic!()
    };
    assert!(matches!(replay(&db,begin,"reserve"),Ok(Reply::Upload{upload:u,..}) if u==upload));
    db.part(user, upload.clone(), 0, b"abc").unwrap();
    let finish = Action::Finish {
        upload,
        copy_as: None,
    };
    let Reply::Entry { entry } = replay(&db, finish.clone(), "publish").unwrap() else {
        panic!()
    };
    let item = db.item(entry.node).unwrap();
    let delete = Action::Delete {
        target: entry.target(),
    };
    let mut op = Intent::new(
        Place::Live(0, entry.name.clone()),
        Place::Trash(super::error::token().unwrap()),
        item.stamp,
        Some(entry.target()),
    );
    op.ticket = Some(Ticket::new(
        user,
        "delete".into(),
        crate::idempotency::req_hash(
            "POST",
            "/v1/filesystem/photos",
            &serde_json::to_vec(&delete).unwrap(),
        ),
    ));
    op.prepare(&db).unwrap();
    op.perform(&db, true).unwrap();
    drop(db);
    let db = open(d, &cfg, clock.clone()).unwrap();
    db.recover().unwrap();
    let after = db.cursor().unwrap();
    let Reply::Entry { entry: gone } = replay(&db, delete, "delete").unwrap() else {
        panic!()
    };
    assert_eq!(gone.revision, after);
    assert!(gone.deleted.is_some());
    assert_eq!(
        replay(&db, finish, "publish").unwrap(),
        Reply::Entry { entry }
    );
    let purge = Action::Purge {
        target: gone.target(),
    };
    replay(&db, purge.clone(), "purge").unwrap();
    let cursor = db.cursor().unwrap();
    replay(&db, purge, "purge").unwrap();
    assert_eq!(db.cursor().unwrap(), cursor);
    let new_folder = Action::Mkdir {
        parent: 0,
        name: "other".into(),
    };
    assert!(matches!(
        replay(&db, new_folder.clone(), "delete"),
        Err(Fault::Bad(_))
    ));
    clock.advance(Duration::from_secs(86_400));
    db.expire().unwrap();
    replay(&db, new_folder, "delete").unwrap();
}

#[test]
fn resumption_checksums_cover_each_block_and_the_exact_durable_tail() {
    use fsync_proto::filesystem::PART;
    use sha2::{Digest, Sha256};
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(5)).unwrap();
    let size = u64::from(PART);
    let key = start(&db, "clip.mp4", size * 2, None);
    let user = &[1; 48];
    let bytes = vec![0x6a; size as usize];
    db.part(user, key.clone(), 0, &bytes).unwrap();
    db.part(user, key.clone(), size, b"end").unwrap();
    let through = size + 3;
    let check = |pos| {
        db.prefix(user, &key, pos, through)
            .unwrap()
            .checksums()
            .unwrap()
    };
    let first = hex::encode(Sha256::digest(&bytes));
    let last = hex::encode(Sha256::digest(b"end"));
    assert_eq!(
        check(0),
        Reply::Checksums {
            checksums: vec![first, last.clone()]
        }
    );
    assert_eq!(
        check(size),
        Reply::Checksums {
            checksums: vec![last]
        }
    );
    assert!(matches!(
        db.prefix(&[2; 48], &key, 0, through),
        Err(Fault::Missing)
    ));
    assert!(matches!(
        db.prefix(user, &key, 1, through),
        Err(Fault::Bad(_))
    ));
    assert!(matches!(
        db.prefix(user, &key, 0, size),
        Err(Fault::Conflict)
    ));
    let running = db.prefix(user, &key, 0, through).unwrap();
    db.part(user, key, through, b"more").unwrap();
    assert!(matches!(running.checksums(), Err(Fault::Conflict)));
}

#[test]
#[ignore = "set FSYNC_TEST_NATIVE_NFS to a disposable NFS directory, then run with --ignored"]
fn native_nfs_round_trip() {
    let root = std::env::var_os("FSYNC_TEST_NATIVE_NFS").expect("missing test mount");
    let (t, nas, cfg) = mounted_library(root.as_ref(), "full");
    let d = t.path();
    let cfg = format!("{cfg}require_nfs=true\n");
    let dir = nas.path().join("photos");
    let clock = ManualClock::new(10);
    let db = open(d, &cfg, clock.clone()).unwrap();
    fs::write(dir.join("photo"), "street").unwrap();
    db.scan(0).unwrap();
    let original = db.named(0, "photo").unwrap().unwrap().entry;
    assert!(original.recoverable);
    let user = &[1; 48];
    let key = start(&db, "photo", 6, Some(&original));
    db.part(user, key.clone(), 0, b"garden").unwrap();
    let mut reader = fs::File::open(dir.join("photo")).unwrap();
    let saved = db.finish(user, key, None).unwrap();
    let mut previous = String::new();
    reader.read_to_string(&mut previous).unwrap();
    assert_eq!(previous, "street");
    drop(reader);
    assert_eq!(content(&db, &saved), "garden");
    assert_eq!(fs::read(dir.join("photo")).unwrap(), b"garden");
    let folder = db.mkdir(0, "trip".into()).unwrap();
    let mut held = fs::File::open(dir.join("photo")).unwrap();
    let moved = db
        .relocate(saved.target(), folder.node, "print".into())
        .unwrap();
    let mut visible = String::new();
    held.read_to_string(&mut visible).unwrap();
    assert_eq!(visible, "garden");
    db.scan(folder.node).unwrap();
    assert_eq!(
        db.named(folder.node, "print").unwrap().unwrap().entry.node,
        moved.node
    );
    let Reply::Page { entries, .. } = db.page(folder.node, false, 0, (0, vec![])).unwrap() else {
        panic!()
    };
    assert!(
        entries
            .iter()
            .any(|e| e.node == moved.node && e.name == "print")
    );
    drop(held);
    let key = match db
        .begin(
            user,
            folder.node,
            "print".into(),
            6,
            Some(moved.target()),
            None,
        )
        .unwrap()
    {
        Reply::Upload { upload, .. } => upload,
        _ => panic!(),
    };
    db.part(user, key.clone(), 0, b"market").unwrap();
    fs::write(dir.join("stage"), "beach").unwrap();
    fs::rename(dir.join("stage"), dir.join("trip/print")).unwrap();
    assert!(matches!(
        db.finish(user, key.clone(), None),
        Err(Fault::Conflict)
    ));
    db.finish(user, key, Some("copy".into())).unwrap();
    db.scan(folder.node).unwrap();
    let other = db.named(folder.node, "print").unwrap().unwrap().entry;
    assert_eq!(other.node, original.node);
    assert_eq!(content(&db, &other), "beach");
    let gone = db.delete(folder.target()).unwrap();
    drop(db);
    clock.set(120_000);
    let db = open(d, &cfg, clock).unwrap();
    db.recover().unwrap();
    let back = db.restore(gone.target(), None, None, None).unwrap();
    db.scan(back.node).unwrap();
    assert_eq!(fs::read(dir.join("trip/print")).unwrap(), b"beach");
    assert_eq!(fs::read(dir.join("trip/copy")).unwrap(), b"market");
    let current = db.item(original.node).unwrap().entry;
    let earliest = db
        .restore(current.target(), Some(original.version), None, None)
        .unwrap();
    assert_eq!(content(&db, &earliest), "street");
    let open_read = fs::File::open(dir.join("trip/print")).unwrap();
    let trashed = db.delete(earliest.target()).unwrap();
    assert_eq!(open_read.metadata().unwrap().len(), 6);
    drop(open_read);
    let trash_key = db.item(trashed.node).unwrap().trash.unwrap();
    let held = fs::File::open(nas.path().join("state/trash").join(&trash_key)).unwrap();
    db.restore(trashed.target(), None, None, None).unwrap();
    assert_eq!(held.metadata().unwrap().len(), 6);
    drop(held);
    let gone = db.delete(back.target()).unwrap();
    db.purge(Some(gone.target()), None).unwrap();
    db.clean(256).unwrap();
    assert_eq!(db.usage().unwrap().history_bytes, 0);
    for part in ["objects", "trash", "work"] {
        assert_eq!(
            fs::read_dir(nas.path().join("state").join(part))
                .unwrap()
                .count(),
            0,
            "{part}"
        );
    }
    denied_unlink_does_not_wedge(&db, &dir, true);
    if let Some(foreign) = std::env::var_os("FSYNC_TEST_NATIVE_FOREIGN") {
        use std::os::unix::fs::MetadataExt;
        let path = dir.join("outside");
        fs::rename(foreign, &path).unwrap();
        let md = path.metadata().unwrap();
        assert_ne!(md.uid(), dir.metadata().unwrap().uid());
        assert_eq!(md.mode() & 0o777, 0o644);
        db.scan(0).unwrap();
        let original = db.named(0, "outside").unwrap().unwrap().entry;
        if db.link_uid().unwrap().is_some() {
            assert!(matches!(db.delete(original.target()), Err(Fault::Bad(_))));
            assert_eq!(fs::read(&path).unwrap(), b"outside");
        }
        drop(db);
        let cfg = format!("{cfg}preserve_owner=false\n");
        let db = open(d, &cfg, ManualClock::new(121_000)).unwrap();
        db.recover().unwrap();
        let gone = db.delete(original.target()).unwrap();
        let restored = db.restore(gone.target(), None, None, None).unwrap();
        assert_eq!(content(&db, &restored), "outside");
        let after = path.metadata().unwrap();
        assert_eq!(after.gid(), md.gid());
        assert_eq!(after.mode() & 0o777, 0o644);
        eprintln!(
            "Read-only external UID {} restored as UID {}",
            md.uid(),
            after.uid()
        );

        if let Some(source) = std::env::var_os("FSYNC_TEST_NATIVE_ROLLBACK") {
            use super::journal::{Intent, Place};
            let path = dir.join("foreign");
            fs::rename(source, &path).unwrap();
            db.scan(0).unwrap();
            let item = db.named(0, "foreign").unwrap().unwrap();
            let key = start(&db, "foreign", 6, Some(&item.entry));
            db.part(user, key.clone(), 0, b"second").unwrap();
            let stamp = paths::current(&db.dirs.work, &key).unwrap().unwrap();
            let mut intent = Intent::new(
                Place::Work(key.clone()),
                Place::Live(0, "foreign".into()),
                stamp,
                Some(item.entry.target()),
            );
            intent.upload = Some(key.clone());
            intent.replacing(item.stamp).unwrap();
            intent.prepare(&db).unwrap();
            let retired = &intent.replace.as_ref().unwrap().1;
            paths::park(&db.dirs.root, "foreign", &db.dirs.work, retired).unwrap();
            assert!(!path.exists());
            drop(db);
            let db = open(d, &cfg, ManualClock::new(122_000)).unwrap();
            db.recover().unwrap();
            db.recover().unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"incumbent");
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o644);
            assert!(db.status(user, key).is_ok());
            db.scan(0).unwrap();
            assert_eq!(
                db.named(0, "foreign").unwrap().unwrap().entry.node,
                item.entry.node
            );
            db.mkdir(0, "ok-after-rollback".into()).unwrap();

            if let Some(other) = std::env::var_os("FSYNC_TEST_NATIVE_RACED") {
                let item = db.named(0, "foreign").unwrap().unwrap();
                let trash = super::error::token().unwrap();
                let delete = Intent::new(
                    Place::Live(0, "foreign".into()),
                    Place::Trash(trash.clone()),
                    item.stamp,
                    Some(item.entry.target()),
                );
                delete.prepare(&db).unwrap();
                fs::rename(other, &path).unwrap();
                paths::park(&db.dirs.root, "foreign", &db.dirs.trash, &trash).unwrap();
                drop(db);
                let db = open(d, &cfg, ManualClock::new(123_000)).unwrap();
                db.recover().unwrap();
                db.recover().unwrap();
                assert_eq!(fs::read(&path).unwrap(), b"external");
                assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o644);
                db.scan(0).unwrap();
                db.mkdir(0, "ok-after-race".into()).unwrap();
            }
        }
    }
}

#[test]
fn older_version_restore_preserves_the_latest_physical_trash_contents() {
    use std::io::Write;
    for (mode, edited, limit, fits) in [
        ("full", false, None, true),
        ("managed", false, None, true),
        ("full", true, None, true),
        ("managed", true, None, true),
        // Managed history holds only 'first'.
        ("managed", false, Some(5), false),
        // 'first' and 'latest' fit, but 'latest!' does not.
        ("full", true, Some(17), false),
        // The restored copy of 'first' can wait for its snapshot.
        ("full", true, Some(18), true),
    ] {
        let (t, cfg) = setup();
        let d = t.path();
        let clock = ManualClock::new(10);
        let mut cfg = cfg.replace("full", mode);
        if let Some(limit) = limit {
            cfg.push_str(&format!("max_history_bytes={limit}"));
        }
        let db = open(d, &cfg, clock.clone()).unwrap();
        fs::write(d.join("photos/a"), "first").unwrap();
        db.scan(0).unwrap();
        let first = db.named(0, "a").unwrap().unwrap().entry;
        let key = start(&db, "a", 6, Some(&first));
        db.part(&[1; 48], key.clone(), 0, b"latest").unwrap();
        let latest = db.finish(&[1; 48], key, None).unwrap();
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(d.join("photos/a"))
            .unwrap();
        let gone = db.delete(latest.target()).unwrap();
        if edited {
            file.write_all(b"!").unwrap();
            file.sync_all().unwrap();
        }
        let expected = if edited { "latest!" } else { "latest" };
        let result = db.restore(gone.target(), Some(first.version), None, None);
        if !fits {
            assert!(matches!(result, Err(Fault::Full)), "{mode}: {result:?}");
            db.clean(256).unwrap();
            assert!(!d.join("photos/a").exists());
            let key = db.matching(gone.target()).unwrap().trash.unwrap();
            assert_eq!(
                fs::read_to_string(d.join("state/trash").join(key)).unwrap(),
                expected
            );
            continue;
        }
        let live = result.unwrap();
        assert_eq!(content(&db, &live), "first");
        assert!(db.usage().unwrap().history_bytes <= limit.unwrap_or(u64::MAX));
        if limit.is_some() {
            assert!(!live.recoverable);
            let Reply::Versions { versions } = db.versions(live.target()).unwrap() else {
                panic!()
            };
            let mut saved = String::new();
            db.retained(live.node, versions[0].version)
                .unwrap()
                .0
                .read_to_string(&mut saved)
                .unwrap();
            assert_eq!(saved, expected);
            continue;
        }
        if edited {
            file.write_all(b" later").unwrap();
            file.sync_all().unwrap();
        }
        drop(db);
        clock.set(100_000);
        let db = open(d, &cfg, clock).unwrap();
        db.clean(256).unwrap();
        let Reply::Versions { versions } = db.versions(live.target()).unwrap() else {
            panic!()
        };
        let prior = versions.iter().find(|v| v.version != live.version).unwrap();
        let restored = db
            .restore(live.target(), Some(prior.version), None, None)
            .unwrap();
        assert_eq!(content(&db, &restored), expected, "{mode} {edited}");
        if edited {
            assert_eq!(trash_files(&db), ["latest! later"]);
        }
    }
}

fn denied_unlink_does_not_wedge(db: &Catalog, dir: &std::path::Path, require_denial: bool) {
    use super::journal::{Intent, Place};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let folder = db.mkdir(0, "readonly".into()).unwrap();
    let from = dir.join("readonly");
    let source = from.join("original");
    let dest = dir.join("renamed");
    fs::write(&source, "one").unwrap();
    fs::set_permissions(&from, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(from.join("probe"), "").is_ok() {
        fs::set_permissions(&from, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!require_denial, "run the NFS client as a nonprivileged UID");
        return;
    }
    for crash in [false, true] {
        db.scan(folder.node).unwrap();
        let old = db.named(folder.node, "original").unwrap().unwrap();
        let move_file = Intent::new(
            Place::Live(folder.node, "original".into()),
            Place::Live(0, "renamed".into()),
            old.stamp,
            Some(old.entry.target()),
        );
        move_file.prepare(db).unwrap();
        if crash {
            fs::hard_link(&source, &dest).unwrap();
        } else {
            let failure = move_file.perform(db, true).unwrap_err();
            assert!(failure.permission(), "{failure}");
        }
        db.recover().unwrap();
        db.recover().unwrap();
        assert_eq!(
            db.db
                .query_row("SELECT count(*) FROM pending", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            0
        );
        assert_eq!(fs::read(&source).unwrap(), b"one");
        assert_eq!(source.metadata().unwrap().nlink(), 1);
        assert!(!dest.exists());
        db.scan(folder.node).unwrap();
        db.mkdir(0, format!("available-{crash}")).unwrap();
    }
    fs::set_permissions(&from, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn permission_errors_roll_back_only_the_created_alias() {
    let (t, cfg) = setup();
    let db = open(t.path(), &cfg, ManualClock::new(100)).unwrap();
    denied_unlink_does_not_wedge(&db, &t.path().join("photos"), false);
}

#[test]
fn delete_racing_an_external_save_restores_or_tracks_the_real_entry() {
    use super::journal::{Intent, Place};
    for replacement in ["file", "link", "folder"] {
        for occupied in [false, true] {
            let (t, cfg) = setup();
            let d = t.path();
            let clock = ManualClock::new(100);
            let db = open(d, &cfg, clock.clone()).unwrap();
            let path = d.join("photos/save");
            fs::write(&path, b"first").unwrap();
            db.scan(0).unwrap();
            db.capture_small(0).unwrap();
            let item = db.named(0, "save").unwrap().unwrap();
            let key = super::error::token().unwrap();
            let op = Intent::new(
                Place::Live(0, "save".into()),
                Place::Trash(key.clone()),
                item.stamp,
                Some(item.entry.target()),
            );
            op.prepare(&db).unwrap();
            let outside = d.join("outside");
            fs::write(&outside, "untouched").unwrap();
            let staged = d.join("next");
            match replacement {
                "link" => symlink(&outside, &staged).unwrap(),
                "folder" => {
                    fs::create_dir(&staged).unwrap();
                    fs::write(staged.join("data"), "second").unwrap();
                    fs::remove_file(&path).unwrap();
                }
                _ => fs::write(&staged, "second").unwrap(),
            }
            fs::rename(staged, &path).unwrap();
            paths::park(&db.dirs.root, "save", &db.dirs.trash, &key).unwrap();
            if occupied {
                fs::write(&path, "third").unwrap();
            }
            drop(db);
            let db = open(d, &cfg, clock).unwrap();
            db.recover().unwrap();
            db.recover().unwrap();
            db.clean(256).unwrap();
            db.scan(0).unwrap();
            let hidden = d.join("state/trash").join(&key);
            let check = |where_: &std::path::Path| match replacement {
                "link" => assert_eq!(fs::read_link(where_).unwrap(), outside),
                "folder" => assert_eq!(fs::read_to_string(where_.join("data")).unwrap(), "second"),
                _ => assert_eq!(fs::read_to_string(where_).unwrap(), "second"),
            };
            if occupied {
                assert_eq!(fs::read_to_string(&path).unwrap(), "third");
                check(&hidden);
                if replacement == "link" {
                    assert!(
                        db.db
                            .query_row(
                                "SELECT kind='trash' FROM quarantine WHERE key=?",
                                [&key],
                                |r| r.get::<_, bool>(0)
                            )
                            .unwrap()
                    );
                } else {
                    let Reply::Page { entries, .. } = db.page(0, true, 0, (0, vec![])).unwrap()
                    else {
                        panic!()
                    };
                    let recovery = entries
                        .iter()
                        .find(|e| db.item(e.node).unwrap().trash.as_ref() == Some(&key))
                        .unwrap();
                    assert_ne!(recovery.node, item.entry.node);
                    db.restore(recovery.target(), None, Some(0), Some("recovered".into()))
                        .unwrap();
                    check(&d.join("photos/recovered"));
                    assert_eq!(fs::read_to_string(&path).unwrap(), "third");
                }
            } else {
                check(&path);
                assert!(!hidden.try_exists().unwrap());
            }
            assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
            assert_eq!(
                db.db
                    .query_row("SELECT count(*) FROM pending", [], |r| r.get::<_, u64>(0))
                    .unwrap(),
                0
            );
            db.mkdir(0, "ok".into()).unwrap();
        }
    }
}

#[test]
fn replace_racing_an_unsupported_entry_preserves_it_and_the_outside_target() {
    use super::journal::{Intent, Place};
    for portable in [false, true] {
        for collision in [false, true] {
            let (t, cfg) = setup();
            let d = t.path();
            let clock = ManualClock::new(100);
            let db = open(d, &cfg, clock.clone()).unwrap();
            let path = d.join("photos/item");
            let outside = d.join("outside");
            fs::write(&outside, "outside").unwrap();
            fs::write(&path, "first").unwrap();
            db.scan(0).unwrap();
            db.capture_small(0).unwrap();
            let item = db.named(0, "item").unwrap().unwrap();
            let key = start(&db, "item", 4, Some(&item.entry));
            db.part(&[1; 48], key.clone(), 0, b"next").unwrap();
            let mut op = Intent::new(
                Place::Work(key.clone()),
                Place::Live(0, "item".into()),
                paths::current(&db.dirs.work, &key).unwrap().unwrap(),
                Some(item.entry.target()),
            );
            op.replacing(item.stamp).unwrap();
            op.upload = Some(key.clone());
            op.prepare(&db).unwrap();
            fs::remove_file(&path).unwrap();
            symlink(&outside, &path).unwrap();
            let hidden = if portable {
                let retired = op.replace.as_ref().unwrap().1.clone();
                paths::park(&db.dirs.root, "item", &db.dirs.work, &retired).unwrap();
                retired
            } else {
                if !paths::exchange(&db.dirs.work, &key, &db.dirs.root, "item").unwrap() {
                    continue;
                }
                key.clone()
            };
            if collision {
                let new = d.join("new");
                fs::write(&new, "third").unwrap();
                fs::rename(&new, &path).unwrap();
            }
            drop(db);
            let db = open(d, &cfg, clock).unwrap();
            db.recover().unwrap();
            db.clean(256).unwrap();
            db.scan(0).unwrap();
            if collision {
                assert_eq!(fs::read_to_string(&path).unwrap(), "third");
                assert!(
                    db.db
                        .query_row(
                            "SELECT kind='work' FROM quarantine WHERE key=?",
                            [&hidden],
                            |r| r.get::<_, bool>(0)
                        )
                        .unwrap()
                );
                assert_eq!(
                    fs::read_link(d.join("state/work").join(&hidden)).unwrap(),
                    outside
                );
            } else {
                assert_eq!(fs::read_link(&path).unwrap(), outside);
                assert_eq!(
                    fs::read_to_string(d.join("state/work").join(&key)).unwrap(),
                    "next"
                );
            }
            assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
            db.mkdir(0, "ok".into()).unwrap();
        }
    }
}

#[test]
fn only_a_partial_first_open_can_resume_without_an_intact_pair() {
    for phase in [
        "lock", "folders", "empty", "absent", "short", "complete", "live", "foreign", "bytes",
        "lost",
    ] {
        let (t, cfg) = setup();
        let d = t.path();
        let clock = ManualClock::new(1);
        let state = d.join("state");
        let index = d.join("index/photos.sqlite3");
        let marker = state.join("space.id");
        super::config::private(&state).unwrap();
        fs::write(state.join("writer.lock"), b"").unwrap();
        if phase != "lock" {
            fs::create_dir(state.join("work")).unwrap();
        }
        if phase == "empty" {
            super::config::private(&d.join("index")).unwrap();
            fs::write(&index, b"").unwrap();
        }
        if phase == "bytes" {
            fs::write(state.join("work/important"), b"data").unwrap();
        }
        if !matches!(phase, "lock" | "folders" | "empty" | "bytes") {
            let db = open(d, &cfg, clock.clone()).unwrap();
            if !matches!(phase, "live" | "lost") {
                db.db
                    .execute("CREATE TABLE initializing(unused INTEGER)", [])
                    .unwrap();
            }
            drop(db);
            match phase {
                "absent" | "live" => fs::remove_file(&marker).unwrap(),
                "short" => fs::write(&marker, b"sync-files-v1").unwrap(),
                "foreign" => fs::write(&marker, b"someone else").unwrap(),
                "lost" => fs::remove_file(&index).unwrap(),
                _ => {}
            }
        }
        if matches!(phase, "live" | "foreign" | "bytes" | "lost") {
            assert!(open(d, &cfg, clock).is_err(), "{phase}");
            if phase == "bytes" {
                assert_eq!(fs::read(state.join("work/important")).unwrap(), b"data");
            }
            continue;
        }
        let db = open(d, &cfg, clock.clone()).unwrap();
        db.mkdir(0, "still here".into()).unwrap();
        drop(db);
        let db = open(d, &cfg, clock).unwrap();
        assert!(db.named(0, "still here").unwrap().is_some(), "{phase}");
    }
}

#[test]
fn gained_birth_times_keep_pairing_folders_files_and_physical_trash() {
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(1);
    let db = open(d, &cfg, clock.clone()).unwrap();
    let root = paths::Stamp::require(&db.dirs.root).unwrap();
    if root.identity == root.without_birth() {
        return;
    }
    let folder = db.mkdir(0, "box".into()).unwrap();
    fs::write(d.join("photos/box/data"), "today").unwrap();
    fs::write(d.join("photos/gone"), "yesterday").unwrap();
    db.scan(folder.node).unwrap();
    db.scan(0).unwrap();
    let file = db.named(folder.node, "data").unwrap().unwrap();
    let gone = db.named(0, "gone").unwrap().unwrap().entry;
    db.delete(gone.target()).unwrap();
    let original = paths::read_marker(&db.dirs.state).unwrap();
    let old = original.replace(&root.identity, &root.without_birth());
    db.db
        .execute("UPDATE volume SET binding=?", [&old])
        .unwrap();
    fs::write(d.join("state/space.id"), old).unwrap();
    db.db
        .execute(
            "UPDATE items SET identity=substr(identity,1,instr(identity,':'))||'0:0'",
            [],
        )
        .unwrap();
    drop(db);
    let db = open(d, &cfg, clock.clone()).unwrap();
    db.scan(0).unwrap();
    db.scan(folder.node).unwrap();
    assert_eq!(db.named(0, "box").unwrap().unwrap().entry.node, folder.node);
    let observed = db.named(folder.node, "data").unwrap().unwrap();
    assert_eq!(file.entry.target(), observed.entry.target());
    assert_eq!(file.stamp.identity, observed.stamp.identity);
    let deleted = db.item(gone.node).unwrap().entry;
    let restored = db.restore(deleted.target(), None, None, None).unwrap();
    assert_eq!(content(&db, &restored), "yesterday");
    drop(db);
    let db = open(d, &cfg, clock.clone()).unwrap();
    db.db
        .execute("UPDATE learned_root SET identity='other'", [])
        .unwrap();
    drop(db);
    assert!(open(d, &cfg, clock).is_err());
}

#[test]
fn nfs_acl_inheritance_is_detected_and_malformed_entries_are_refused() {
    use super::attributes::nfs_inherits;
    let acl = |flags: u32| {
        let mut buf = Vec::new();
        for val in [2_u32, 0, 0, 7, 3] {
            buf.extend_from_slice(&val.to_be_bytes());
        }
        buf.extend_from_slice(b"abc\0");
        for val in [1, flags, 3, 4] {
            buf.extend_from_slice(&val.to_be_bytes());
        }
        buf.extend_from_slice(b"user");
        buf
    };
    assert!(!nfs_inherits(&acl(0), true).unwrap());
    for dir in [false, true] {
        assert!(nfs_inherits(&acl(1), dir).unwrap());
        assert_eq!(nfs_inherits(&acl(2), dir).unwrap(), dir);
        assert!(nfs_inherits(&acl(3), dir).unwrap());
        let mut bad = acl(0);
        bad.pop();
        assert!(nfs_inherits(&bad, dir).is_err());
    }
}

#[test]
fn foreground_copies_allow_other_operations_and_recheck_the_original() {
    use super::transfer::Copies;
    use fsync_proto::filesystem::Action;
    let user = &[1; 48];
    let bytes = vec![b'b'; 1024 * 1024 + 41];
    for case in ["conflict", "cancel", "restart", "success", "managed"] {
        let (t, cfg) = setup();
        let cfg = if case == "managed" {
            cfg.replace("full", "managed")
        } else {
            cfg
        };
        let d = t.path();
        let path = d.join("photos/example");
        let clock = ManualClock::new(50);
        let db = open(d, &cfg, clock.clone()).unwrap();
        let original = vec![b'a'; bytes.len()];
        fs::write(&path, &original).unwrap();
        db.scan(0).unwrap();
        let entry = db.named(0, "example").unwrap().unwrap().entry;
        let upload = start(&db, "example", bytes.len() as u64, Some(&entry));
        db.part(user, upload.clone(), 0, &bytes).unwrap();
        let request = Action::Finish {
            upload: upload.clone(),
            copy_as: None,
        };
        let mut copies = Copies::plan(&db, user, &request).unwrap().unwrap();
        let expected = if case == "managed" { 1 } else { 2 };
        assert_eq!(db.copying().unwrap(), bytes.len() as u64 * expected);
        // The copying thread owns only files, no catalog or mutex guard.
        let worker = std::thread::spawn(move || {
            copies.run().unwrap();
            copies
        });
        db.mkdir(0, "other".into()).unwrap();
        let small = start(&db, "other.txt", 2, None);
        db.part(user, small.clone(), 0, b"ok").unwrap();
        let file = db.finish(user, small, None).unwrap();
        assert_eq!(content(&db, &file), "ok");
        let copies = worker.join().unwrap();
        db.clean(256).unwrap();
        if case == "restart" {
            drop(db);
            let db = open(d, &cfg, clock).unwrap();
            db.clean(256).unwrap();
            assert!(matches!(copies.release(&db), Err(Fault::Conflict)));
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(db.copying().unwrap(), 0);
            continue;
        }
        if case == "conflict" {
            fs::write(&path, "written outside").unwrap();
        }
        if case == "cancel" {
            db.cancel(user, &upload).unwrap();
        }
        let ready = copies.release(&db).unwrap();
        assert_eq!(db.copying().unwrap(), 0);
        let result = db.keyed_ready(user, request, None, ready);
        match case {
            "cancel" => {
                assert!(matches!(result, Err(Fault::Missing)));
                assert_eq!(db.usage().unwrap().history_bytes, 2);
                assert_eq!(fs::read(&path).unwrap(), original);
            }
            "conflict" => {
                assert!(matches!(result, Err(Fault::Conflict)));
                assert_eq!(fs::read(&path).unwrap(), b"written outside");
            }
            _ => {
                let Reply::Entry { entry: next } = result.unwrap() else {
                    panic!()
                };
                assert_eq!(fs::read(&path).unwrap(), bytes);
                let restore = Action::Restore {
                    target: next.target(),
                    version: Some(entry.version),
                    parent: None,
                    name: None,
                };
                let mut copies = Copies::plan(&db, user, &restore).unwrap().unwrap();
                copies.run().unwrap();
                db.clean(256).unwrap();
                assert_eq!(db.working().unwrap(), bytes.len() as u64);
                let ready = copies.release(&db).unwrap();
                let Reply::Entry { entry: restored } =
                    db.keyed_ready(user, restore, None, ready).unwrap()
                else {
                    panic!()
                };
                assert_eq!(fs::read(&path).unwrap(), original);
                assert_eq!(db.working().unwrap(), 0);
                assert_ne!(restored.version, entry.version);
                assert!(db.retained(restored.node, next.version).is_ok());
            }
        }
    }
}

#[tokio::test]
async fn large_metadata_comparisons_are_unlocked_and_guarded_by_the_observed_stamp() {
    use super::checks::Batch;
    use std::os::unix::fs::PermissionsExt;
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(1)).unwrap();
    let path = d.join("photos/large");
    let size = 3 * 1024 * 1024;
    fs::write(&path, vec![b'a'; size]).unwrap();
    db.scan(0).unwrap();
    let original = db.named(0, "large").unwrap().unwrap();
    let backup = db.prepare_capture(original.entry.node).unwrap().unwrap();
    let copied = backup.copy();
    backup.finish(&db, copied).unwrap();

    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let (page, checks) = db.first_page(0).unwrap();
    let Reply::Page {
        entries,
        skipped,
        notices,
        ..
    } = page
    else {
        panic!()
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].version, original.entry.version);
    assert_eq!(skipped, 1);
    assert_eq!(notices[0].name, "large");
    assert!(checks.pending());
    assert!(db.db.is_autocommit());
    let mut checks = checks.compare().await.unwrap();
    db.reconcile_with(0, &mut checks).unwrap();
    assert!(!checks.pending());
    let after = db.named(0, "large").unwrap().unwrap().entry;
    assert_eq!(after.version, original.entry.version);
    assert_ne!(after.revision, original.entry.revision);

    let dest = d.join("photos/renamed");
    fs::rename(&path, &dest).unwrap();
    let mut checks = Batch::default();
    db.reconcile_with(0, &mut checks).unwrap();
    assert!(checks.pending());
    let mut checks = checks.compare().await.unwrap();
    assert!(db.item(after.node).unwrap().entry.deleted.is_none());
    db.mkdir(0, "another request".into()).unwrap();
    // Race an apparently metadata-only change with a real write. From
    // outside both files still have the same length and modification time.
    let modified = dest.metadata().unwrap().modified().unwrap();
    fs::write(&dest, vec![b'b'; size]).unwrap();
    let file = fs::File::options().write(true).open(&dest).unwrap();
    file.set_modified(modified).unwrap();
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).unwrap();
    db.reconcile_with(0, &mut checks).unwrap();
    assert!(checks.pending());
    let slot = std::sync::Arc::new(tokio::sync::Mutex::new(super::Slot {
        index: d.join("index"),
        info: db.info.clone(),
        clock: db.clock.clone(),
        current: Some(db),
    }));
    super::checks::verify_folder(std::sync::Arc::downgrade(&slot), 0, checks)
        .await
        .unwrap();
    let mut lock = slot.lock().await;
    let db = lock.get().unwrap();
    let current = db.named(0, "renamed").unwrap().unwrap().entry;
    assert_eq!(current.node, after.node);
    assert_ne!(current.version, after.version);
    assert!(db.retained(after.node, after.version).is_ok());
}

#[test]
fn restored_folder_replay_does_not_assign_old_versions_to_external_edits() {
    use super::journal::{Intent, Place};
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(100);
    let db = open(d, &cfg, clock.clone()).unwrap();
    let dir = d.join("photos/box");
    fs::create_dir(&dir).unwrap();
    for name in ["same", "resized", "removed", "untouched"] {
        fs::write(dir.join(name), "first").unwrap();
    }
    db.scan(0).unwrap();
    let folder = db.named(0, "box").unwrap().unwrap().entry;
    db.scan(folder.node).unwrap();
    for (node, _) in db.capture_queue(folder.node, false).unwrap() {
        let job = db.prepare_capture(node).unwrap().unwrap();
        let copied = job.copy();
        job.finish(&db, copied).unwrap();
    }
    assert!(db.tree_complete(folder.node).unwrap());
    let original = db.named(folder.node, "same").unwrap().unwrap().entry;
    let unchanged = db.named(folder.node, "untouched").unwrap().unwrap().entry;
    fs::remove_dir_all(&dir).unwrap();
    db.scan(0).unwrap();
    let deleted = db.item(folder.node).unwrap().entry;
    assert!(deleted.recoverable);
    let key = db.allocate("work").unwrap();
    let parent = paths::create_dir(&db.dirs.work, &key).unwrap();
    db.materialize(folder.node, &parent, 0).unwrap();
    let op = Intent::new(
        Place::Work(key),
        Place::Live(0, "box".into()),
        paths::Stamp::require(&parent).unwrap(),
        Some(deleted.target()),
    );
    op.prepare(&db).unwrap();
    op.perform(&db, false).unwrap();
    drop(parent);
    drop(db);
    let same = dir.join("same");
    let modified = same.metadata().unwrap().modified().unwrap();
    // Include a same-size outside save which preserves even the mtime.
    let tmp = dir.join("tmp");
    fs::write(&tmp, "third").unwrap();
    fs::File::options()
        .write(true)
        .open(&tmp)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::rename(tmp, &same).unwrap();
    fs::write(dir.join("resized"), "changed size").unwrap();
    fs::remove_file(dir.join("removed")).unwrap();
    let db = open(d, &cfg, clock.clone()).unwrap();
    db.recover().unwrap();
    assert!(db.item(folder.node).unwrap().entry.deleted.is_none());
    assert_eq!(
        db.db
            .query_row("SELECT count(*) FROM pending_children", [], |r| r
                .get::<_, usize>(0))
            .unwrap(),
        0
    );
    let stale = db.item(original.node).unwrap();
    assert!(db.live(stale.entry.target()).is_err());
    db.scan(folder.node).unwrap();
    let changed = db.named(folder.node, "same").unwrap().unwrap().entry;
    assert_eq!(changed.node, original.node);
    assert_ne!(changed.version, original.version);
    assert_eq!(content(&db, &changed), "third");
    assert_eq!(
        db.named(folder.node, "untouched")
            .unwrap()
            .unwrap()
            .entry
            .version,
        unchanged.version
    );
    assert!(db.named(folder.node, "removed").unwrap().is_none());
    assert_eq!(
        content(
            &db,
            &db.named(folder.node, "resized").unwrap().unwrap().entry
        ),
        "changed size"
    );
    db.restore(changed.target(), Some(original.version), None, None)
        .unwrap();
    clock.set(100_000);
    db.clean(256).unwrap();
    let mut saved = String::new();
    db.retained(changed.node, changed.version)
        .unwrap()
        .0
        .read_to_string(&mut saved)
        .unwrap();
    assert_eq!(saved, "third");
    assert_eq!(fs::read_to_string(&same).unwrap(), "first");
}

#[test]
fn grouped_parts_commit_only_the_contiguous_window_and_survive_reopen() {
    use super::uploads::Part;
    use fsync_proto::filesystem::UploadAttempt;
    let (t, cfg) = setup();
    let owner = &[1; 48];
    let db = open(t.path(), &cfg, ManualClock::new(10)).unwrap();
    let id = start(&db, "group", 10, None);
    let stream = UploadAttempt {
        start: 0,
        id: "ac".repeat(16),
    };
    let step = |db: &Catalog, at, part: &[u8], tails: &[(u64, &[u8])]| {
        db.part_if_ready(owner, id.clone(), at, part, Some(&stream), tails)
    };
    // Interrupt after the file flush and before the catalog commit. A
    // retry can safely replace the whole unacknowledged suffix.
    db.db
        .execute_batch(
            "CREATE TEMP TRIGGER fail_group BEFORE UPDATE OF offset ON uploads
        BEGIN SELECT RAISE(ABORT,'simulated catalog failure'); END;",
        )
        .unwrap();
    assert!(step(&db, 0, b"X", &[(1, b"Y"), (2, b"Z")]).is_err());
    assert_eq!(db.upload(owner, &id).unwrap().offset, 0);
    drop(db);
    let mut db = open(t.path(), &cfg, ManualClock::new(20)).unwrap();
    assert!(matches!(
        step(&db, 0, b"a", &[(1, b"b"), (2, b"c"), (3, b"d"), (4, b"e")]),
        Ok(Part::Stored(Reply::Upload { offset: 1, .. }, 3))
    ));
    assert_eq!(db.upload(owner, &id).unwrap().offset, 4);
    // Replaying a committed prefix may not acknowledge any followers.
    assert!(matches!(
        step(&db, 0, b"a", &[(1, b"z")]),
        Ok(Part::Stored(_, 0))
    ));
    // Exercise the contiguous window with a fresh budget each time. A
    // slow flush of these tiny parts can otherwise exclude all followers.
    db.upload_rate = Default::default();
    assert!(matches!(
        step(&db, 4, b"e", &[(5, b"f"), (7, b"h")]),
        Ok(Part::Stored(_, 1))
    ));
    assert_eq!(db.upload(owner, &id).unwrap().offset, 6);
    db.upload_rate = Default::default();
    assert!(matches!(
        step(&db, 6, b"g", &[(7, b"h"), (8, b"ijk")]),
        Ok(Part::Stored(_, 1))
    ));
    drop(db);
    let db = open(t.path(), &cfg, ManualClock::new(30)).unwrap();
    assert_eq!(db.upload(owner, &id).unwrap().offset, 8);
    assert!(matches!(
        step(&db, 8, b"i", &[(9, b"j")]),
        Ok(Part::Stored(_, 1))
    ));
    db.finish(owner, id, None).unwrap();
    assert_eq!(
        fs::read(t.path().join("photos/group")).unwrap(),
        b"abcdefghij"
    );
}

#[test]
fn a_library_cannot_migrate_midway_through_a_version_copy() {
    let (temp, cfg) = setup();
    let d = temp.path();
    let db = open(d, &cfg, ManualClock::new(50)).unwrap();
    fs::write(d.join("photos/existing"), b"original").unwrap();
    db.reconcile(0).unwrap();
    let node = db.named(0, "existing").unwrap().unwrap().entry.node;
    let capture = db.prepare_capture(node).unwrap().unwrap();
    let review = || {
        let Reply::Migration {
            review, blocked, ..
        } = db.review_migration().unwrap()
        else {
            panic!()
        };
        (review.pending, blocked)
    };
    assert_eq!(review(), (1, true));
    let result = capture.copy();
    capture.finish(&db, result).unwrap();
    assert_eq!(review(), (0, false));
}

#[test]
fn migration_reports_legacy_blockers_without_mutating_the_source_or_index() {
    use fsync_proto::filesystem::{Access, Action};
    assert!(!Action::ReviewMigration.mutates());
    for role in [Access::Reader, Access::Editor] {
        assert!(super::authorize(role, &Action::ReviewMigration).is_err());
    }
    super::authorize(Access::Owner, &Action::ReviewMigration).unwrap();
    let (temp, cfg) = setup();
    let d = temp.path();
    let root = d.join("photos");
    let cfg = format!(
        "{cfg}\nreaders=['{}']\neditors=['{}']\n",
        "11".repeat(32),
        "12".repeat(32)
    );
    let db = open(d, &cfg, ManualClock::new(50)).unwrap();
    fs::write(root.join("existing"), b"original").unwrap();
    fs::create_dir(root.join("folder")).unwrap();
    fs::write(root.join("folder/keep"), b"kept").unwrap();
    fs::write(root.join("remove"), b"removed").unwrap();
    let folder = db.scan_children(0).unwrap()[0];
    db.scan(folder).unwrap();
    fs::write(root.join("existing"), b"changed").unwrap();
    db.scan(0).unwrap();
    db.delete(db.named(0, "remove").unwrap().unwrap().entry.target())
        .unwrap();
    db.begin(&[2; 48], 0, "incoming".into(), 123, None, None)
        .unwrap();
    fs::write(root.join(".DS_Store"), b"ignored").unwrap();
    symlink(d, root.join("link")).unwrap();
    let cursor = db.cursor().unwrap();
    let changes = db.db.total_changes();
    let Reply::Migration {
        review, blocked, ..
    } = db.review_migration().unwrap()
    else {
        panic!()
    };
    assert!(blocked);
    assert_eq!((review.files, review.folders, review.bytes), (2, 1, 11));
    assert_eq!(
        (review.readers, review.editors, review.uploads, review.trash),
        (1, 1, 1, 1)
    );
    assert!(review.versions >= 1);
    assert_eq!((review.ignored, review.unsupported), (1, 1));
    assert!(!review.changed, "{review:?}");
    fs::write(root.join("different"), b"unindexed").unwrap();
    let Reply::Migration {
        review, blocked, ..
    } = db.review_migration().unwrap()
    else {
        panic!()
    };
    assert!(blocked && review.changed);
    assert_eq!(db.cursor().unwrap(), cursor);
    assert_eq!(db.db.total_changes(), changes);
    assert!(db.named(0, "different").unwrap().is_none());
    assert_eq!(fs::read(root.join("existing")).unwrap(), b"changed");
    assert_eq!(fs::read(root.join(".DS_Store")).unwrap(), b"ignored");
    assert!(root.join("link").is_symlink());
}

#[test]
fn uncaptured_items_move_to_trash_without_room_for_a_copy() {
    let (t, cfg) = setup();
    let d = t.path();
    let root = d.join("photos");
    let clock = ManualClock::new(10);
    let db = open(d, &format!("{cfg}max_history_bytes=1\n"), clock.clone()).unwrap();
    fs::write(root.join("small"), "a small file").unwrap();
    let large = vec![b'x'; super::capture::INTERACTIVE_LIMIT as usize + 9];
    fs::write(root.join("large"), &large).unwrap();
    fs::create_dir_all(root.join("album/nested")).unwrap();
    fs::write(root.join("album/nested/photo"), "a photo").unwrap();
    db.scan(0).unwrap();
    let objects = || fs::read_dir(d.join("state/objects")).unwrap().count();
    for name in ["small", "large", "album"] {
        let item = db.named(0, name).unwrap().unwrap().entry;
        assert!(!item.recoverable);
        let request = fsync_proto::filesystem::Action::Delete {
            target: item.target(),
        };
        // No reservation, and so no copy before or after the lock.
        assert!(
            super::transfer::Copies::plan(&db, &[1; 48], &request)
                .unwrap()
                .is_none()
        );
        let Reply::Entry { entry: gone } = db.action(&[1; 48], request).unwrap() else {
            panic!()
        };
        assert!(gone.recoverable, "{name}");
        assert!(!root.join(name).exists());
        assert_eq!(objects(), 0);
        if name == "small" {
            assert_eq!(content(&db, &gone), "a small file");
        }
        let back = db.restore(gone.target(), None, None, None).unwrap();
        assert_eq!((back.node, back.version), (item.node, item.version));
        assert_eq!(objects(), 0);
    }
    assert_eq!(fs::read(root.join("large")).unwrap(), large);
    assert_eq!(
        fs::read(root.join("album/nested/photo")).unwrap(),
        b"a photo"
    );
    // Entries which Sync cannot manage still stop the deletion.
    symlink(d, root.join("album/nested/link")).unwrap();
    let album = db.named(0, "album").unwrap().unwrap().entry;
    assert!(matches!(db.delete(album.target()), Err(Fault::Bad(_))));
    fs::remove_file(root.join("album/nested/link")).unwrap();
    let gone = db.delete(album.target()).unwrap();
    drop(db);
    // With more room, the restored files get their snapshots after all.
    let db = open(d, &cfg, clock).unwrap();
    db.restore(gone.target(), None, None, None).unwrap();
    db.scan(0).unwrap();
    assert!(db.named(0, "small").unwrap().unwrap().entry.recoverable);
}

#[test]
fn retained_files_can_be_restored_without_room_for_another_copy() {
    use fsync_proto::filesystem::Action;
    let user = &[1; 48];
    for size in [8, super::capture::INTERACTIVE_LIMIT as usize + 41] {
        for deleted in [false, true] {
            let (t, cfg) = setup();
            let d = t.path();
            let path = d.join("photos/file");
            // Room for the original and a short replacement only.
            let cfg = format!("{cfg}max_history_bytes={}\n", size + 2);
            let db = open(d, &cfg, ManualClock::new(10)).unwrap();
            let capture = || {
                let node = db.named(0, "file").unwrap().unwrap().entry.node;
                if let Some(job) = db.prepare_capture(node).unwrap() {
                    let copied = job.copy();
                    job.finish(&db, copied).unwrap();
                }
            };
            let original = vec![b'a'; size];
            fs::write(&path, &original).unwrap();
            db.scan(0).unwrap();
            capture();
            let first = db.named(0, "file").unwrap().unwrap().entry;
            if deleted {
                fs::remove_file(&path).unwrap();
            } else {
                fs::write(&path, "b").unwrap();
            }
            db.scan(0).unwrap();
            let before = db.item(first.node).unwrap().entry;
            assert_eq!(before.deleted.is_some(), deleted);
            let request = Action::Restore {
                target: before.target(),
                version: (!deleted).then_some(first.version),
                parent: None,
                name: None,
            };
            let ready = match super::transfer::Copies::plan(&db, user, &request).unwrap() {
                Some(mut copies) => {
                    assert!(size > 8);
                    copies.run().unwrap();
                    copies.release(&db).unwrap()
                }
                None => Default::default(),
            };
            let Reply::Entry { entry } = db.keyed_ready(user, request, None, ready).unwrap() else {
                panic!()
            };
            assert_eq!(entry.node, first.node);
            assert!(!entry.recoverable);
            assert_eq!(fs::read(&path).unwrap(), original);
            assert!(db.retained(first.node, first.version).is_ok());
            if !deleted {
                assert!(db.retained(first.node, before.version).is_ok());
            }
            assert!(db.usage().unwrap().history_bytes <= size as u64 + 2);
            assert_eq!((db.copying().unwrap(), db.working().unwrap()), (0, 0));
            // The current contents still need their own snapshot before
            // Sync replaces them.
            fs::write(&path, vec![b'c'; 9]).unwrap();
            db.scan(0).unwrap();
            let edited = db.item(first.node).unwrap().entry;
            assert!(matches!(
                db.restore(edited.target(), Some(first.version), None, None),
                Err(Fault::Full)
            ));
            assert_eq!(fs::read(&path).unwrap(), vec![b'c'; 9]);
        }
    }
}

#[tokio::test]
async fn deleting_a_folder_compares_large_files_without_the_library_lock() {
    use std::os::unix::fs::PermissionsExt;
    let (t, cfg) = setup();
    let d = t.path();
    let root = d.join("photos");
    let db = open(d, &cfg, ManualClock::new(10)).unwrap();
    fs::create_dir_all(root.join("album/nested")).unwrap();
    fs::write(root.join("other"), "another file").unwrap();
    let size = super::capture::INTERACTIVE_LIMIT as usize + 1;
    // More than one listing would verify.
    let count = 150;
    let path = |i: usize| root.join(format!("album/nested/{i}"));
    for i in 0..count {
        fs::write(path(i), vec![i as u8; size]).unwrap();
    }
    let slot = Arc::new(tokio::sync::Mutex::new(super::Slot {
        index: d.join("index"),
        info: db.info.clone(),
        clock: db.clock.clone(),
        current: Some(db),
    }));
    let weak = Arc::downgrade(&slot);
    let mut folders = vec![0];
    while let Some(parent) = folders.pop() {
        let (children, files) = super::checks::background_folder(slot.clone(), parent)
            .await
            .unwrap();
        folders.extend(children);
        let mut pass = super::capture::Pass::default();
        assert!(pass.run(&weak, "photos", files).await);
    }
    for i in 0..count {
        fs::set_permissions(path(i), fs::Permissions::from_mode(0o640)).unwrap();
    }
    let (album, versions) = {
        let mut lock = slot.lock().await;
        let db = lock.get().unwrap();
        let album = db.named(0, "album").unwrap().unwrap().entry;
        let nested = db.named(album.node, "nested").unwrap().unwrap().entry;
        assert!(matches!(db.delete(album.target()), Err(Fault::Unverified)));
        let versions = move |db: &Catalog| -> Vec<_> {
            db.children(nested.node)
                .unwrap()
                .into_iter()
                .map(|i| (i.entry.node, i.entry.version, i.entry.recoverable))
                .collect()
        };
        let before = versions(db);
        assert_eq!(before.len(), count);
        (album, (before, versions))
    };
    let work = {
        let slot = slot.clone();
        tokio::spawn(async move { super::checks::verify_tree(&slot, album.node).await })
    };
    let mut listings = 0;
    while !work.is_finished() {
        let mut lock = slot.lock().await;
        let (page, _) = lock.get().unwrap().first_page(0).unwrap();
        assert!(matches!(page, Reply::Page { entries, .. } if entries.len() == 2));
        listings += 1;
        drop(lock);
        tokio::task::yield_now().await;
    }
    work.await.unwrap().unwrap();
    assert!(listings > 1, "{listings}");
    let mut lock = slot.lock().await;
    let db = lock.get().unwrap();
    assert_eq!(versions.1(db), versions.0);
    let gone = db.delete(album.target()).unwrap();
    assert!(!root.join("album").exists());
    db.restore(gone.target(), None, None, None).unwrap();
    assert_eq!(fs::read(path(7)).unwrap(), vec![7; size]);
    // Entries which Sync cannot manage are reported without a comparison.
    fs::set_permissions(path(3), fs::Permissions::from_mode(0o600)).unwrap();
    symlink(d, root.join("album/nested/link")).unwrap();
    let album = db.named(0, "album").unwrap().unwrap().entry;
    assert!(matches!(
        db.delete(album.target()),
        Err(Fault::Bad(super::error::UNSUPPORTED))
    ));
}

#[tokio::test]
async fn a_refused_file_does_not_hold_back_others_that_fit_the_budget() {
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(
        d,
        &format!("{cfg}max_history_bytes=900000\n"),
        ManualClock::new(10),
    )
    .unwrap();
    for (name, size) in [
        ("a", 1_500_000),
        ("b", 800_000),
        ("c", 700_000),
        ("d", 90_000),
    ] {
        fs::write(d.join("photos").join(name), vec![b'x'; size]).unwrap();
    }
    db.reconcile(0).unwrap();
    let files = db.capture_queue(0, false).unwrap();
    assert_eq!(files.len(), 4);
    let slot = Arc::new(tokio::sync::Mutex::new(super::Slot {
        index: d.join("index"),
        info: db.info.clone(),
        clock: db.clock.clone(),
        current: Some(db),
    }));
    let weak = Arc::downgrade(&slot);
    // The second pass starts with less room, and tries one file only.
    for expected in [(2, 2), (1, 2)] {
        let files = {
            let mut lock = slot.lock().await;
            lock.get().unwrap().capture_queue(0, false).unwrap()
        };
        let mut pass = super::capture::Pass::default();
        assert!(pass.run(&weak, "photos", files).await);
        assert_eq!((pass.refused, pass.deferred), expected);
        let mut lock = slot.lock().await;
        let db = lock.get().unwrap();
        for (name, saved) in [("a", false), ("b", true), ("c", false), ("d", true)] {
            let entry = db.named(0, name).unwrap().unwrap().entry;
            assert_eq!(entry.recoverable, saved, "{name}");
        }
        assert_eq!(db.usage().unwrap().history_bytes, 890_000);
        assert_eq!(db.history_room().unwrap(), 10_000);
    }
}

#[test]
fn a_full_library_ends_the_capture_pass_without_starving_small_files() {
    let mut pass = super::capture::Pass::default();
    let mut tried = Vec::new();
    // A hundred thousand uncaptured files, and room for up to 100 bytes.
    for node in 0..100_000 {
        if pass.admits(4096) {
            tried.push(4096);
            // The disk refused it even though the budget has room.
            pass.settle("photos", node, 4096, 1 << 30, Err(Fault::Full));
        }
    }
    assert_eq!(tried, [4096]);
    for size in [2048, 1500, 1000, 600, 500, 100, 90] {
        if pass.admits(size) {
            tried.push(size);
            let result = if size > 100 { Err(Fault::Full) } else { Ok(()) };
            pass.settle("photos", 0, size, 1 << 30, result);
        }
    }
    assert_eq!(tried, [4096, 2048, 1000, 500, 100, 90]);
    assert_eq!(pass.refused, 4);
    assert_eq!(pass.deferred, 100_005);
    // Other failures concern one file only.
    pass.settle("photos", 1, 50, 0, Err(Fault::Conflict));
    assert!(pass.admits(90));
    // A known budget admits everything that fits, without halving.
    pass.settle("photos", 1, 1500, 900, Err(Fault::Full));
    assert!(pass.admits(800) && !pass.admits(901));
}

#[test]
fn cleanup_of_a_large_tree_yields_and_resumes_after_a_restart() {
    use super::paths::Budget;
    use std::time::Duration;
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(10);
    let db = open(d, &cfg.replace("full", "managed"), clock.clone()).unwrap();
    let root = d.join("photos");
    for sub in ["one", "two/deeper"] {
        fs::create_dir_all(root.join("tree").join(sub)).unwrap();
        for i in 0..150 {
            fs::write(root.join("tree").join(sub).join(i.to_string()), "x").unwrap();
        }
    }
    db.scan(0).unwrap();
    let tree = db.named(0, "tree").unwrap().unwrap().entry;
    let gone = db.delete(tree.target()).unwrap();
    db.purge(Some(gone.target()), None).unwrap();
    let left = || {
        fn count(path: &std::path::Path) -> usize {
            fs::read_dir(path)
                .unwrap()
                .map(|e| e.unwrap())
                .map(|e| {
                    1 + if e.path().is_dir() {
                        count(&e.path())
                    } else {
                        0
                    }
                })
                .sum()
        }
        count(&d.join("state/trash"))
    };
    assert_eq!(left(), 304);
    let small = |db: &Catalog| db.clean_with(128, Budget::new(100, Duration::from_secs(60)));
    assert_eq!(small(&db).unwrap(), 128);
    assert_eq!(left(), 204);
    // Other requests run between two passes and see a consistent index.
    fs::write(root.join("new"), "listed").unwrap();
    db.scan(0).unwrap();
    assert!(db.named(0, "new").unwrap().is_some());
    drop(db);
    let db = open(d, &cfg.replace("full", "managed"), clock).unwrap();
    // A slow mount runs out of time but always finishes a first batch.
    assert_eq!(
        db.clean_with(128, Budget::new(1024, Duration::ZERO))
            .unwrap(),
        128
    );
    assert_eq!(left(), 188);
    while db.clean(128).unwrap() == 128 {}
    assert_eq!(left(), 0);
    assert_eq!(db.clean(128).unwrap(), 0);
}

#[test]
fn pages_name_their_own_snapshot_and_trash_ignores_unrelated_changes() {
    let (t, cfg) = setup();
    let d = t.path();
    let clock = ManualClock::new(10);
    let db = open(d, &cfg.replace("full", "managed"), clock.clone()).unwrap();
    let root = d.join("photos");
    let import = db.mkdir(0, "import".into()).unwrap().node;
    let album = db.mkdir(0, "album".into()).unwrap().node;
    for i in 0..600 {
        fs::write(root.join("album").join(i.to_string()), "x").unwrap();
    }
    db.scan(album).unwrap();
    let page = |parent, trash, after| {
        let Reply::Page {
            entries,
            next,
            scope,
            revision,
            ..
        } = db.page(parent, trash, after, (0, vec![])).unwrap()
        else {
            panic!()
        };
        (entries, next, scope.unwrap(), revision)
    };
    let (entries, next, scope, revision) = page(album, false, 0);
    assert_eq!(entries.len(), 256);
    fs::write(root.join("import/one"), "1").unwrap();
    db.scan(import).unwrap();
    let (_, next, same, later) = page(album, false, next.unwrap());
    assert_eq!(scope, same);
    assert!(later > revision);
    // Each kind of change to the folder itself is visible in its scope.
    let file = db.named(album, "599").unwrap().unwrap().entry;
    let mut last = scope;
    let mut changed = |step: &str| {
        let scope = page(album, false, next.unwrap()).2;
        assert!(scope > last, "{step}");
        last = scope;
    };
    let moved = db.relocate(file.target(), import, "599".into()).unwrap();
    changed("move out");
    let moved = db.relocate(moved.target(), album, "599".into()).unwrap();
    changed("move in");
    let gone = db.delete(moved.target()).unwrap();
    changed("delete");
    let trash = page(0, true, 0);
    assert_eq!(trash.0.len(), 1);
    let back = db.restore(gone.target(), None, None, None).unwrap();
    changed("restore");
    assert!(page(0, true, 0).2 > trash.2);
    db.delete(back.target()).unwrap();
    let (entries, _, scope, revision) = page(0, true, 0);
    assert_eq!(entries.len(), 1);
    // The owner confirms while an import continues in the background.
    fs::write(root.join("import/two"), "2").unwrap();
    db.scan(import).unwrap();
    assert_eq!(page(0, true, 0).2, scope);
    db.purge(None, Some(revision)).unwrap();
    assert!(page(0, true, 0).0.is_empty());
    assert!(page(0, true, 0).2 > scope);
}

#[tokio::test]
async fn a_long_migration_check_outlives_its_requests() {
    use std::time::Duration;
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(10)).unwrap();
    for name in ["a", "b", "c"] {
        fs::create_dir(d.join("photos").join(name)).unwrap();
        fs::write(d.join("photos").join(name).join("file"), "12345").unwrap();
    }
    for id in db.scan_children(0).unwrap() {
        db.scan(id).unwrap();
    }
    let slot = Arc::new(tokio::sync::Mutex::new(super::Slot {
        index: d.join("index"),
        info: db.info.clone(),
        clock: db.clock.clone(),
        current: Some(db),
    }));
    let reviews = super::migration::Reviews::default();
    let short = Duration::from_millis(20);
    // The walk cannot take a step while another operation is running.
    let busy = slot.clone().lock_owned().await;
    for _ in 0..3 {
        let Reply::Migration {
            running, blocked, ..
        } = reviews.poll(&slot, short).await.unwrap()
        else {
            panic!()
        };
        assert!(running && blocked);
        // Every retry joined the same walk.
        assert_eq!(Arc::weak_count(&slot), 1);
    }
    drop(busy);
    let long = Duration::from_secs(30);
    let (one, two) = tokio::join!(reviews.poll(&slot, long), reviews.poll(&slot, long));
    let one = one.unwrap();
    assert_eq!(one, two.unwrap());
    let Reply::Migration {
        review,
        blocked,
        running,
    } = one
    else {
        panic!()
    };
    assert!(!running && !blocked);
    assert_eq!((review.files, review.folders, review.bytes), (3, 3, 15));
    // A finished result is not reused for the next check.
    fs::write(d.join("photos/a/file"), "changed").unwrap();
    let next = reviews.poll(&slot, long).await.unwrap();
    assert!(matches!(
        next,
        Reply::Migration {
            blocked: true,
            running: false,
            ..
        }
    ));
    // A failure is reported once and does not prevent another check.
    let db = slot.lock().await.current.take();
    assert!(matches!(
        reviews.poll(&slot, long).await,
        Err(Fault::Offline)
    ));
    slot.lock().await.current = db;
    assert!(reviews.poll(&slot, long).await.is_ok());
}

#[test]
fn refusals_have_a_stable_type_and_replacements_fail_before_the_upload() {
    use super::error;
    use crate::error::ApiError;
    let kind = |fault: Fault| {
        let error = ApiError::from(fault);
        assert_eq!(*error.code(), fsync_proto::ErrorCode::InvalidRequest);
        error.problem().kind().map(str::to_owned)
    };
    for (detail, expected) in [
        (error::OWNER, Some("file_owner")),
        (error::RESTORE_OWNER, Some("file_owner")),
        (error::ATTRIBUTES, Some("file_permissions")),
        (error::INHERITED, Some("file_permissions")),
        (error::PRIVILEGED, Some("file_permissions")),
        (error::IGNORED, Some("ignored_name")),
        (error::UNSUPPORTED, Some("unsupported_entries")),
        (error::TOO_MANY, Some("too_many_entries")),
        (error::TOO_DEEP, Some("too_deep")),
        (error::INTO_ITSELF, Some("folder_in_itself")),
        (error::INCOMPLETE, Some("incomplete_snapshot")),
        ("Invalid folder or cursor.", None),
    ] {
        assert_eq!(kind(Fault::Bad(detail)).as_deref(), expected);
    }
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert_eq!(kind(denied.into()).as_deref(), Some("host_permissions"));

    use std::os::unix::fs::PermissionsExt;
    let (t, cfg) = setup();
    let d = t.path();
    let db = open(d, &cfg, ManualClock::new(10)).unwrap();
    let path = d.join("photos/tool");
    fs::write(&path, "program").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o4755)).unwrap();
    db.scan(0).unwrap();
    let begin = |replace: bool| {
        let item = db.named(0, "tool").unwrap().unwrap().entry;
        db.begin(
            &[1; 48],
            0,
            if replace { "tool" } else { "other" }.into(),
            1 << 20,
            replace.then(|| item.target()),
            None,
        )
    };
    let Err(e) = begin(true) else { panic!() };
    assert_eq!(kind(e).as_deref(), Some("file_permissions"));
    assert_eq!(db.usage().unwrap().staged_bytes, 0);
    db.clean(16).unwrap();
    assert_eq!(fs::read_dir(d.join("state/work")).unwrap().count(), 0);
    let name = db.destination(0, ".DS_Store").unwrap_err();
    assert_eq!(kind(name).as_deref(), Some("ignored_name"));

    let many = paths::list_up_to(&db.dirs.root, 0).unwrap_err();
    assert_eq!(kind(many).as_deref(), Some("too_many_entries"));
    let folder = db.mkdir(0, "folder".into()).unwrap();
    let inner = db.mkdir(folder.node, "inner".into()).unwrap();
    let folder = db.item(folder.node).unwrap().entry;
    let nested = db
        .relocate(folder.target(), inner.node, "folder".into())
        .unwrap_err();
    assert_eq!(kind(nested).as_deref(), Some("folder_in_itself"));
    // The host deletes a folder with a file that was never saved.
    fs::write(d.join("photos/folder/inner/file"), "contents").unwrap();
    db.reconcile(0).unwrap();
    db.reconcile(folder.node).unwrap();
    db.reconcile(inner.node).unwrap();
    fs::remove_dir_all(d.join("photos/folder")).unwrap();
    db.scan(0).unwrap();
    let gone = db.item(folder.node).unwrap().entry;
    let incomplete = db.restore(gone.target(), None, None, None).unwrap_err();
    assert_eq!(kind(incomplete).as_deref(), Some("incomplete_snapshot"));
    let mut parent = 0;
    let deep = loop {
        match db.mkdir(parent, "d".into()) {
            Ok(next) => parent = next.node,
            Err(e) => break e,
        }
    };
    assert_eq!(kind(deep).as_deref(), Some("too_deep"));
}
