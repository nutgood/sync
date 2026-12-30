//! Renames on volumes which ignore case or don't report creation times.
//! Ordinary directories emulate both. Set `FSYNC_CASEFOLD_DIR` to repeat
//! the first group on a real volume.
use super::isolation::{Native, paths};
use super::*;
use fsync_client::NodeId;
use fsync_server::testing::{Emulated, emulate};
use std::fs;

struct Volume {
    // Close everything before the emulation ends.
    native: Native,
    _emulated: Option<Emulated>,
}

impl std::ops::Deref for Volume {
    type Target = Native;
    fn deref(&self) -> &Native {
        &self.native
    }
}

impl Volume {
    async fn emulated(folds: bool, births: bool) -> Self {
        let mount = Mounted {
            kind: "local",
            dir: tempfile::tempdir().unwrap(),
        };
        let volume = emulate(mount.dir.path(), folds, births).unwrap();
        Self {
            native: Native::start_on(Some(mount)).await,
            _emulated: Some(volume),
        }
    }

    async fn real() -> Self {
        let base = std::env::var_os("FSYNC_CASEFOLD_DIR").unwrap();
        let kind = match std::env::var("FSYNC_TEST_MOUNT").as_deref() {
            Ok("nfs") => "nfs",
            Ok("smb") => "smb",
            _ => "local",
        };
        let mount = Mounted {
            kind,
            dir: tempfile::tempdir_in(base).unwrap(),
        };
        let native = Native::start_on(Some(mount)).await;
        native.write("Probe", b"");
        assert!(
            native.root.join("pROBE").exists(),
            "expected a directory that ignores case"
        );
        fs::remove_file(native.root.join("Probe")).unwrap();
        Self {
            native,
            _emulated: None,
        }
    }

    /// Another program takes the same two steps.
    fn respell(&self, from: &str, to: &str) {
        fs::rename(self.root.join(from), self.root.join("between")).unwrap();
        fs::rename(self.root.join("between"), self.root.join(to)).unwrap();
    }

    fn listed(&self, folder: &str) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.root.join(folder))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    async fn names(&self, folder: &str) -> Vec<String> {
        let entries = self.space.list(&format!("/{folder}")).await.unwrap();
        let mut names: Vec<_> = entries.into_iter().map(|e| e.name).collect();
        names.sort();
        names
    }

    async fn id(&self, path: &str) -> NodeId {
        let node = self.space.node(&format!("/{path}")).await.unwrap();
        node.unwrap_or_else(|| panic!("{path} is missing")).id()
    }

    async fn rename(&self, path: &str, name: &str) {
        let node = self.space.node(&format!("/{path}")).await.unwrap();
        node.unwrap().rename(name).await.unwrap();
    }

    async fn trash(&self) -> Vec<String> {
        let directory = self.space.directory().await.unwrap();
        let mut names: Vec<_> = directory
            .trash_roots()
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.name)
            .collect();
        names.sort();
        names
    }

    async fn agree(&self, folder: &str, names: &[&str]) {
        assert_eq!(self.listed(folder), names, "outside");
        assert_eq!(self.names(folder).await, names, "in Drive");
    }
}

async fn renamed_outside(v: &Volume) {
    v.write("photos/a.jpg", b"a");
    v.write("photos/deep/b.jpg", b"b");
    v.write("IMG.JPG", b"img");
    v.published().await;
    let mut ids = vec![];
    for path in ["photos", "photos/a.jpg", "photos/deep/b.jpg", "IMG.JPG"] {
        ids.push(v.id(path).await);
    }
    v.respell("photos", "Photos");
    v.respell("Photos/a.jpg", "Photos/A.jpg");
    v.respell("IMG.JPG", "img.jpg");
    v.published().await;
    v.agree("", &["Photos", "img.jpg"]).await;
    v.agree("Photos", &["A.jpg", "deep"]).await;
    for (path, id) in ["Photos", "Photos/A.jpg", "Photos/deep/b.jpg", "img.jpg"]
        .iter()
        .zip(ids)
    {
        assert_eq!(v.id(path).await, id, "{path} keeps its history");
    }
    assert!(v.trash().await.is_empty());
    // Both directions still work inside.
    v.write("Photos/deep/b.jpg", b"edited outside");
    put(&v.space, "/Photos/A.jpg", b"edited in Drive").await;
    v.published().await;
    assert_eq!(
        v.drive("/Photos/deep/b.jpg").await.unwrap(),
        b"edited outside"
    );
    assert_eq!(v.external("Photos/A.jpg").unwrap(), b"edited in Drive");
}

async fn renamed_in_drive(v: &Volume) {
    v.write("photos/a.jpg", b"a");
    v.write("photos/deep/b.jpg", b"b");
    v.write("IMG.JPG", b"img");
    v.write("note.txt", b"note");
    v.published().await;
    let id = v.id("photos/a.jpg").await;
    v.rename("photos", "Photos").await;
    v.rename("Photos/a.jpg", "A.jpg").await;
    v.rename("IMG.JPG", "img.jpg").await;
    v.rename("note.txt", "Note.txt").await;
    put(&v.space, "/img.jpg", b"edited in Drive").await;
    // This edit belongs to the renamed file, not to a new one. Nor does a
    // link outside of Sync's control hold up its folder.
    v.write("note.txt", b"edited outside");
    let link = v.root.join("photos/link");
    if let Some(smb) = v.mount.as_ref().filter(|m| m.kind == "smb") {
        // SMB without POSIX extensions can still expose a file linked
        // from outside the publication. Leave it behind on either spelling.
        let source = smb.dir.path().join("outside");
        fs::write(&source, b"unrelated").unwrap();
        fs::hard_link(source, link).unwrap();
    } else {
        std::os::unix::fs::symlink("a.jpg", link).unwrap();
    }
    let status = v.scan().await;
    assert_eq!(paths(&status), ["Photos/link"], "{status:?}");
    fs::remove_file(v.root.join("Photos/link")).unwrap();
    v.published().await;
    v.agree("", &["Note.txt", "Photos", "img.jpg"]).await;
    v.agree("Photos", &["A.jpg", "deep"]).await;
    assert_eq!(v.id("Photos/A.jpg").await, id);
    assert_eq!(v.external("Photos/A.jpg").unwrap(), b"a");
    assert_eq!(v.external("Photos/deep/b.jpg").unwrap(), b"b");
    assert_eq!(v.external("img.jpg").unwrap(), b"edited in Drive");
    assert_eq!(v.drive("/Note.txt").await.unwrap(), b"edited outside");
    assert!(v.trash().await.is_empty());
}

async fn renamed_on_both_sides(v: &Volume) {
    v.write("photos/a.jpg", b"a");
    v.write("one", b"1");
    v.write("two", b"2");
    v.published().await;
    let ids = [v.id("photos/a.jpg").await, v.id("one").await];
    v.respell("photos", "Photos");
    v.rename("photos", "PHOTOS").await;
    // Exchange two names in Drive, each in another spelling.
    v.rename("one", "between").await;
    v.rename("two", "ONE").await;
    v.rename("between", "TWO").await;
    v.published().await;
    v.agree("", &["ONE", "PHOTOS", "TWO"]).await;
    v.agree("PHOTOS", &["a.jpg"]).await;
    assert_eq!([v.id("PHOTOS/a.jpg").await, v.id("TWO").await], ids);
    assert_eq!(v.external("TWO").unwrap(), b"1");
    assert_eq!(v.external("ONE").unwrap(), b"2");
    assert!(v.trash().await.is_empty());
}

async fn independent_items(v: &Volume) {
    v.write("report.txt", b"outside");
    v.write("gone/x.txt", b"x");
    v.write("old.txt", b"old");
    v.published().await;
    // Drive can hold both names. The volume can't, and keeps what it has.
    put(&v.space, "/Report.txt", b"other").await;
    for _ in 0..2 {
        let status = v.scan().await;
        assert_eq!(paths(&status), ["Report.txt"], "{status:?}");
        assert!(status.issues[0].reason.contains("already uses"));
        assert_eq!(v.listed(""), ["gone", "old.txt", "report.txt"]);
        assert_eq!(v.external("report.txt").unwrap(), b"outside");
        assert_eq!(v.drive("/Report.txt").await.unwrap(), b"other");
        assert_eq!(v.drive("/report.txt").await.unwrap(), b"outside");
    }
    v.rename("Report.txt", "Other.txt").await;
    v.published().await;
    v.agree("", &["Other.txt", "gone", "old.txt", "report.txt"])
        .await;

    // A folder that was replaced in Drive, and its file along with it.
    let gone = v.space.node("/gone").await.unwrap().unwrap();
    gone.delete().await.unwrap();
    put(&v.space, "/Gone/X.txt", b"new").await;
    // A file that was replaced outside. The earlier one was deleted.
    let old = v.id("old.txt").await;
    fs::write(v.root.join("new"), b"replaced").unwrap();
    fs::remove_file(v.root.join("old.txt")).unwrap();
    fs::rename(v.root.join("new"), v.root.join("Old.txt")).unwrap();
    v.scan().await;
    v.published().await;
    v.agree("", &["Gone", "Old.txt", "Other.txt", "report.txt"])
        .await;
    v.agree("Gone", &["X.txt"]).await;
    assert_eq!(v.external("Gone/X.txt").unwrap(), b"new");
    assert_eq!(v.drive("/Old.txt").await.unwrap(), b"replaced");
    assert_ne!(v.id("Old.txt").await, old);
    assert_eq!(v.trash().await, ["gone", "old.txt"]);
}

async fn independent_folders(v: &Volume) {
    v.write("reports/first.txt", b"outside");
    v.published().await;
    let original = v.id("reports").await;
    put(&v.space, "/Reports/second.txt", b"inside").await;
    for _ in 0..2 {
        let status = v.scan().await;
        assert!(paths(&status).contains(&"Reports"), "{status:?}");
        assert_eq!(v.listed(""), ["reports"]);
        assert_eq!(v.listed("reports"), ["first.txt"]);
        assert_eq!(v.external("reports/first.txt").unwrap(), b"outside");
        assert_eq!(v.drive("/Reports/second.txt").await.unwrap(), b"inside");
    }
    v.rename("Reports", "New").await;
    v.published().await;
    v.agree("", &["New", "reports"]).await;
    v.agree("New", &["second.txt"]).await;
    assert_eq!(v.id("reports").await, original);
    assert!(v.trash().await.is_empty());
}

#[test]
fn a_new_spelling_outside_keeps_the_item() {
    run_local(async { renamed_outside(&Volume::emulated(true, true).await).await });
}

#[test]
fn a_new_spelling_in_drive_reaches_the_volume() {
    run_local(async { renamed_in_drive(&Volume::emulated(true, true).await).await });
}

#[test]
fn different_spellings_from_both_sides_settle_on_one() {
    run_local(async { renamed_on_both_sides(&Volume::emulated(true, true).await).await });
}

#[test]
fn names_that_differ_only_in_case_never_replace_each_other() {
    run_local(async { independent_items(&Volume::emulated(true, true).await).await });
    run_local(async { independent_folders(&Volume::emulated(true, true).await).await });
}

#[test]
#[ignore = "set FSYNC_CASEFOLD_DIR to a directory that ignores case, and FSYNC_TEST_MOUNT=smb for a share"]
fn spellings_on_a_real_volume_that_ignores_case() {
    run_local(async { renamed_outside(&Volume::real().await).await });
    run_local(async { renamed_in_drive(&Volume::real().await).await });
    run_local(async { renamed_on_both_sides(&Volume::real().await).await });
    run_local(async { independent_items(&Volume::real().await).await });
    run_local(async { independent_folders(&Volume::real().await).await });
}

/// Renaming a file and writing another one over it looks the same as
/// creating a file which received the inode number of a deleted one.
#[test]
fn a_reused_inode_number_never_takes_over_a_deleted_file() {
    run_local(async {
        let v = Volume::emulated(false, false).await;
        v.write("A", b"the deleted file");
        v.write("moved", b"moved");
        v.write("in/x", b"x");
        v.write("in/y", b"y");
        fs::create_dir(v.root.join("empty")).unwrap();
        v.write("stale/z", b"z");
        v.published().await;
        let deleted = [v.id("A").await, v.id("stale").await];
        let kept = [
            v.id("moved").await,
            v.id("in").await,
            v.id("in/x").await,
            v.id("empty").await,
        ];
        let rename = |from: &str, to: &str| {
            fs::rename(v.root.join(from), v.root.join(to)).unwrap();
        };
        rename("A", "B");
        v.write("B", b"an unrelated file");
        fs::remove_file(v.root.join("stale/z")).unwrap();
        rename("stale", "fresh");
        v.write("fresh/new", b"new");
        // Ordinary renames are still followed.
        rename("moved", "renamed");
        rename("in", "out");
        rename("empty", "Reports");
        v.scan().await;
        v.published().await;
        assert_eq!(v.drive("/B").await.unwrap(), b"an unrelated file");
        assert_ne!(v.id("B").await, deleted[0]);
        assert_ne!(v.id("fresh").await, deleted[1]);
        assert_eq!(v.trash().await, ["A", "stale"]);
        assert_eq!(
            [
                v.id("renamed").await,
                v.id("out").await,
                v.id("out/x").await,
                v.id("Reports").await
            ],
            kept
        );
        v.agree("", &["B", "Reports", "fresh", "out", "renamed"])
            .await;
        // Its history is still there, and separate from the new file.
        let old = v.space.node_by_id(deleted[0]).await.unwrap().unwrap();
        old.restore_from_trash().await.unwrap();
        v.published().await;
        assert_eq!(v.external("A").unwrap(), b"the deleted file");
        assert_eq!(v.external("B").unwrap(), b"an unrelated file");
    });
}
